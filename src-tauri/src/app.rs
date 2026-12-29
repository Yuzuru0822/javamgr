use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, RwLock},
};

use async_trait::async_trait;
use path_clean::PathClean;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{
    build::{BuildCatalog, BuildRunner, BuildTreeKiller, SystemBuildProcessFactory},
    config::{ensure_dirs, AppPaths, ConfigStore},
    contracts::{
        EncodingOverride, ExitPolicy, Jdk, LogChunk, Maven, McpInfo, Project, ProjectRuntimeState,
        RunStatus, Settings, StatusChangedEvent, UpdaterStatus, WebInfo,
    },
    error::{AppError, AppResult, IpcErrorCode},
    events::{EventBus, LOG_APPENDED, PROC_STATUS_CHANGED},
    log::{
        manager::{LogConfigProvider, LogManager, LogManagerOptions, ProjectLogConfig},
        store::LogStoreLimits,
    },
    process::{
        ProcessCatalog, ProcessManager, ProcessManagerOptions, ProcessOps, RunSpawner,
        WindowsProcessOps,
    },
};

const EVENT_CAPACITY: usize = 1024;
const STDOUT_LOG_DIR_NAME: &str = "javamgr-logs";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PickFileFilter {
    pub name: String,
    pub extensions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PickFileOptions {
    pub title: Option<String>,
    pub directory: Option<bool>,
    pub filters: Option<Vec<PickFileFilter>>,
}

#[async_trait]
pub trait UpdaterDispatch: Send + Sync {
    async fn check(&self) -> AppResult<UpdaterStatus>;
    async fn install(&self) -> AppResult<()>;
    fn state(&self) -> UpdaterStatus;
}

#[async_trait]
pub trait NativeHost: Send + Sync {
    async fn pick_file(&self, options: PickFileOptions) -> AppResult<Option<String>>;
}

#[async_trait]
pub trait HostReloader: Send + Sync {
    async fn reload(&self, previous: Settings, current: Settings) -> AppResult<()>;
}

struct StoreCatalog {
    store: Arc<ConfigStore>,
}

#[async_trait]
impl ProcessCatalog for StoreCatalog {
    async fn get_project(&self, project_id: &str) -> Option<Project> {
        self.store.project_snapshot(project_id)
    }

    async fn get_jdk(&self, jdk_id: &str) -> Option<Jdk> {
        self.store.jdk_snapshot(jdk_id)
    }

    async fn settings(&self) -> Settings {
        self.store.settings_snapshot()
    }

    async fn list_projects(&self) -> Vec<Project> {
        self.store.projects_snapshot()
    }
}

#[async_trait]
impl BuildCatalog for StoreCatalog {
    async fn get_project(&self, project_id: &str) -> AppResult<Option<Project>> {
        Ok(self.store.project_snapshot(project_id))
    }

    async fn get_jdk(&self, jdk_id: &str) -> AppResult<Option<Jdk>> {
        Ok(self.store.jdk_snapshot(jdk_id))
    }

    async fn get_maven(&self, maven_id: &str) -> AppResult<Option<Maven>> {
        Ok(self.store.maven_snapshot(maven_id))
    }
}

impl LogConfigProvider for StoreCatalog {
    fn project(&self, project_id: &str) -> Option<ProjectLogConfig> {
        self.store
            .project_snapshot(project_id)
            .map(|project| ProjectLogConfig {
                id: project.id,
                log_file_path: project.log_file_path.map(PathBuf::from),
                encoding_override: project.encoding_override.unwrap_or(EncodingOverride::Auto),
            })
    }

    fn log_limits(&self) -> LogStoreLimits {
        let settings = self.store.settings_snapshot();
        LogStoreLimits {
            max_file_bytes: u64::from(settings.log_max_file_mb).saturating_mul(1024 * 1024),
            max_rotations: settings.log_max_rotations,
            runs_to_keep: settings.log_runs_to_keep as usize,
            retention_ms: u64::from(settings.log_retention_days)
                .saturating_mul(24 * 60 * 60 * 1000),
            max_total_bytes: settings.log_max_total_mb.saturating_mul(1024 * 1024),
        }
    }

    fn tail_initial_lines(&self) -> usize {
        self.store.settings_snapshot().tail_initial_lines as usize
    }
}

struct ProcessOpsTreeKiller {
    ops: Arc<dyn ProcessOps>,
}

#[async_trait]
impl BuildTreeKiller for ProcessOpsTreeKiller {
    async fn kill_tree(&self, pid: u32, timeout: std::time::Duration) -> io::Result<()> {
        let result = self.ops.kill_tree(pid, timeout).await;
        if result.ok {
            Ok(())
        } else {
            Err(io::Error::other(
                result
                    .error
                    .unwrap_or_else(|| "终止构建进程树失败".to_owned()),
            ))
        }
    }
}

struct ProcessLogBridge {
    store: Arc<ConfigStore>,
    process: OnceLock<ProcessManager>,
    logs: OnceLock<Arc<LogManager>>,
    active_runs: Mutex<HashMap<String, String>>,
}

impl ProcessLogBridge {
    fn handle_status(&self, event: StatusChangedEvent) {
        let Some(logs) = self.logs.get() else {
            return;
        };
        match event.status {
            RunStatus::Starting | RunStatus::Running => {
                let Some(process) = self.process.get() else {
                    return;
                };
                let run_id = process.current_run_id(&event.project_id).or_else(|| {
                    // Legacy reidentified file routes have no run id. They can still tail the
                    // configured file; stdout remains history-only because no pipe survives.
                    self.store
                        .project_snapshot(&event.project_id)
                        .filter(|project| project.log_file_path.is_some())
                        .map(|_| format!("reidentified-{}", event.start_time.unwrap_or_default()))
                });
                let Some(run_id) = run_id else {
                    return;
                };
                let unchanged = self
                    .active_runs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(&event.project_id)
                    == Some(&run_id);
                if unchanged {
                    return;
                }
                match logs.start_run(&event.project_id, &run_id) {
                    Ok(()) => {
                        self.active_runs
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(event.project_id, run_id);
                    }
                    Err(error) => eprintln!(
                        "failed to start log route for {}: {error}",
                        event.project_id
                    ),
                }
            }
            RunStatus::Stopped | RunStatus::AbnormalExit => {
                let active = self
                    .active_runs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&event.project_id)
                    .is_some();
                if active {
                    if let Err(error) = logs.finish_run(&event.project_id) {
                        eprintln!(
                            "failed to finish log route for {}: {error}",
                            event.project_id
                        );
                    }
                }
            }
        }
    }
}

