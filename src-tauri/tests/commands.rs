use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use java_mgr::{
    app::{
        AppState, EventLoopMonitor, EventLoopMonitorOptions, HostReloader, NativeHost,
        PickFileOptions, UpdaterDispatch,
    },
    commands::{CHANNELS, MCP_TOOLS},
    config::{AppPaths, SettingsPatch},
    contracts::{
        DiscoverySource, EncodingOverride, Jdk, Maven, Project, RunRecord, Settings, UpdaterState,
        UpdaterStatus,
    },
    error::{AppError, AppResult, IpcErrorCode},
    process::{
        KillResult, ProcessExit, ProcessOps, ProcessPipe, ProcessPresence, ProcessSnapshot,
        SpawnRequest, SpawnedProcess, Spawner,
    },
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt, sync::oneshot};

const CHANNEL_NAMES: [&str; 39] = [
    "projects:list",
    "projects:create",
    "projects:scanJars",
    "projects:update",
    "projects:delete",
    "projects:start",
    "projects:stop",
    "projects:restart",
    "projects:startAll",
    "projects:stopAll",
    "jdk:scan",
    "jdk:list",
    "jdk:validate",
    "jdk:add",
    "jdk:update",
    "jdk:remove",
    "maven:scan",
    "maven:list",
    "maven:validate",
    "maven:add",
    "maven:update",
    "maven:remove",
    "build:run",
    "build:stop",
    "build:getState",
    "logs:readHistory",
    "logs:search",
    "logs:getStorageInfo",
    "logs:cleanup",
    "settings:get",
    "settings:set",
    "app:getMcpInfo",
    "app:getVersion",
    "app:getEventLoopMetrics",
    "app:pickFile",
    "updater:check",
    "updater:installNow",
    "updater:getState",
    "web:getInfo",
];

const TOOL_NAMES: [&str; 16] = [
    "list_projects",
    "get_status",
    "start_project",
    "stop_project",
    "restart_project",
    "read_logs",
    "search_logs",
    "list_jdks",
    "list_mavens",
    "create_project",
    "update_project",
    "delete_project",
    "start_all_projects",
    "stop_all_projects",
    "scan_jars",
    "batch_create_projects",
];

fn project(id: &str, name: &str, jar_path: &str) -> Project {
    Project {
        id: id.to_owned(),
        name: name.to_owned(),
        jar_path: jar_path.to_owned(),
        jdk_id: "jdk-1".to_owned(),
        jvm_args: vec![],
        program_args: vec![],
        env_vars: HashMap::new(),
        log_file_path: None,
        encoding_override: None,
        maven_id: None,
        build_command: None,
        build_dir: None,
    }
}

fn jdk() -> Jdk {
    Jdk {
        id: "jdk-1".to_owned(),
        name: "Test JDK".to_owned(),
        home_path: r"D:\fake-jdk".to_owned(),
        version: "17".to_owned(),
        vendor: "Test".to_owned(),
        source: DiscoverySource::Manual,
    }
}

fn maven() -> Maven {
    Maven {
        id: "maven-1".to_owned(),
        name: "Test Maven".to_owned(),
        home_path: r"D:\fake-maven".to_owned(),
        version: "3.9.9".to_owned(),
        settings_path: Some(r"D:\missing\settings.xml".to_owned()),
        local_repo_path: None,
        source: DiscoverySource::Manual,
    }
}

#[derive(Default)]
struct FakeProcessOps {
    kills: AtomicUsize,
    fail_kills: AtomicBool,
    kill_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl FakeProcessOps {
    fn set_kill_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.kill_hook.lock().unwrap() = Some(hook);
    }

    fn set_kill_failure(&self, fail: bool) {
        self.fail_kills.store(fail, Ordering::SeqCst);
    }
}

#[async_trait]
impl ProcessOps for FakeProcessOps {
    fn probe_alive(&self, _pid: u32) -> ProcessPresence {
        ProcessPresence::Alive
    }

    async fn query_processes(&self, pids: &[u32]) -> Option<HashMap<u32, ProcessSnapshot>> {
        Some(
            pids.iter()
                .map(|pid| {
                    (
                        *pid,
                        ProcessSnapshot {
                            name: "java.exe".to_owned(),
                            start_time_ms: Some(123_456),
                        },
                    )
                })
                .collect(),
        )
    }

    async fn kill_tree(&self, _pid: u32, _timeout: Duration) -> KillResult {
        self.kills.fetch_add(1, Ordering::SeqCst);
        if self.fail_kills.load(Ordering::SeqCst) {
            return KillResult {
                ok: false,
                error: Some("injected kill failure".to_owned()),
                ..KillResult::default()
            };
        }
        if let Some(hook) = self.kill_hook.lock().unwrap().clone() {
            hook();
        }
        KillResult {
            ok: true,
            ..KillResult::default()
        }
    }
}

struct ScriptedProcess {
    stdout: Option<ProcessPipe>,
    stderr: Option<ProcessPipe>,
    exit: oneshot::Receiver<ProcessExit>,
}

#[async_trait]
impl SpawnedProcess for ScriptedProcess {
    fn pid(&self) -> Option<u32> {
        Some(4242)
    }

    fn take_stdout(&mut self) -> Option<ProcessPipe> {
        self.stdout.take()
    }

    fn take_stderr(&mut self) -> Option<ProcessPipe> {
        self.stderr.take()
    }

    async fn wait(self: Box<Self>) -> io::Result<ProcessExit> {
        self.exit
            .await
            .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))
    }
}

struct ScriptedSpawner {
    stdout_chunks: Vec<&'static [u8]>,
    stderr_chunks: Vec<&'static [u8]>,
    exit: Mutex<Option<oneshot::Sender<ProcessExit>>>,
}

impl ScriptedSpawner {
    fn new(stdout_chunks: Vec<&'static [u8]>, stderr_chunks: Vec<&'static [u8]>) -> Arc<Self> {
        Arc::new(Self {
            stdout_chunks,
            stderr_chunks,
            exit: Mutex::new(None),
        })
    }

    fn finish(&self) {
        if let Some(exit) = self.exit.lock().unwrap().take() {
            let _ = exit.send(ProcessExit { code: Some(0) });
        }
    }
}

#[async_trait]
impl Spawner for ScriptedSpawner {
    async fn spawn(&self, _request: SpawnRequest) -> io::Result<Box<dyn SpawnedProcess>> {
        let (stdout, mut stdout_writer) = tokio::io::duplex(32);
        let (stderr, mut stderr_writer) = tokio::io::duplex(32);
        let (exit, receiver) = oneshot::channel();
        *self.exit.lock().unwrap() = Some(exit);
        let stdout_chunks = self.stdout_chunks.clone();
        let stderr_chunks = self.stderr_chunks.clone();
        tokio::spawn(async move {
            for chunk in stdout_chunks {
                stdout_writer.write_all(chunk).await.unwrap();
                tokio::task::yield_now().await;
            }
        });
        tokio::spawn(async move {
            for chunk in stderr_chunks {
                stderr_writer.write_all(chunk).await.unwrap();
                tokio::task::yield_now().await;
            }
        });
        Ok(Box::new(ScriptedProcess {
            stdout: Some(Box::new(stdout)),
            stderr: Some(Box::new(stderr)),
            exit: receiver,
        }))
    }
}

struct ManualRun {
    stdout: Option<tokio::io::DuplexStream>,
    stderr: Option<tokio::io::DuplexStream>,
    exit: Option<oneshot::Sender<ProcessExit>>,
}

#[derive(Default)]
struct ManualSpawner {
    runs: Mutex<Vec<ManualRun>>,
}

impl ManualSpawner {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    async fn emit(&self, run: usize, stdout: bool, bytes: &[u8], close: bool) {
        let mut writer = {
            let mut runs = self.runs.lock().unwrap();
            let run = &mut runs[run];
            if stdout {
                run.stdout.take().expect("stdout writer")
            } else {
                run.stderr.take().expect("stderr writer")
            }
        };
        writer.write_all(bytes).await.unwrap();
        if !close {
            let mut runs = self.runs.lock().unwrap();
            if stdout {
                runs[run].stdout = Some(writer);
            } else {
                runs[run].stderr = Some(writer);
            }
        }
    }

    fn finish(&self, run: usize) {
        if let Some(exit) = self.runs.lock().unwrap()[run].exit.take() {
            let _ = exit.send(ProcessExit { code: Some(0) });
        }
    }
}

#[async_trait]
impl Spawner for ManualSpawner {
    async fn spawn(&self, _request: SpawnRequest) -> io::Result<Box<dyn SpawnedProcess>> {
        let (stdout, stdout_writer) = tokio::io::duplex(128);
        let (stderr, stderr_writer) = tokio::io::duplex(128);
        let (exit, receiver) = oneshot::channel();
        self.runs.lock().unwrap().push(ManualRun {
            stdout: Some(stdout_writer),
            stderr: Some(stderr_writer),
            exit: Some(exit),
        });
        Ok(Box::new(ScriptedProcess {
            stdout: Some(Box::new(stdout)),
            stderr: Some(Box::new(stderr)),
            exit: receiver,
        }))
    }
}

