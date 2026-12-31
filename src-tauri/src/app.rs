use std::{
    collections::{HashMap, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, RwLock,
    },
    time::{Duration, Instant},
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
        EncodingOverride, EventLoopMetrics, Jdk, LogChunk, Maven, McpInfo, Project,
        ProjectRuntimeState, RunStatus, Settings, StatusChangedEvent, UpdaterStatus, WebInfo,
    },
    error::{AppError, AppResult, IpcErrorCode},
    events::{EventBus, LOG_APPENDED, PROC_STATUS_CHANGED},
    log::{
        decoder::StreamKind,
        manager::{LogConfigProvider, LogManager, LogManagerOptions, ProjectLogConfig},
        store::LogStoreLimits,
    },
    process::{
        ProcessCatalog, ProcessManager, ProcessManagerOptions, ProcessOps, ProcessPipe, RunSpawner,
        RunStartedEvent, Spawner, WindowsProcessOps,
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

struct RunLogEntry {
    run_id: String,
    readers: usize,
    terminal: bool,
    fallback_scheduled: bool,
}

/// Serializes project log writers and tracks the generation of every pipe reader.
struct ProcessLogBridge {
    store: Arc<ConfigStore>,
    process: OnceLock<ProcessManager>,
    logs: OnceLock<Arc<LogManager>>,
    operation: Mutex<()>,
    runs: Mutex<HashMap<String, RunLogEntry>>,
    reader_stop: tokio::sync::watch::Sender<bool>,
    reader_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    reader_count: AtomicUsize,
    reader_changed: tokio::sync::Notify,
    finish_error: Mutex<Option<String>>,
    draining: AtomicBool,
}

impl ProcessLogBridge {
    fn handle_run_started(self: &Arc<Self>, event: &mut RunStartedEvent) {
        let _operation = self
            .operation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *self.reader_stop.borrow() {
            // A start already in flight may publish after keep's local drain deadline.
            // Close these pipe handles rather than spawning an untracked fallback reader.
            drop(event.stdout.take());
            drop(event.stderr.take());
            return;
        }
        let Some(logs) = self.logs.get() else {
            return;
        };
        if let Err(error) = logs.start_run(&event.project_id, &event.run_id) {
            eprintln!(
                "failed to start log route for {}: {error}",
                event.project_id
            );
            return;
        }

        let mut pipes = Vec::new();
        if let Some(pipe) = event.stdout.take() {
            pipes.push((StreamKind::Stdout, pipe));
        }
        if let Some(pipe) = event.stderr.take() {
            pipes.push((StreamKind::Stderr, pipe));
        }
        self.runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                event.project_id.clone(),
                RunLogEntry {
                    run_id: event.run_id.clone(),
                    readers: pipes.len(),
                    terminal: false,
                    fallback_scheduled: false,
                },
            );
        for (stream, pipe) in pipes {
            let bridge = Arc::clone(self);
            let project_id = event.project_id.clone();
            let run_id = event.run_id.clone();
            let stopped = self.reader_stop.subscribe();
            self.reader_count.fetch_add(1, Ordering::Release);
            let reader = tokio::spawn(async move {
                read_process_pipe(pipe, stream, &project_id, &run_id, &bridge, stopped).await;
                bridge.reader_finished(&project_id, &run_id);
                bridge.reader_count.fetch_sub(1, Ordering::Release);
                bridge.reader_changed.notify_one();
            });
            let mut readers = self
                .reader_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            readers.retain(|reader| !reader.is_finished());
            readers.push(reader);
        }
    }

    fn handle_status(self: &Arc<Self>, event: StatusChangedEvent) {
        match event.status {
            RunStatus::Starting | RunStatus::Running => {
                let Some(project) = self.store.project_snapshot(&event.project_id) else {
                    return;
                };
                if project.log_file_path.is_none() {
                    return;
                }
                let run_id = self.effective_run_id(&event);
                // mark_running callbacks take this fast path and never recursively lock operation.
                if self.has_run(&event.project_id, &run_id) {
                    return;
                }
                let _operation = self
                    .operation
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if *self.reader_stop.borrow() {
                    return;
                }
                if self.has_run(&event.project_id, &run_id) {
                    return;
                }
                let Some(logs) = self.logs.get() else {
                    return;
                };
                match logs.start_run(&event.project_id, &run_id) {
                    Ok(()) => {
                        self.runs
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(
                                event.project_id,
                                RunLogEntry {
                                    run_id,
                                    readers: 0,
                                    terminal: false,
                                    fallback_scheduled: false,
                                },
                            );
                    }
                    Err(error) => eprintln!(
                        "failed to restore file log route for {}: {error}",
                        event.project_id
                    ),
                }
            }
            RunStatus::Stopped | RunStatus::AbnormalExit => {
                let run_id = self.effective_run_id(&event);
                let _operation = self
                    .operation
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut direct_finish = false;
                let mut schedule_fallback = false;
                {
                    let mut runs = self
                        .runs
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let Some(entry) = runs.get_mut(&event.project_id) else {
                        return;
                    };
                    if entry.run_id != run_id {
                        return;
                    }
                    entry.terminal = true;
                    if entry.readers == 0 {
                        runs.remove(&event.project_id);
                        direct_finish = true;
                    } else if !entry.fallback_scheduled {
                        entry.fallback_scheduled = true;
                        schedule_fallback = true;
                    }
                }
                if direct_finish {
                    self.finish_run(&event.project_id);
                } else if schedule_fallback {
                    self.schedule_fallback(event.project_id, run_id);
                }
            }
        }
    }

    fn effective_run_id(&self, event: &StatusChangedEvent) -> String {
        self.process
            .get()
            .and_then(|process| process.current_run_id(&event.project_id))
            .unwrap_or_else(|| format!("reidentified-{}", event.start_time.unwrap_or_default()))
    }

    fn has_run(&self, project_id: &str, run_id: &str) -> bool {
        self.runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(project_id)
            .is_some_and(|entry| entry.run_id == run_id)
    }

    fn reader_finished(&self, project_id: &str, run_id: &str) {
        let _operation = self
            .operation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let terminal = {
            let mut runs = self
                .runs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = runs.get_mut(project_id) else {
                return;
            };
            if entry.run_id != run_id {
                return;
            }
            entry.readers = entry.readers.saturating_sub(1);
            if entry.readers > 0 {
                return;
            }
            entry.terminal
        };
        if self.draining.load(Ordering::Acquire) {
            return;
        }
        let Some(logs) = self.logs.get() else {
            return;
        };
        logs.finish_stdout(project_id);
        if terminal {
            let removed = self
                .runs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(project_id)
                .is_some_and(|entry| entry.run_id == run_id);
            if removed {
                self.finish_run(project_id);
            }
        }
    }

    fn ingest_bytes(&self, project_id: &str, run_id: &str, stream: StreamKind, bytes: &[u8]) {
        let _operation = self
            .operation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (Some(logs), Some(process)) = (self.logs.get(), self.process.get()) else {
            return;
        };
        if process.current_run_id(project_id).as_deref() != Some(run_id)
            || !self.has_run(project_id, run_id)
        {
            return;
        }
        if let Err(error) = logs.ingest_process_output(project_id, stream, bytes) {
            eprintln!("failed to ingest {stream:?} for {project_id}: {error}");
        }
    }

    fn schedule_fallback(self: &Arc<Self>, project_id: String, run_id: String) {
        let bridge = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let Some(bridge) = bridge.upgrade() else {
                return;
            };
            bridge.finish_after_timeout(&project_id, &run_id);
        });
    }

    fn finish_after_timeout(&self, project_id: &str, run_id: &str) {
        let _operation = self
            .operation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.draining.load(Ordering::Acquire) {
            return;
        }
        let terminal = {
            let mut runs = self
                .runs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if runs
                .get(project_id)
                .is_some_and(|entry| entry.run_id == run_id && entry.terminal)
            {
                runs.remove(project_id);
                true
            } else {
                false
            }
        };
        if !terminal {
            return;
        }
        if let Some(logs) = self.logs.get() {
            logs.finish_stdout(project_id);
        }
        self.finish_run(project_id);
    }

    fn finish_run(&self, project_id: &str) {
        if self.draining.load(Ordering::Acquire) {
            return;
        }
        if let Some(logs) = self.logs.get() {
            if let Err(error) = logs.finish_run(project_id) {
                eprintln!("failed to finish log route for {project_id}: {error}");
                self.finish_error
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get_or_insert_with(|| format!("日志路由关闭失败（{project_id}）：{error}"));
            }
        }
    }

    fn begin_shutdown(&self) {
        let _operation = self
            .operation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.draining.store(true, Ordering::Release);
    }

    async fn shutdown_readers(&self) -> AppResult<()> {
        // The deadline belongs to the drain operation, not to an individual read.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let changed = self.reader_changed.notified();
            if self.reader_count.load(Ordering::Acquire) == 0 {
                break;
            }
            if tokio::time::timeout_at(deadline, changed).await.is_err() {
                break;
            }
        }
        {
            let _operation = self
                .operation
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.reader_stop.send_replace(true);
        }
        let readers = std::mem::take(
            &mut *self
                .reader_tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let mut first_error = None;
        for reader in readers {
            if let Err(error) = reader.await {
                first_error
                    .get_or_insert_with(|| internal(format!("进程日志读取任务关闭失败：{error}")));
            }
        }
        {
            let _operation = self
                .operation
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.runs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
        }
        if let Some(error) = self
            .finish_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            first_error.get_or_insert_with(|| internal(error));
        }
        first_error.map_or(Ok(()), Err)
    }
}

