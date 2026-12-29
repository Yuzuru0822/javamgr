use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use java_mgr::{
    build::{
        build_command_line, resolve_build_work_dir, BuildCatalog, BuildProcess,
        BuildProcessFactory, BuildProcessSpec, BuildRunner, BuildTreeKiller,
    },
    contracts::{
        BuildOutputEvent, BuildState, BuildStatus, BuildStatusEvent, DiscoverySource, Jdk, Maven,
        Project,
    },
    error::{AppResult, IpcErrorCode},
    events::{AppEvent, EventBus, BUILD_OUTPUT, BUILD_STATUS_CHANGED},
};
use tokio::{
    io::{AsyncRead, AsyncWriteExt},
    sync::{broadcast, oneshot, Notify},
    time::timeout,
};

const KILL_TIMEOUT: Duration = Duration::from_millis(8_000);

fn project(id: &str) -> Project {
    Project {
        id: id.to_owned(),
        name: format!("Project {id}"),
        jar_path: r"D:\proj\target\app.jar".to_owned(),
        jdk_id: "jdk-17".to_owned(),
        jvm_args: vec![],
        program_args: vec![],
        env_vars: HashMap::from([("APP_ENV".to_owned(), "demo".to_owned())]),
        log_file_path: None,
        encoding_override: None,
        maven_id: Some("maven-39".to_owned()),
        build_command: Some("clean package -DskipTests".to_owned()),
        build_dir: None,
    }
}

fn jdk() -> Jdk {
    Jdk {
        id: "jdk-17".to_owned(),
        name: "Temurin 17".to_owned(),
        home_path: r"D:\Java 17".to_owned(),
        version: "17.0.12".to_owned(),
        vendor: "Temurin".to_owned(),
        source: DiscoverySource::Manual,
    }
}

fn maven(home: &Path) -> Maven {
    Maven {
        id: "maven-39".to_owned(),
        name: "Apache Maven".to_owned(),
        home_path: home.to_string_lossy().into_owned(),
        version: "3.9.9".to_owned(),
        settings_path: Some(r"D:\Maven Config\my-settings.xml".to_owned()),
        local_repo_path: Some(r"D:\Maven Repo".to_owned()),
        source: DiscoverySource::Manual,
    }
}

fn fake_maven_home(root: &Path) -> Maven {
    let home = root.join("maven home");
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    #[cfg(windows)]
    std::fs::write(bin.join("mvn.cmd"), "@echo off\r\n").unwrap();
    #[cfg(not(windows))]
    std::fs::write(bin.join("mvn"), "#!/bin/sh\n").unwrap();
    maven(&home)
}

#[derive(Clone)]
struct FakeCatalog {
    projects: Arc<HashMap<String, Project>>,
    jdks: Arc<HashMap<String, Jdk>>,
    mavens: Arc<HashMap<String, Maven>>,
}

impl FakeCatalog {
    fn new(projects: Vec<Project>, maven: Maven) -> Self {
        Self {
            projects: Arc::new(
                projects
                    .into_iter()
                    .map(|project| (project.id.clone(), project))
                    .collect(),
            ),
            jdks: Arc::new(HashMap::from([(jdk().id.clone(), jdk())])),
            mavens: Arc::new(HashMap::from([(maven.id.clone(), maven)])),
        }
    }
}

#[async_trait]
impl BuildCatalog for FakeCatalog {
    async fn get_project(&self, project_id: &str) -> AppResult<Option<Project>> {
        Ok(self.projects.get(project_id).cloned())
    }

    async fn get_jdk(&self, jdk_id: &str) -> AppResult<Option<Jdk>> {
        Ok(self.jdks.get(jdk_id).cloned())
    }

    async fn get_maven(&self, maven_id: &str) -> AppResult<Option<Maven>> {
        Ok(self.mavens.get(maven_id).cloned())
    }
}

struct BlockingCatalog {
    inner: FakeCatalog,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    block_first: AtomicBool,
}

#[async_trait]
impl BuildCatalog for BlockingCatalog {
    async fn get_project(&self, project_id: &str) -> AppResult<Option<Project>> {
        if self.block_first.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        self.inner.get_project(project_id).await
    }

    async fn get_jdk(&self, jdk_id: &str) -> AppResult<Option<Jdk>> {
        self.inner.get_jdk(jdk_id).await
    }

