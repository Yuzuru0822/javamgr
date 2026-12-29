//! Tauri 桌面适配层，不包含业务 dispatcher 实现。
//! 集成契约：AppState::init 返回 Arc<AppState>，events() 暴露 EventBus；
//! McpHost::new / WebHost::new 接收同一 Arc<AppState>。若并行任务签名不同，仅在此装配层对齐。

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

use java_mgr::{
    app::AppState,
    contracts::{UpdaterState, UpdaterStatus},
    error::{AppError, AppResult, IpcErrorCode},
    events::{EventBus, MCP_PORT_CHANGED, UPDATER_STATUS},
    mcp::McpHost,
    web::WebHost,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, RunEvent, State, WebviewWindow, WindowEvent,
};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_updater::{Update, UpdaterExt};
use tokio::runtime::Runtime;

const MAIN_WINDOW: &str = "main";
const MAIN_TRAY: &str = "main-tray";

#[derive(Clone)]
struct DesktopHosts {
    mcp: Arc<McpHost>,
    web: Arc<WebHost>,
}

impl DesktopHosts {
    fn new(state: Arc<AppState>) -> Self {
        Self {
            mcp: Arc::new(McpHost::new(state.clone())),
            web: Arc::new(WebHost::new(state)),
        }
    }

    async fn start(&self) {
        if let Err(error) = self.mcp.start().await {
            eprintln!("MCP host startup failed: {error}");
        }
        if let Err(error) = self.web.start().await {
            eprintln!("Web host startup failed: {error}");
        }
    }

    async fn stop(&self) {
        if let Err(error) = self.mcp.stop().await {
            eprintln!("MCP host shutdown failed: {error}");
        }
        if let Err(error) = self.web.stop().await {
            eprintln!("Web host shutdown failed: {error}");
        }
    }
}

struct PendingUpdate {
    update: Update,
    bytes: Vec<u8>,
}

struct DesktopUpdater {
    events: EventBus,
    status: Mutex<UpdaterStatus>,
    pending: tokio::sync::Mutex<Option<PendingUpdate>>,
}

impl DesktopUpdater {
    fn new(events: EventBus) -> Self {
        Self {
            events,
            status: Mutex::new(empty_updater_status(UpdaterState::Idle)),
            pending: tokio::sync::Mutex::new(None),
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

    fn begin_check(self: &Arc<Self>, app: &AppHandle) -> UpdaterStatus {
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
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            this.check_and_download(app).await;
        });
        checking
    }

    async fn check_and_download(self: Arc<Self>, app: AppHandle) {
        if let Err(error) = self.download_latest(&app).await {
            self.set_status(
                UpdaterStatus {
                    error: Some(error),
                    ..empty_updater_status(UpdaterState::Error)
                },
            );
        }
    }

    async fn download_latest(self: &Arc<Self>, app: &AppHandle) -> Result<(), String> {
        let update = app
            .updater()
            .map_err(|error| error.to_string())?
            .check()
            .await
            .map_err(|error| error.to_string())?;

        let Some(update) = update else {
            self.set_status(
                UpdaterStatus {
                    version: Some(app.package_info().version.to_string()),
                    ..empty_updater_status(UpdaterState::NotAvailable)
                },
            );
            return Ok(());
        };

        let version = update.version.clone();
        self.set_status(
            UpdaterStatus {
                version: Some(version.clone()),
                ..empty_updater_status(UpdaterState::Available)
            },
        );
        self.set_status(
            UpdaterStatus {
                version: Some(version.clone()),
                transferred: Some(0),
                ..empty_updater_status(UpdaterState::Downloading)
            },
        );

        let progress_self = self.clone();
        let progress_version = version.clone();
        let started_at = Instant::now();
        let mut transferred = 0_u64;
        let bytes = update
            .download(
                move |chunk_length, total| {
                    transferred = transferred.saturating_add(chunk_length as u64);
                    let elapsed_seconds = started_at.elapsed().as_secs_f64();
                    progress_self.set_status(
                        UpdaterStatus {
                            version: Some(progress_version.clone()),
                            percent: total.filter(|total| *total > 0).map(|total| {
                                (transferred as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
                            }),
                            transferred: Some(transferred),
                            total,
                            bytes_per_second: (elapsed_seconds > 0.0)
                                .then_some(transferred as f64 / elapsed_seconds),
                            ..empty_updater_status(UpdaterState::Downloading)
                        },
                    );
                },
                || {},
            )
            .await
            .map_err(|error| error.to_string())?;

        *self.pending.lock().await = Some(PendingUpdate { update, bytes });
        self.set_status(
            UpdaterStatus {
                version: Some(version),
                ..empty_updater_status(UpdaterState::Downloaded)
            },
        );
        Ok(())
    }

    async fn install_now(
        &self,
        app: AppHandle,
        shutdown: Arc<ShutdownCoordinator>,
    ) -> AppResult<()> {
        if self.pending.lock().await.is_none() {
            return Ok(());
        }

        let version = self.snapshot().version;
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
                app.exit(0);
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
                app.exit(1);
                Err(internal_error(error))
            }
        }
    }
}

