use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex, RwLock,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use java_mgr::{
    contracts::{
        EncodingOverride, LogChunk, LogCleanupScope, LogSource, LogSourceChoice, ReadHistoryParams,
        SearchParams,
    },
    log::{
        manager::{LogConfigProvider, LogManager, LogManagerOptions, ProjectLogConfig},
        store::LogStoreLimits,
    },
};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "javamgr-log-manager-{name}-{}-{nonce}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct TestConfig {
    projects: RwLock<HashMap<String, ProjectLogConfig>>,
    limits: RwLock<LogStoreLimits>,
}

impl TestConfig {
    fn with_project(id: &str, log_file_path: Option<PathBuf>) -> Self {
        let config = Self::default();
        config.set_project(id, log_file_path);
        config
    }

    fn set_project(&self, id: &str, log_file_path: Option<PathBuf>) {
        self.projects.write().unwrap().insert(
            id.into(),
            ProjectLogConfig {
                id: id.into(),
                log_file_path,
                encoding_override: EncodingOverride::Auto,
            },
        );
    }

    fn set_encoding_override(&self, id: &str, encoding_override: EncodingOverride) {
        self.projects
            .write()
            .unwrap()
            .get_mut(id)
            .unwrap()
            .encoding_override = encoding_override;
    }
}

impl LogConfigProvider for TestConfig {
    fn project(&self, project_id: &str) -> Option<ProjectLogConfig> {
        self.projects.read().unwrap().get(project_id).cloned()
    }

    fn log_limits(&self) -> LogStoreLimits {
        *self.limits.read().unwrap()
    }
}

fn options(
    root: &Path,
    config: Arc<dyn LogConfigProvider>,
    chunks: Arc<Mutex<Vec<LogChunk>>>,
) -> LogManagerOptions {
    let mut options = LogManagerOptions::new(root, config);
    options.tail_poll_interval = Duration::from_millis(20);
    options.batch_flush_interval = Duration::from_millis(40);
    options.broadcaster = Some(Arc::new(move |chunk| {
        chunks.lock().unwrap().push(chunk);
    }));
    options
}