    async fn get_maven(&self, maven_id: &str) -> AppResult<Option<Maven>> {
        self.inner.get_maven(maven_id).await
    }
}

#[derive(Clone)]
struct FakeChildHandle {
    stdout: Arc<tokio::sync::Mutex<tokio::io::DuplexStream>>,
    stderr: Arc<tokio::sync::Mutex<tokio::io::DuplexStream>>,
    exit: Arc<Mutex<Option<oneshot::Sender<i32>>>>,
    killed: Arc<Mutex<bool>>,
    wait_completed: Arc<Mutex<bool>>,
    kill_attempts: Arc<Mutex<u32>>,
    kill_failures_remaining: Arc<Mutex<u32>>,
}

impl FakeChildHandle {
    async fn write_stdout(&self, bytes: &[u8]) {
        self.stdout.lock().await.write_all(bytes).await.unwrap();
    }

    async fn write_stderr(&self, bytes: &[u8]) {
        self.stderr.lock().await.write_all(bytes).await.unwrap();
    }

    async fn exit(&self, code: i32) {
        self.close_stdout().await;
        self.close_stderr().await;
        self.signal_exit(code);
    }

    async fn close_stdout(&self) {
        self.stdout.lock().await.shutdown().await.unwrap();
    }

    async fn close_stderr(&self) {
        self.stderr.lock().await.shutdown().await.unwrap();
    }

    fn signal_exit(&self, code: i32) {
        if let Some(sender) = self.exit.lock().unwrap().take() {
            let _ = sender.send(code);
        }
    }

    fn fallback_kill_called(&self) -> bool {
        *self.killed.lock().unwrap()
    }

    fn fallback_kill_attempts(&self) -> u32 {
        *self.kill_attempts.lock().unwrap()
    }

    fn fail_fallback_kills(&self, count: u32) {
        *self.kill_failures_remaining.lock().unwrap() = count;
    }

    fn wait_completed(&self) -> bool {
        *self.wait_completed.lock().unwrap()
    }
}

struct FakeProcess {
    pid: u32,
    stdout: Option<tokio::io::DuplexStream>,
    stderr: Option<tokio::io::DuplexStream>,
    exit: oneshot::Receiver<i32>,
    killed: Arc<Mutex<bool>>,
    wait_completed: Arc<Mutex<bool>>,
    kill_attempts: Arc<Mutex<u32>>,
    kill_failures_remaining: Arc<Mutex<u32>>,
}

#[async_trait]
impl BuildProcess for FakeProcess {
    fn pid(&self) -> Option<u32> {
        Some(self.pid)
    }

    fn take_stdout(&mut self) -> Option<Box<dyn AsyncRead + Unpin + Send>> {
        self.stdout
            .take()
            .map(|stream| Box::new(stream) as Box<dyn AsyncRead + Unpin + Send>)
    }

    fn take_stderr(&mut self) -> Option<Box<dyn AsyncRead + Unpin + Send>> {
        self.stderr
            .take()
            .map(|stream| Box::new(stream) as Box<dyn AsyncRead + Unpin + Send>)
    }

    async fn wait(&mut self) -> io::Result<Option<i32>> {
        let code = (&mut self.exit)
            .await
            .map_err(|error| io::Error::new(io::ErrorKind::BrokenPipe, error))?;
        *self.wait_completed.lock().unwrap() = true;
        Ok(Some(code))
    }

    fn start_kill(&mut self) -> io::Result<()> {
        *self.kill_attempts.lock().unwrap() += 1;
        let mut failures = self.kill_failures_remaining.lock().unwrap();
        if *failures > 0 {
            *failures -= 1;
            return Err(io::Error::other("fake start_kill failure"));
        }
        *self.killed.lock().unwrap() = true;
        Ok(())
    }
}

#[derive(Default)]
struct FakeProcessFactory {
    specs: Arc<Mutex<Vec<BuildProcessSpec>>>,
    children: Arc<Mutex<Vec<FakeChildHandle>>>,
}

impl FakeProcessFactory {
    fn specs(&self) -> Vec<BuildProcessSpec> {
        self.specs.lock().unwrap().clone()
    }

    fn child(&self, index: usize) -> FakeChildHandle {
        self.children.lock().unwrap()[index].clone()
    }
}