struct ShutdownCoordinator {
    state: Arc<AppState>,
    hosts: DesktopHosts,
    started: AtomicBool,
    completed: AtomicBool,
    gate: tokio::sync::Mutex<()>,
}

impl ShutdownCoordinator {
    fn new(state: Arc<AppState>, hosts: DesktopHosts) -> Self {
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

fn to_json(value: impl serde::Serialize) -> AppResult<Value> {
    serde_json::to_value(value).map_err(|error| internal_error(error.to_string()))
}

/// 桌面与 Web 共用逻辑通道；只有桌面更新器在这里截获，其余请求直接进入共享 dispatcher。
#[tauri::command]
async fn invoke_channel(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    updater: State<'_, Arc<DesktopUpdater>>,
    shutdown: State<'_, Arc<ShutdownCoordinator>>,
    channel: String,
    payload: Value,
) -> AppResult<Value> {
    match channel.as_str() {
        "updater:check" => to_json(updater.begin_check(&app)),
        "updater:getState" => to_json(updater.snapshot()),
        "updater:installNow" => {
            updater.install_now(app, shutdown.inner().clone()).await?;
            Ok(Value::Null)
        }
        _ => state.inner().dispatch(&channel, payload).await,
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PickFileOptions {
    title: Option<String>,
    directory: bool,
    filters: Vec<PickFileFilter>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PickFileFilter {
    name: String,
    extensions: Vec<String>,
}

/// 原生文件／目录选择；取消返回 null，JSON 形状与旧 app:pickFile 通道一致。
#[tauri::command]
async fn pick_file(window: WebviewWindow, options: PickFileOptions) -> AppResult<Value> {
    let mut builder = window.dialog().file().set_parent(&window);
    if let Some(title) = options.title {
        builder = builder.set_title(title);
    }
    for filter in options.filters {
        let extensions: Vec<&str> = filter.extensions.iter().map(String::as_str).collect();
        builder = builder.add_filter(filter.name, &extensions);
    }

    let selected = if options.directory {
        builder.blocking_pick_folder()
    } else {
        builder.blocking_pick_file()
    };
    let Some(selected) = selected else {
        return Ok(Value::Null);
    };
    let path = selected
        .into_path()
        .map_err(|error| internal_error(format!("selected path is not local: {error}")))?;
    Ok(Value::String(path.to_string_lossy().into_owned()))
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
            let hosts = DesktopHosts::new(state.clone());
            let updater = Arc::new(DesktopUpdater::new(state.events().clone()));
            let shutdown = Arc::new(ShutdownCoordinator::new(state.clone(), hosts.clone()));
            app.manage(state.clone());
            app.manage(hosts.clone());
            app.manage(updater);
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
            if app.state::<Arc<ShutdownCoordinator>>().started() {
                return;
            }
            let state = app.state::<Arc<AppState>>().inner().clone();
            match close_runtime.block_on(state.dispatch("settings:get", json!({}))) {
                Ok(settings) if settings.get("closeToTray").and_then(Value::as_bool) == Some(true) => {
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

    let app_shutdown = app.state::<Arc<ShutdownCoordinator>>().inner().clone();
    app.run(move |app_handle, event| {
        let RunEvent::ExitRequested { api, .. } = event else {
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
        let shutdown = app_shutdown.clone();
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

    // 与原 Electron 占位图标一致：无外部资产的 16×16 绿色图标。
    let mut rgba = Vec::with_capacity(16 * 16 * 4);
    for _ in 0..(16 * 16) {
        rgba.extend_from_slice(&[46, 204, 113, 255]);
    }

    TrayIconBuilder::with_id(MAIN_TRAY)
        .icon(Image::new_owned(rgba, 16, 16))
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
                            let _ = tray.set_tooltip(tooltip);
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
