use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::contracts::{
    EncodingOverride, LogChunk, LogCleanupResult, LogCleanupScope, LogSource, LogSourceChoice,
    LogStorageInfo, ReadHistoryParams, ReadHistoryResult, SearchParams, SearchResult,
};

use super::{
    decoder::DecodedLineFeeder,
    search::{search_log_files, SearchFileParams},
    store::{LogStore, LogStoreLimits, RunLogWriter},
    tailer::{tail_file_lines, FileTailer, FileTailerOptions},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLogConfig {
    pub id: String,
    pub log_file_path: Option<PathBuf>,
    pub encoding_override: EncodingOverride,
}

/// Log-module-owned configuration boundary; Task 2 can adapt its store later.
pub trait LogConfigProvider: Send + Sync + 'static {
    fn project(&self, project_id: &str) -> Option<ProjectLogConfig>;

    fn log_limits(&self) -> LogStoreLimits {
        LogStoreLimits::default()
    }

    fn tail_initial_lines(&self) -> usize {
        200
    }
}

pub type LogBroadcaster = Arc<dyn Fn(LogChunk) + Send + Sync + 'static>;
pub type MarkRunning = Arc<dyn Fn(&str) + Send + Sync + 'static>;
#[cfg(test)]
type FlushProbe = Arc<dyn Fn() + Send + Sync + 'static>;

pub struct LogManagerOptions {
    pub config: Arc<dyn LogConfigProvider>,
    pub logs_dir: PathBuf,
    pub legacy_logs_dir: Option<PathBuf>,
    pub storage_error: Option<String>,
    pub tail_poll_interval: Duration,
    pub batch_flush_interval: Duration,
    pub batch_flush_lines: usize,
    pub broadcaster: Option<LogBroadcaster>,
    pub mark_running: Option<MarkRunning>,
}

impl LogManagerOptions {
    pub fn new(logs_dir: impl Into<PathBuf>, config: Arc<dyn LogConfigProvider>) -> Self {
        Self {
            config,
            logs_dir: logs_dir.into(),
            legacy_logs_dir: None,
            storage_error: None,
            tail_poll_interval: Duration::from_secs(2),
            batch_flush_interval: Duration::from_millis(200),
            batch_flush_lines: 100,
            broadcaster: None,
            mark_running: None,
        }
    }
}

struct ProjectState {
    route: LogSource,
    run_id: String,
    writer: Option<RunLogWriter>,
    tailer: Option<FileTailer>,
    stdout_feeder: DecodedLineFeeder,
    batch: Vec<String>,
    batch_source: Option<LogSource>,
    batch_started: Option<Instant>,
    first_line_signaled: bool,
}

struct LogManagerInner {
    config: Arc<dyn LogConfigProvider>,
    store: LogStore,
    legacy_store: Option<LogStore>,
    logs_dir: PathBuf,
    default_logs_dir: PathBuf,
    storage_error: Mutex<Option<String>>,
    tail_poll_interval: Duration,
    batch_flush_interval: Duration,
    batch_flush_lines: usize,
    broadcaster: Option<LogBroadcaster>,
    mark_running: Option<MarkRunning>,
    states: Mutex<HashMap<String, ProjectState>>,
    project_gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    #[cfg(test)]
    flush_probe: Mutex<Option<FlushProbe>>,
    stopping: AtomicBool,
}