impl BuildProcessFactory for FakeProcessFactory {
    fn spawn(&self, spec: BuildProcessSpec) -> io::Result<Box<dyn BuildProcess>> {
        let pid = 4_321 + self.specs.lock().unwrap().len() as u32;
        self.specs.lock().unwrap().push(spec);
        let (stdout_writer, stdout_reader) = tokio::io::duplex(64 * 1024);
        let (stderr_writer, stderr_reader) = tokio::io::duplex(64 * 1024);
        let (exit_sender, exit_receiver) = oneshot::channel();
        let killed = Arc::new(Mutex::new(false));
        let wait_completed = Arc::new(Mutex::new(false));
        let kill_attempts = Arc::new(Mutex::new(0));
        let kill_failures_remaining = Arc::new(Mutex::new(0));
        self.children.lock().unwrap().push(FakeChildHandle {
            stdout: Arc::new(tokio::sync::Mutex::new(stdout_writer)),
            stderr: Arc::new(tokio::sync::Mutex::new(stderr_writer)),
            exit: Arc::new(Mutex::new(Some(exit_sender))),
            killed: killed.clone(),
            wait_completed: wait_completed.clone(),
            kill_attempts: kill_attempts.clone(),
            kill_failures_remaining: kill_failures_remaining.clone(),
        });
        Ok(Box::new(FakeProcess {
            pid,
            stdout: Some(stdout_reader),
            stderr: Some(stderr_reader),
            exit: exit_receiver,
            killed,
            wait_completed,
            kill_attempts,
            kill_failures_remaining,
        }))
    }
}

#[derive(Default)]
struct FakeTreeKiller {
    calls: Arc<Mutex<Vec<(u32, Duration)>>>,
    fail: bool,
}

#[async_trait]
impl BuildTreeKiller for FakeTreeKiller {
    async fn kill_tree(&self, pid: u32, timeout: Duration) -> io::Result<()> {
        self.calls.lock().unwrap().push((pid, timeout));
        if self.fail {
            Err(io::Error::other("fake tree-kill failure"))
        } else {
            Ok(())
        }
    }
}

struct Harness {
    runner: BuildRunner,
    processes: Arc<FakeProcessFactory>,
    killer: Arc<FakeTreeKiller>,
    events: broadcast::Receiver<AppEvent>,
}

fn harness(projects: Vec<Project>, maven: Maven) -> Harness {
    let catalog = Arc::new(FakeCatalog::new(projects, maven));
    let processes = Arc::new(FakeProcessFactory::default());
    let killer = Arc::new(FakeTreeKiller::default());
    let event_bus = EventBus::new(1_024);
    let events = event_bus.subscribe();
    let runner = BuildRunner::new(catalog, event_bus, processes.clone(), killer.clone());
    Harness {
        runner,
        processes,
        killer,
        events,
    }
}

