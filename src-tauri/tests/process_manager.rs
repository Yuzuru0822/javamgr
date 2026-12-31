use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use java_mgr::contracts::{
    BatchResult, DiscoverySource, ExitPolicy, Jdk, LogSource, Project, RunRecord, RunStatus,
    Settings,
};
use java_mgr::process::{
    CommandOutput, CommandRequest, CommandRunner, KillResult, NoopSleep, ProcessCatalog,
    ProcessExit, ProcessManager, ProcessManagerOptions, ProcessOps, ProcessPresence,
    ProcessSnapshot, RunSpawner, RunStartedHook, SpawnRequest, SpawnedProcess, Spawner,
    WindowsProcessOps,
};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;

fn project(id: &str, jar_path: &Path) -> Project {
    Project {
        id: id.to_owned(),
        name: format!("Project {id}"),
        jar_path: jar_path.to_string_lossy().into_owned(),
        jdk_id: "jdk-1".to_owned(),
        jvm_args: vec!["-Xmx128m".to_owned(), "-Ddemo=true".to_owned()],
        program_args: vec!["--interval=1000".to_owned(), "two words".to_owned()],
        env_vars: HashMap::from([("APP_ENV".to_owned(), "test".to_owned())]),
        log_file_path: None,
        encoding_override: None,
        maven_id: None,
        build_command: None,
        build_dir: None,
    }
}

fn jdk(home: &Path) -> Jdk {
    Jdk {
        id: "jdk-1".to_owned(),
        name: "Fake Temurin".to_owned(),
        home_path: home.to_string_lossy().into_owned(),
        version: "17".to_owned(),
        vendor: "test".to_owned(),
        source: DiscoverySource::Manual,
    }
}

#[derive(Default)]
struct CatalogData {
    projects: Vec<Project>,
    jdks: Vec<Jdk>,
    settings: Settings,
}

struct FakeCatalog {
    data: RwLock<CatalogData>,
}

impl FakeCatalog {
    fn new(projects: Vec<Project>, jdks: Vec<Jdk>) -> Self {
        Self {
            data: RwLock::new(CatalogData {
                projects,
                jdks,
                settings: Settings {
                    startup_grace_seconds: 60,
                    ..Settings::default()
                },
            }),
        }
    }

    fn put_project(&self, value: Project) {
        let mut data = self.data.write().unwrap();
        if let Some(existing) = data.projects.iter_mut().find(|item| item.id == value.id) {
            *existing = value;
        } else {
            data.projects.push(value);
        }
    }

    fn set_grace_seconds(&self, seconds: u32) {
        self.data.write().unwrap().settings.startup_grace_seconds = seconds;
    }
}

#[async_trait]
impl ProcessCatalog for FakeCatalog {
    async fn get_project(&self, project_id: &str) -> Option<Project> {
        self.data
            .read()
            .unwrap()
            .projects
            .iter()
            .find(|item| item.id == project_id)
            .cloned()
    }

    async fn get_jdk(&self, jdk_id: &str) -> Option<Jdk> {
        self.data
            .read()
            .unwrap()
            .jdks
            .iter()
            .find(|item| item.id == jdk_id)
            .cloned()
    }

    async fn settings(&self) -> Settings {
        self.data.read().unwrap().settings.clone()
    }

    async fn list_projects(&self) -> Vec<Project> {
        self.data.read().unwrap().projects.clone()
    }
}

struct FakeControl {
    pid: u32,
    exit: Option<oneshot::Sender<ProcessExit>>,
}

struct FakeProcess {
    pid: u32,
    exit: oneshot::Receiver<ProcessExit>,
}

#[async_trait]
impl SpawnedProcess for FakeProcess {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    async fn wait(self: Box<Self>) -> io::Result<ProcessExit> {
        Ok(self.exit.await.expect("fake exit sender dropped"))
    }
}

struct FakeSpawner {
    calls: Mutex<Vec<SpawnRequest>>,
    controls: Mutex<Vec<FakeControl>>,
    auto_exit: Mutex<VecDeque<ProcessExit>>,
    next_pid: AtomicU32,
    operations: Arc<Mutex<Vec<String>>>,
}

impl FakeSpawner {
    fn new(operations: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            controls: Mutex::new(Vec::new()),
            auto_exit: Mutex::new(VecDeque::new()),
            next_pid: AtomicU32::new(4000),
            operations,
        }
    }

    fn calls(&self) -> Vec<SpawnRequest> {
        self.calls.lock().unwrap().clone()
    }

    fn exit(&self, index: usize, code: Option<i32>) {
        let sender = self.controls.lock().unwrap()[index].exit.take().unwrap();
        sender.send(ProcessExit { code }).unwrap();
    }

    fn push_auto_exit(&self, code: Option<i32>) {
        self.auto_exit
            .lock()
            .unwrap()
            .push_back(ProcessExit { code });
    }

    fn pid(&self, index: usize) -> u32 {
        self.controls.lock().unwrap()[index].pid
    }
}