struct Fixture {
    _root: TempDir,
    paths: AppPaths,
    state: Arc<AppState>,
    ops: Arc<FakeProcessOps>,
}

async fn write_seed(path: &Path, value: impl serde::Serialize) {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.unwrap();
    }
    tokio::fs::write(path, serde_json::to_vec(&value).unwrap())
        .await
        .unwrap();
}

async fn fixture(projects: Vec<Project>, running: bool) -> Fixture {
    fixture_with_mavens(projects, vec![], running).await
}

async fn fixture_with_mavens(projects: Vec<Project>, mavens: Vec<Maven>, running: bool) -> Fixture {
    fixture_with_mavens_and_run_id(projects, mavens, running, Some("run-fake")).await
}

async fn fixture_with_run_id(projects: Vec<Project>, run_id: Option<&str>) -> Fixture {
    fixture_with_mavens_and_run_id(projects, vec![], true, run_id).await
}

async fn fixture_with_mavens_and_run_id(
    projects: Vec<Project>,
    mavens: Vec<Maven>,
    running: bool,
    run_id: Option<&str>,
) -> Fixture {
    let root = TempDir::new().unwrap();
    let paths = AppPaths::new(root.path());
    write_seed(&paths.projects_file, &projects).await;
    write_seed(&paths.jdks_file, vec![jdk()]).await;
    write_seed(&paths.mavens_file, &mavens).await;
    if running {
        write_seed(
            &paths.runs_file,
            vec![RunRecord {
                project_id: projects[0].id.clone(),
                pid: 4242,
                start_time: 123_456,
                log_source: java_mgr::contracts::LogSource::Stdout,
                run_id: run_id.map(str::to_owned),
            }],
        )
        .await;
    }
    let ops = Arc::new(FakeProcessOps::default());
    let state = AppState::init_with_paths_and_process_ops(paths.clone(), ops.clone())
        .await
        .unwrap();
    Fixture {
        _root: root,
        paths,
        state,
        ops,
    }
}

async fn fixture_with_spawner(projects: Vec<Project>, spawner: Arc<dyn Spawner>) -> Fixture {
    let root = TempDir::new().unwrap();
    let paths = AppPaths::new(root.path());
    write_seed(&paths.projects_file, &projects).await;
    let mut jdk = jdk();
    jdk.home_path = paths
        .user_data_dir
        .join("fake-jdk")
        .to_string_lossy()
        .into_owned();
    tokio::fs::create_dir_all(Path::new(&jdk.home_path).join("bin"))
        .await
        .unwrap();
    tokio::fs::write(
        Path::new(&jdk.home_path).join("bin").join("java.exe"),
        b"fake",
    )
    .await
    .unwrap();
    write_seed(&paths.jdks_file, vec![jdk]).await;
    write_seed(&paths.mavens_file, Vec::<Maven>::new()).await;
    let ops = Arc::new(FakeProcessOps::default());
    let state =
        AppState::init_with_paths_and_process_ops_and_spawner(paths.clone(), ops.clone(), spawner)
            .await
            .unwrap();
    Fixture {
        _root: root,
        paths,
        state,
        ops,
    }
}

fn project_payload(name: &str, jar_path: &str) -> Value {
    json!({
        "name": name,
        "jarPath": jar_path,
        "jdkId": "jdk-1",
        "jvmArgs": [],
        "programArgs": [],
        "envVars": {}
    })
}

fn assert_code<T: std::fmt::Debug>(result: AppResult<T>, code: IpcErrorCode) -> AppError {
    let error = result.expect_err("operation should fail");
    assert_eq!(error.code, code, "unexpected error: {error:?}");
    error
}