async fn wait_for_state(runner: &BuildRunner, project_id: &str, status: BuildStatus) -> BuildState {
    timeout(Duration::from_secs(2), async {
        loop {
            if let Some(state) = runner.get_state(project_id) {
                if state.status == status {
                    return state;
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {status:?}"))
}

async fn spin_until(mut predicate: impl FnMut() -> bool) {
    for _ in 0..1_000 {
        if predicate() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("condition did not become true");
}

async fn next_output(events: &mut broadcast::Receiver<AppEvent>) -> BuildOutputEvent {
    timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.channel == BUILD_OUTPUT {
                return serde_json::from_value(event.payload).unwrap();
            }
        }
    })
    .await
    .expect("timed out waiting for build output")
}

async fn next_status(events: &mut broadcast::Receiver<AppEvent>) -> BuildStatusEvent {
    timeout(Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.unwrap();
            if event.channel == BUILD_STATUS_CHANGED {
                return serde_json::from_value(event.payload).unwrap();
            }
        }
    })
    .await
    .expect("timed out waiting for build status")
}

#[test]
fn resolves_explicit_target_and_flat_work_directories() {
    let mut explicit = project("p1");
    explicit.build_dir = Some(r"D:\work\proj".to_owned());
    assert_eq!(
        resolve_build_work_dir(&explicit),
        PathBuf::from(r"D:\work\proj")
    );

    assert_eq!(
        resolve_build_work_dir(&project("p1")),
        PathBuf::from(r"D:\proj")
    );

    let mut flat = project("p1");
    flat.jar_path = r"D:\flat\app.jar".to_owned();
    assert_eq!(resolve_build_work_dir(&flat), PathBuf::from(r"D:\flat"));
}

#[test]
fn command_line_quotes_paths_and_honors_default_goals() {
    let maven = maven(Path::new(r"D:\Apache Maven"));
    let command = build_command_line(
        &project("p1"),
        &maven,
        Path::new(r"D:\Apache Maven\bin\mvn.cmd"),
    );
    assert_eq!(
        command,
        r#""D:\Apache Maven\bin\mvn.cmd" -B -s "D:\Maven Config\my-settings.xml" "-Dmaven.repo.local=D:\Maven Repo" clean package -DskipTests"#
    );

    let mut defaults = project("p1");
    defaults.build_command = None;
    let mut minimal_maven = maven;
    minimal_maven.settings_path = None;
    minimal_maven.local_repo_path = None;
    assert_eq!(
        build_command_line(
            &defaults,
            &minimal_maven,
            Path::new(r"D:\Maven\bin\mvn.cmd")
        ),
        r#""D:\Maven\bin\mvn.cmd" -B clean package"#
    );
}

#[test]
fn command_line_quotes_cmd_metacharacters_in_maven_paths() {
    for metacharacter in ['&', '|', '<', '>', '^'] {
        let mut maven = maven(Path::new(r"D:\Maven"));
        maven.settings_path = Some(format!(r"D:\set{metacharacter}tings.xml"));
        maven.local_repo_path = Some(format!(r"D:\re{metacharacter}po"));

        let command =
            build_command_line(&project("p1"), &maven, Path::new(r"D:\Maven\bin\mvn.cmd"));

        assert!(command.contains(&format!("-s \"{}\"", maven.settings_path.unwrap())));
        assert!(command.contains(&format!(
            "\"-Dmaven.repo.local={}\"",
            maven.local_repo_path.unwrap()
        )));
    }
}

#[test]
fn command_line_escapes_percent_expansion_in_maven_paths() {
    let mut maven = maven(Path::new(r"D:\Maven"));
    maven.settings_path = Some(r"D:\set%VAR%tings.xml".to_owned());
    maven.local_repo_path = Some(r"D:\re%OTHER%po".to_owned());
    let command = build_command_line(&project("p1"), &maven, Path::new(r"D:\Maven\bin\mvn.cmd"));
    assert!(command.contains(r"-s D:\set^%VAR^%tings.xml"));
    assert!(command.contains(r"-Dmaven.repo.local=D:\re^%OTHER^%po"));
    assert!(!command.contains("%VAR%"));
    assert!(!command.contains("%OTHER%"));

    maven.settings_path = Some(r"D:\My Settings\set%VAR%tings.xml".to_owned());
    let command = build_command_line(&project("p1"), &maven, Path::new(r"D:\Maven %MVN%\mvn.cmd"));
    assert!(command.starts_with("\"D:\\Maven \"^%\"MVN\"^%\"\\mvn.cmd\""));
    assert!(command.contains("-s \"D:\\My Settings\\set\"^%\"VAR\"^%\"tings.xml\""));
}

#[tokio::test]
async fn run_spawns_hidden_cmd_with_maven_arguments_and_jdk_environment() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));

    let state = harness.runner.run("p1").await.unwrap();

    let specs = harness.processes.specs();
    assert_eq!(specs.len(), 1);
    let spec = &specs[0];
    assert_eq!(spec.program, "cmd.exe");
    assert_eq!(spec.args[0..3], ["/d", "/s", "/c"]);
    assert!(spec.args[3].contains("-B"));
    assert!(spec.args[3].contains("clean package -DskipTests"));
    assert!(spec.hide_window);
    assert!(spec.verbatim_command);
    assert_eq!(spec.cwd, PathBuf::from(r"D:\proj"));
    assert_eq!(spec.env.get("JAVA_HOME").unwrap(), r"D:\Java 17");
    assert!(spec.env.get("PATH").unwrap().starts_with(&format!(
        r"D:\Java 17\bin{}",
        if cfg!(windows) { ';' } else { ':' }
    )));
    assert_eq!(spec.env.get("APP_ENV").unwrap(), "demo");
    assert_eq!(state.status, BuildStatus::Running);
    assert_eq!(state.command_line, spec.args[3]);
    assert!(state.lines.is_empty());

    harness.processes.child(0).exit(0).await;
    wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
}