#[async_trait]
impl Spawner for FakeSpawner {
    async fn spawn(&self, request: SpawnRequest) -> io::Result<Box<dyn SpawnedProcess>> {
        let pid = self.next_pid.fetch_add(1, Ordering::SeqCst);
        self.operations.lock().unwrap().push(format!("spawn:{pid}"));
        self.calls.lock().unwrap().push(request);
        let (tx, rx) = oneshot::channel();
        let exit = if let Some(exit) = self.auto_exit.lock().unwrap().pop_front() {
            tx.send(exit).unwrap();
            None
        } else {
            Some(tx)
        };
        self.controls
            .lock()
            .unwrap()
            .push(FakeControl { pid, exit });
        Ok(Box::new(FakeProcess { pid, exit: rx }))
    }
}

struct FakeOps {
    killed: Mutex<Vec<u32>>,
    kill_results: Mutex<VecDeque<KillResult>>,
    presences: Mutex<HashMap<u32, ProcessPresence>>,
    snapshots: Mutex<HashMap<u32, ProcessSnapshot>>,
    query_timeout: AtomicBool,
    kill_delay: Mutex<Duration>,
    operations: Arc<Mutex<Vec<String>>>,
}

impl FakeOps {
    fn new(operations: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            killed: Mutex::new(Vec::new()),
            kill_results: Mutex::new(VecDeque::new()),
            presences: Mutex::new(HashMap::new()),
            snapshots: Mutex::new(HashMap::new()),
            query_timeout: AtomicBool::new(false),
            kill_delay: Mutex::new(Duration::ZERO),
            operations,
        }
    }

    fn killed(&self) -> Vec<u32> {
        self.killed.lock().unwrap().clone()
    }

    fn push_kill_result(&self, result: KillResult) {
        self.kill_results.lock().unwrap().push_back(result);
    }

    fn set_kill_delay(&self, delay: Duration) {
        *self.kill_delay.lock().unwrap() = delay;
    }

    fn set_presence(&self, pid: u32, value: ProcessPresence) {
        self.presences.lock().unwrap().insert(pid, value);
    }

    fn set_snapshot(&self, pid: u32, value: ProcessSnapshot) {
        self.snapshots.lock().unwrap().insert(pid, value);
    }

    fn clear_snapshots(&self) {
        self.snapshots.lock().unwrap().clear();
    }

    fn set_query_timeout(&self, value: bool) {
        self.query_timeout.store(value, Ordering::SeqCst);
    }
}

#[async_trait]
impl ProcessOps for FakeOps {
    fn probe_alive(&self, pid: u32) -> ProcessPresence {
        self.presences
            .lock()
            .unwrap()
            .get(&pid)
            .copied()
            .unwrap_or(ProcessPresence::Alive)
    }

    async fn query_processes(&self, pids: &[u32]) -> Option<HashMap<u32, ProcessSnapshot>> {
        if self.query_timeout.load(Ordering::SeqCst) {
            return None;
        }
        let snapshots = self.snapshots.lock().unwrap();
        Some(
            pids.iter()
                .filter_map(|pid| snapshots.get(pid).cloned().map(|value| (*pid, value)))
                .collect(),
        )
    }

    async fn kill_tree(&self, pid: u32, _timeout: Duration) -> KillResult {
        self.operations.lock().unwrap().push(format!("kill:{pid}"));
        self.killed.lock().unwrap().push(pid);
        let result = self
            .kill_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| KillResult {
                ok: true,
                duration_ms: 1,
                ..KillResult::default()
            });
        let delay = *self.kill_delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        result
    }
}

struct Harness {
    _temp: TempDir,
    base: PathBuf,
    project_id: String,
    catalog: Arc<FakeCatalog>,
    spawner: Arc<FakeSpawner>,
    ops: Arc<FakeOps>,
    operations: Arc<Mutex<Vec<String>>>,
    manager: ProcessManager,
}