fn wait_for(chunks: &Arc<Mutex<Vec<LogChunk>>>, text: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if chunks
            .lock()
            .unwrap()
            .iter()
            .any(|chunk| chunk.lines.iter().any(|line| line == text))
        {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {text}: {:?}", chunks.lock().unwrap());
}

fn history(manager: &LogManager, project: &str, source: LogSourceChoice) -> Vec<String> {
    manager
        .read_history(&ReadHistoryParams {
            project_id: project.into(),
            lines: Some(200),
            source: Some(source),
        })
        .unwrap()
        .lines
}

#[test]
fn stdout_threshold_broadcasts_once_marks_once_and_persists_utf8() {
    let temp = TempDir::new("stdout");
    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let marks = Arc::new(Mutex::new(Vec::new()));
    let mark_sink = Arc::clone(&marks);
    let mut options = options(temp.path(), config.clone(), Arc::clone(&chunks));
    options.mark_running = Some(Arc::new(move |project, run_id| {
        mark_sink
            .lock()
            .unwrap()
            .push((project.to_owned(), run_id.to_owned()));
    }));
    let manager = LogManager::with_options(options);
    manager.start_run("p1", "run-batch").unwrap();
    let lines: Vec<String> = (1..=100)
        .map(|index| format!("2026-11-09 10:00:00.{index:03} [INFO] 服务-{index}"))
        .collect();
    manager
        .ingest_stdout("p1", format!("{}\n", lines.join("\n")).as_bytes())
        .unwrap();
    assert_eq!(chunks.lock().unwrap().len(), 1);
    assert_eq!(chunks.lock().unwrap()[0].lines, lines);
    assert_eq!(chunks.lock().unwrap()[0].source, LogSource::Stdout);
    assert_eq!(
        *marks.lock().unwrap(),
        [("p1".to_owned(), "run-batch".to_owned())]
    );
    manager.ingest_stdout("p1", b"after-threshold\n").unwrap();
    assert_eq!(
        *marks.lock().unwrap(),
        [("p1".to_owned(), "run-batch".to_owned())]
    );
    manager.shutdown().unwrap();
    let persisted = history(&manager, "p1", LogSourceChoice::Stdout);
    assert!(persisted.iter().any(|line| line.ends_with("服务-100")));
    assert!(persisted.contains(&"after-threshold".into()));
}

#[test]
fn timer_flushes_small_batches_and_shutdown_drains_unterminated_text() {
    let temp = TempDir::new("timer");
    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager = LogManager::with_options(options(temp.path(), config, Arc::clone(&chunks)));
    manager.start_run("p1", "run-timer").unwrap();
    manager.ingest_stdout("p1", b"out-line-1\n").unwrap();
    thread::sleep(Duration::from_millis(10));
    assert!(chunks.lock().unwrap().is_empty());
    wait_for(&chunks, "out-line-1");

    manager
        .ingest_stdout("p1", b"partial-without-newline")
        .unwrap();
    manager.shutdown().unwrap();
    assert!(chunks
        .lock()
        .unwrap()
        .iter()
        .any(|chunk| chunk.lines.contains(&"partial-without-newline".into())));
    assert_eq!(
        history(&manager, "p1", LogSourceChoice::Stdout),
        ["out-line-1", "partial-without-newline"]
    );
}

#[test]
fn restart_residual_signals_the_original_run_id() {
    let temp = TempDir::new("restart-signal");
    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let marks = Arc::new(Mutex::new(Vec::new()));
    let mark_sink = Arc::clone(&marks);
    let mut options = options(temp.path(), config, chunks);
    options.mark_running = Some(Arc::new(move |project, run_id| {
        mark_sink
            .lock()
            .unwrap()
            .push((project.to_owned(), run_id.to_owned()));
    }));
    let manager = LogManager::with_options(options);
    manager.start_run("p1", "run-old").unwrap();
    manager.ingest_stdout("p1", b"old-half").unwrap();
    assert!(marks.lock().unwrap().is_empty());
    manager.start_run("p1", "run-new").unwrap();
    assert_eq!(
        *marks.lock().unwrap(),
        [("p1".to_owned(), "run-old".to_owned())]
    );
    manager.ingest_stdout("p1", b"new-line\n").unwrap();
    assert_eq!(
        *marks.lock().unwrap(),
        [
            ("p1".to_owned(), "run-old".to_owned()),
            ("p1".to_owned(), "run-new".to_owned()),
        ]
    );
    manager.shutdown().unwrap();
}

#[test]
fn file_history_is_broadcast_without_liveness_signal_and_stdout_is_drained() {
    let temp = TempDir::new("file");
    let file = temp.join("app.log");
    fs::write(&file, "old-1\nold-2\n").unwrap();
    let config = Arc::new(TestConfig::with_project("p1", Some(file.clone())));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let marks = Arc::new(Mutex::new(Vec::new()));
    let mark_sink = Arc::clone(&marks);
    let mut options = options(temp.path(), config, Arc::clone(&chunks));
    options.mark_running = Some(Arc::new(move |project, run_id| {
        mark_sink
            .lock()
            .unwrap()
            .push((project.to_owned(), run_id.to_owned()));
    }));
    let manager = LogManager::with_options(options);
    manager.start_run("p1", "run-file").unwrap();
    wait_for(&chunks, "old-2");
    assert!(marks.lock().unwrap().is_empty());
    manager.ingest_stdout("p1", b"console-banner\n").unwrap();
    assert!(!chunks
        .lock()
        .unwrap()
        .iter()
        .any(|chunk| chunk.lines.contains(&"console-banner".into())));

    fs::write(&file, "old-1\nold-2\nfresh-run-line\n").unwrap();
    wait_for(&chunks, "fresh-run-line");
    assert_eq!(
        *marks.lock().unwrap(),
        [("p1".to_owned(), "run-file".to_owned())]
    );
    assert!(chunks
        .lock()
        .unwrap()
        .iter()
        .filter(|chunk| chunk.lines.contains(&"fresh-run-line".into()))
        .all(|chunk| chunk.source == LogSource::File));
    manager.shutdown().unwrap();
}

#[test]
fn switch_file_to_file_restarts_initial_tail() {
    let temp = TempDir::new("switch-file");
    let file_a = temp.join("a.log");
    let file_b = temp.join("b.log");
    fs::write(&file_a, "a-1\na-2\n").unwrap();
    fs::write(&file_b, "b-1\nb-2\n").unwrap();
    let config = Arc::new(TestConfig::with_project("p1", Some(file_a)));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager =
        LogManager::with_options(options(temp.path(), config.clone(), Arc::clone(&chunks)));
    manager.start_run("p1", "run-switch").unwrap();
    wait_for(&chunks, "a-2");
    config.set_project("p1", Some(file_b));
    manager.switch_route("p1").unwrap();
    wait_for(&chunks, "b-2");
    assert!(chunks
        .lock()
        .unwrap()
        .iter()
        .any(|chunk| chunk.lines.contains(&"b-1".into())));
    manager.shutdown().unwrap();
}

#[test]
fn switch_file_to_stdout_forwards_and_persists_new_stdout() {
    let temp = TempDir::new("switch-stdout");
    let file = temp.join("app.log");
    fs::write(&file, "f-only-1\n").unwrap();
    let config = Arc::new(TestConfig::with_project("p1", Some(file)));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager =
        LogManager::with_options(options(temp.path(), config.clone(), Arc::clone(&chunks)));
    manager.start_run("p1", "run-f2s").unwrap();
    wait_for(&chunks, "f-only-1");
    config.set_project("p1", None);
    manager.switch_route("p1").unwrap();
    manager
        .ingest_stdout("p1", b"after-switch-stdout\n")
        .unwrap();
    wait_for(&chunks, "after-switch-stdout");
    manager.shutdown().unwrap();
    assert!(history(&manager, "p1", LogSourceChoice::Auto).contains(&"after-switch-stdout".into()));
}

#[test]
fn switch_stdout_to_file_flushes_pending_batch_to_old_run() {
    let temp = TempDir::new("switch-pending");
    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager = LogManager::with_options(options(temp.path(), config.clone(), chunks));
    manager.start_run("p1", "run-pending").unwrap();
    manager
        .ingest_stdout("p1", b"pending-before-route\n")
        .unwrap();
    config.set_project("p1", Some(temp.join("external.log")));
    manager.switch_route("p1").unwrap();
    manager.shutdown().unwrap();
    assert_eq!(
        history(&manager, "p1", LogSourceChoice::Stdout),
        ["pending-before-route"]
    );
}

#[test]
fn history_and_search_use_configured_file_and_latest_stdout_run() {
    let temp = TempDir::new("read-search");
    let file = temp.join("history.log");
    let lines: Vec<String> = (1..=30).map(|index| format!("h-{index}")).collect();
    fs::write(&file, format!("{}\n", lines.join("\n"))).unwrap();
    let config = Arc::new(TestConfig::with_project("p1", Some(file.clone())));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager = LogManager::with_options(options(temp.path(), config.clone(), chunks));
    let tail = manager
        .read_history(&ReadHistoryParams {
            project_id: "p1".into(),
            lines: Some(5),
            source: Some(LogSourceChoice::Auto),
        })
        .unwrap();
    assert_eq!(tail.source, LogSource::File);
    assert_eq!(tail.lines, ["h-26", "h-27", "h-28", "h-29", "h-30"]);
    fs::write(file.with_file_name("history.log.1"), "older TARGET\n").unwrap();
    let result = manager
        .search(&SearchParams {
            project_id: "p1".into(),
            keyword: Some("target".into()),
            level: None,
            start_time: None,
            end_time: None,
            max_results: None,
            context_lines: None,
        })
        .unwrap();
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].text, "older TARGET");

    config.set_project("p1", None);
    manager.start_run("p1", "run-history").unwrap();
    manager
        .ingest_stdout("p1", b"persist-1\npersist-2\n")
        .unwrap();
    manager.shutdown().unwrap();
    assert_eq!(
        history(&manager, "p1", LogSourceChoice::Auto),
        ["persist-1", "persist-2"]
    );
}