#[tokio::test]
async fn project_environment_overrides_jdk_and_inherited_path() {
    let temp = tempfile::tempdir().unwrap();
    let mut project = project("p1");
    project.env_vars.extend([
        ("JAVA_HOME".to_owned(), r"D:\custom-jdk".to_owned()),
        ("PATH".to_owned(), r"D:\custom-bin".to_owned()),
    ]);
    let harness = harness(vec![project], fake_maven_home(temp.path()));

    harness.runner.run("p1").await.unwrap();

    let specs = harness.processes.specs();
    assert_eq!(specs[0].env.get("JAVA_HOME").unwrap(), r"D:\custom-jdk");
    assert_eq!(specs[0].env.get("PATH").unwrap(), r"D:\custom-bin");
    harness.processes.child(0).exit(0).await;
    wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
}

#[tokio::test]
async fn stop_during_blocked_catalog_cancels_before_spawn() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = Arc::new(BlockingCatalog {
        inner: FakeCatalog::new(vec![project("p1")], fake_maven_home(temp.path())),
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
        block_first: AtomicBool::new(true),
    });
    let processes = Arc::new(FakeProcessFactory::default());
    let killer = Arc::new(FakeTreeKiller::default());
    let runner = BuildRunner::new(
        catalog.clone(),
        EventBus::new(32),
        processes.clone(),
        killer.clone(),
    );
    let running = {
        let runner = runner.clone();
        tokio::spawn(async move { runner.run("p1").await })
    };
    timeout(Duration::from_secs(2), catalog.entered.notified())
        .await
        .unwrap();

    runner.stop("p1").await.unwrap();
    catalog.release.notify_one();
    let state = running.await.unwrap().unwrap();

    if !processes.specs().is_empty() {
        processes.child(0).exit(0).await;
    }
    assert_eq!(state.status, BuildStatus::Cancelled);
    assert!(processes.specs().is_empty());
    assert!(killer.calls.lock().unwrap().is_empty());
    assert_eq!(
        runner.get_state("p1").unwrap().status,
        BuildStatus::Cancelled
    );
    let rerun = runner.run("p1").await.unwrap();
    assert_eq!(rerun.status, BuildStatus::Running);
    assert_eq!(processes.specs().len(), 1);
    processes.child(0).exit(0).await;
    wait_for_state(&runner, "p1", BuildStatus::Success).await;
}

#[tokio::test]
async fn rejects_duplicate_project_but_runs_other_projects_in_parallel() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(
        vec![project("p1"), project("p2")],
        fake_maven_home(temp.path()),
    );

    harness.runner.run("p1").await.unwrap();
    let conflict = harness.runner.run("p1").await.unwrap_err();
    assert_eq!(conflict.code, IpcErrorCode::Conflict);
    harness.runner.run("p2").await.unwrap();

    assert_eq!(harness.processes.specs().len(), 2);
    assert_eq!(
        harness.runner.get_state("p1").unwrap().status,
        BuildStatus::Running
    );
    assert_eq!(
        harness.runner.get_state("p2").unwrap().status,
        BuildStatus::Running
    );

    harness.processes.child(0).exit(0).await;
    harness.processes.child(1).exit(0).await;
    wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
    wait_for_state(&harness.runner, "p2", BuildStatus::Success).await;
}

#[tokio::test]
async fn joins_chunked_stdout_and_stderr_and_decodes_gbk() {
    let temp = tempfile::tempdir().unwrap();
    let mut harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);

    child.write_stdout(b"[INFO] Build").await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    child.write_stdout(b"ing...\r\n").await;
    child
        .write_stdout(&[
            0x47, 0x42, 0x4b, 0x3a, 0x20, 0xb9, 0xb9, 0xbd, 0xa8, 0xca, 0xa7, 0xb0, 0xdc, 0x0a,
        ])
        .await;
    child.write_stderr(b"[ERROR] boom\r\nlast line").await;
    child.exit(1).await;

    let state = wait_for_state(&harness.runner, "p1", BuildStatus::Failure).await;
    assert_eq!(state.exit_code, Some(1));
    assert!(state.lines.contains(&"[INFO] Building...".to_owned()));
    assert!(state.lines.contains(&"GBK: 构建失败".to_owned()));
    assert!(state.lines.contains(&"[ERROR] boom".to_owned()));
    assert!(state.lines.contains(&"last line".to_owned()));
    let status = next_status(&mut harness.events).await;
    assert_eq!(status.status, BuildStatus::Failure);
    assert_eq!(status.exit_code, Some(1));
}