impl Harness {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let jar = base.join("app.jar");
        std::fs::write(&jar, b"fake jar").unwrap();
        let jdk_home = base.join("jdk");
        std::fs::create_dir_all(jdk_home.join("bin")).unwrap();
        std::fs::write(jdk_home.join("bin").join("java.exe"), b"fake java").unwrap();
        let definition = project("p1", &jar);
        let project_id = definition.id.clone();
        let catalog = Arc::new(FakeCatalog::new(vec![definition], vec![jdk(&jdk_home)]));
        let operations = Arc::new(Mutex::new(Vec::new()));
        let spawner = Arc::new(FakeSpawner::new(operations.clone()));
        let ops = Arc::new(FakeOps::new(operations.clone()));
        let manager = ProcessManager::with_options(
            catalog.clone(),
            ops.clone(),
            spawner.clone(),
            base.join("runs.json"),
            ProcessManagerOptions {
                batch_stagger: Duration::ZERO,
                ..ProcessManagerOptions::default()
            },
        );
        Self {
            _temp: temp,
            base,
            project_id,
            catalog,
            spawner,
            ops,
            operations,
            manager,
        }
    }

    fn jar(&self) -> PathBuf {
        self.base.join("app.jar")
    }

    fn mark_current_running(&self) {
        let run_id = self.manager.current_run_id(&self.project_id).unwrap();
        assert!(self.manager.mark_running_for_run(&self.project_id, &run_id));
    }

    async fn add_project(&self, id: &str, jar: PathBuf) {
        self.catalog.put_project(project(id, &jar));
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

async fn wait_for_status(manager: &ProcessManager, id: &str, status: RunStatus) {
    for _ in 0..100 {
        if manager
            .get_runtime_state(id)
            .is_some_and(|state| state.status == status)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "status did not become {status:?}: {:?}",
        manager.get_runtime_state(id)
    );
}

#[tokio::test]
async fn validation_happens_before_spawn() {
    let harness = Harness::new();
    let missing = harness.base.join("moved").join("missing.jar");
    harness
        .catalog
        .put_project(project(&harness.project_id, &missing));

    let result = harness.manager.start_project(&harness.project_id).await;

    assert!(!result.ok);
    assert!(result.error.unwrap().contains("jar 文件不存在"));
    assert!(harness.spawner.calls().is_empty());
    assert!(harness
        .manager
        .get_runtime_state(&harness.project_id)
        .is_none());
}

#[tokio::test]
async fn concurrent_start_is_idempotent() {
    let harness = Harness::new();
    let first = harness.manager.start_project(&harness.project_id);
    let second = harness.manager.start_project(&harness.project_id);
    let third = harness.manager.start_project(&harness.project_id);
    let results = tokio::join!(first, second, third);

    assert_eq!(harness.spawner.calls().len(), 1);
    assert!(results.0.ok && results.1.ok && results.2.ok);
    assert_eq!(results.0.pid, results.1.pid);
    assert_eq!(results.1.pid, results.2.pid);
    assert_eq!(
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .unwrap()
            .status,
        RunStatus::Starting
    );
}

#[tokio::test]
async fn spawn_contract_preserves_argument_order_cwd_environment_and_run_id() {
    let harness = Harness::new();
    let result = harness.manager.start_project(&harness.project_id).await;
    assert!(result.ok);

    let calls = harness.spawner.calls();
    let call = &calls[0];
    assert_eq!(
        call.program,
        PathBuf::from(&call.env["JAVA_HOME"])
            .join("bin")
            .join("java.exe")
    );
    assert_eq!(
        call.args,
        vec![
            "-Xmx128m",
            "-Ddemo=true",
            "-jar",
            &harness.jar().to_string_lossy(),
            "--interval=1000",
            "two words",
        ]
    );
    assert_eq!(call.cwd, harness.base);
    assert_eq!(
        PathBuf::from(&call.env["JAVA_HOME"]),
        harness.base.join("jdk")
    );
    assert_eq!(call.env["APP_ENV"], "test");
    assert!(call.detached);
    assert!(call.windows_hide);

    let run_id = harness.manager.current_run_id(&harness.project_id).unwrap();
    assert!(run_id.len() >= 24);
    assert_eq!(run_id.as_bytes()[8], b'-');
    assert_eq!(run_id.as_bytes()[15], b'-');
    let record = harness
        .manager
        .registry()
        .get_record(&harness.project_id)
        .await
        .unwrap();
    assert_eq!(record.run_id.as_deref(), Some(run_id.as_str()));
    assert_eq!(record.log_source, LogSource::Stdout);
}

#[tokio::test]
async fn running_start_is_idempotent_and_mark_running_cancels_grace() {
    let harness = Harness::new();
    harness.manager.start_project(&harness.project_id).await;
    harness.mark_current_running();
    let pid = harness.spawner.pid(0);

    let again = harness.manager.start_project(&harness.project_id).await;

    assert!(again.ok);
    assert_eq!(again.pid, Some(pid));
    assert_eq!(again.status, Some(RunStatus::Running));
    assert_eq!(harness.spawner.calls().len(), 1);
}

#[tokio::test]
async fn grace_fallback_marks_starting_process_running() {
    let harness = Harness::new();
    harness.catalog.set_grace_seconds(0);
    harness.manager.start_project(&harness.project_id).await;

    wait_for_status(&harness.manager, &harness.project_id, RunStatus::Running).await;
    assert_eq!(
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .unwrap()
            .status,
        RunStatus::Running
    );
}

#[tokio::test]
async fn restart_holds_project_slot_and_ignores_stale_run_exit() {
    let harness = Harness::new();
    harness.manager.start_project(&harness.project_id).await;
    harness.mark_current_running();
    let old_pid = harness.spawner.pid(0);
    let old_run_id = harness.manager.current_run_id(&harness.project_id).unwrap();

    let restarted = harness
        .manager
        .restart_project(&harness.project_id, None)
        .await;

    assert!(restarted.ok);
    assert_ne!(restarted.pid, Some(old_pid));
    assert_eq!(harness.ops.killed(), vec![old_pid]);
    let operations = harness.operations.lock().unwrap().clone();
    let kill_index = operations
        .iter()
        .position(|item| item == &format!("kill:{old_pid}"))
        .unwrap();
    assert_eq!(operations[kill_index + 1], format!("spawn:{}", old_pid + 1));
    drop(operations);

    let new_run_id = harness.manager.current_run_id(&harness.project_id).unwrap();
    assert_ne!(new_run_id, old_run_id);
    harness.spawner.exit(0, Some(9));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let state = harness
        .manager
        .get_runtime_state(&harness.project_id)
        .unwrap();
    assert_eq!(state.status, RunStatus::Starting);
    assert_eq!(state.pid, restarted.pid);
    assert_eq!(
        harness
            .manager
            .registry()
            .get_record(&harness.project_id)
            .await
            .unwrap()
            .run_id
            .as_deref(),
        Some(new_run_id.as_str())
    );
}

#[tokio::test]
async fn restart_does_not_spawn_when_stop_fails() {
    let harness = Harness::new();
    harness.manager.start_project(&harness.project_id).await;
    harness.mark_current_running();
    harness.ops.push_kill_result(KillResult {
        ok: false,
        duration_ms: 8,
        error: Some("进程树终止超时".to_owned()),
        ..KillResult::default()
    });

    let result = harness
        .manager
        .restart_project(&harness.project_id, None)
        .await;

    assert!(!result.ok);
    assert!(result.error.unwrap().contains("超时"));
    assert_eq!(harness.spawner.calls().len(), 1);
    assert_eq!(
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .unwrap()
            .status,
        RunStatus::Running
    );
}

#[tokio::test]
async fn exit_codes_map_to_terminal_states() {
    let harness = Harness::new();
    harness.manager.start_project(&harness.project_id).await;
    harness.spawner.exit(0, Some(0));
    wait_for_status(&harness.manager, &harness.project_id, RunStatus::Stopped).await;

    harness.manager.start_project(&harness.project_id).await;
    harness.spawner.exit(1, Some(3));
    wait_for_status(
        &harness.manager,
        &harness.project_id,
        RunStatus::AbnormalExit,
    )
    .await;
    let state = harness
        .manager
        .get_runtime_state(&harness.project_id)
        .unwrap();
    assert_eq!(state.exit_code, Some(3));
    assert!(harness
        .manager
        .registry()
        .get_record(&harness.project_id)
        .await
        .is_none());
}

#[tokio::test]
async fn late_exit_after_stop_does_not_turn_state_abnormal() {
    let harness = Harness::new();
    harness.manager.start_project(&harness.project_id).await;
    let stopped = harness
        .manager
        .stop_project(&harness.project_id, None)
        .await;
    assert!(stopped.ok);

    harness.spawner.exit(0, Some(1));
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .unwrap()
            .status,
        RunStatus::Stopped
    );
}