async fn read_process_pipe(
    mut pipe: ProcessPipe,
    stream: StreamKind,
    project_id: &str,
    run_id: &str,
    bridge: &ProcessLogBridge,
    mut stopped: tokio::sync::watch::Receiver<bool>,
) {
    let stream_name = match stream {
        StreamKind::Stdout => "stdout",
        StreamKind::Stderr => "stderr",
    };
    let mut buffer = [0_u8; 8192];
    loop {
        if *stopped.borrow() {
            break;
        }
        let result = tokio::select! {
            biased;
            _ = stopped.changed() => break,
            result = tokio::io::AsyncReadExt::read(&mut pipe, &mut buffer) => result,
        };
        match result {
            Ok(0) => break,
            Ok(read) => bridge.ingest_bytes(project_id, run_id, stream, &buffer[..read]),
            Err(error) => {
                eprintln!("failed to read {stream_name} for {project_id}: {error}");
                break;
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct EventLoopMonitorOptions {
    pub sample_interval: Duration,
    pub window: Duration,
    pub high_threshold: Duration,
    pub sustained: Duration,
}

impl Default for EventLoopMonitorOptions {
    fn default() -> Self {
        Self {
            sample_interval: Duration::from_secs(1),
            window: Duration::from_secs(30),
            high_threshold: Duration::from_millis(100),
            sustained: Duration::from_secs(30),
        }
    }
}

#[derive(Debug)]
struct EventLoopSample {
    at: Instant,
    lag_ms: f64,
}

#[derive(Debug, Default)]
struct EventLoopSamples {
    values: VecDeque<EventLoopSample>,
    high_since: Option<Instant>,
}

struct EventLoopWorker {
    stop: tokio::sync::watch::Sender<bool>,
    join: tokio::task::JoinHandle<()>,
}

/// Tokio scheduling-lag monitor with the same rolling semantics as the Electron monitor.
pub struct EventLoopMonitor {
    options: EventLoopMonitorOptions,
    samples: Arc<Mutex<EventLoopSamples>>,
    worker: Mutex<Option<EventLoopWorker>>,
}

impl EventLoopMonitor {
    pub fn new(options: EventLoopMonitorOptions) -> Self {
        Self {
            options,
            samples: Arc::new(Mutex::new(EventLoopSamples::default())),
            worker: Mutex::new(None),
        }
    }

    pub fn start(&self) {
        let mut worker = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if worker.is_some() {
            return;
        }
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let samples = Arc::clone(&self.samples);
        let options = self.options.clone();
        let join = tokio::spawn(async move {
            loop {
                let scheduled = Instant::now();
                tokio::task::yield_now().await;
                Self::record_samples(&samples, scheduled, scheduled.elapsed(), options.window);
                tokio::select! {
                    () = tokio::time::sleep(options.sample_interval) => {}
                    _ = stopped.changed() => break,
                }
            }
        });
        *worker = Some(EventLoopWorker { stop, join });
    }

    pub async fn stop(&self) -> AppResult<()> {
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some(worker) = worker else {
            return Ok(());
        };
        let _ = worker.stop.send(true);
        worker
            .join
            .await
            .map_err(|error| internal(format!("Tokio 调度指标采样任务停止失败：{error}")))
    }

    pub fn metrics(&self) -> EventLoopMetrics {
        self.metrics_at(Instant::now())
    }

    #[doc(hidden)]
    pub fn record_at(&self, at: Instant, lag: Duration) {
        Self::record_samples(&self.samples, at, lag, self.options.window);
    }

    #[doc(hidden)]
    pub fn metrics_at(&self, at: Instant) -> EventLoopMetrics {
        let mut samples = self
            .samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::evict(&mut samples, at, self.options.window);
        let mut lags: Vec<f64> = samples.values.iter().map(|sample| sample.lag_ms).collect();
        lags.sort_by(f64::total_cmp);
        let p95 = if lags.is_empty() {
            0.0
        } else {
            let index = (0.95_f64 * lags.len() as f64).ceil() as usize;
            lags[index.saturating_sub(1).min(lags.len() - 1)]
        };
        let high = p95 > self.options.high_threshold.as_secs_f64() * 1000.0;
        let sustained_high = if high {
            let since = samples.high_since.get_or_insert(at);
            at.saturating_duration_since(*since) >= self.options.sustained
        } else {
            samples.high_since = None;
            false
        };
        EventLoopMetrics {
            last_ms: round_metric(
                samples
                    .values
                    .back()
                    .map(|sample| sample.lag_ms)
                    .unwrap_or(0.0),
            ),
            p95_ms: round_metric(p95),
            samples: samples.values.len().min(u32::MAX as usize) as u32,
            window_ms: self.options.window.as_millis().min(u128::from(u64::MAX)) as u64,
            sustained_high,
        }
    }

    fn record_samples(
        samples: &Arc<Mutex<EventLoopSamples>>,
        at: Instant,
        lag: Duration,
        window: Duration,
    ) {
        let mut samples = samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        samples.values.push_back(EventLoopSample {
            at,
            lag_ms: lag.as_secs_f64() * 1000.0,
        });
        Self::evict(&mut samples, at, window);
    }

    fn evict(samples: &mut EventLoopSamples, at: Instant, window: Duration) {
        while samples
            .values
            .front()
            .is_some_and(|sample| at.saturating_duration_since(sample.at) > window)
        {
            samples.values.pop_front();
        }
    }
}

impl Default for EventLoopMonitor {
    fn default() -> Self {
        Self::new(EventLoopMonitorOptions::default())
    }
}

fn round_metric(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

pub struct AppState {
    paths: AppPaths,
    store: Arc<ConfigStore>,
    process: ProcessManager,
    logs: Arc<LogManager>,
    log_bridge: Arc<ProcessLogBridge>,
    build: BuildRunner,
    events: EventBus,
    event_loop: EventLoopMonitor,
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
        Self::init_with_paths_and_process_ops_and_spawner(paths, ops, Arc::new(RunSpawner)).await
    }

    #[doc(hidden)]
    pub async fn init_with_paths_and_process_ops_and_spawner(
        paths: AppPaths,
        ops: Arc<dyn ProcessOps>,
        spawner: Arc<dyn Spawner>,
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
            operation: Mutex::new(()),
            runs: Mutex::new(HashMap::new()),
            reader_stop: tokio::sync::watch::channel(false).0,
            reader_tasks: Mutex::new(Vec::new()),
            reader_count: AtomicUsize::new(0),
            reader_changed: tokio::sync::Notify::new(),
            finish_error: Mutex::new(None),
            draining: AtomicBool::new(false),
        });

        let status_events = events.clone();
        let status_bridge = Arc::clone(&bridge);
        let run_bridge = Arc::clone(&bridge);
        let process = ProcessManager::with_options(
            catalog.clone(),
            ops.clone(),
            spawner,
            paths.runs_file.clone(),
            ProcessManagerOptions {
                broadcaster: Some(Arc::new(move |event| {
                    if let Err(error) = status_events.emit(PROC_STATUS_CHANGED, event.clone()) {
                        eprintln!("failed to publish process status: {error}");
                    }
                    status_bridge.handle_status(event);
                })),
                run_started_hook: Some(Arc::new(move |event| {
                    run_bridge.handle_run_started(event);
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
            mark_running: Some(Arc::new(move |project_id, run_id| {
                mark_process.mark_running_for_run(project_id, run_id);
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
            log_bridge: bridge,
            build,
            events,
            event_loop: EventLoopMonitor::default(),
            mcp_info: RwLock::new(None),
            web_info: RwLock::new(None),
            updater: RwLock::new(None),
            native_host: RwLock::new(None),
            host_reloader: RwLock::new(None),
            shutdown_gate: tokio::sync::Mutex::new(()),
        });

        state.event_loop.start();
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

    pub(crate) fn event_loop_metrics(&self) -> EventLoopMetrics {
        self.event_loop.metrics()
    }

    pub async fn dispatch(&self, channel: &str, payload: Value) -> AppResult<Value> {
        if self.log_bridge.draining.load(Ordering::Acquire)
            && matches!(
                channel,
                "projects:start" | "projects:restart" | "projects:startAll" | "build:run"
            )
        {
            return Err(internal("应用退出已开始，拒绝新的启动请求"));
        }
        crate::commands::dispatch(self, channel, payload).await
    }

    pub async fn call_mcp_tool(&self, name: &str, args: Value) -> AppResult<Value> {
        if self.log_bridge.draining.load(Ordering::Acquire)
            && matches!(
                name,
                "start_project" | "restart_project" | "start_all_projects"
            )
        {
            return Err(internal("应用退出已开始，拒绝新的启动请求"));
        }
        crate::commands::call_mcp_tool(self, name, args).await
    }

    pub fn resolve_project(&self, input: &str) -> AppResult<Project> {
        crate::commands::resolve_project(&self.store.projects_snapshot(), input)
    }

    pub async fn shutdown(&self) -> AppResult<()> {
        let _guard = self.shutdown_gate.lock().await;
        let mut first_error: Option<AppError> = None;
        self.log_bridge.begin_shutdown();
        let settings = self.store.settings_snapshot();
        let outcome = self.process.prepare_exit(settings.exit_policy).await;
        if let Some(error) = outcome.prepare_error {
            if first_error.is_none() {
                first_error = Some(AppError {
                    code: IpcErrorCode::Internal,
                    message: format!("进程退出准备失败：{error}"),
                    details: Some(serde_json::json!({"stage": "prepare_for_exit"})),
                });
            }
        }
        if !outcome.failed.is_empty() && first_error.is_none() {
            first_error = Some(AppError {
                code: IpcErrorCode::Internal,
                message: format!(
                    "退出时终止失败：{} 个项目未能停止：{}",
                    outcome.failed.len(),
                    outcome.failed.join("、")
                ),
                details: Some(serde_json::json!({"failed": outcome.failed})),
            });
        }
        if let Err(error) = self.event_loop.stop().await {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        if let Err(error) = self.log_bridge.shutdown_readers().await {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
        if let Err(error) = self.logs.shutdown() {
            if first_error.is_none() {
                first_error = Some(internal(format!("日志管理器关闭失败：{error}")));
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