#[tokio::test]
async fn stdout_partial_line_does_not_join_stderr_line() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);

    child.write_stdout(b"foo").await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    child.write_stderr(b"bar\n").await;
    spin_until(|| {
        harness
            .runner
            .get_state("p1")
            .is_some_and(|state| !state.lines.is_empty())
    })
    .await;
    child.write_stdout(b"\n").await;
    child.exit(0).await;

    let state = wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
    assert!(state.lines.contains(&"foo".to_owned()));
    assert!(state.lines.contains(&"bar".to_owned()));
    assert!(!state.lines.contains(&"foobar".to_owned()));
}

#[tokio::test]
async fn stderr_partial_line_does_not_join_stdout_line() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);

    child.write_stderr(b"foo").await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    child.write_stdout(b"bar\n").await;
    spin_until(|| {
        harness
            .runner
            .get_state("p1")
            .is_some_and(|state| !state.lines.is_empty())
    })
    .await;
    child.write_stderr(b"\n").await;
    child.exit(0).await;

    let state = wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
    assert!(state.lines.contains(&"foo".to_owned()));
    assert!(state.lines.contains(&"bar".to_owned()));
    assert!(!state.lines.contains(&"foobar".to_owned()));
}

#[tokio::test]
async fn flushes_one_hundred_lines_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let mut harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);
    let input = (0..100)
        .map(|line| format!("line-{line}\n"))
        .collect::<String>();

    child.write_stdout(input.as_bytes()).await;

    let output = next_output(&mut harness.events).await;
    assert_eq!(output.project_id, "p1");
    assert_eq!(output.lines.len(), 100);
    assert_eq!(output.lines.first().unwrap(), "line-0");
    assert_eq!(output.lines.last().unwrap(), "line-99");
    child.exit(0).await;
    wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
}

#[tokio::test(start_paused = true)]
async fn flushes_a_partial_batch_after_two_hundred_milliseconds() {
    let temp = tempfile::tempdir().unwrap();
    let mut harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);

    child.write_stdout(b"timer line\n").await;
    spin_until(|| {
        harness
            .runner
            .get_state("p1")
            .is_some_and(|state| state.lines.contains(&"timer line".to_owned()))
    })
    .await;
    assert!(matches!(
        harness.events.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));

    tokio::time::advance(Duration::from_millis(201)).await;

    let output = next_output(&mut harness.events).await;
    assert_eq!(output.lines, vec!["timer line"]);
    child.exit(0).await;
    wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
}

#[tokio::test]
async fn unterminated_long_line_is_emitted_in_bounded_chunks() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);
    let mut input = vec![b'x'; 70_123];
    input.push(b'\n');

    child.write_stdout(&input).await;
    child.exit(0).await;

    let state = wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
    let long_line_chunks = state
        .lines
        .iter()
        .filter(|line| line.starts_with('x'))
        .collect::<Vec<_>>();
    assert_eq!(long_line_chunks.len(), 2);
    assert_eq!(long_line_chunks[0].len(), 64 * 1024);
    assert_eq!(long_line_chunks[1].len(), 70_123 - 64 * 1024);
    assert_eq!(
        long_line_chunks
            .iter()
            .map(|line| line.len())
            .sum::<usize>(),
        70_123
    );
}

#[tokio::test]
async fn long_utf8_multibyte_line_preserves_character_boundaries() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);
    let source = "中".repeat(21_846);
    let mut input = source.as_bytes().to_vec();
    input.push(b'\n');

    child.write_stdout(&input).await;
    child.exit(0).await;

    let state = wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
    let chunks = state
        .lines
        .iter()
        .filter(|line| line.chars().all(|character| character == '中'))
        .collect::<Vec<_>>();
    assert_eq!(
        chunks.iter().map(|line| line.as_str()).collect::<String>(),
        source
    );
    assert_eq!(chunks[0].len(), 65_535);
    assert_eq!(chunks[1].len(), 3);
}