#[tokio::test]
async fn batch_failures_are_isolated() {
    let harness = Harness::new();
    harness
        .add_project("broken", harness.base.join("missing.jar"))
        .await;
    harness.add_project("p2", harness.jar()).await;

    let BatchResult { mut results } = harness.manager.start_all_projects().await;
    results.sort_by(|left, right| left.id.cmp(&right.id));
    assert_eq!(results.len(), 3);
    assert!(!results.iter().find(|item| item.id == "broken").unwrap().ok);
    assert!(results.iter().find(|item| item.id == "p1").unwrap().ok);
    assert!(results.iter().find(|item| item.id == "p2").unwrap().ok);
    assert_eq!(harness.spawner.calls().len(), 2);

    let stopped = harness.manager.stop_all_projects().await;
    assert_eq!(stopped.results.len(), 3);
    assert!(stopped.results.iter().all(|item| item.ok));
}

#[tokio::test]
async fn runs_file_is_atomically_updated_and_removed_on_stop() {
    let harness = Harness::new();
    harness.manager.start_project(&harness.project_id).await;
    let raw = std::fs::read_to_string(harness.base.join("runs.json")).unwrap();
    let records: Vec<RunRecord> = serde_json::from_str(&raw).unwrap();
    assert_eq!(records.len(), 1);
    assert!(!std::fs::read_dir(&harness.base).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));

    harness
        .manager
        .stop_project(&harness.project_id, None)
        .await;
    let raw = std::fs::read_to_string(harness.base.join("runs.json")).unwrap();
    let records: Vec<RunRecord> = serde_json::from_str(&raw).unwrap();
    assert!(records.is_empty());
}

#[tokio::test]
async fn reidentification_and_polling_are_conservative() {
    let harness = Harness::new();
    let start_time = now_ms();
    let record = RunRecord {
        project_id: harness.project_id.clone(),
        pid: 4242,
        start_time,
        log_source: LogSource::Stdout,
        run_id: Some("old-run".to_owned()),
    };
    harness.manager.registry().upsert(record).await.unwrap();
    harness.ops.set_presence(4242, ProcessPresence::Alive);
    harness.ops.set_snapshot(
        4242,
        ProcessSnapshot {
            name: "javaw".to_owned(),
            start_time_ms: Some(start_time + 2_000),
        },
    );

    harness.manager.initialize().await.unwrap();
    let state = harness
        .manager
        .get_runtime_state(&harness.project_id)
        .unwrap();
    assert_eq!(state.status, RunStatus::Running);
    assert_eq!(state.pid, Some(4242));
    harness.manager.prepare_for_exit().await.unwrap();

    harness.ops.set_query_timeout(true);
    harness.manager.poll_once().await.unwrap();
    assert_eq!(
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .unwrap()
            .status,
        RunStatus::Running
    );

    harness.ops.set_query_timeout(false);
    harness.ops.set_presence(4242, ProcessPresence::Dead);
    harness.ops.clear_snapshots();
    harness.manager.poll_once().await.unwrap();
    let state = harness
        .manager
        .get_runtime_state(&harness.project_id)
        .unwrap();
    assert_eq!(state.status, RunStatus::Stopped);
    assert!(state.note.unwrap().contains("退出码未知"));
}

