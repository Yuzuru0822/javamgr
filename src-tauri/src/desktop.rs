//! Tauri 桌面适配层，不包含业务 dispatcher 实现。
//! 集成契约：AppState::init 返回 Arc<AppState>，events() 暴露 EventBus；
//! McpHost::new / WebHost::new 接收同一 Arc<AppState>。若并行任务签名不同，仅在此装配层对齐。

use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::Instant,
};

use async_trait::async_trait;
use java_mgr::{
    app::{AppState, HostReloader, NativeHost, PickFileOptions, UpdaterDispatch},
    contracts::{PortChangeReason, PortChangedEvent, Settings, UpdaterState, UpdaterStatus},
    error::{AppError, AppResult, IpcErrorCode},
    events::{EventBus, MCP_PORT_CHANGED, UPDATER_STATUS},
    mcp::McpHost,
    web::WebHost,
};
use serde_json::{json, Value};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, RunEvent, State, WindowEvent,
};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::runtime::Runtime;

const MAIN_WINDOW: &str = "main";
const MAIN_TRAY: &str = "main-tray";

#[derive(Clone)]
struct DesktopHosts {
    state: Arc<AppState>,
    mcp: Arc<McpHost>,
    web: Arc<WebHost>,
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl DesktopHosts {
    fn new(state: Arc<AppState>, web_root: PathBuf) -> Self {
        Self {
            mcp: Arc::new(McpHost::new(state.clone())),
            web: Arc::new(WebHost::new(state.clone()).with_root(web_root)),
            state,
            gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    async fn start(&self) {
        let _guard = self.gate.lock().await;
        if let Err(error) = self.start_mcp(false).await {
            eprintln!("MCP host startup failed: {error}");
        }
        if let Err(error) = self.web.start().await {
            eprintln!("Web host startup failed: {error}");
        }
    }

    async fn stop(&self) {
        let _guard = self.gate.lock().await;
        if let Err(error) = self.mcp.stop().await {
            eprintln!("MCP host shutdown failed: {error}");
        }
        if let Err(error) = tokio::fs::remove_file(self.state.mcp_port_file()).await {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("failed to remove MCP port file during desktop shutdown: {error}");
            }
        }
        if let Err(error) = self.web.stop().await {
            eprintln!("Web host shutdown failed: {error}");
        }
    }

    async fn start_mcp(&self, user_changed: bool) -> AppResult<()> {
        match self.mcp.start().await {
            Ok(info) => {
                let failed = info.error.is_some();
                if failed || user_changed {
                    self.state.events().emit(
                        MCP_PORT_CHANGED,
                        PortChangedEvent {
                            port: info.port,
                            reason: if failed {
                                PortChangeReason::BindFailed
                            } else {
                                PortChangeReason::UserChanged
                            },
                            occupant_name: info.occupant_name.clone(),
                        },
                    )?;
                }
                if let Some(error) = info.error {
                    eprintln!("MCP host is unavailable: {error}");
                }
                Ok(())
            }
            Err(error) => {
                self.state.events().emit(
                    MCP_PORT_CHANGED,
                    PortChangedEvent {
                        port: self.state.store().settings_snapshot().mcp_port,
                        reason: PortChangeReason::BindFailed,
                        occupant_name: None,
                    },
                )?;
                Err(error)
            }
        }
    }
}

impl DesktopHosts {
    async fn reload(&self, previous: Settings, current: Settings) -> AppResult<()> {
        let mcp_changed =
            previous.mcp_enabled != current.mcp_enabled || previous.mcp_port != current.mcp_port;
        let web_changed =
            previous.web_enabled != current.web_enabled || previous.web_port != current.web_port;
        if !mcp_changed && !web_changed {
            return Ok(());
        }

        let _guard = self.gate.lock().await;
        let mut first_error = None;
        if mcp_changed {
            if let Err(error) = self.start_mcp(true).await {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        if web_changed {
            if let Err(error) = self.web.start().await {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

struct DesktopHostReloader {
    hosts: Weak<DesktopHosts>,
}

impl DesktopHostReloader {
    fn new(hosts: &Arc<DesktopHosts>) -> Self {
        Self {
            hosts: Arc::downgrade(hosts),
        }
    }
}

#[async_trait]
impl HostReloader for DesktopHostReloader {
    async fn reload(&self, previous: Settings, current: Settings) -> AppResult<()> {
        let hosts = self
            .hosts
            .upgrade()
            .ok_or_else(|| internal_error("MCP/Web 宿主已停止，无法重载".to_owned()))?;
        hosts.reload(previous, current).await
    }
}

struct PendingUpdate {
    update: Update,
    bytes: Vec<u8>,
}

#[derive(Clone)]
struct DesktopUpdater {
    app: AppHandle,
    events: EventBus,
    shutdown: Weak<ShutdownCoordinator>,
    status: Arc<Mutex<UpdaterStatus>>,
    pending: Arc<tokio::sync::Mutex<Option<PendingUpdate>>>,
}

impl DesktopUpdater {
    fn new(app: AppHandle, events: EventBus, shutdown: &Arc<ShutdownCoordinator>) -> Self {
        Self {
            app,
            events,
            shutdown: Arc::downgrade(shutdown),
            status: Arc::new(Mutex::new(empty_updater_status(UpdaterState::Idle))),
            pending: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    fn snapshot(&self) -> UpdaterStatus {
        self.status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn publish_status(&self, status: UpdaterStatus) {
        // 同一 EventBus 同时服务桌面 forward_events 与 Web SSE，不在这里直接 app.emit 造成双发。
        if let Err(error) = self.events.emit(UPDATER_STATUS, status) {
            eprintln!("failed to publish updater status to shared event bus: {error}");
        }
    }

    fn set_status(&self, status: UpdaterStatus) {
        *self
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = status.clone();
        self.publish_status(status);
    }

    fn begin_check(&self) -> UpdaterStatus {
        let checking = {
            let mut current = self
                .status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if matches!(
                current.state,
                UpdaterState::Checking | UpdaterState::Downloading
            ) {
                return current.clone();
            }

            // 检查当前状态与迁移到 Checking 必须在同一临界区，避免并发检查重复下载。
            *current = empty_updater_status(UpdaterState::Checking);
            current.clone()
        };
        self.publish_status(checking.clone());
        let this = self.clone();
        tauri::async_runtime::spawn(async move {
            this.check_and_download().await;
        });
        checking
    }

    async fn check_and_download(self) {
        if let Err(error) = self.download_latest().await {
            self.set_status(UpdaterStatus {
                error: Some(error),
                ..empty_updater_status(UpdaterState::Error)
            });
        }
    }

    async fn download_latest(&self) -> Result<(), String> {
        let app = &self.app;
        let update = app
            .updater()
            .map_err(|error| error.to_string())?
            .check()
            .await
            .map_err(|error| error.to_string())?;

        let Some(update) = update else {
            self.set_status(UpdaterStatus {
                version: Some(app.package_info().version.to_string()),
                ..empty_updater_status(UpdaterState::NotAvailable)
            });
            return Ok(());
        };

        let version = update.version.clone();
        self.set_status(UpdaterStatus {
            version: Some(version.clone()),
            ..empty_updater_status(UpdaterState::Available)
        });
        self.set_status(UpdaterStatus {
            version: Some(version.clone()),
            transferred: Some(0),
            ..empty_updater_status(UpdaterState::Downloading)
        });

        let progress_self = self.clone();
        let progress_version = version.clone();
        let started_at = Instant::now();
        let mut transferred = 0_u64;
        let bytes = update
            .download(
                move |chunk_length, total| {
                    transferred = transferred.saturating_add(chunk_length as u64);
                    let elapsed_seconds = started_at.elapsed().as_secs_f64();
                    progress_self.set_status(UpdaterStatus {
                        version: Some(progress_version.clone()),
                        percent: total.filter(|total| *total > 0).map(|total| {
                            (transferred as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
                        }),
                        transferred: Some(transferred),
                        total,
                        bytes_per_second: (elapsed_seconds > 0.0)
                            .then_some(transferred as f64 / elapsed_seconds),
                        ..empty_updater_status(UpdaterState::Downloading)
                    });
                },
                || {},
            )
            .await
            .map_err(|error| error.to_string())?;

        *self.pending.lock().await = Some(PendingUpdate { update, bytes });
        self.set_status(UpdaterStatus {
            version: Some(version),
            ..empty_updater_status(UpdaterState::Downloaded)
        });
        Ok(())
    }

    async fn install_now(&self) -> AppResult<()> {
        if self.pending.lock().await.is_none() {
            return Ok(());
        }

        let version = self.snapshot().version;
        let shutdown = self
            .shutdown
            .upgrade()
            .ok_or_else(|| internal_error("应用已退出，无法安装更新".to_owned()))?;
        // Windows updater 会调用 cleanup_before_exit，可能绕过 RunEvent；先走同一幂等收尾。
        shutdown.shutdown().await;
        let installed = {
            let pending = self.pending.lock().await;
            if let Some(pending) = pending.as_ref() {
                pending
                    .update
                    .install(&pending.bytes)
                    .map_err(|error| error.to_string())
            } else {
                Ok(())
            }
        };

        match installed {
            Ok(()) => {
                // install 在未自动结束进程的平台会返回；业务已收尾时绝不让 GUI 半退出驻留。
                self.app.exit(0);
                Ok(())
            }
            Err(error) => {
                eprintln!("update installation failed after shutdown; continuing exit: {error}");
                self.set_status(UpdaterStatus {
                    version,
                    error: Some(error.clone()),
                    ..empty_updater_status(UpdaterState::Error)
                });
                // 收尾不可逆向重试；显式记录 Error 并继续退出，避免业务全关但 GUI 存活。
                self.app.exit(1);
                Err(internal_error(error))
            }
        }
    }
}

#[async_trait]
impl UpdaterDispatch for DesktopUpdater {
    async fn check(&self) -> AppResult<UpdaterStatus> {
        Ok(self.begin_check())
    }

    async fn install(&self) -> AppResult<()> {
        self.install_now().await
    }

    fn state(&self) -> UpdaterStatus {
        self.snapshot()
    }
}

struct TauriNativeHost {
    app: AppHandle,
}

impl TauriNativeHost {
    fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

#[async_trait]
impl NativeHost for TauriNativeHost {
    async fn pick_file(&self, options: PickFileOptions) -> AppResult<Option<String>> {
        let mut builder = self.app.dialog().file();
        if let Some(window) = self.app.get_webview_window(MAIN_WINDOW) {
            builder = builder.set_parent(&window);
        }
        if let Some(title) = options.title {
            builder = builder.set_title(title);
        }
        for filter in options.filters.unwrap_or_default() {
            let extensions: Vec<&str> = filter.extensions.iter().map(String::as_str).collect();
            builder = builder.add_filter(filter.name, &extensions);
        }

        let selected = if options.directory.unwrap_or(false) {
            builder.blocking_pick_folder()
        } else {
            builder.blocking_pick_file()
        };
        let Some(selected) = selected else {
            return Ok(None);
        };
        let path = selected
            .into_path()
            .map_err(|error| internal_error(format!("selected path is not local: {error}")))?;
        Ok(Some(path.to_string_lossy().into_owned()))
    }
}

struct ShutdownCoordinator {
    state: Arc<AppState>,
    hosts: Arc<DesktopHosts>,
    started: AtomicBool,
    completed: AtomicBool,
    gate: tokio::sync::Mutex<()>,
}

impl ShutdownCoordinator {
    fn new(state: Arc<AppState>, hosts: Arc<DesktopHosts>) -> Self {
        Self {
            state,
            hosts,
            started: AtomicBool::new(false),
            completed: AtomicBool::new(false),
            gate: tokio::sync::Mutex::new(()),
        }
    }

    fn started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    fn completed(&self) -> bool {
        self.completed.load(Ordering::SeqCst)
    }

    fn mark_started(&self) -> bool {
        self.started.swap(true, Ordering::SeqCst)
    }

    async fn shutdown(&self) {
        let _guard = self.gate.lock().await;
        if self.completed() {
            return;
        }
        self.started.store(true, Ordering::SeqCst);
        // AppState::shutdown 负责日志 drain 与配置的 keep/stopAll；随后关闭网络宿主。
        if let Err(error) = self.state.shutdown().await {
            eprintln!("application state shutdown failed: {error}");
        }
        self.hosts.stop().await;
        self.completed.store(true, Ordering::SeqCst);
    }
}

fn empty_updater_status(state: UpdaterState) -> UpdaterStatus {
    UpdaterStatus {
        state,
        version: None,
        percent: None,
        transferred: None,
        total: None,
        bytes_per_second: None,
        error: None,
    }
}

fn internal_error(message: String) -> AppError {
    AppError {
        code: IpcErrorCode::Internal,
        message,
        details: None,
    }
}

// 所有桌面请求经 AppState::dispatch 统一处理，错误形状由 AppError 保持。
/// 桌面与 Web 共用同一个 dispatcher，包括全部 updater:* 通道。
#[tauri::command]
async fn invoke_channel(
    state: State<'_, Arc<AppState>>,
    channel: String,
    payload: Value,
) -> AppResult<Value> {
    state.inner().dispatch(&channel, payload).await
}

/// 保留旧 Tauri command 名称，但校验与 NativeHost 调用统一走 app:pickFile。
#[tauri::command]
async fn pick_file(state: State<'_, Arc<AppState>>, options: Value) -> AppResult<Value> {
    state.inner().dispatch("app:pickFile", options).await
}

pub fn run(runtime: Arc<Runtime>) {
    let setup_runtime = runtime.clone();
    let close_runtime = runtime.clone();

    let app = tauri::Builder::default()
        // 单实例插件必须最先注册；其屏障完成后才执行下面的业务 setup。
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![invoke_channel, pick_file])
        .setup(move |app| {
            // AppState、MCP/Web 只能在单实例屏障后初始化，第二实例不得产生业务副作用。
            let state = setup_runtime.block_on(AppState::init()).map_err(|error| {
                eprintln!("application state initialization failed: {error}");
                error
            })?;
            let web_root = if cfg!(debug_assertions) {
                std::env::current_dir()?.join("out").join("renderer")
            } else {
                app.path().resource_dir()?.join("out").join("renderer")
            };
            let hosts = Arc::new(DesktopHosts::new(state.clone(), web_root));
            let shutdown = Arc::new(ShutdownCoordinator::new(state.clone(), hosts.clone()));
            let updater =
                DesktopUpdater::new(app.handle().clone(), state.events().clone(), &shutdown);

            state.set_updater(Arc::new(updater));
            state.set_native_host(Arc::new(TauriNativeHost::new(app.handle().clone())));
            state.set_host_reloader(Arc::new(DesktopHostReloader::new(&hosts)));
            app.manage(state.clone());
            app.manage(shutdown);

            setup_tray(app.handle())?;
            forward_events(app.handle().clone(), state);
            setup_runtime.block_on(hosts.start());
            Ok(())
        })
        .on_window_event(move |window, event| {
            let WindowEvent::CloseRequested { api, .. } = event else {
                return;
            };
            let app = window.app_handle();
            let Some(shutdown) = app.try_state::<Arc<ShutdownCoordinator>>() else {
                return;
            };
            if shutdown.started() {
                return;
            }
            let Some(state) = app.try_state::<Arc<AppState>>() else {
                return;
            };
            let state = state.inner().clone();
            match close_runtime.block_on(state.dispatch("settings:get", json!({}))) {
                Ok(settings)
                    if settings.get("closeToTray").and_then(Value::as_bool) == Some(true) =>
                {
                    api.prevent_close();
                    if let Err(error) = window.hide() {
                        eprintln!("failed to hide main window: {error}");
                    }
                }
                Ok(_) => {}
                Err(error) => {
                    // 读取失败保持旧默认值：关闭到托盘，不意外终止托管进程管理器。
                    eprintln!("failed to read close-to-tray setting: {error}");
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .build(tauri::generate_context!())
        .unwrap_or_else(|error| panic!("failed to build Tauri application: {error}"));

    app.run(move |app_handle, event| {
        let RunEvent::ExitRequested { api, .. } = event else {
            return;
        };
        let Some(app_shutdown) = app_handle.try_state::<Arc<ShutdownCoordinator>>() else {
            return;
        };
        if app_shutdown.completed() {
            return;
        }
        api.prevent_exit();
        if app_shutdown.mark_started() {
            return;
        }

        let app_handle = app_handle.clone();
        let shutdown = app_shutdown.inner().clone();
        tauri::async_runtime::spawn(async move {
            shutdown.shutdown().await;
            app_handle.exit(0);
        });
    });
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn dispatch_from_tray(app: &AppHandle, channel: &'static str) {
    let state = app.state::<Arc<AppState>>().inner().clone();
    tauri::async_runtime::spawn(async move {
        if let Err(error) = state.dispatch(channel, json!({})).await {
            eprintln!("tray command {channel} failed: {error}");
        }
    });
}

fn setup_tray(app: &AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "显示面板", true, None::<&str>)?;
    let start_all = MenuItem::with_id(app, "start-all", "全部启动", true, None::<&str>)?;
    let stop_all = MenuItem::with_id(app, "stop-all", "全部停止", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &start_all, &stop_all, &quit])?;

    let icon = app
        .default_window_icon()
        .expect("Tauri bundle icons are configured")
        .clone();

    TrayIconBuilder::with_id(MAIN_TRAY)
        .icon(icon)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .tooltip("Java 进程管理器")
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show" => show_main_window(app),
            "start-all" => dispatch_from_tray(app, "projects:startAll"),
            "stop-all" => dispatch_from_tray(app, "projects:stopAll"),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

fn forward_events(app: AppHandle, state: Arc<AppState>) {
    tauri::async_runtime::spawn(async move {
        let mut events = state.events().subscribe();
        loop {
            match events.recv().await {
                Ok(event) => {
                    if event.channel == MCP_PORT_CHANGED {
                        if let Some(tray) = app.tray_by_id(MAIN_TRAY) {
                            let tooltip = match (
                                event.payload.get("port").and_then(Value::as_u64),
                                event.payload.get("reason").and_then(Value::as_str),
                            ) {
                                (Some(port), Some("bind-failed")) => {
                                    format!("Java 进程管理器 — MCP 端口 {port} 被占用")
                                }
                                (Some(port), _) => format!("Java 进程管理器（MCP :{port}）"),
                                _ => "Java 进程管理器".to_owned(),
                            };
                            let _ = tray.set_tooltip(Some(tooltip));
                        }
                    }
                    if let Err(error) = app.emit(&event.channel, event.payload) {
                        eprintln!("failed to forward application event: {error}");
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    eprintln!("desktop event consumer lagged; skipped {skipped} events");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}