async fn stdout_history(state: &AppState, project_id: &str) -> Vec<String> {
    state
        .dispatch(
            "logs:readHistory",
            json!({"projectId":project_id,"lines":100,"source":"stdout"}),
        )
        .await
        .map(|result| {
            result["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|line| line.as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

async fn wait_for_history_line(state: &AppState, project_id: &str, expected: &str) -> bool {
    for _ in 0..200 {
        if stdout_history(state, project_id)
            .await
            .iter()
            .any(|line| line == expected)
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[test]
fn channel_and_tool_tables_are_complete() {
    assert_eq!(CHANNELS, CHANNEL_NAMES);
    assert_eq!(MCP_TOOLS, TOOL_NAMES);
    assert_eq!(
        CHANNELS
            .iter()
            .filter(|name| name.starts_with("projects:"))
            .count(),
        10
    );
    assert_eq!(
        CHANNELS
            .iter()
            .filter(|name| name.starts_with("jdk:"))
            .count(),
        6
    );
    assert_eq!(
        CHANNELS
            .iter()
            .filter(|name| name.starts_with("maven:"))
            .count(),
        6
    );
    assert_eq!(
        CHANNELS
            .iter()
            .filter(|name| name.starts_with("build:"))
            .count(),
        3
    );
    assert_eq!(
        CHANNELS
            .iter()
            .filter(|name| name.starts_with("logs:"))
            .count(),
        4
    );
    assert_eq!(
        CHANNELS
            .iter()
            .filter(|name| name.starts_with("settings:"))
            .count(),
        2
    );
    assert_eq!(
        CHANNELS
            .iter()
            .filter(|name| name.starts_with("app:"))
            .count(),
        4
    );
    assert_eq!(
        CHANNELS
            .iter()
            .filter(|name| name.starts_with("updater:"))
            .count(),
        3
    );
    assert_eq!(
        CHANNELS
            .iter()
            .filter(|name| name.starts_with("web:"))
            .count(),
        1
    );
}

#[tokio::test]
async fn unknown_channel_and_tool_return_not_implemented() {
    let fixture = fixture(vec![], false).await;
    assert_code(
        fixture.state.dispatch("projects:nope", json!({})).await,
        IpcErrorCode::NotImplemented,
    );
    assert_code(
        fixture.state.call_mcp_tool("no_such_tool", json!({})).await,
        IpcErrorCode::NotImplemented,
    );
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn every_parameterized_channel_rejects_unknown_fields() {
    let fixture = fixture(vec![], false).await;
    let channels = [
        "projects:create",
        "projects:scanJars",
        "projects:update",
        "projects:delete",
        "projects:start",
        "projects:stop",
        "projects:restart",
        "jdk:validate",
        "jdk:add",
        "jdk:update",
        "jdk:remove",
        "maven:validate",
        "maven:add",
        "maven:update",
        "maven:remove",
        "build:run",
        "build:stop",
        "build:getState",
        "logs:readHistory",
        "logs:search",
        "logs:cleanup",
        "settings:set",
        "app:pickFile",
    ];
    for channel in channels {
        assert_code(
            fixture
                .state
                .dispatch(channel, json!({"misspelledField": true}))
                .await,
            IpcErrorCode::ValidationError,
        );
    }
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn project_ipc_create_is_strict_and_update_is_full_replacement() {
    let fixture = fixture(vec![], false).await;
    let mut create = project_payload("IPC project", r"D:\apps\ipc.jar");
    create["logFilePath"] = json!(r"D:\logs\ipc.log");
    create["encodingOverride"] = json!("utf8");
    create["id"] = json!("client-supplied");
    assert_code(
        fixture
            .state
            .dispatch("projects:create", create.clone())
            .await,
        IpcErrorCode::ValidationError,
    );

    create.as_object_mut().unwrap().remove("id");
    let created = fixture
        .state
        .dispatch("projects:create", create)
        .await
        .unwrap();
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["logFilePath"], r"D:\logs\ipc.log");

    let mut update = project_payload("IPC renamed", r"D:\apps\new.jar");
    update["id"] = json!(id);
    let updated = fixture
        .state
        .dispatch("projects:update", update)
        .await
        .unwrap();
    assert_eq!(updated["name"], "IPC renamed");
    assert!(updated.get("logFilePath").is_none());
    assert!(updated.get("encodingOverride").is_none());
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn running_project_delete_requires_confirmation_and_stops_before_delete() {
    let seeded = project("p-running", "Running", r"D:\apps\running.jar");
    let fixture = fixture(vec![seeded], true).await;
    let listed = fixture
        .state
        .dispatch("projects:list", json!({}))
        .await
        .unwrap();
    assert_eq!(listed[0]["status"], "RUNNING");

    let error = assert_code(
        fixture
            .state
            .dispatch("projects:delete", json!({"id":"p-running","confirm":false}))
            .await,
        IpcErrorCode::Conflict,
    );
    assert_eq!(error.details.as_ref().unwrap()["status"], "RUNNING");
    assert_eq!(fixture.ops.kills.load(Ordering::SeqCst), 0);

    let weak: Weak<AppState> = Arc::downgrade(&fixture.state);
    fixture.ops.set_kill_hook(Arc::new(move || {
        let state = weak.upgrade().unwrap();
        let projects = state.store().projects_snapshot();
        assert!(projects.iter().any(|project| project.id == "p-running"));
    }));
    let deleted = fixture
        .state
        .dispatch("projects:delete", json!({"id":"p-running","confirm":true}))
        .await
        .unwrap();
    assert_eq!(deleted, Value::Null);
    assert_eq!(fixture.ops.kills.load(Ordering::SeqCst), 1);
    assert!(fixture.state.store().projects_snapshot().is_empty());
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn settings_patch_merges_and_enforces_every_numeric_range() {
    let fixture = fixture(vec![], false).await;
    let original = fixture
        .state
        .dispatch("settings:get", json!({}))
        .await
        .unwrap();
    let saved = fixture
        .state
        .dispatch("settings:set", json!({"tailInitialLines": 50}))
        .await
        .unwrap();
    assert_eq!(saved["tailInitialLines"], 50);
    assert_eq!(saved["mcpPort"], original["mcpPort"]);
    assert_eq!(saved["webEnabled"], original["webEnabled"]);
    let noop = fixture
        .state
        .dispatch("settings:set", json!({}))
        .await
        .unwrap();
    assert_eq!(noop, saved);

    let invalid = [
        json!({"mcpPort": 0}),
        json!({"mcpPort": 65536}),
        json!({"webPort": 0}),
        json!({"startupGraceSeconds": 601}),
        json!({"pollIntervalSeconds": 4}),
        json!({"pollIntervalSeconds": 11}),
        json!({"tailInitialLines": 10001}),
        json!({"logMaxFileMb": 1025}),
        json!({"logMaxRotations": 11}),
        json!({"logRunsToKeep": 101}),
        json!({"logRetentionDays": 366}),
        json!({"logMaxTotalMb": 1048577}),
        json!({"tailInitialLines": 1.5}),
        json!({"scanRoots": ["ok", ""]}),
    ];
    for patch in invalid {
        assert_code(
            fixture.state.dispatch("settings:set", patch).await,
            IpcErrorCode::ValidationError,
        );
    }
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn mcp_resolver_supports_id_exact_case_insensitive_and_unique_prefix() {
    let projects = vec![
        project("id-alpha", "Alpha", r"D:\apps\alpha.jar"),
        project("id-alphabet", "alphabet", r"D:\apps\alphabet.jar"),
        project("id-beta", "Beta", r"D:\apps\beta.jar"),
        project("id-dup-1", "Dup", r"D:\apps\dup-1.jar"),
        project("id-dup-2", "Dup", r"D:\apps\dup-2.jar"),
    ];
    let fixture = fixture(projects, false).await;
    for (query, expected) in [
        ("id-alpha", "id-alpha"),
        ("Alpha", "id-alpha"),
        ("ALPHA", "id-alpha"),
        ("bet", "id-beta"),
    ] {
        let status = fixture
            .state
            .call_mcp_tool("get_status", json!({"project": query}))
            .await
            .unwrap();
        assert_eq!(status["id"], expected);
        assert_eq!(status["status"], "STOPPED");
    }
    assert_code(
        fixture
            .state
            .call_mcp_tool("get_status", json!({"project":"Alph"}))
            .await,
        IpcErrorCode::Conflict,
    );
    assert_code(
        fixture
            .state
            .call_mcp_tool("get_status", json!({"project":"Dup"}))
            .await,
        IpcErrorCode::Conflict,
    );
    let missing = assert_code(
        fixture
            .state
            .call_mcp_tool("get_status", json!({"project":"missing"}))
            .await,
        IpcErrorCode::NotFound,
    );
    assert!(missing.message.contains("Alpha"));
    let empty = assert_code(
        fixture
            .state
            .call_mcp_tool("get_status", json!({"project":"  "}))
            .await,
        IpcErrorCode::ValidationError,
    );
    assert!(
        empty.message.contains("Alpha"),
        "empty resolver must include candidates"
    );
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn mcp_create_defaults_and_update_preserves_or_creates_tri_state() {
    let fixture = fixture(vec![], false).await;
    let created = fixture
        .state
        .call_mcp_tool(
            "create_project",
            json!({
                "name":"MCP project",
                "jarPath":r"D:\apps\mcp.jar",
                "jdkId":"jdk-1",
                "logFilePath":r"D:\logs\mcp.log",
                "encodingOverride":"gbk"
            }),
        )
        .await
        .unwrap();
    let id = created["created"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["created"]["jvmArgs"], json!([]));
    assert_eq!(created["created"]["programArgs"], json!([]));
    assert_eq!(created["created"]["envVars"], json!({}));

    let updated = fixture
        .state
        .call_mcp_tool("update_project", json!({"project":id,"name":"MCP renamed"}))
        .await
        .unwrap();
    assert_eq!(updated["updated"]["logFilePath"], r"D:\logs\mcp.log");
    assert_eq!(updated["updated"]["encodingOverride"], "gbk");
    assert_eq!(updated["updated"]["name"], "MCP renamed");

    let cleared = fixture
        .state
        .call_mcp_tool(
            "update_project",
            json!({"project":"MCP renamed","logFilePath":null,"encodingOverride":null}),
        )
        .await
        .unwrap();
    assert!(cleared["updated"].get("logFilePath").is_none());
    assert!(cleared["updated"].get("encodingOverride").is_none());

    let deleted = fixture
        .state
        .call_mcp_tool(
            "delete_project",
            json!({"project":"MCP renamed","confirm":false}),
        )
        .await
        .unwrap();
    assert_eq!(deleted["deleted"]["name"], "MCP renamed");
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn mcp_batch_create_skips_existing_and_continues_after_item_failure() {
    let root = TempDir::new().unwrap();
    let existing = root
        .path()
        .join("existing.jar")
        .to_string_lossy()
        .into_owned();
    let valid = root.path().join("valid.jar").to_string_lossy().into_owned();
    let seeded = project("p-existing", "Existing", &existing);
    let fixture = fixture(vec![seeded], false).await;
    let batch = fixture
        .state
        .call_mcp_tool(
            "batch_create_projects",
            json!({"projects":[
                {"name":"Duplicate existing","jarPath":existing,"jdkId":"jdk-1"},
                {"name":"Valid","jarPath":valid,"jdkId":"jdk-1"},
                {"name":"Bad JDK","jarPath":r"D:\apps\bad.jar","jdkId":"missing"},
                {"name":"Duplicate within batch","jarPath":valid,"jdkId":"jdk-1"}
            ]}),
        )
        .await
        .unwrap();
    assert_eq!(batch["created"], 1);
    assert_eq!(batch["skipped"], 2);
    assert_eq!(batch["failed"], 1);
    assert_eq!(batch["results"].as_array().unwrap().len(), 4);
    assert_eq!(batch["results"][0]["skipped"], true);
    assert!(batch["results"][1]["id"].is_string());
    assert_eq!(batch["results"][2]["ok"], false);
    assert_eq!(batch["results"][3]["skipped"], true);
    assert_code(
        fixture
            .state
            .call_mcp_tool("batch_create_projects", json!({"projects":[]}))
            .await,
        IpcErrorCode::ValidationError,
    );
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn jar_scan_and_log_tools_share_dispatcher_business_behavior() {
    let root = TempDir::new().unwrap();
    tokio::fs::write(root.path().join("demo.jar"), b"fake jar")
        .await
        .unwrap();
    let log_path = root.path().join("app.log");
    tokio::fs::write(&log_path, "INFO first\nERROR second\n")
        .await
        .unwrap();
    let mut seeded = project("p-logs", "Logs", r"D:\apps\logs.jar");
    seeded.log_file_path = Some(log_path.to_string_lossy().into_owned());
    let fixture = fixture(vec![seeded], false).await;

    let scanned = fixture
        .state
        .call_mcp_tool("scan_jars", json!({"rootDir":root.path()}))
        .await
        .unwrap();
    assert_eq!(scanned["jars"][0]["suggestedName"], "demo");
    assert_eq!(scanned["jars"][0]["alreadyManaged"], false);

    let history = fixture
        .state
        .call_mcp_tool("read_logs", json!({"project":"Logs"}))
        .await
        .unwrap();
    assert_eq!(history["source"], "file");
    assert_eq!(history["lines"], json!(["INFO first", "ERROR second"]));
    let search = fixture
        .state
        .call_mcp_tool(
            "search_logs",
            json!({"project":"p-logs","keyword":"second"}),
        )
        .await
        .unwrap();
    assert_eq!(search["matches"].as_array().unwrap().len(), 1);
    fixture.state.shutdown().await.unwrap();
}

struct FakeNativeHost;

#[async_trait]
impl NativeHost for FakeNativeHost {
    async fn pick_file(&self, _options: PickFileOptions) -> AppResult<Option<String>> {
        Ok(Some(r"D:\chosen\demo.jar".to_owned()))
    }
}

struct FakeUpdater;

#[async_trait]
impl UpdaterDispatch for FakeUpdater {
    async fn check(&self) -> AppResult<UpdaterStatus> {
        Ok(UpdaterStatus {
            state: UpdaterState::Idle,
            version: None,
            percent: None,
            transferred: None,
            total: None,
            bytes_per_second: None,
            error: None,
        })
    }

    async fn install(&self) -> AppResult<()> {
        Ok(())
    }

    fn state(&self) -> UpdaterStatus {
        UpdaterStatus {
            state: UpdaterState::NotAvailable,
            version: Some("0.8.1".to_owned()),
            percent: None,
            transferred: None,
            total: None,
            bytes_per_second: None,
            error: None,
        }
    }
}

#[tokio::test]
async fn desktop_traits_are_explicit_until_registered() {
    let fixture = fixture(vec![], false).await;
    for channel in [
        "updater:check",
        "updater:installNow",
        "updater:getState",
        "app:pickFile",
    ] {
        assert_code(
            fixture.state.dispatch(channel, json!({})).await,
            IpcErrorCode::NotImplemented,
        );
    }
    fixture.state.set_native_host(Arc::new(FakeNativeHost));
    fixture.state.set_updater(Arc::new(FakeUpdater));
    assert_eq!(
        fixture
            .state
            .dispatch("app:pickFile", json!({}))
            .await
            .unwrap(),
        json!(r"D:\chosen\demo.jar")
    );
    assert_eq!(
        fixture
            .state
            .dispatch("updater:getState", json!({}))
            .await
            .unwrap()["state"],
        "not-available"
    );
    assert_eq!(
        fixture
            .state
            .dispatch("updater:installNow", json!({}))
            .await
            .unwrap(),
        Value::Null
    );
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn lightweight_host_accessors_and_metrics_keep_contract_shape() {
    let fixture = fixture(vec![], false).await;
    assert_eq!(fixture.state.version(), env!("CARGO_PKG_VERSION"));
    assert_eq!(fixture.state.paths(), &fixture.paths);
    assert_eq!(fixture.state.mcp_port_file(), fixture.paths.mcp_port_file);
    assert!(fixture.state.bridge_command().contains("--mcp-stdio"));
    assert!(fixture
        .state
        .web_root()
        .ends_with(PathBuf::from("out/renderer")));
    let version = fixture
        .state
        .dispatch("app:getVersion", json!({}))
        .await
        .unwrap();
    assert_eq!(version, json!(env!("CARGO_PKG_VERSION")));
    let metrics = fixture
        .state
        .dispatch("app:getEventLoopMetrics", json!({}))
        .await
        .unwrap();
    assert_eq!(metrics["windowMs"], 30_000);
    assert!(metrics["lastMs"].as_f64().is_some_and(f64::is_finite));
    assert!(metrics["p95Ms"].as_f64().is_some_and(f64::is_finite));
    assert!(metrics["samples"].is_u64());
    assert!(metrics["sustainedHigh"].is_boolean());
    let mcp = fixture.state.mcp_info();
    assert_eq!(mcp.port, Settings::default().mcp_port);
    assert!(!mcp.enabled);
    let web = fixture.state.web_info();
    assert_eq!(web.port, Settings::default().web_port);
    assert!(!web.enabled);
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn process_free_read_channels_and_build_state_have_legacy_shapes() {
    let fixture = fixture(vec![], false).await;
    assert_eq!(
        fixture
            .state
            .dispatch("projects:list", json!({}))
            .await
            .unwrap(),
        json!([])
    );
    assert_eq!(
        fixture
            .state
            .dispatch("projects:startAll", json!({}))
            .await
            .unwrap(),
        json!({"results":[]})
    );
    assert_eq!(
        fixture
            .state
            .dispatch("projects:stopAll", json!({}))
            .await
            .unwrap(),
        json!({"results":[]})
    );
    assert!(fixture
        .state
        .dispatch("jdk:list", json!({}))
        .await
        .unwrap()
        .is_array());
    assert!(fixture
        .state
        .dispatch("maven:list", json!({}))
        .await
        .unwrap()
        .is_array());
    assert_eq!(
        fixture
            .state
            .dispatch("build:getState", json!({"projectId":"p1"}))
            .await
            .unwrap(),
        Value::Null
    );
    assert_eq!(
        fixture
            .state
            .dispatch("build:stop", json!({"projectId":"p1"}))
            .await
            .unwrap(),
        Value::Null
    );
    assert!(fixture
        .state
        .dispatch("app:getMcpInfo", json!({}))
        .await
        .unwrap()["bridgeCommand"]
        .is_string());
    assert!(fixture
        .state
        .dispatch("web:getInfo", json!({}))
        .await
        .unwrap()["url"]
        .is_string());
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn ipc_log_search_allows_empty_optional_keyword() {
    let root = TempDir::new().unwrap();
    let log_path = root.path().join("app.log");
    tokio::fs::write(&log_path, "INFO first\nERROR second\n")
        .await
        .unwrap();
    let mut seeded = project("p-search", "Search", r"D:\apps\search.jar");
    seeded.log_file_path = Some(log_path.to_string_lossy().into_owned());
    let fixture = fixture(vec![seeded], false).await;
    let result = fixture
        .state
        .dispatch("logs:search", json!({"projectId":"p-search","keyword":""}))
        .await
        .unwrap();
    assert_eq!(result["matches"].as_array().unwrap().len(), 2);
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn log_cleanup_rejects_explicit_null_scope() {
    let fixture = fixture(vec![], false).await;
    assert_code(
        fixture
            .state
            .dispatch("logs:cleanup", json!({"scope":null}))
            .await,
        IpcErrorCode::ValidationError,
    );
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn maven_name_update_does_not_revalidate_stored_settings_path() {
    let fixture = fixture_with_mavens(vec![], vec![maven()], false).await;
    let updated = fixture
        .state
        .dispatch(
            "maven:update",
            json!({"id":"maven-1","homePath":r"D:\fake-maven","name":"Renamed Maven"}),
        )
        .await
        .unwrap();
    assert_eq!(updated[0]["name"], "Renamed Maven");
    assert_eq!(updated[0]["settingsPath"], r"D:\missing\settings.xml");
    fixture.state.shutdown().await.unwrap();
}

struct DelayedHostReloader {
    finished: tokio::sync::mpsc::Sender<()>,
}

#[async_trait]
impl HostReloader for DelayedHostReloader {
    async fn reload(&self, _previous: Settings, _current: Settings) -> AppResult<()> {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = self.finished.send(()).await;
        Ok(())
    }
}

#[tokio::test]
async fn settings_set_returns_before_delayed_reloader_finishes() {
    let fixture = fixture(vec![], false).await;
    let (finished, mut finished_rx) = tokio::sync::mpsc::channel(1);
    fixture
        .state
        .set_host_reloader(Arc::new(DelayedHostReloader { finished }));

    let saved = tokio::time::timeout(
        Duration::from_millis(100),
        fixture
            .state
            .dispatch("settings:set", json!({"mcpPort": 7788})),
    )
    .await
    .expect("settings:set must not wait for the reloader")
    .unwrap();
    assert_eq!(saved["mcpPort"], 7788);
    assert_eq!(fixture.state.store().settings_snapshot().mcp_port, 7788);

    tokio::time::timeout(Duration::from_secs(2), finished_rx.recv())
        .await
        .expect("reloader must run after the response")
        .unwrap();
    fixture.state.shutdown().await.unwrap();
}

struct DelayedUpdater {
    finished: tokio::sync::mpsc::Sender<()>,
}

impl DelayedUpdater {
    fn status(state: UpdaterState) -> UpdaterStatus {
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
}

#[async_trait]
impl UpdaterDispatch for DelayedUpdater {
    async fn check(&self) -> AppResult<UpdaterStatus> {
        Ok(Self::status(UpdaterState::Idle))
    }

    async fn install(&self) -> AppResult<()> {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = self.finished.send(()).await;
        Ok(())
    }

    fn state(&self) -> UpdaterStatus {
        Self::status(UpdaterState::NotAvailable)
    }
}

#[tokio::test]
async fn updater_install_returns_null_before_delayed_install_finishes() {
    let fixture = fixture(vec![], false).await;
    let (finished, mut finished_rx) = tokio::sync::mpsc::channel(1);
    fixture
        .state
        .set_updater(Arc::new(DelayedUpdater { finished }));

    let result = tokio::time::timeout(
        Duration::from_millis(100),
        fixture.state.dispatch("updater:installNow", json!({})),
    )
    .await
    .expect("updater:installNow must not wait for installer shutdown")
    .unwrap();
    assert_eq!(result, Value::Null);

    tokio::time::timeout(Duration::from_secs(2), finished_rx.recv())
        .await
        .expect("installer must run after the response")
        .unwrap();
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn maven_update_enforces_empty_local_repo_and_both_tri_state_fields() {
    let root = TempDir::new().unwrap();
    let settings_file = root.path().join("settings.xml");
    tokio::fs::write(&settings_file, "<settings/>")
        .await
        .unwrap();
    let mut seeded = maven();
    seeded.local_repo_path = Some(r"D:\repo-old".to_owned());
    let fixture = fixture_with_mavens(vec![], vec![seeded], false).await;

    assert_code(
        fixture
            .state
            .dispatch(
                "maven:update",
                json!({"id":"maven-1","homePath":r"D:\fake-maven","settingsPath":""}),
            )
            .await,
        IpcErrorCode::ValidationError,
    );
    assert_code(
        fixture
            .state
            .dispatch(
                "maven:update",
                json!({"id":"maven-1","homePath":r"D:\fake-maven","localRepoPath":""}),
            )
            .await,
        IpcErrorCode::ValidationError,
    );

    let cleared_settings = fixture
        .state
        .dispatch(
            "maven:update",
            json!({"id":"maven-1","homePath":r"D:\fake-maven","settingsPath":null}),
        )
        .await
        .unwrap();
    assert!(cleared_settings[0].get("settingsPath").is_none());
    assert_eq!(cleared_settings[0]["localRepoPath"], r"D:\repo-old");

    let cleared_repo = fixture
        .state
        .dispatch(
            "maven:update",
            json!({
                "id":"maven-1",
                "homePath":r"D:\fake-maven",
                "settingsPath":settings_file,
                "localRepoPath":null
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        cleared_repo[0]["settingsPath"],
        settings_file.to_string_lossy().as_ref()
    );
    assert!(cleared_repo[0].get("localRepoPath").is_none());

    let new_repo = fixture
        .state
        .dispatch(
            "maven:update",
            json!({"id":"maven-1","homePath":r"D:\fake-maven","localRepoPath":r"D:\repo-new"}),
        )
        .await
        .unwrap();
    assert_eq!(new_repo[0]["localRepoPath"], r"D:\repo-new");
    let preserved = fixture
        .state
        .dispatch(
            "maven:update",
            json!({"id":"maven-1","homePath":r"D:\fake-maven","name":"Still Renamed"}),
        )
        .await
        .unwrap();
    assert_eq!(preserved[0]["localRepoPath"], r"D:\repo-new");
    assert_eq!(
        preserved[0]["settingsPath"],
        settings_file.to_string_lossy().as_ref()
    );
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_reports_kill_failure_and_still_closes_config_store() {
    let seeded = project("p-exit-fail", "Exit failure", r"D:\apps\exit.jar");
    let fixture = fixture(vec![seeded], true).await;
    fixture
        .state
        .dispatch("settings:set", json!({"exitPolicy":"stopAll"}))
        .await
        .unwrap();
    fixture.ops.set_kill_failure(true);

    let error = fixture
        .state
        .shutdown()
        .await
        .expect_err("kill failure must be returned");
    assert!(error.message.contains("p-exit-fail") || error.message.contains("退出"));
    assert_eq!(
        error.details.as_ref().unwrap()["failed"],
        json!(["p-exit-fail"])
    );
    let write_after_shutdown = fixture
        .state
        .store()
        .set_settings(SettingsPatch {
            close_to_tray: Some(false),
            ..SettingsPatch::default()
        })
        .await;
    assert!(
        write_after_shutdown.is_err(),
        "ConfigStore was not shut down"
    );
    fixture.state.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_stop_all_drains_both_pipes_after_stop_callback() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("shutdown-tail.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project(
        "p-shutdown-tail",
        "Shutdown tail",
        jar_path.to_str().unwrap(),
    );
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("settings:set", json!({"exitPolicy":"stopAll"}))
        .await
        .unwrap();
    fixture
        .state
        .dispatch("projects:start", json!({"id":"p-shutdown-tail"}))
        .await
        .unwrap();

    let (stopped, after_stop) = oneshot::channel();
    let stopped = Mutex::new(Some(stopped));
    fixture.ops.set_kill_hook(Arc::new(move || {
        if let Some(stopped) = stopped.lock().unwrap().take() {
            let _ = stopped.send(());
        }
    }));
    let output = spawner.clone();
    let last_output = tokio::spawn(async move {
        after_stop.await.unwrap();
        tokio::task::yield_now().await;
        output
            .emit(0, true, "INFO 退出标准输出残行".as_bytes(), true)
            .await;
        output
            .emit(0, false, "ERROR 退出错误输出残行".as_bytes(), true)
            .await;
        output.finish(0);
    });
    tokio::time::timeout(Duration::from_secs(4), fixture.state.shutdown())
        .await
        .unwrap()
        .unwrap();
    last_output.await.unwrap();
    let history = stdout_history(&fixture.state, "p-shutdown-tail").await;
    assert!(
        history.contains(&"INFO 退出标准输出残行".to_owned()),
        "missing stdout tail: {history:?}"
    );
    assert!(
        history.contains(&"ERROR 退出错误输出残行".to_owned()),
        "missing stderr tail: {history:?}"
    );
    assert_eq!(history.len(), 2);
}

#[tokio::test]
async fn shutdown_stop_all_bounds_descendant_pipes_and_closes_readers() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("shutdown-descendant.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project(
        "p-shutdown-descendant",
        "Descendant",
        jar_path.to_str().unwrap(),
    );
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("settings:set", json!({"exitPolicy":"stopAll"}))
        .await
        .unwrap();
    fixture
        .state
        .dispatch("projects:start", json!({"id":"p-shutdown-descendant"}))
        .await
        .unwrap();
    spawner.emit(0, true, b"INFO ready\n", false).await;
    assert!(wait_for_history_line(&fixture.state, "p-shutdown-descendant", "INFO ready").await);
    spawner
        .emit(0, false, "ERROR 后代持管残行".as_bytes(), false)
        .await;

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(4), fixture.state.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(1_800),
        "open pipes were not given a drain window"
    );
    assert_eq!(fixture.ops.kills.load(Ordering::SeqCst), 1);
    let history = stdout_history(&fixture.state, "p-shutdown-descendant").await;
    assert!(
        history.contains(&"ERROR 后代持管残行".to_owned()),
        "missing descendant tail: {history:?}"
    );
    let mut writers = {
        let mut runs = spawner.runs.lock().unwrap();
        [
            runs[0].stdout.take().unwrap(),
            runs[0].stderr.take().unwrap(),
        ]
    };
    for writer in &mut writers {
        assert!(
            writer.write_all(b"late").await.is_err(),
            "local reader remained open after shutdown"
        );
    }
    let registry: Vec<RunRecord> =
        serde_json::from_slice(&tokio::fs::read(&fixture.paths.runs_file).await.unwrap()).unwrap();
    assert!(registry.is_empty());
    fixture.state.shutdown().await.unwrap();
    assert_eq!(fixture.ops.kills.load(Ordering::SeqCst), 1);
    spawner.finish(0);
}

#[tokio::test]
async fn shutdown_keep_bounds_continuous_output_and_keeps_registry() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("shutdown-keep.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project("p-shutdown-keep", "Keep", jar_path.to_str().unwrap());
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("projects:start", json!({"id":"p-shutdown-keep"}))
        .await
        .unwrap();
    spawner.emit(0, true, b"INFO ready\n", false).await;
    assert!(wait_for_history_line(&fixture.state, "p-shutdown-keep", "INFO ready").await);
    spawner
        .emit(0, false, "ERROR 保留进程残行".as_bytes(), false)
        .await;
    let mut stdout = spawner.runs.lock().unwrap()[0].stdout.take().unwrap();
    let producing = tokio::spawn(async move {
        let mut written = 0;
        loop {
            if stdout
                .write_all("INFO 持续输出\n".as_bytes())
                .await
                .is_err()
            {
                return written;
            }
            written += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(4), fixture.state.shutdown())
        .await
        .unwrap()
        .unwrap();
    let produced = tokio::time::timeout(Duration::from_millis(200), producing)
        .await
        .expect("local reader was not stopped at the fixed deadline")
        .unwrap();
    assert!(produced > 1);
    assert_eq!(fixture.ops.kills.load(Ordering::SeqCst), 0);
    let history = stdout_history(&fixture.state, "p-shutdown-keep").await;
    assert!(
        history.contains(&"ERROR 保留进程残行".to_owned()),
        "missing keep tail: {history:?}"
    );
    assert!(history.contains(&"INFO 持续输出".to_owned()));
    let registry: Vec<RunRecord> =
        serde_json::from_slice(&tokio::fs::read(&fixture.paths.runs_file).await.unwrap()).unwrap();
    assert_eq!(registry.len(), 1);
    assert_eq!(registry[0].project_id, "p-shutdown-keep");
    assert_eq!(registry[0].pid, 4242);
    let projects = fixture
        .state
        .dispatch("projects:list", json!({}))
        .await
        .unwrap();
    assert_eq!(projects[0]["status"], "RUNNING");
    fixture.state.shutdown().await.unwrap();
    assert_eq!(fixture.ops.kills.load(Ordering::SeqCst), 0);
    spawner.finish(0);
}

#[tokio::test]
async fn shutdown_rejects_new_starts_and_restarts_through_ipc_and_mcp() {
    let seeded = project("p-exit-gate", "Exit gate", r"D:\apps\keep.jar");
    let fixture = fixture(vec![seeded], true).await;
    fixture.state.shutdown().await.unwrap();
    for (channel, payload) in [
        ("projects:start", json!({"id":"p-exit-gate"})),
        ("projects:restart", json!({"id":"p-exit-gate"})),
        ("projects:startAll", json!({})),
        ("build:run", json!({"projectId":"p-exit-gate"})),
    ] {
        let error = fixture
            .state
            .dispatch(channel, payload)
            .await
            .expect_err("shutdown must reject new producers");
        assert_eq!(error.code, IpcErrorCode::Internal);
        assert!(
            error.message.contains("退出"),
            "unexpected rejection: {error:?}"
        );
    }
    for (tool, args) in [
        ("start_project", json!({"project":"p-exit-gate"})),
        ("restart_project", json!({"project":"p-exit-gate"})),
        ("start_all_projects", json!({})),
    ] {
        let error = fixture
            .state
            .call_mcp_tool(tool, args)
            .await
            .expect_err("shutdown must reject MCP producers");
        assert_eq!(error.code, IpcErrorCode::Internal);
        assert!(
            error.message.contains("退出"),
            "unexpected MCP rejection: {error:?}"
        );
    }
    assert_eq!(
        fixture.ops.kills.load(Ordering::SeqCst),
        0,
        "restart after keep killed the live Java process"
    );
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_does_not_promote_new_run_from_old_unterminated_stdout() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("restart-residual.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project("p-restart-residual", "Residual", jar_path.to_str().unwrap());
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("settings:set", json!({"startupGraceSeconds":60}))
        .await
        .unwrap();
    fixture
        .state
        .dispatch("projects:start", json!({"id":"p-restart-residual"}))
        .await
        .unwrap();
    spawner.emit(0, true, &b"old-half".repeat(100), false).await;
    let mut events = fixture.state.events().subscribe();
    spawner.finish(0);
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.channel == "proc:statusChanged"
                && event.payload["projectId"] == "p-restart-residual"
                && event.payload["status"] == "STOPPED"
            {
                break;
            }
        }
    })
    .await
    .expect("old stdout run did not publish STOPPED");
    let restarted = fixture
        .state
        .dispatch("projects:restart", json!({"id":"p-restart-residual"}))
        .await
        .unwrap();
    assert_eq!(
        restarted["status"], "STARTING",
        "old run's first residual promoted the replacement"
    );
    spawner.emit(0, true, b"", true).await;
    spawner.emit(0, false, b"", true).await;
    spawner.emit(1, true, b"", true).await;
    spawner.emit(1, false, b"", true).await;
    spawner.finish(1);
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_file_tail_residual_does_not_reenter_bridge_lock() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("restart-file-residual.jar");
    let log_path = assets.path().join("restart.log");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    tokio::fs::write(&log_path, "旧文件未换行残行")
        .await
        .unwrap();
    let mut seeded = project(
        "p-restart-file-residual",
        "File residual",
        jar_path.to_str().unwrap(),
    );
    seeded.log_file_path = Some(log_path.to_string_lossy().into_owned());
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("settings:set", json!({"startupGraceSeconds":60}))
        .await
        .unwrap();
    fixture
        .state
        .dispatch("projects:start", json!({"id":"p-restart-file-residual"}))
        .await
        .unwrap();
    let mut events = fixture.state.events().subscribe();
    spawner.finish(0);
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.channel == "proc:statusChanged"
                && event.payload["projectId"] == "p-restart-file-residual"
                && event.payload["status"] == "STOPPED"
            {
                break;
            }
        }
    })
    .await
    .expect("old file run did not publish STOPPED");
    let state = Arc::clone(&fixture.state);
    let runtime = tokio::runtime::Handle::current();
    let (finished, result) = oneshot::channel();
    let restarting = std::thread::spawn(move || {
        let restarted = runtime
            .block_on(state.dispatch("projects:restart", json!({"id":"p-restart-file-residual"})));
        let _ = finished.send(restarted);
    });
    let restarted = tokio::time::timeout(Duration::from_secs(3), result)
        .await
        .expect("file residual reentered the bridge lock")
        .unwrap()
        .unwrap();
    restarting.join().unwrap();
    assert_eq!(restarted["status"], "STARTING");
    for run in 0..2 {
        spawner.emit(run, true, b"", true).await;
        spawner.emit(run, false, b"", true).await;
        spawner.finish(run);
    }
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn route_switch_failure_reports_saved_project_in_error_details() {
    let root = TempDir::new().unwrap();
    let log_path = root.path().join("running.log");
    tokio::fs::write(&log_path, "INFO locked\n").await.unwrap();
    #[cfg(windows)]
    let _log_lock = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&log_path)
            .unwrap()
    };
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("switch.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project("p-switch", "Switch", jar_path.to_string_lossy().as_ref());
    let spawner = ScriptedSpawner::new(vec![b"INFO boot\n"], vec![]);
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    let started = fixture
        .state
        .dispatch("projects:start", json!({"id":"p-switch"}))
        .await
        .unwrap();
    assert_eq!(started["ok"], true);
    for _ in 0..100 {
        if let Ok(history) = fixture
            .state
            .dispatch("logs:readHistory", json!({"projectId":"p-switch"}))
            .await
        {
            if history["lines"]
                .as_array()
                .is_some_and(|lines| !lines.is_empty())
            {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut update = project_payload("Switch saved", jar_path.to_string_lossy().as_ref());
    update["id"] = json!("p-switch");
    update["logFilePath"] = json!(log_path);
    let error = assert_code(
        fixture.state.dispatch("projects:update", update).await,
        IpcErrorCode::Internal,
    );
    let details = error.details.expect("saved error details");
    assert_eq!(details["saved"], true);
    assert_eq!(details["updated"]["id"], "p-switch");
    assert_eq!(details["updated"]["name"], "Switch saved");
    assert_eq!(
        details["updated"]["logFilePath"],
        log_path.to_string_lossy().as_ref()
    );
    assert_eq!(
        fixture
            .state
            .store()
            .project_snapshot("p-switch")
            .unwrap()
            .log_file_path
            .as_deref(),
        Some(log_path.to_string_lossy().as_ref())
    );
    spawner.finish();
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn tokio_metrics_collect_real_samples_and_stop_with_app_state() {
    let fixture = fixture(vec![], false).await;
    let mut sampled = None;
    for _ in 0..100 {
        let metrics = fixture
            .state
            .dispatch("app:getEventLoopMetrics", json!({}))
            .await
            .unwrap();
        if metrics["samples"].as_u64().unwrap_or(0) > 0 {
            sampled = Some(metrics);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let sampled = sampled.expect("Tokio monitor did not collect a real scheduling sample");
    assert_eq!(sampled["windowMs"], 30_000);
    assert!(sampled["lastMs"].as_f64().unwrap().is_finite());
    assert!(sampled["p95Ms"].as_f64().unwrap().is_finite());

    fixture.state.shutdown().await.unwrap();
    let stopped = fixture
        .state
        .dispatch("app:getEventLoopMetrics", json!({}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let later = fixture
        .state
        .dispatch("app:getEventLoopMetrics", json!({}))
        .await
        .unwrap();
    assert_eq!(later["samples"], stopped["samples"]);
}

#[test]
fn event_loop_monitor_computes_rolling_p95_and_expires_samples() {
    let monitor = EventLoopMonitor::new(EventLoopMonitorOptions {
        window: Duration::from_secs(30),
        ..EventLoopMonitorOptions::default()
    });
    let base = Instant::now();
    monitor.record_at(base, Duration::from_millis(10));
    monitor.record_at(base + Duration::from_secs(1), Duration::from_millis(200));
    let current = monitor.metrics_at(base + Duration::from_secs(1));
    assert_eq!(current.samples, 2);
    assert_eq!(current.last_ms, 200.0);
    assert_eq!(current.p95_ms, 200.0);
    assert_eq!(current.window_ms, 30_000);
    assert!(!current.sustained_high);

    let retained = monitor.metrics_at(base + Duration::from_secs(31));
    assert_eq!(retained.samples, 1);
    let expired = monitor.metrics_at(base + Duration::from_secs(32));
    assert_eq!(expired.samples, 0);
    assert_eq!(expired.last_ms, 0.0);
    assert_eq!(expired.p95_ms, 0.0);
}

#[test]
fn event_loop_monitor_marks_high_only_after_full_sustained_window() {
    let monitor = EventLoopMonitor::new(EventLoopMonitorOptions::default());
    let base = Instant::now();
    monitor.record_at(base, Duration::from_millis(200));
    assert!(!monitor.metrics_at(base).sustained_high);
    assert!(
        !monitor
            .metrics_at(base + Duration::from_secs(29))
            .sustained_high
    );
    assert!(
        monitor
            .metrics_at(base + Duration::from_secs(30))
            .sustained_high
    );
    assert!(
        !monitor
            .metrics_at(base + Duration::from_secs(31))
            .sustained_high
    );
}

#[tokio::test]
async fn run_started_hook_keeps_stream_lines_independent_and_flushes_eof_residuals() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("app.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project("p-pipes", "Pipes", jar_path.to_string_lossy().as_ref());
    let spawner = ScriptedSpawner::new(
        vec![b"INFO out-half", b"-joined\nERROR stdout-tail"],
        vec![b"WARN err-line\nERR", b"OR stderr-tail"],
    );
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    let started = fixture
        .state
        .dispatch("projects:start", json!({"id":"p-pipes"}))
        .await
        .unwrap();
    assert_eq!(started["ok"], true);

    let expected = [
        "INFO out-half-joined",
        "ERROR stdout-tail",
        "WARN err-line",
        "ERROR stderr-tail",
    ];
    let mut observed = Vec::new();
    for _ in 0..200 {
        if let Ok(history) = fixture
            .state
            .dispatch(
                "logs:readHistory",
                json!({"projectId":"p-pipes","lines":20,"source":"stdout"}),
            )
            .await
        {
            observed = history["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|line| line.as_str().unwrap().to_owned())
                .collect();
            if expected
                .iter()
                .all(|line| observed.iter().any(|seen| seen == line))
            {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for line in expected {
        assert!(
            observed.iter().any(|seen| seen == line),
            "missing {line}: {observed:?}"
        );
    }
    assert!(!observed.iter().any(|line| line.contains("joinedERROR")));

    let projects = fixture
        .state
        .dispatch("projects:list", json!({}))
        .await
        .unwrap();
    assert_eq!(projects[0]["status"], "RUNNING");
    spawner.finish();
    for _ in 0..100 {
        let projects = fixture
            .state
            .dispatch("projects:list", json!({}))
            .await
            .unwrap();
        if projects[0]["status"] == "STOPPED" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn reidentified_file_run_restores_incremental_tailing() {
    let root = TempDir::new().unwrap();
    let log_path = root.path().join("reidentified.log");
    tokio::fs::write(&log_path, "INFO initial\n").await.unwrap();
    let mut seeded = project("p-tail", "Tail", r"D:\apps\tail.jar");
    seeded.log_file_path = Some(log_path.to_string_lossy().into_owned());
    let fixture = fixture(vec![seeded], true).await;
    let mut events = fixture.state.events().subscribe();
    tokio::fs::OpenOptions::new()
        .append(true)
        .open(&log_path)
        .await
        .unwrap()
        .write_all(b"INFO increment\n")
        .await
        .unwrap();

    let mut received = false;
    for _ in 0..20 {
        let event = tokio::time::timeout(Duration::from_secs(4), events.recv())
            .await
            .expect("timed out waiting for reidentified file tail")
            .unwrap();
        if event.channel == "log:appended"
            && event.payload["projectId"] == "p-tail"
            && event.payload["lines"]
                .as_array()
                .is_some_and(|lines| lines.iter().any(|line| line == "INFO increment"))
        {
            received = true;
            break;
        }
    }
    assert!(received, "reidentified file route did not tail new content");
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn terminal_before_final_pipe_residual_does_not_lose_the_line() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("final.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project("p-final", "Final", jar_path.to_string_lossy().as_ref());
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    let started = fixture
        .state
        .dispatch("projects:start", json!({"id":"p-final"}))
        .await
        .unwrap();
    assert_eq!(started["ok"], true);

    // Force the process terminal transition before either pipe yields its final bytes.
    spawner.finish(0);
    let mut stopped = false;
    for _ in 0..100 {
        let projects = fixture
            .state
            .dispatch("projects:list", json!({}))
            .await
            .unwrap();
        if projects[0]["status"] == "STOPPED" {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(stopped, "pipes must not be released before STOPPED");
    spawner.emit(0, true, b"ERROR final-residual", true).await;
    spawner.emit(0, false, b"", true).await;

    assert!(
        wait_for_history_line(&fixture.state, "p-final", "ERROR final-residual").await,
        "final residual was lost: {:?}",
        stdout_history(&fixture.state, "p-final").await
    );
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn old_run_pipes_after_restart_cannot_write_nor_finish_new_run() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("restart.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project("p-restart", "Restart", jar_path.to_string_lossy().as_ref());
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    let started = fixture
        .state
        .dispatch("projects:start", json!({"id":"p-restart"}))
        .await
        .unwrap();
    assert_eq!(started["ok"], true);

    // Restart while run 1 still owns open pipes; run 2 becomes current before run 1 emits.
    let restarted = fixture
        .state
        .dispatch("projects:restart", json!({"id":"p-restart"}))
        .await
        .unwrap();
    assert_eq!(restarted["ok"], true);
    spawner.emit(1, true, b"INFO new-boot\n", false).await;
    spawner.emit(1, false, b"", true).await;
    assert!(wait_for_history_line(&fixture.state, "p-restart", "INFO new-boot").await);

    spawner.emit(0, true, b"INFO old-run-late\n", true).await;
    spawner.emit(0, false, b"", true).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after_old_eof = stdout_history(&fixture.state, "p-restart").await;
    assert!(
        !after_old_eof.iter().any(|line| line == "INFO old-run-late"),
        "old run wrote into new writer: {after_old_eof:?}"
    );

    spawner
        .emit(1, true, b"INFO new-after-old-eof\n", true)
        .await;
    assert!(
        wait_for_history_line(&fixture.state, "p-restart", "INFO new-after-old-eof").await,
        "old EOF finished the new run: {:?}",
        stdout_history(&fixture.state, "p-restart").await
    );
    spawner.finish(0);
    spawner.finish(1);
    fixture.state.shutdown().await.unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn shutdown_returns_prepare_save_failure_and_still_closes_config_store() {
    use std::os::windows::fs::OpenOptionsExt;

    let seeded = project("p-save-fail", "Save failure", r"D:\apps\save.jar");
    let fixture = fixture(vec![seeded], true).await;
    let _runs_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&fixture.paths.runs_file)
        .unwrap();

    let error = fixture
        .state
        .shutdown()
        .await
        .expect_err("locked runs.json must make prepare_for_exit fail");
    assert!(
        error.message.contains("退出") || error.message.contains("runs.json"),
        "unexpected prepare error: {error:?}"
    );
    let write_after_shutdown = fixture
        .state
        .store()
        .set_settings(SettingsPatch {
            close_to_tray: Some(false),
            ..SettingsPatch::default()
        })
        .await;
    assert!(
        write_after_shutdown.is_err(),
        "ConfigStore was not shut down"
    );
    fixture.state.store().shutdown().await.unwrap();
}

#[tokio::test]
async fn terminal_fallback_closes_run_when_descendants_hold_pipes_open() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("fallback.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project(
        "p-fallback",
        "Fallback",
        jar_path.to_string_lossy().as_ref(),
    );
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("projects:start", json!({"id":"p-fallback"}))
        .await
        .unwrap();
    spawner
        .emit(0, true, b"INFO before-terminal\n", false)
        .await;
    assert!(wait_for_history_line(&fixture.state, "p-fallback", "INFO before-terminal").await);

    spawner.finish(0);
    tokio::time::sleep(Duration::from_millis(2_200)).await;
    spawner.emit(0, true, b"INFO after-fallback\n", true).await;
    spawner.emit(0, false, b"", true).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    let history = stdout_history(&fixture.state, "p-fallback").await;
    assert!(history.iter().any(|line| line == "INFO before-terminal"));
    assert!(
        !history.iter().any(|line| line == "INFO after-fallback"),
        "fallback did not close the run: {history:?}"
    );
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn unterminated_large_pipe_input_is_segmented_without_data_loss() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("large.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project("p-large", "Large", jar_path.to_string_lossy().as_ref());
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("projects:start", json!({"id":"p-large"}))
        .await
        .unwrap();
    let input = vec![b'x'; 70 * 1024];
    spawner.emit(0, true, &input, true).await;
    spawner.emit(0, false, b"", true).await;

    let mut history = Vec::new();
    for _ in 0..200 {
        history = stdout_history(&fixture.state, "p-large").await;
        if history.iter().map(|line| line.len()).sum::<usize>() == input.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        history.iter().map(|line| line.len()).sum::<usize>(),
        input.len()
    );
    assert!(history.len() >= 2, "large input was not segmented");
    assert!(history.iter().all(|line| line.len() <= 64 * 1024));
    spawner.finish(0);
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn old_timeout_cannot_unregister_or_finish_new_run() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("timeout-restart.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project(
        "p-old-timeout",
        "Old timeout",
        jar_path.to_string_lossy().as_ref(),
    );
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("projects:start", json!({"id":"p-old-timeout"}))
        .await
        .unwrap();
    fixture
        .state
        .dispatch("projects:restart", json!({"id":"p-old-timeout"}))
        .await
        .unwrap();
    spawner.emit(1, true, b"INFO run2-boot\n", false).await;
    spawner.emit(1, false, b"", true).await;
    assert!(wait_for_history_line(&fixture.state, "p-old-timeout", "INFO run2-boot").await);

    // Keep run 2 active beyond run 1's two-second fallback, then close run 1 pipes.
    tokio::time::sleep(Duration::from_millis(2_200)).await;
    spawner.emit(0, true, b"", true).await;
    spawner.emit(0, false, b"", true).await;
    spawner
        .emit(1, true, b"INFO run2-after-old-timeout\n", true)
        .await;
    assert!(
        wait_for_history_line(
            &fixture.state,
            "p-old-timeout",
            "INFO run2-after-old-timeout"
        )
        .await,
        "old timeout removed run2: {:?}",
        stdout_history(&fixture.state, "p-old-timeout").await
    );
    spawner.finish(0);
    spawner.finish(1);
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_none_run_id_uses_same_effective_id_for_restore_and_terminal() {
    let root = TempDir::new().unwrap();
    let log_path = root.path().join("legacy.log");
    tokio::fs::write(&log_path, "INFO legacy-initial\n")
        .await
        .unwrap();
    let mut seeded = project("p-legacy-none", "Legacy None", r"D:\apps\legacy.jar");
    seeded.log_file_path = Some(log_path.to_string_lossy().into_owned());
    let fixture = fixture_with_run_id(vec![seeded], None).await;
    let stopped = fixture
        .state
        .dispatch("projects:stop", json!({"id":"p-legacy-none"}))
        .await
        .unwrap();
    assert_eq!(stopped["ok"], true);
    let mut events = fixture.state.events().subscribe();
    tokio::fs::OpenOptions::new()
        .append(true)
        .open(&log_path)
        .await
        .unwrap()
        .write_all(b"INFO after-legacy-stop\n")
        .await
        .unwrap();

    let received_after_stop = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.channel == "log:appended"
                && event.payload["projectId"] == "p-legacy-none"
                && event.payload["lines"]
                    .as_array()
                    .is_some_and(|lines| lines.iter().any(|line| line == "INFO after-legacy-stop"))
            {
                return true;
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        !received_after_stop,
        "legacy file tailer remained active after terminal"
    );
    fixture.state.shutdown().await.unwrap();
}

async fn assert_pipe_text_round_trip(
    project_id: &str,
    text: &str,
    bytes: &[u8],
    encoding_override: EncodingOverride,
) {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("text.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let mut seeded = project(project_id, "Text", jar_path.to_string_lossy().as_ref());
    seeded.encoding_override = Some(encoding_override);
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("projects:start", json!({"id":project_id}))
        .await
        .unwrap();
    spawner.emit(0, true, bytes, true).await;
    spawner.emit(0, false, b"", true).await;
    spawner.finish(0);

    let mut recovered = String::new();
    for _ in 0..200 {
        recovered = stdout_history(&fixture.state, project_id).await.join("");
        if recovered == text {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    fixture.state.shutdown().await.unwrap();
    let lines = stdout_history(&fixture.state, project_id).await;
    assert_eq!(
        lines.len(),
        2,
        "unexpected long-line segment count: {lines:?}"
    );
    assert!(lines.iter().all(|line| !line.is_empty()));
    let mismatch = recovered
        .char_indices()
        .zip(text.char_indices())
        .find(|(left, right)| left != right);
    assert!(
        recovered == text,
        "recovered chars={} expected={} bytes={}/{} mismatch={mismatch:?} recovered_tail={:?} expected_tail={:?}",
        recovered.chars().count(),
        text.chars().count(),
        recovered.len(),
        text.len(),
        recovered.chars().rev().take(12).collect::<String>(),
        text.chars().rev().take(12).collect::<String>()
    );
}

#[tokio::test]
async fn long_utf8_chinese_segments_preserve_every_character() {
    let text = "中".repeat(30_000);
    assert_pipe_text_round_trip(
        "p-utf8-text",
        &text,
        text.as_bytes(),
        EncodingOverride::Utf8,
    )
    .await;
}

#[tokio::test]
async fn long_gbk_chinese_segments_preserve_every_character() {
    let text = format!("x{}", "服".repeat(40_000));
    let bytes = encoding_rs::GBK.encode(&text).0.into_owned();
    assert_pipe_text_round_trip("p-gbk-text", &text, &bytes, EncodingOverride::Gbk).await;
}

#[tokio::test]
async fn segment_tail_cr_is_preserved_when_next_byte_is_not_lf() {
    let text = format!("{}\rX", "a".repeat(64 * 1024 - 1));
    assert_pipe_text_round_trip("p-cr-text", &text, text.as_bytes(), EncodingOverride::Utf8).await;
}

fn utf16le(text: &str, bom: bool) -> Vec<u8> {
    let mut bytes = if bom { vec![0xff, 0xfe] } else { Vec::new() };
    bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    bytes
}

#[tokio::test]
async fn process_decoder_shares_utf16_lock_but_not_stream_pending_text() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("utf16.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project("p-utf16", "UTF16", jar_path.to_string_lossy().as_ref());
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("projects:start", json!({"id":"p-utf16"}))
        .await
        .unwrap();

    spawner
        .emit(0, true, &utf16le("INFO shared\n", true), false)
        .await;
    assert!(wait_for_history_line(&fixture.state, "p-utf16", "INFO shared").await);
    spawner
        .emit(0, false, &utf16le("ERR stream\n", false), false)
        .await;
    assert!(wait_for_history_line(&fixture.state, "p-utf16", "ERR stream").await);

    spawner
        .emit(0, true, &utf16le("INFO half", false), false)
        .await;
    spawner
        .emit(0, false, &utf16le("ERR whole\n", false), true)
        .await;
    spawner.emit(0, true, b"", true).await;
    spawner.finish(0);
    assert!(wait_for_history_line(&fixture.state, "p-utf16", "INFO half").await);
    assert!(wait_for_history_line(&fixture.state, "p-utf16", "ERR whole").await);
    let history = stdout_history(&fixture.state, "p-utf16").await;
    assert_eq!(history.len(), 4, "unexpected lines: {history:?}");
    assert!(!history.iter().any(|line| line == "INFO halfERR whole"));
    assert!(!history.iter().any(String::is_empty));
    fixture.state.shutdown().await.unwrap();
}

async fn assert_auto_encoding_is_shared(
    project_id: &str,
    first_bytes: &[u8],
    first_text: &str,
    second_bytes: &[u8],
    second_expected: &str,
) {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("auto.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let seeded = project(project_id, "Auto", jar_path.to_string_lossy().as_ref());
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("projects:start", json!({"id":project_id}))
        .await
        .unwrap();
    spawner.emit(0, true, first_bytes, false).await;
    assert!(wait_for_history_line(&fixture.state, project_id, first_text).await);
    spawner.emit(0, false, second_bytes, true).await;
    spawner.emit(0, true, b"", true).await;
    spawner.finish(0);
    let matched = wait_for_history_line(&fixture.state, project_id, second_expected).await;
    let history = stdout_history(&fixture.state, project_id).await;
    assert!(matched, "missing {second_expected:?} in {history:?}");
    assert_eq!(history.len(), 2, "unexpected lines: {history:?}");
    fixture.state.shutdown().await.unwrap();
}

#[tokio::test]
async fn auto_gbk_and_utf8_locks_are_shared_across_streams() {
    let gbk_lock = encoding_rs::GBK.encode("中文首行\n").0.into_owned();
    let utf8_stream = "服务\n".as_bytes();
    let shared_gbk = encoding_rs::GBK.decode(utf8_stream).0.trim_end().to_owned();
    assert_auto_encoding_is_shared(
        "p-auto-gbk",
        &gbk_lock,
        "中文首行",
        utf8_stream,
        &shared_gbk,
    )
    .await;

    let utf8_lock = "中文首行\n".as_bytes();
    let gbk_stream = encoding_rs::GBK.encode("服务\n").0.into_owned();
    let shared_utf8 = String::from_utf8_lossy(&gbk_stream).trim_end().to_owned();
    assert_auto_encoding_is_shared(
        "p-auto-utf8",
        utf8_lock,
        "中文首行",
        &gbk_stream,
        &shared_utf8,
    )
    .await;
}

#[tokio::test]
async fn route_switch_flushes_shared_pending_and_resets_both_streams() {
    let assets = TempDir::new().unwrap();
    let jar_path = assets.path().join("routes.jar");
    tokio::fs::write(&jar_path, b"fake jar").await.unwrap();
    let log_path = assets.path().join("route.log");
    let seeded = project("p-routes", "Routes", jar_path.to_string_lossy().as_ref());
    let spawner = ManualSpawner::new();
    let fixture = fixture_with_spawner(vec![seeded], spawner.clone()).await;
    fixture
        .state
        .dispatch("projects:start", json!({"id":"p-routes"}))
        .await
        .unwrap();
    spawner.emit(0, true, b"INFO old-half", false).await;

    let mut to_file = project_payload("Routes", jar_path.to_string_lossy().as_ref());
    to_file["id"] = json!("p-routes");
    to_file["logFilePath"] = json!(log_path);
    fixture
        .state
        .dispatch("projects:update", to_file)
        .await
        .unwrap();
    assert!(
        wait_for_history_line(&fixture.state, "p-routes", "INFO old-half").await,
        "stdout pending was not flushed to old writer"
    );

    spawner.emit(0, true, b"-done\n", false).await;
    spawner.emit(0, false, b"ERR file-pending", false).await;
    let mut to_stdout = project_payload("Routes", jar_path.to_string_lossy().as_ref());
    to_stdout["id"] = json!("p-routes");
    fixture
        .state
        .dispatch("projects:update", to_stdout)
        .await
        .unwrap();
    spawner.emit(0, true, b"INFO new-stdout\n", true).await;
    spawner.emit(0, false, b"", true).await;
    spawner.finish(0);
    assert!(wait_for_history_line(&fixture.state, "p-routes", "INFO new-stdout").await);
    let history = stdout_history(&fixture.state, "p-routes").await;
    assert_eq!(history.len(), 2, "route pending leaked: {history:?}");
    assert!(history.iter().any(|line| line == "INFO old-half"));
    assert!(history.iter().any(|line| line == "INFO new-stdout"));
    assert!(!history.iter().any(|line| line == "INFO old-half-done"));
    fixture.state.shutdown().await.unwrap();
}