#[tokio::test]
async fn reidentification_rejects_reused_pid_by_name_and_start_time() {
    let harness = Harness::new();
    let start_time = now_ms();
    harness
        .manager
        .registry()
        .upsert(RunRecord {
            project_id: harness.project_id.clone(),
            pid: 5151,
            start_time,
            log_source: LogSource::Stdout,
            run_id: Some("old-run".to_owned()),
        })
        .await
        .unwrap();
    harness.ops.set_presence(5151, ProcessPresence::Alive);
    harness.ops.set_snapshot(
        5151,
        ProcessSnapshot {
            name: "notepad".to_owned(),
            start_time_ms: Some(start_time),
        },
    );

    harness.manager.initialize().await.unwrap();

    assert_eq!(
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .unwrap()
            .status,
        RunStatus::Stopped
    );
    assert!(harness
        .manager
        .registry()
        .get_record(&harness.project_id)
        .await
        .is_none());
    harness.manager.prepare_for_exit().await.unwrap();
}

#[tokio::test]
async fn exit_policy_keep_preserves_runs_and_stop_all_kills() {
    let harness = Harness::new();
    harness.manager.start_project(&harness.project_id).await;

    let kept = harness.manager.prepare_exit(ExitPolicy::Keep).await;
    assert_eq!(kept.attempted, 0);
    assert!(kept.failed.is_empty());
    assert!(harness.ops.killed().is_empty());
    assert!(harness
        .manager
        .registry()
        .get_record(&harness.project_id)
        .await
        .is_some());

    let stopped = harness.manager.prepare_exit(ExitPolicy::StopAll).await;
    assert_eq!(stopped.attempted, 1);
    assert!(stopped.failed.is_empty());
    assert_eq!(harness.ops.killed().len(), 1);
    assert!(harness
        .manager
        .registry()
        .get_record(&harness.project_id)
        .await
        .is_none());
}

struct FakeRunner {
    calls: Mutex<Vec<CommandRequest>>,
    responses: Mutex<VecDeque<CommandOutput>>,
}

impl FakeRunner {
    fn new(responses: Vec<CommandOutput>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            responses: Mutex::new(responses.into()),
        }
    }

    fn calls(&self) -> Vec<CommandRequest> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl CommandRunner for FakeRunner {
    async fn run(&self, request: CommandRequest) -> CommandOutput {
        self.calls.lock().unwrap().push(request);
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(CommandOutput {
                code: Some(0),
                stdout: "WALK=OK\r\nTREE=4242\r\nMAIN=OK\r\n".to_owned(),
                ..CommandOutput::default()
            })
    }
}

struct SequenceProbe {
    values: Mutex<VecDeque<ProcessPresence>>,
}

#[async_trait]
impl java_mgr::process::ProcessProbe for SequenceProbe {
    fn probe(&self, _pid: u32) -> ProcessPresence {
        self.values
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ProcessPresence::Dead)
    }
}

fn output(stdout: &str) -> CommandOutput {
    CommandOutput {
        code: Some(0),
        stdout: stdout.to_owned(),
        ..CommandOutput::default()
    }
}

#[cfg(windows)]
#[test]
fn native_probe_detects_exited_process_with_retained_handle() {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    use java_mgr::process::{NativeProcessProbe, ProcessProbe};

    for exit_code in [0, 259] {
        let mut child = Command::new("cmd.exe")
            .args(["/d", "/c", &format!("exit {exit_code}")])
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(exit_code));
        // Keep Child's native handle open while probing the terminated process object.
        assert_eq!(
            NativeProcessProbe.probe(child.id()),
            ProcessPresence::Dead,
            "cmd PID {} exited with {exit_code}, but its retained handle made it look alive",
            child.id()
        );
        drop(child);
    }
}

#[cfg(windows)]
#[test]
fn native_probe_detects_running_child() {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    use java_mgr::process::{NativeProcessProbe, ProcessProbe};

    let mut child = Command::new("cmd.exe")
        .args(["/d", "/c", "ping.exe -n 3 -w 1000 127.0.0.1 >nul"])
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let presence = NativeProcessProbe.probe(child.id());
    // The command exits by itself; reap this exact child before asserting the probe result.
    let status = child.wait().unwrap();
    assert!(status.success());
    assert_eq!(presence, ProcessPresence::Alive);
}