#[cfg(windows)]
#[test]
fn legacy_alias_of_current_directory_cannot_purge_current_logs() {
    let temp = TempDir::new("legacy-alias");
    let current = temp.join("logs");
    let current_log = current.join("p1/run-current.log");
    fs::create_dir_all(current_log.parent().unwrap()).unwrap();
    fs::write(&current_log, "current\n").unwrap();
    let alias = current.join("..").join("LOGS");
    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let mut options = options(&current, config, chunks);
    options.legacy_logs_dir = Some(alias);
    let manager = LogManager::with_options(options);
    assert!(manager.cleanup_now(LogCleanupScope::LegacyDefault).is_err());
    assert_eq!(fs::read_to_string(current_log).unwrap(), "current\n");
    manager.shutdown().unwrap();
}

#[test]
fn switch_stdout_to_file_flushes_unterminated_old_line_to_old_writer() {
    let temp = TempDir::new("switch-old-partial");
    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager = LogManager::with_options(options(temp.path(), config.clone(), chunks));
    manager.start_run("p1", "run-old-partial").unwrap();
    manager.ingest_stdout("p1", b"old-partial").unwrap();
    config.set_project("p1", Some(temp.join("external.log")));
    manager.switch_route("p1").unwrap();
    assert_eq!(
        history(&manager, "p1", LogSourceChoice::Stdout),
        ["old-partial"]
    );
    manager.shutdown().unwrap();
}