pub struct AppState {
    paths: AppPaths,
    store: Arc<ConfigStore>,
    process: ProcessManager,
    logs: Arc<LogManager>,
    build: BuildRunner,
    events: EventBus,
    web_root: PathBuf,
    mcp_info: RwLock<Option<McpInfo>>,
    web_info: RwLock<Option<WebInfo>>,
    updater: RwLock<Option<Arc<dyn UpdaterDispatch>>>,
    native_host: RwLock<Option<Arc<dyn NativeHost>>>,
    host_reloader: RwLock<Option<Arc<dyn HostReloader>>>,
    shutdown_gate: tokio::sync::Mutex<()>,
}

impl AppState {
    pub async fn init() -> AppResult<Arc<Self>> {
        let root = std::env::var_os("APPDATA")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .or_else(|| std::env::var_os("HOME"))
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
                    .map(|home| home.join("AppData").join("Roaming"))
            })
            .ok_or_else(|| AppError {
                code: IpcErrorCode::Internal,
                message: "无法确定应用数据目录：APPDATA 与用户主目录均不可用".to_owned(),
                details: None,
            })?
            .join("javamgr");
        Self::init_with_paths(AppPaths::new(root)).await
    }

    pub async fn init_with_paths(paths: AppPaths) -> AppResult<Arc<Self>> {
        let ops: Arc<dyn ProcessOps> = Arc::new(WindowsProcessOps::new());
        Self::init_with_paths_and_process_ops(paths, ops).await
    }

    /// Platform-process injection keeps lifecycle tests hermetic. Production callers use
    /// `init`/`init_with_paths`, which always select WindowsProcessOps and RunSpawner.
    #[doc(hidden)]
    pub async fn init_with_paths_and_process_ops(
        paths: AppPaths,
        ops: Arc<dyn ProcessOps>,
    ) -> AppResult<Arc<Self>> {
        ensure_dirs(&paths).await?;
        let store = ConfigStore::init(paths.clone()).await?;
        let events = EventBus::new(EVENT_CAPACITY);
        let catalog = Arc::new(StoreCatalog {
            store: Arc::clone(&store),
        });
        let bridge = Arc::new(ProcessLogBridge {
            store: Arc::clone(&store),
            process: OnceLock::new(),
            logs: OnceLock::new(),
            active_runs: Mutex::new(HashMap::new()),
        });

        let status_events = events.clone();
        let status_bridge = Arc::clone(&bridge);
        let process = ProcessManager::with_options(
            catalog.clone(),
            ops.clone(),
            Arc::new(RunSpawner::new()),
            paths.runs_file.clone(),
            ProcessManagerOptions {
                broadcaster: Some(Arc::new(move |event| {
                    if let Err(error) = status_events.emit(PROC_STATUS_CHANGED, event.clone()) {
                        eprintln!("failed to publish process status: {error}");
                    }
                    status_bridge.handle_status(event);
                })),
                ..ProcessManagerOptions::default()
            },
        );
        let _ = bridge.process.set(process.clone());

        let settings = store.settings_snapshot();
        let (logs_dir, storage_error) =
            match resolve_stdout_log_dir(&settings.stdout_log_dir, &paths.logs_dir) {
                Ok(directory) => {
                    if let Err(error) = validate_stdout_log_dir(&directory).await {
                        (
                            paths
                                .user_data_dir
                                .join("invalid-stdout-log-parent")
                                .join(STDOUT_LOG_DIR_NAME),
                            Some(error.message),
                        )
                    } else {
                        (directory, None)
                    }
                }
                Err(error) => (
                    paths
                        .user_data_dir
                        .join("invalid-stdout-log-parent")
                        .join(STDOUT_LOG_DIR_NAME),
                    Some(error.message),
                ),
            };
        let log_events = events.clone();
        let mark_process = process.clone();
        let logs = Arc::new(LogManager::with_options(LogManagerOptions {
            config: catalog.clone(),
            logs_dir,
            legacy_logs_dir: Some(paths.logs_dir.clone()),
            storage_error,
            broadcaster: Some(Arc::new(move |chunk: LogChunk| {
                if let Err(error) = log_events.emit(LOG_APPENDED, chunk) {
                    eprintln!("failed to publish log chunk: {error}");
                }
            })),
            mark_running: Some(Arc::new(move |project_id| {
                if let Some(run_id) = mark_process.current_run_id(project_id) {
                    mark_process.mark_running_for_run(project_id, &run_id);
                }
            })),
            ..LogManagerOptions::new(paths.logs_dir.clone(), catalog.clone())
        }));
        let _ = bridge.logs.set(Arc::clone(&logs));

        let build = BuildRunner::new(
            catalog,
            events.clone(),
            Arc::new(SystemBuildProcessFactory),
            Arc::new(ProcessOpsTreeKiller { ops }),
        );
        let state = Arc::new(Self {
            web_root: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("out")
                .join("renderer"),
            paths,
            store,
            process,
            logs,
            build,
            events,
            mcp_info: RwLock::new(None),
            web_info: RwLock::new(None),
            updater: RwLock::new(None),
            native_host: RwLock::new(None),
            host_reloader: RwLock::new(None),
            shutdown_gate: tokio::sync::Mutex::new(()),
        });

        // Reidentification failure is non-fatal, matching the legacy startup behavior.
        if let Err(error) = state.process.initialize().await {
            eprintln!("process reidentification failed; continuing startup: {error}");
        }
        Ok(state)
    }

    pub fn events(&self) -> &EventBus {
        &self.events
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub fn store(&self) -> &Arc<ConfigStore> {
        &self.store
    }

    pub fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    pub fn mcp_port_file(&self) -> &Path {
        &self.paths.mcp_port_file
    }

    pub fn bridge_command(&self) -> String {
        let executable = std::env::current_exe()
            .unwrap_or_else(|_| PathBuf::from("javamgr"))
            .to_string_lossy()
            .into_owned();
        format!("\"{executable}\" --mcp-stdio")
    }

    pub fn mcp_info(&self) -> McpInfo {
        if let Some(info) = self
            .mcp_info
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return info;
        }
        let settings = self.store.settings_snapshot();
        McpInfo {
            enabled: false,
            port: settings.mcp_port,
            url: format!("http://127.0.0.1:{}/mcp", settings.mcp_port),
            bridge_command: self.bridge_command(),
            error: None,
            occupant_name: None,
        }
    }

    pub fn set_mcp_info(&self, info: McpInfo) {
        *self
            .mcp_info
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(info);
    }

    pub fn web_info(&self) -> WebInfo {
        if let Some(info) = self
            .web_info
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return info;
        }
        let settings = self.store.settings_snapshot();
        WebInfo {
            enabled: false,
            port: settings.web_port,
            url: format!("http://127.0.0.1:{}", settings.web_port),
            error: None,
        }
    }

    pub fn set_web_info(&self, info: WebInfo) {
        *self
            .web_info
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(info);
    }

    pub fn web_root(&self) -> &Path {
        &self.web_root
    }

    pub fn set_updater(&self, updater: Arc<dyn UpdaterDispatch>) {
        *self
            .updater
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(updater);
    }

    pub fn set_native_host(&self, host: Arc<dyn NativeHost>) {
        *self
            .native_host
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(host);
    }

    pub fn set_host_reloader(&self, reloader: Arc<dyn HostReloader>) {
        *self
            .host_reloader
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reloader);
    }

    pub(crate) fn updater(&self) -> Option<Arc<dyn UpdaterDispatch>> {
        self.updater
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn native_host(&self) -> Option<Arc<dyn NativeHost>> {
        self.native_host
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn host_reloader(&self) -> Option<Arc<dyn HostReloader>> {
        self.host_reloader
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn runtime(&self, project_id: &str) -> ProjectRuntimeState {
        self.process
            .get_runtime_state(project_id)
            .unwrap_or(ProjectRuntimeState {
                status: RunStatus::Stopped,
                pid: None,
                start_time: None,
                uptime_ms: None,
                exit_code: None,
                note: None,
            })
    }

    pub(crate) fn process(&self) -> &ProcessManager {
        &self.process
    }

    pub(crate) fn logs(&self) -> &LogManager {
        &self.logs
    }

    pub(crate) fn build(&self) -> &BuildRunner {
        &self.build
    }

    pub async fn dispatch(&self, channel: &str, payload: Value) -> AppResult<Value> {
        crate::commands::dispatch(self, channel, payload).await
    }

    pub async fn call_mcp_tool(&self, name: &str, args: Value) -> AppResult<Value> {
        crate::commands::call_mcp_tool(self, name, args).await
    }

    pub fn resolve_project(&self, input: &str) -> AppResult<Project> {
        crate::commands::resolve_project(&self.store.projects_snapshot(), input)
    }

    pub async fn shutdown(&self) -> AppResult<()> {
        let _guard = self.shutdown_gate.lock().await;
        let mut first_error: Option<AppError> = None;
        if let Err(error) = self.logs.shutdown() {
            first_error = Some(internal(format!("日志管理器关闭失败：{error}")));
        }

        let settings = self.store.settings_snapshot();
        if settings.exit_policy == ExitPolicy::StopAll {
            let _ = self.process.kill_all_for_exit().await;
        }
        if let Err(error) = self.process.prepare_for_exit().await {
            if first_error.is_none() {
                first_error = Some(internal(format!("进程退出准备失败：{error}")));
            }
        }
        if let Err(error) = self.store.shutdown().await {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

pub(crate) fn normalize_stdout_log_parent(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        Path::new(trimmed).clean().to_string_lossy().into_owned()
    }
}

pub(crate) fn resolve_stdout_log_dir(
    stdout_log_dir: &str,
    default_logs_dir: &Path,
) -> AppResult<PathBuf> {
    let parent = normalize_stdout_log_parent(stdout_log_dir);
    if parent.is_empty() {
        return Ok(default_logs_dir.clean());
    }
    let path = PathBuf::from(&parent);
    if !path.is_absolute() {
        return Err(validation(format!(
            "stdout 日志父目录必须是绝对路径：{parent}"
        )));
    }
    if path.parent().is_none() {
        return Err(validation(format!(
            "stdout 日志父目录不能是磁盘或文件系统根目录：{parent}"
        )));
    }
    Ok(path.join(STDOUT_LOG_DIR_NAME))
}

pub(crate) async fn validate_stdout_log_dir(directory: &Path) -> AppResult<()> {
    tokio::fs::create_dir_all(directory)
        .await
        .map_err(|error| {
            validation(format!(
                "无法创建 stdout 日志目录「{}」：{error}",
                directory.display()
            ))
        })?;
    let probe = directory.join(format!(
        ".javamgr-write-probe-{}-{}.tmp",
        std::process::id(),
        Uuid::new_v4()
    ));
    let created = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .await;
    let result = match created {
        Ok(file) => {
            drop(file);
            tokio::fs::remove_file(&probe).await.map_err(|error| {
                validation(format!(
                    "stdout 日志目录无法清理写入探针「{}」：{error}",
                    directory.display()
                ))
            })
        }
        Err(error) => Err(validation(format!(
            "stdout 日志目录不可写「{}」：{error}",
            directory.display()
        ))),
    };
    result
}

pub(crate) fn validation(message: impl Into<String>) -> AppError {
    AppError {
        code: IpcErrorCode::ValidationError,
        message: message.into(),
        details: None,
    }
}

pub(crate) fn internal(message: impl Into<String>) -> AppError {
    AppError {
        code: IpcErrorCode::Internal,
        message: message.into(),
        details: None,
    }
}