#[tokio::test]
async fn windows_tree_kill_uses_cim_children_then_main_without_taskkill() {
    let runner = Arc::new(FakeRunner::new(vec![output(
        "WALK=OK\r\nTREE=4243,4242\r\nMAIN=OK\r\n",
    )]));
    let probe = Arc::new(SequenceProbe {
        values: Mutex::new(VecDeque::new()),
    });
    let ops = WindowsProcessOps::with_dependencies(runner.clone(), probe, Arc::new(NoopSleep));

    let result = ops.kill_tree(4242, Duration::from_millis(8_000)).await;

    assert!(result.ok);
    assert!(!result.degraded);
    let calls = runner.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].program, "powershell");
    let script = calls[0].args.last().unwrap();
    assert!(script.contains("Get-CimInstance Win32_Process"));
    assert!(script.contains("-OperationTimeoutSec 1"));
    assert!(script.contains("Stop-Process"));
    assert!(!script.contains("taskkill"));
    assert_eq!(calls[0].timeout, Duration::from_millis(3_000));
}

#[tokio::test]
async fn windows_tree_kill_timeout_degrades_to_main_only_with_note() {
    let runner = Arc::new(FakeRunner::new(vec![
        CommandOutput {
            timed_out: true,
            ..CommandOutput::default()
        },
        output("MAIN=OK\r\n"),
    ]));
    let probe = Arc::new(SequenceProbe {
        values: Mutex::new(VecDeque::new()),
    });
    let ops = WindowsProcessOps::with_dependencies(runner.clone(), probe, Arc::new(NoopSleep));

    let result = ops.kill_tree(4242, Duration::from_millis(8_000)).await;

    assert!(result.ok);
    assert!(result.degraded);
    assert!(result.degraded_reason.unwrap().contains("仅终止主进程"));
    let calls = runner.calls();
    assert_eq!(calls.len(), 2);
    let fallback = calls[1].args.last().unwrap();
    assert!(fallback.contains("Stop-Process"));
    assert!(!fallback.contains("Get-CimInstance"));
    assert!(calls[1].timeout <= Duration::from_millis(2_000));
}

#[tokio::test]
async fn windows_query_timeout_is_unknown_not_death() {
    let runner = Arc::new(FakeRunner::new(vec![CommandOutput {
        timed_out: true,
        ..CommandOutput::default()
    }]));
    let probe = Arc::new(SequenceProbe {
        values: Mutex::new(VecDeque::from([ProcessPresence::Unknown])),
    });
    let ops = WindowsProcessOps::with_dependencies(runner.clone(), probe, Arc::new(NoopSleep));

    assert_eq!(ops.probe_alive(4242), ProcessPresence::Unknown);
    assert_eq!(ops.query_processes(&[4242]).await, None);
    assert_eq!(runner.calls()[0].timeout, Duration::from_millis(2_500));
}

#[tokio::test]
async fn windows_java_name_matching_is_case_insensitive_and_exe_tolerant() {
    assert!(java_mgr::process::matches_java_name("JAVA.EXE"));
    assert!(java_mgr::process::matches_java_name("javaw"));
    assert!(java_mgr::process::matches_java_name("javac"));
    assert!(java_mgr::process::matches_java_name("javafoo"));
    assert!(!java_mgr::process::matches_java_name("notepad.exe"));
}

#[tokio::test]
async fn exit_kill_failure_preserves_active_state_and_run_for_retry() {
    let harness = Harness::new();
    harness.manager.start_project(&harness.project_id).await;
    let run_id = harness.manager.current_run_id(&harness.project_id).unwrap();
    harness.ops.push_kill_result(KillResult {
        ok: false,
        duration_ms: 8,
        error: Some("termination denied".to_owned()),
        ..KillResult::default()
    });

    assert_eq!(harness.manager.kill_all_for_exit().await.len(), 1);

    let state = harness
        .manager
        .get_runtime_state(&harness.project_id)
        .unwrap();
    assert_eq!(state.status, RunStatus::Starting);
    assert!(state.note.unwrap().contains("退出时终止失败"));
    assert_eq!(
        harness
            .manager
            .registry()
            .get_record(&harness.project_id)
            .await
            .unwrap()
            .run_id
            .as_deref(),
        Some(run_id.as_str())
    );

    harness.ops.push_kill_result(KillResult {
        ok: true,
        duration_ms: 1,
        ..KillResult::default()
    });
    assert_eq!(harness.manager.kill_all_for_exit().await.len(), 1);
    assert_eq!(harness.ops.killed().len(), 2);
    assert_eq!(
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .unwrap()
            .status,
        RunStatus::Stopped
    );
    assert!(harness
        .manager
        .registry()
        .get_record(&harness.project_id)
        .await
        .is_none());
}

#[tokio::test]
async fn unreadable_start_time_is_unknown_not_pid_reuse() {
    let harness = Harness::new();
    let start_time = now_ms();
    harness
        .manager
        .registry()
        .upsert(RunRecord {
            project_id: harness.project_id.clone(),
            pid: 5252,
            start_time,
            log_source: LogSource::Stdout,
            run_id: Some("unknown-start-run".to_owned()),
        })
        .await
        .unwrap();
    harness.ops.set_presence(5252, ProcessPresence::Alive);
    harness.ops.set_snapshot(
        5252,
        ProcessSnapshot {
            name: "java".to_owned(),
            start_time_ms: None,
        },
    );

    harness.manager.initialize().await.unwrap();

    let state = harness
        .manager
        .get_runtime_state(&harness.project_id)
        .unwrap();
    assert_eq!(state.status, RunStatus::Running);
    assert!(state.note.unwrap().contains("未完全验证"));
    assert!(
        harness
            .manager
            .registry()
            .is_in_pool(&harness.project_id)
            .await
    );
    harness.manager.prepare_for_exit().await.unwrap();
}