#[test]
fn switch_file_to_stdout_resets_drained_partial_stdout() {
    let temp = TempDir::new("switch-reset-feeder");
    let file = temp.join("app.log");
    let config = Arc::new(TestConfig::with_project("p1", Some(file)));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager = LogManager::with_options(options(temp.path(), config.clone(), chunks));
    manager.start_run("p1", "run-reset-feeder").unwrap();
    manager.ingest_stdout("p1", b"old-console-partial").unwrap();
    config.set_project("p1", None);
    manager.switch_route("p1").unwrap();
    manager.ingest_stdout("p1", b"fresh-stdout\n").unwrap();
    manager.shutdown().unwrap();
    assert_eq!(
        history(&manager, "p1", LogSourceChoice::Stdout),
        ["fresh-stdout"]
    );
}

#[test]
fn ingest_after_shutdown_is_an_error_and_does_not_change_history() {
    let temp = TempDir::new("ingest-after-shutdown");
    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager = LogManager::with_options(options(temp.path(), config, chunks));
    manager.start_run("p1", "run-closed").unwrap();
    manager.ingest_stdout("p1", b"before-shutdown\n").unwrap();
    manager.shutdown().unwrap();
    assert!(manager.ingest_stdout("p1", b"late-line\n").is_err());
    assert_eq!(
        history(&manager, "p1", LogSourceChoice::Stdout),
        ["before-shutdown"]
    );
}

#[test]
fn batch_append_failure_is_reported_as_storage_error() {
    let temp = TempDir::new("append-storage-error");
    let blocked_root = temp.join("not-a-directory");
    fs::write(&blocked_root, "file blocks log directory").unwrap();
    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager = LogManager::with_options(options(&blocked_root, config, chunks));
    manager.start_run("p1", "run-write-error").unwrap();
    manager.ingest_stdout("p1", b"realtime-line\n").unwrap();
    thread::sleep(Duration::from_millis(150));
    let info = manager.get_storage_info().unwrap();
    assert!(info.storage_error.is_some());
    manager.shutdown().unwrap();
}