#[tokio::test]
async fn long_gbk_multibyte_line_preserves_character_boundaries() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);
    let source = format!("a{}", "构".repeat(32_768));
    let (encoded, _, _) = encoding_rs::GBK.encode(&source);
    let mut input = encoded.into_owned();
    input.push(b'\n');

    child.write_stdout(&input).await;
    child.exit(0).await;

    let state = wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
    let chunks = state
        .lines
        .iter()
        .filter(|line| {
            !line.is_empty()
                && line
                    .chars()
                    .all(|character| character == 'a' || character == '构')
        })
        .collect::<Vec<_>>();
    assert_eq!(
        chunks.iter().map(|line| line.as_str()).collect::<String>(),
        source
    );
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].chars().count(), 32_768);
    assert_eq!(chunks[1].chars().count(), 1);
}

#[tokio::test]
async fn state_keeps_only_the_last_five_thousand_lines() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);
    let input = (0..5_100)
        .map(|line| format!("line-{line}\n"))
        .collect::<String>();

    child.write_stdout(input.as_bytes()).await;
    child.exit(0).await;

    let state = wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
    assert_eq!(state.lines.len(), 5_000);
    assert!(state.lines.contains(&"line-5099".to_owned()));
    assert!(!state.lines.contains(&"line-0".to_owned()));
    assert!(state
        .lines
        .last()
        .is_some_and(|line| line.contains("构建结束：成功")));
}

#[tokio::test]
async fn stop_kills_the_process_tree_and_marks_cancelled_without_exit_code() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();

    harness.runner.stop("p1").await.unwrap();

    assert_eq!(
        harness.killer.calls.lock().unwrap().as_slice(),
        &[(4_321, KILL_TIMEOUT)]
    );
    harness.processes.child(0).exit(1).await;
    let state = wait_for_state(&harness.runner, "p1", BuildStatus::Cancelled).await;
    assert_eq!(state.exit_code, None);
    assert!(state.lines.iter().any(|line| line.contains("取消")));

    harness.runner.stop("p1").await.unwrap();
    assert_eq!(harness.killer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn stop_falls_back_to_killing_the_child_when_tree_kill_fails() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = Arc::new(FakeCatalog::new(
        vec![project("p1")],
        fake_maven_home(temp.path()),
    ));
    let processes = Arc::new(FakeProcessFactory::default());
    let killer = Arc::new(FakeTreeKiller {
        calls: Arc::new(Mutex::new(vec![])),
        fail: true,
    });
    let events = EventBus::new(32);
    let runner = BuildRunner::new(catalog, events, processes.clone(), killer);
    runner.run("p1").await.unwrap();

    runner.stop("p1").await.unwrap();

    spin_until(|| processes.child(0).fallback_kill_called()).await;
    processes.child(0).exit(1).await;
    wait_for_state(&runner, "p1", BuildStatus::Cancelled).await;
}

#[tokio::test(start_paused = true)]
async fn failed_fallback_kill_is_logged_retryable_and_cancel_wait_is_supervised() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = Arc::new(FakeCatalog::new(
        vec![project("p1")],
        fake_maven_home(temp.path()),
    ));
    let processes = Arc::new(FakeProcessFactory::default());
    let killer = Arc::new(FakeTreeKiller {
        calls: Arc::new(Mutex::new(vec![])),
        fail: true,
    });
    let runner = BuildRunner::new(
        catalog,
        EventBus::new(64),
        processes.clone(),
        killer.clone(),
    );
    runner.run("p1").await.unwrap();
    let child = processes.child(0);
    child.fail_fallback_kills(1);

    runner.stop("p1").await.unwrap();
    spin_until(|| child.fallback_kill_attempts() == 1).await;
    spin_until(|| {
        runner.get_state("p1").is_some_and(|state| {
            state
                .lines
                .iter()
                .any(|line| line.contains("直接终止构建进程失败"))
        })
    })
    .await;

    runner.stop("p1").await.unwrap();
    spin_until(|| child.fallback_kill_attempts() == 2).await;
    assert_eq!(killer.calls.lock().unwrap().len(), 2);
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::task::yield_now().await;

    assert_eq!(
        runner.get_state("p1").unwrap().status,
        BuildStatus::Cancelled
    );
    assert!(runner
        .get_state("p1")
        .unwrap()
        .lines
        .iter()
        .any(|line| line.contains("取消构建等待超时")));
    let rerun = runner.run("p1").await.unwrap();
    assert_eq!(rerun.status, BuildStatus::Running);
    processes.child(1).exit(0).await;
    wait_for_state(&runner, "p1", BuildStatus::Success).await;
}