#[tokio::test]
async fn stale_poll_cannot_remove_a_newer_run_record() {
    let harness = Harness::new();
    let registry = harness.manager.registry();
    let old = RunRecord {
        project_id: harness.project_id.clone(),
        pid: 6001,
        start_time: now_ms(),
        log_source: LogSource::Stdout,
        run_id: Some("old-run".to_owned()),
    };
    let new = RunRecord {
        pid: 6002,
        run_id: Some("new-run".to_owned()),
        ..old.clone()
    };
    registry.upsert(old.clone()).await.unwrap();
    registry.add_to_pool(old).await;
    registry.upsert(new).await.unwrap();
    harness.ops.set_presence(6001, ProcessPresence::Dead);

    let deaths = registry.poll_once(harness.ops.as_ref()).await.unwrap();

    assert_eq!(deaths.len(), 1);
    assert_eq!(deaths[0].record.run_id.as_deref(), Some("old-run"));
    assert_eq!(
        registry
            .get_record(&harness.project_id)
            .await
            .unwrap()
            .run_id
            .as_deref(),
        Some("new-run")
    );
    assert!(!registry.is_in_pool(&harness.project_id).await);
}

#[tokio::test]
async fn exit_kill_serializes_with_restart_and_blocks_later_start() {
    let harness = Harness::new();
    harness.manager.start_project(&harness.project_id).await;
    harness.ops.set_kill_delay(Duration::from_millis(100));

    let restart_manager = harness.manager.clone();
    let restart_id = harness.project_id.clone();
    let restart =
        tokio::spawn(async move { restart_manager.restart_project(&restart_id, None).await });
    for _ in 0..100 {
        if !harness.ops.killed().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(harness.ops.killed().len(), 1);

    let exit_manager = harness.manager.clone();
    let exit = tokio::spawn(async move { exit_manager.kill_all_for_exit().await });
    let restarted = restart.await.unwrap();
    exit.await.unwrap();

    assert!(!restarted.ok);
    assert!(restarted.error.unwrap().contains("退出"));
    assert_eq!(harness.ops.killed().len(), 1);
    assert_eq!(harness.spawner.calls().len(), 1);
    assert_eq!(
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .unwrap()
            .status,
        RunStatus::Stopped
    );

    let late_start = harness.manager.start_project(&harness.project_id).await;
    assert!(!late_start.ok);
    assert!(late_start.error.unwrap().contains("退出"));
    assert_eq!(harness.spawner.calls().len(), 1);
}

#[tokio::test]
async fn windows_descendant_kill_failure_is_degraded() {
    let runner = Arc::new(FakeRunner::new(vec![output(
        "WALK=OK\r\nTREE=4243,4242\r\nCHILD=ERR\r\nMAIN=OK\r\n",
    )]));
    let probe = Arc::new(SequenceProbe {
        values: Mutex::new(VecDeque::new()),
    });
    let ops = WindowsProcessOps::with_dependencies(runner.clone(), probe, Arc::new(NoopSleep));

    let result = ops.kill_tree(4242, Duration::from_millis(8_000)).await;

    assert!(result.ok);
    assert!(result.degraded);
    assert!(result.degraded_reason.unwrap().contains("后代"));
    let calls = runner.calls();
    let script = calls[0].args.last().unwrap();
    assert!(script.contains("$childFailed = $true"));
    assert!(script.contains("CHILD="));
}

#[tokio::test]
async fn mark_running_for_run_rejects_a_stale_run_id() {
    let harness = Harness::new();
    harness.manager.start_project(&harness.project_id).await;
    let old_run = harness.manager.current_run_id(&harness.project_id).unwrap();
    harness
        .manager
        .restart_project(&harness.project_id, None)
        .await;
    let new_run = harness.manager.current_run_id(&harness.project_id).unwrap();
    assert_ne!(old_run, new_run);

    assert!(!harness
        .manager
        .mark_running_for_run(&harness.project_id, &old_run));
    assert_eq!(
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .unwrap()
            .status,
        RunStatus::Starting
    );

    assert!(harness
        .manager
        .mark_running_for_run(&harness.project_id, &new_run));
    assert_eq!(
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .unwrap()
            .status,
        RunStatus::Running
    );
}

#[cfg(windows)]
#[tokio::test]
async fn command_runner_timeout_bounds_reap_and_pipe_collection() {
    let runner = java_mgr::process::TokioCommandRunner::new();
    let started = std::time::Instant::now();

    let result = runner
        .run(CommandRequest {
            program: "cmd.exe".to_owned(),
            args: vec![
                "/c".to_owned(),
                "powershell".to_owned(),
                "-NoProfile".to_owned(),
                "-Command".to_owned(),
                "Start-Sleep -Seconds 3".to_owned(),
            ],
            timeout: Duration::from_millis(500),
        })
        .await;

    assert!(result.timed_out);
    assert!(
        started.elapsed() < Duration::from_millis(1_800),
        "helper cleanup exceeded its hard cap: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn non_missing_runs_read_error_is_returned_not_treated_as_empty() {
    let harness = Harness::new();
    let runs_as_directory = harness.base.join("runs-as-directory");
    std::fs::create_dir(&runs_as_directory).unwrap();
    let registry = Arc::new(java_mgr::process::PidRegistry::new(&runs_as_directory));

    let read_result = registry.reidentify(harness.ops.as_ref()).await;
    assert!(read_result.is_err());

    let save_error = registry
        .upsert(RunRecord {
            project_id: harness.project_id.clone(),
            pid: 7001,
            start_time: now_ms(),
            log_source: LogSource::Stdout,
            run_id: Some("run".to_owned()),
        })
        .await
        .expect_err("saving over a directory must fail");
    assert!(matches!(
        save_error.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Other
    ));
}

#[tokio::test]
async fn start_result_uses_latest_runtime_status() {
    let harness = Harness::new();
    harness.spawner.push_auto_exit(Some(0));

    let result = harness.manager.start_project(&harness.project_id).await;

    assert!(result.ok);
    assert_eq!(result.status, Some(RunStatus::Stopped));
    assert_eq!(
        result.status,
        harness
            .manager
            .get_runtime_state(&harness.project_id)
            .map(|state| state.status)
    );
}

struct RealCommandSpawner {
    request: SpawnRequest,
}

#[async_trait]
impl Spawner for RealCommandSpawner {
    async fn spawn(&self, _request: SpawnRequest) -> io::Result<Box<dyn SpawnedProcess>> {
        RunSpawner::new().spawn(self.request.clone()).await
    }
}

fn real_command_manager(
    harness: &Harness,
    request: SpawnRequest,
    run_started_hook: Option<RunStartedHook>,
) -> ProcessManager {
    ProcessManager::with_options(
        harness.catalog.clone(),
        harness.ops.clone(),
        Arc::new(RealCommandSpawner { request }),
        harness.base.join("runs.json"),
        ProcessManagerOptions {
            batch_stagger: Duration::ZERO,
            run_started_hook,
            ..ProcessManagerOptions::default()
        },
    )
}

#[cfg(windows)]
#[tokio::test]
async fn run_started_hook_receives_real_stdout_and_stderr() {
    let harness = Harness::new();
    let request = SpawnRequest {
        program: PathBuf::from("cmd.exe"),
        args: vec![
            "/c".to_owned(),
            "echo hook-out&echo hook-err 1>&2".to_owned(),
        ],
        cwd: harness.base.clone(),
        env: Default::default(),
        detached: true,
        windows_hide: true,
    };
    let metadata = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = oneshot::channel();
    let sender = Arc::new(Mutex::new(Some(tx)));
    let hook: RunStartedHook = {
        let metadata = metadata.clone();
        Arc::new(move |event| {
            metadata.lock().unwrap().push((
                event.project_id.clone(),
                event.run_id.clone(),
                event.log_source,
            ));
            let mut stdout = event.stdout.take().expect("stdout pipe");
            let mut stderr = event.stderr.take().expect("stderr pipe");
            let sender = sender.lock().unwrap().take();
            tokio::spawn(async move {
                let mut stdout_bytes = Vec::new();
                let mut stderr_bytes = Vec::new();
                stdout.read_to_end(&mut stdout_bytes).await.unwrap();
                stderr.read_to_end(&mut stderr_bytes).await.unwrap();
                if let Some(sender) = sender {
                    sender.send((stdout_bytes, stderr_bytes)).unwrap();
                }
            });
        })
    };
    let manager = real_command_manager(&harness, request, Some(hook));

    let started = manager.start_project(&harness.project_id).await;
    assert!(started.ok);
    let (stdout, stderr) = tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("hook did not receive pipe EOF")
        .unwrap();
    assert!(String::from_utf8_lossy(&stdout).contains("hook-out"));
    assert!(String::from_utf8_lossy(&stderr).contains("hook-err"));
    let seen = metadata.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, harness.project_id);
    assert_eq!(
        seen[0].1,
        manager.current_run_id(&harness.project_id).unwrap()
    );
    assert_eq!(seen[0].2, LogSource::Stdout);
}

#[cfg(windows)]
#[tokio::test]
async fn no_run_started_hook_still_drains_large_real_pipes() {
    let harness = Harness::new();
    let script = "$s=[Text.StringBuilder]::new().Append('x',262144).ToString(); [Console]::Out.Write($s); [Console]::Error.Write($s)";
    let request = SpawnRequest {
        program: PathBuf::from("powershell.exe"),
        args: vec![
            "-NoProfile".to_owned(),
            "-Command".to_owned(),
            script.to_owned(),
        ],
        cwd: harness.base.clone(),
        env: Default::default(),
        detached: true,
        windows_hide: true,
    };
    let manager = real_command_manager(&harness, request, None);

    let started = manager.start_project(&harness.project_id).await;
    assert!(started.ok);
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if manager
                .get_runtime_state(&harness.project_id)
                .is_some_and(|state| state.status == RunStatus::Stopped)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("process blocked without a run-start hook");
}