#[test]
fn legacy_physical_alias_of_current_directory_cannot_purge_current_logs() {
    let temp = TempDir::new("legacy-physical-alias");
    let current = temp.join("current-logs");
    let current_log = current.join("p1/run-current.log");
    fs::create_dir_all(current_log.parent().unwrap()).unwrap();
    fs::write(&current_log, "current\n").unwrap();
    let alias = temp.join("physical-alias");
    if let Err(error) = make_directory_link(&current, &alias) {
        eprintln!(
            "SKIP legacy_physical_alias_of_current_directory_cannot_purge_current_logs: {}",
            error
        );
        return;
    }

    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let mut options = options(&current, config, chunks);
    options.legacy_logs_dir = Some(alias);
    let manager = LogManager::with_options(options);
    assert!(manager.cleanup_now(LogCleanupScope::LegacyDefault).is_err());
    assert_eq!(fs::read_to_string(current_log).unwrap(), "current\n");
    manager.shutdown().unwrap();
}

#[cfg(windows)]
fn make_directory_link(target: &Path, link: &Path) -> std::io::Result<()> {
    let junction = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .status();
    if junction.is_ok_and(|status| status.success()) {
        return Ok(());
    }
    std::os::windows::fs::symlink_dir(target, link)
}

#[cfg(unix)]
fn make_directory_link(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[test]
fn shutdown_and_ingest_stdout_are_linearized_per_project() {
    let temp = TempDir::new("shutdown-ingest-linearization");
    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let release_for_broadcast = Arc::clone(&release_rx);
    let mut options = options(temp.path(), config, chunks);
    options.batch_flush_lines = 1;
    options.broadcaster = Some(Arc::new(move |_| {
        entered_tx.send(()).unwrap();
        let _ = release_for_broadcast.lock().unwrap().recv();
    }));
    let manager = Arc::new(LogManager::with_options(options));
    manager.start_run("p1", "run-linearized").unwrap();

    let first_manager = Arc::clone(&manager);
    let first = thread::spawn(move || first_manager.ingest_stdout("p1", b"first-line\n"));
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let shutdown_manager = Arc::clone(&manager);
    let (shutdown_tx, shutdown_rx) = mpsc::channel();
    let shutdown = thread::spawn(move || {
        let result = shutdown_manager.shutdown();
        shutdown_tx.send(result).unwrap();
    });
    let late_manager = Arc::clone(&manager);
    let late = thread::spawn(move || late_manager.ingest_stdout("p1", b"late-line\n"));

    let early_shutdown = shutdown_rx.recv_timeout(Duration::from_millis(100)).ok();
    let shutdown_finished_early = early_shutdown.is_some();
    release_tx.send(()).unwrap();
    let first_result = first.join().unwrap();
    let late_result = late.join().unwrap();
    let shutdown_result = match early_shutdown {
        Some(result) => result,
        None => shutdown_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
    };
    shutdown.join().unwrap();

    assert!(
        !shutdown_finished_early,
        "shutdown returned during blocked ingest"
    );
    first_result.unwrap();
    shutdown_result.unwrap();
    assert_eq!(
        late_result.unwrap_err().kind(),
        std::io::ErrorKind::BrokenPipe
    );
    assert_eq!(
        history(&manager, "p1", LogSourceChoice::Stdout),
        ["first-line"]
    );
}

#[test]
fn switch_file_to_stdout_preserves_gbk_override_when_resetting_feeder() {
    let temp = TempDir::new("switch-gbk-override");
    let file = temp.join("app.log");
    let config = Arc::new(TestConfig::with_project("p1", Some(file)));
    config.set_encoding_override("p1", EncodingOverride::Gbk);
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager = LogManager::with_options(options(temp.path(), config.clone(), chunks));
    manager.start_run("p1", "run-gbk-override").unwrap();
    manager.ingest_stdout("p1", b"old-console-partial").unwrap();
    config.set_project("p1", None);
    config.set_encoding_override("p1", EncodingOverride::Gbk);
    manager.switch_route("p1").unwrap();
    // C2 B3 is valid UTF-8 (³) and valid GBK (鲁), so auto-detection
    // distinguishes a preserved override from an accidental reset to auto.
    manager.ingest_stdout("p1", &[0xc2, 0xb3, b'\n']).unwrap();
    manager.shutdown().unwrap();
    assert_eq!(history(&manager, "p1", LogSourceChoice::Stdout), ["鲁"]);
}

#[test]
fn finish_run_flushes_and_closes_stdout_then_allows_project_restart() {
    let temp = TempDir::new("finish-stdout-restart");
    let config = Arc::new(TestConfig::with_project("p1", None));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager = LogManager::with_options(options(temp.path(), config, chunks));
    manager.start_run("p1", "run-old").unwrap();
    manager
        .ingest_stdout("p1", b"complete-before-finish\npartial-before-finish")
        .unwrap();

    manager.finish_run("p1").unwrap();
    assert_eq!(
        history(&manager, "p1", LogSourceChoice::Stdout),
        ["complete-before-finish", "partial-before-finish"]
    );

    manager.start_run("p1", "run-new").unwrap();
    manager.ingest_stdout("p1", b"new-run-line\n").unwrap();
    manager.finish_run("p1").unwrap();
    assert_eq!(
        history(&manager, "p1", LogSourceChoice::Stdout),
        ["new-run-line"]
    );
}

#[test]
fn finish_run_stops_file_tailer_delivers_final_increment_and_old_run_does_not_leak() {
    let temp = TempDir::new("finish-file-restart");
    let file = temp.join("app.log");
    fs::write(&file, "seed\n").unwrap();
    let config = Arc::new(TestConfig::with_project("p1", Some(file.clone())));
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let mut options = options(temp.path(), config.clone(), Arc::clone(&chunks));
    options.tail_poll_interval = Duration::from_secs(60);
    let manager = LogManager::with_options(options);
    manager.start_run("p1", "run-old-file").unwrap();
    fs::write(&file, "seed\nfinal-old-file\n").unwrap();
    manager.finish_run("p1").unwrap();
    assert!(chunks
        .lock()
        .unwrap()
        .iter()
        .any(|chunk| chunk.lines.contains(&"final-old-file".into())));

    fs::write(&file, "seed\nfinal-old-file\nlate-old-file\n").unwrap();
    thread::sleep(Duration::from_millis(100));
    config.set_project("p1", None);
    manager.start_run("p1", "run-new-stdout").unwrap();
    manager.ingest_stdout("p1", b"new-stdout-line\n").unwrap();
    manager.finish_run("p1").unwrap();
    assert!(!chunks
        .lock()
        .unwrap()
        .iter()
        .any(|chunk| chunk.lines.contains(&"late-old-file".into())));
    assert_eq!(
        history(&manager, "p1", LogSourceChoice::Stdout),
        ["new-stdout-line"]
    );
}

#[test]
fn finish_run_only_tears_down_the_target_project() {
    let temp = TempDir::new("finish-target-only");
    let config = Arc::new(TestConfig::with_project("p1", None));
    config.set_project("p2", None);
    let chunks = Arc::new(Mutex::new(Vec::new()));
    let manager = LogManager::with_options(options(temp.path(), config, chunks));
    manager.start_run("p1", "run-p1").unwrap();
    manager.start_run("p2", "run-p2").unwrap();
    manager.finish_run("p1").unwrap();

    manager.ingest_stdout("p2", b"p2-still-running\n").unwrap();
    manager.finish_run("p2").unwrap();
    assert_eq!(
        history(&manager, "p2", LogSourceChoice::Stdout),
        ["p2-still-running"]
    );
}