impl LogManagerInner {
    fn project(&self, project_id: &str) -> io::Result<ProjectLogConfig> {
        self.config.project(project_id).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("项目不存在：{project_id}"))
        })
    }

    fn project_gate(&self, project_id: &str) -> Arc<Mutex<()>> {
        let mut gates = self.project_gates.lock().expect("project gates poisoned");
        Arc::clone(
            gates
                .entry(project_id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn storage_available(&self) -> bool {
        self.storage_error
            .lock()
            .expect("storage error poisoned")
            .is_none()
    }

    fn report_storage_error(&self, error: &io::Error) {
        *self.storage_error.lock().expect("storage error poisoned") =
            Some(format!("日志落盘失败：{error}"));
    }

    fn ingest_lines(
        self: &Arc<Self>,
        project_id: &str,
        lines: Vec<String>,
        source: LogSource,
        initial: bool,
    ) {
        if lines.is_empty() {
            return;
        }
        let mut should_mark = false;
        let should_flush = {
            let mut states = self.states.lock().expect("log states poisoned");
            let Some(state) = states.get_mut(project_id) else {
                return;
            };
            if !state.first_line_signaled && !initial {
                state.first_line_signaled = true;
                should_mark = true;
            }
            if state.batch.is_empty() {
                state.batch_source = Some(source);
                state.batch_started = Some(Instant::now());
            }
            state.batch.extend(lines);
            state.batch.len() >= self.batch_flush_lines
        };
        if should_mark {
            if let Some(mark_running) = &self.mark_running {
                mark_running(project_id);
            }
        }
        if should_flush {
            let _ = Self::flush_batch(self, project_id);
        }
    }

    fn flush_batch(self: &Arc<Self>, project_id: &str) -> io::Result<()> {
        let (lines, source, writer) = {
            let mut states = self.states.lock().expect("log states poisoned");
            let Some(state) = states.get_mut(project_id) else {
                return Ok(());
            };
            if state.batch.is_empty() {
                return Ok(());
            }
            let lines = std::mem::take(&mut state.batch);
            let source = state.batch_source.take().unwrap_or(state.route);
            state.batch_started = None;
            (lines, source, state.writer.clone())
        };
        #[cfg(test)]
        {
            let probe = self
                .flush_probe
                .lock()
                .expect("flush probe poisoned")
                .clone();
            if let Some(probe) = probe {
                probe();
            }
        }
        let write_result = if let Some(writer) = writer {
            writer.append(&lines)
        } else {
            Ok(())
        };
        if let Err(error) = &write_result {
            self.report_storage_error(error);
        }
        if let Some(broadcaster) = &self.broadcaster {
            broadcaster(LogChunk {
                project_id: project_id.to_owned(),
                source,
                lines,
            });
        }
        write_result
    }

    fn flush_due(self: &Arc<Self>) {
        let due: Vec<String> = {
            let states = self.states.lock().expect("log states poisoned");
            states
                .iter()
                .filter(|(_, state)| {
                    !state.batch.is_empty()
                        && state
                            .batch_started
                            .is_some_and(|started| started.elapsed() >= self.batch_flush_interval)
                })
                .map(|(project_id, _)| project_id.clone())
                .collect()
        };
        for project_id in due {
            let gate = self.project_gate(&project_id);
            let _operation = gate.lock().expect("project gate poisoned");
            let _ = Self::flush_batch(self, &project_id);
        }
    }

    fn flush_stdout(self: &Arc<Self>, project_id: &str) {
        let (lines, route) = {
            let mut states = self.states.lock().expect("log states poisoned");
            let Some(state) = states.get_mut(project_id) else {
                return;
            };
            (state.stdout_feeder.flush(), state.route)
        };
        if route == LogSource::Stdout {
            self.ingest_lines(project_id, lines, LogSource::Stdout, false);
        }
    }

    fn start_tailer(self: &Arc<Self>, project_id: &str) -> io::Result<()> {
        let project = self.project(project_id)?;
        let Some(file_path) = project.log_file_path else {
            return Ok(());
        };
        let weak = Arc::downgrade(self);
        let follow_project = project_id.to_owned();
        let on_lines = Arc::new(move |lines: Vec<String>| {
            if let Some(manager) = weak.upgrade() {
                manager.ingest_lines(&follow_project, lines, LogSource::File, false);
            }
        });
        let weak = Arc::downgrade(self);
        let initial_project = project_id.to_owned();
        let on_initial_lines = Arc::new(move |lines: Vec<String>| {
            if let Some(manager) = weak.upgrade() {
                manager.ingest_lines(&initial_project, lines, LogSource::File, true);
            }
        });
        let mut tailer = FileTailer::new(FileTailerOptions {
            file_path,
            initial_lines: self.config.tail_initial_lines(),
            poll_interval: self.tail_poll_interval,
            encoding_override: project.encoding_override,
            on_lines,
            on_initial_lines: Some(on_initial_lines),
            on_error: None,
        });
        tailer.start()?;
        let mut states = self.states.lock().expect("log states poisoned");
        if let Some(state) = states.get_mut(project_id) {
            state.tailer = Some(tailer);
        }
        Ok(())
    }

    fn teardown(self: &Arc<Self>, project_id: &str) -> io::Result<()> {
        self.flush_stdout(project_id);
        let tailer = {
            let mut states = self.states.lock().expect("log states poisoned");
            states
                .get_mut(project_id)
                .and_then(|state| state.tailer.take())
        };
        let mut failure = None;
        if let Some(mut tailer) = tailer {
            if let Err(error) = tailer.stop() {
                failure = Some(error);
            }
        }
        if let Err(error) = Self::flush_batch(self, project_id) {
            failure = Some(error);
        }
        let writer = {
            let mut states = self.states.lock().expect("log states poisoned");
            states
                .remove(project_id)
                .and_then(|mut state| state.writer.take())
        };
        if let Some(writer) = writer {
            if let Err(error) = writer.close() {
                failure = Some(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

pub struct LogManager {
    inner: Arc<LogManagerInner>,
    flush_worker: Mutex<Option<JoinHandle<()>>>,
}

impl LogManager {
    pub fn new(logs_dir: impl Into<PathBuf>, config: Arc<dyn LogConfigProvider>) -> Self {
        Self::with_options(LogManagerOptions::new(logs_dir, config))
    }

    pub fn with_options(options: LogManagerOptions) -> Self {
        let default_logs_dir = options
            .legacy_logs_dir
            .clone()
            .unwrap_or_else(|| options.logs_dir.clone());
        let limits_config = Arc::clone(&options.config);
        let store = LogStore::new(options.logs_dir.clone(), move || limits_config.log_limits());
        let legacy_store = options.legacy_logs_dir.as_ref().and_then(|directory| {
            if same_log_directory(directory, &options.logs_dir) {
                return None;
            }
            let limits_config = Arc::clone(&options.config);
            Some(LogStore::with_clock_and_purge(
                directory.clone(),
                move || limits_config.log_limits(),
                current_epoch_ms,
                true,
            ))
        });
        let inner = Arc::new(LogManagerInner {
            config: options.config,
            store,
            legacy_store,
            logs_dir: options.logs_dir,
            default_logs_dir,
            storage_error: Mutex::new(options.storage_error),
            tail_poll_interval: options.tail_poll_interval,
            batch_flush_interval: options.batch_flush_interval,
            batch_flush_lines: options.batch_flush_lines.max(1),
            broadcaster: options.broadcaster,
            mark_running: options.mark_running,
            states: Mutex::new(HashMap::new()),
            project_gates: Mutex::new(HashMap::new()),
            #[cfg(test)]
            flush_probe: Mutex::new(None),
            stopping: AtomicBool::new(false),
        });
        let weak: Weak<LogManagerInner> = Arc::downgrade(&inner);
        let tick = inner.batch_flush_interval.min(Duration::from_millis(20));
        let worker = thread::spawn(move || loop {
            thread::park_timeout(tick);
            let Some(manager) = weak.upgrade() else {
                break;
            };
            if manager.stopping.load(Ordering::Acquire) {
                break;
            }
            manager.flush_due();
        });
        Self {
            inner,
            flush_worker: Mutex::new(Some(worker)),
        }
    }

    /// Process-integration boundary: starts routing for one run without Task 2 types.
    pub fn start_run(&self, project_id: &str, run_id: &str) -> io::Result<()> {
        let gate = self.inner.project_gate(project_id);
        let _operation = gate.lock().expect("project gate poisoned");
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "日志管理器已关闭",
            ));
        }
        let project = self.inner.project(project_id)?;
        self.inner.teardown(project_id)?;
        let route = if project.log_file_path.is_some() {
            LogSource::File
        } else {
            LogSource::Stdout
        };
        let writer = if route == LogSource::Stdout && self.inner.storage_available() {
            Some(self.inner.store.open_run(project_id, run_id)?)
        } else {
            None
        };
        self.inner
            .states
            .lock()
            .expect("log states poisoned")
            .insert(
                project_id.to_owned(),
                ProjectState {
                    route,
                    run_id: run_id.to_owned(),
                    writer,
                    tailer: None,
                    stdout_feeder: DecodedLineFeeder::new(project.encoding_override),
                    batch: Vec::new(),
                    batch_source: None,
                    batch_started: None,
                    first_line_signaled: false,
                },
            );
        if route == LogSource::File {
            self.inner.start_tailer(project_id)?;
        }
        Ok(())
    }

    /// Process-integration boundary: accepts arbitrary stdout/stderr byte chunks.
    pub fn ingest_stdout(&self, project_id: &str, bytes: &[u8]) -> io::Result<()> {
        let gate = self.inner.project_gate(project_id);
        let _operation = gate.lock().expect("project gate poisoned");
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "日志管理器已关闭，拒绝接收 stdout",
            ));
        }
        let (lines, route) = {
            let mut states = self.inner.states.lock().expect("log states poisoned");
            let Some(state) = states.get_mut(project_id) else {
                return Ok(());
            };
            (state.stdout_feeder.push(bytes), state.route)
        };
        if route == LogSource::Stdout {
            self.inner
                .ingest_lines(project_id, lines, LogSource::Stdout, false);
        }
        Ok(())
    }

    /// Process integration for independent per-stream decoders. Lines are already decoded and
    /// segmented; no project-level decoder is shared between stdout and stderr.
    pub fn ingest_decoded_lines(&self, project_id: &str, lines: Vec<String>) -> io::Result<()> {
        let gate = self.inner.project_gate(project_id);
        let _operation = gate.lock().expect("project gate poisoned");
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "日志管理器已关闭，拒绝接收解码日志行",
            ));
        }
        let route = {
            let states = self.inner.states.lock().expect("log states poisoned");
            let Some(state) = states.get(project_id) else {
                return Ok(());
            };
            state.route
        };
        if route == LogSource::Stdout {
            self.inner
                .ingest_lines(project_id, lines, LogSource::Stdout, false);
        }
        Ok(())
    }

    pub fn finish_stdout(&self, project_id: &str) {
        let gate = self.inner.project_gate(project_id);
        let _operation = gate.lock().expect("project gate poisoned");
        self.inner.flush_stdout(project_id);
    }

    /// Finishes one project's current run on normal or abnormal process exit.
    /// The manager remains usable and the project may start a new run later.
    pub fn finish_run(&self, project_id: &str) -> io::Result<()> {
        let gate = self.inner.project_gate(project_id);
        let _operation = gate.lock().expect("project gate poisoned");
        self.inner.teardown(project_id)
    }

    pub fn switch_route(&self, project_id: &str) -> io::Result<()> {
        let gate = self.inner.project_gate(project_id);
        let _operation = gate.lock().expect("project gate poisoned");
        let project = match self.inner.project(project_id) {
            Ok(project) => project,
            Err(_) => return self.inner.teardown(project_id),
        };
        let new_route = if project.log_file_path.is_some() {
            LogSource::File
        } else {
            LogSource::Stdout
        };
        let current_route = {
            let states = self.inner.states.lock().expect("log states poisoned");
            let Some(state) = states.get(project_id) else {
                return Ok(());
            };
            state.route
        };
        if current_route == LogSource::Stdout && new_route == LogSource::Stdout {
            return Ok(());
        }
        if current_route == LogSource::Stdout && new_route == LogSource::File {
            self.inner.flush_stdout(project_id);
        }
        let tailer = {
            let mut states = self.inner.states.lock().expect("log states poisoned");
            states
                .get_mut(project_id)
                .and_then(|state| state.tailer.take())
        };
        if let Some(mut tailer) = tailer {
            tailer.stop()?;
        }
        LogManagerInner::flush_batch(&self.inner, project_id)?;

        let old_writer = {
            let mut states = self.inner.states.lock().expect("log states poisoned");
            let Some(state) = states.get_mut(project_id) else {
                return Ok(());
            };
            let old_writer = if new_route == LogSource::File {
                state.writer.take()
            } else {
                None
            };
            if current_route == LogSource::File && new_route == LogSource::Stdout {
                state.stdout_feeder.reset();
            }
            state.route = new_route;
            if new_route == LogSource::Stdout && state.writer.is_none() {
                state.writer = if self.inner.storage_available() {
                    Some(self.inner.store.open_run(project_id, &state.run_id)?)
                } else {
                    None
                };
            }
            old_writer
        };
        if let Some(writer) = old_writer {
            writer.close()?;
        }
        if new_route == LogSource::File {
            self.inner.start_tailer(project_id)?;
        }
        Ok(())
    }

    pub fn read_history(&self, params: &ReadHistoryParams) -> io::Result<ReadHistoryResult> {
        let project = self.inner.project(&params.project_id)?;
        let source = match params.source.unwrap_or(LogSourceChoice::Auto) {
            LogSourceChoice::Auto => {
                if project.log_file_path.is_some() {
                    LogSource::File
                } else {
                    LogSource::Stdout
                }
            }
            LogSourceChoice::File => LogSource::File,
            LogSourceChoice::Stdout => LogSource::Stdout,
        };
        let lines = params.lines.unwrap_or(200).max(1) as usize;
        if source == LogSource::File {
            let Some(file) = project.log_file_path else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "项目未配置日志文件路径",
                ));
            };
            return Ok(ReadHistoryResult {
                source,
                lines: tail_file_lines(file, lines, project.encoding_override),
            });
        }
        Ok(ReadHistoryResult {
            source,
            lines: self.inner.store.read_tail(&project.id, lines)?.lines,
        })
    }

    pub fn search(&self, params: &SearchParams) -> io::Result<SearchResult> {
        let project = self.inner.project(&params.project_id)?;
        let files = if let Some(file) = project.log_file_path {
            rotation_candidates(&file)
        } else {
            self.inner.store.latest_run_files(&project.id)?
        };
        search_log_files(
            &files,
            &SearchFileParams {
                keyword: params.keyword.clone(),
                level: params.level,
                start_time: params.start_time.clone(),
                end_time: params.end_time.clone(),
                max_results: params.max_results.map(|value| value as usize),
                context_lines: params.context_lines.unwrap_or(0) as usize,
                max_scan_lines: None,
            },
        )
    }

    pub fn cleanup_now(&self, scope: LogCleanupScope) -> io::Result<LogCleanupResult> {
        match scope {
            LogCleanupScope::Current => self.inner.store.cleanup(scope),
            LogCleanupScope::LegacyDefault => self
                .inner
                .legacy_store
                .as_ref()
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "旧默认目录与当前目录相同，拒绝将当前日志按旧目录全量清理",
                    )
                })?
                .cleanup(scope),
        }
    }

    pub fn get_storage_info(&self) -> io::Result<LogStorageInfo> {
        let stats = self.inner.store.get_storage_stats()?;
        Ok(LogStorageInfo {
            logs_dir: self.inner.logs_dir.to_string_lossy().into_owned(),
            default_logs_dir: self.inner.default_logs_dir.to_string_lossy().into_owned(),
            total_bytes: stats.total_bytes,
            active_bytes: stats.active_bytes,
            last_cleanup_at: None,
            errors: stats.errors,
            storage_error: self
                .inner
                .storage_error
                .lock()
                .expect("storage error poisoned")
                .clone(),
        })
    }

    pub fn shutdown(&self) -> io::Result<()> {
        if self.inner.stopping.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if let Some(worker) = self
            .flush_worker
            .lock()
            .expect("flush worker poisoned")
            .take()
        {
            worker.thread().unpark();
            worker
                .join()
                .map_err(|_| io::Error::other("log flush worker panicked"))?;
        }
        let projects: Vec<String> = self
            .inner
            .states
            .lock()
            .expect("log states poisoned")
            .keys()
            .cloned()
            .collect();
        let mut failure = None;
        for project in projects {
            let gate = self.inner.project_gate(&project);
            let _operation = gate.lock().expect("project gate poisoned");
            if let Err(error) = self.inner.teardown(&project) {
                failure = Some(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

impl Drop for LogManager {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn same_log_directory(left: &Path, right: &Path) -> bool {
    let left = fs::canonicalize(left).unwrap_or_else(|_| normalized_absolute(left));
    let right = fs::canonicalize(right).unwrap_or_else(|_| normalized_absolute(right));
    #[cfg(windows)]
    {
        left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn normalized_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn rotation_candidates(file: &Path) -> Vec<PathBuf> {
    vec![
        PathBuf::from(format!("{}.2", file.to_string_lossy())),
        PathBuf::from(format!("{}.1", file.to_string_lossy())),
        file.to_path_buf(),
    ]
}

fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    struct Config(ProjectLogConfig);

    impl LogConfigProvider for Config {
        fn project(&self, project_id: &str) -> Option<ProjectLogConfig> {
            (self.0.id == project_id).then(|| self.0.clone())
        }
    }

    #[test]
    fn timed_flush_and_finish_run_are_serialized_before_writer_close() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "javamgr-flush-finish-race-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let config = Arc::new(Config(ProjectLogConfig {
            id: "p1".into(),
            log_file_path: None,
            encoding_override: EncodingOverride::Auto,
        }));
        let mut options = LogManagerOptions::new(&root, config);
        options.batch_flush_interval = Duration::from_millis(20);
        let manager = Arc::new(LogManager::with_options(options));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let release_for_probe = Arc::clone(&release_rx);
        *manager.inner.flush_probe.lock().unwrap() = Some(Arc::new(move || {
            entered_tx.send(()).unwrap();
            let _ = release_for_probe.lock().unwrap().recv();
        }));
        manager.start_run("p1", "run-race").unwrap();
        manager.ingest_stdout("p1", b"accepted-batch\n").unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let finishing = Arc::clone(&manager);
        let (finish_tx, finish_rx) = mpsc::channel();
        let finish = thread::spawn(move || {
            let result = finishing.finish_run("p1");
            finish_tx.send(result).unwrap();
        });
        let early_finish = finish_rx.recv_timeout(Duration::from_millis(100)).ok();
        let finished_early = early_finish.is_some();
        release_tx.send(()).unwrap();
        let finish_result = match early_finish {
            Some(result) => result,
            None => finish_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        };
        finish.join().unwrap();
        manager.shutdown().unwrap();
        let persisted = manager
            .read_history(&ReadHistoryParams {
                project_id: "p1".into(),
                lines: Some(10),
                source: Some(LogSourceChoice::Stdout),
            })
            .unwrap()
            .lines;
        let _ = fs::remove_dir_all(root);

        assert!(
            !finished_early,
            "finish_run returned while timed flush held an accepted batch"
        );
        finish_result.unwrap();
        assert_eq!(persisted, ["accepted-batch"]);
    }
}