#[tokio::test(start_paused = true)]
async fn exited_process_with_open_inherited_pipes_times_out_and_can_rerun() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);

    child.signal_exit(0);
    spin_until(|| child.wait_completed()).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;

    let state = harness.runner.get_state("p1").unwrap();
    assert_eq!(state.status, BuildStatus::Success);
    let rerun = harness.runner.run("p1").await.unwrap();
    assert_eq!(rerun.status, BuildStatus::Running);
    harness.processes.child(1).exit(0).await;
    wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
}

#[tokio::test(start_paused = true)]
async fn drain_reads_completed_stderr_while_stdout_stays_open() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    let child = harness.processes.child(0);
    child.signal_exit(0);
    spin_until(|| child.wait_completed()).await;

    child.write_stderr(b"stderr-after-exit\n").await;
    child.close_stderr().await;
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;

    let state = harness.runner.get_state("p1").unwrap();
    assert_eq!(state.status, BuildStatus::Success);
    assert!(state.lines.contains(&"stderr-after-exit".to_owned()));
    assert!(state.lines.iter().any(|line| line.contains("stdout")));
}

#[tokio::test(start_paused = true)]
async fn cancellation_fallback_is_received_while_draining_open_pipes() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = Arc::new(FakeCatalog::new(
        vec![project("p1")],
        fake_maven_home(temp.path()),
    ));
    let processes = Arc::new(FakeProcessFactory::default());
    let killer = Arc::new(FakeTreeKiller {
        calls: Arc::new(Mutex::new(vec![])),
        fail: true,
    });
    let runner = BuildRunner::new(catalog, EventBus::new(32), processes.clone(), killer);
    runner.run("p1").await.unwrap();
    let child = processes.child(0);
    child.signal_exit(1);
    spin_until(|| child.wait_completed()).await;
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }

    runner.stop("p1").await.unwrap();

    spin_until(|| child.fallback_kill_called()).await;
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        runner.get_state("p1").unwrap().status,
        BuildStatus::Cancelled
    );
    let rerun = runner.run("p1").await.unwrap();
    assert_eq!(rerun.status, BuildStatus::Running);
    processes.child(1).exit(0).await;
    wait_for_state(&runner, "p1", BuildStatus::Success).await;
}

#[tokio::test]
async fn terminal_state_can_be_rerun_with_a_clean_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let harness = harness(vec![project("p1")], fake_maven_home(temp.path()));
    harness.runner.run("p1").await.unwrap();
    harness.processes.child(0).write_stdout(b"old\n").await;
    harness.processes.child(0).exit(0).await;
    wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;

    let rerun = harness.runner.run("p1").await.unwrap();

    assert_eq!(rerun.status, BuildStatus::Running);
    assert!(rerun.lines.is_empty());
    assert_eq!(harness.processes.specs().len(), 2);
    assert!(harness.runner.get_state("missing").is_none());
    harness.processes.child(1).exit(0).await;
    wait_for_state(&harness.runner, "p1", BuildStatus::Success).await;
}

#[tokio::test]
async fn invalid_explicit_work_directory_does_not_spawn() {
    let temp = tempfile::tempdir().unwrap();
    let mut project = project("p1");
    project.build_dir = Some(temp.path().join("missing").to_string_lossy().into_owned());
    let harness = harness(vec![project], fake_maven_home(temp.path()));

    let error = harness.runner.run("p1").await.unwrap_err();

    assert_eq!(error.code, IpcErrorCode::ValidationError);
    assert!(error.message.contains("构建目录不存在"));
    assert!(harness.processes.specs().is_empty());
    assert!(harness.runner.get_state("p1").is_none());
}
