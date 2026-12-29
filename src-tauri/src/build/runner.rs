use std::{
    collections::{HashMap, VecDeque},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::mpsc,
    time::MissedTickBehavior,
};

use crate::{
    contracts::{BuildOutputEvent, BuildState, BuildStatus, BuildStatusEvent, Jdk, Maven, Project},
    error::{AppError, AppResult, IpcErrorCode},
    events::{EventBus, BUILD_OUTPUT, BUILD_STATUS_CHANGED},
};

const DEFAULT_BUILD_COMMAND: &str = "clean package";
const MAX_LINES: usize = 5_000;
const MAX_LINE_BYTES: usize = 64 * 1024;
const OUTPUT_BATCH_LINES: usize = 100;
const OUTPUT_FLUSH_INTERVAL: Duration = Duration::from_millis(200);
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const CANCEL_KILL_TIMEOUT: Duration = Duration::from_millis(8_000);
const CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Asynchronous read-only configuration boundary used by the build runner.
#[async_trait]
pub trait BuildCatalog: Send + Sync {
    async fn get_project(&self, project_id: &str) -> AppResult<Option<Project>>;
    async fn get_jdk(&self, jdk_id: &str) -> AppResult<Option<Jdk>>;
    async fn get_maven(&self, maven_id: &str) -> AppResult<Option<Maven>>;
}

/// Complete process launch request, recorded verbatim by fake factories in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildProcessSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub hide_window: bool,
    pub verbatim_command: bool,
}

/// Process abstraction: tests supply scripted streams and exits instead of Maven.
#[async_trait]
pub trait BuildProcess: Send {
    fn pid(&self) -> Option<u32>;
    fn take_stdout(&mut self) -> Option<Box<dyn AsyncRead + Unpin + Send>>;
    fn take_stderr(&mut self) -> Option<Box<dyn AsyncRead + Unpin + Send>>;
    async fn wait(&mut self) -> io::Result<Option<i32>>;
    fn start_kill(&mut self) -> io::Result<()>;
}

pub trait BuildProcessFactory: Send + Sync {
    fn spawn(&self, spec: BuildProcessSpec) -> io::Result<Box<dyn BuildProcess>>;
}

#[async_trait]
pub trait BuildTreeKiller: Send + Sync {
    async fn kill_tree(&self, pid: u32, timeout: Duration) -> io::Result<()>;
}

#[derive(Debug, Default)]
pub struct SystemBuildProcessFactory;

struct SystemBuildProcess {
    child: Child,
}

#[async_trait]
impl BuildProcess for SystemBuildProcess {
    fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    fn take_stdout(&mut self) -> Option<Box<dyn AsyncRead + Unpin + Send>> {
        self.child
            .stdout
            .take()
            .map(|stdout| Box::new(stdout) as Box<dyn AsyncRead + Unpin + Send>)
    }

    fn take_stderr(&mut self) -> Option<Box<dyn AsyncRead + Unpin + Send>> {
        self.child
            .stderr
            .take()
            .map(|stderr| Box::new(stderr) as Box<dyn AsyncRead + Unpin + Send>)
    }

    async fn wait(&mut self) -> io::Result<Option<i32>> {
        self.child.wait().await.map(|status| status.code())
    }

    fn start_kill(&mut self) -> io::Result<()> {
        self.child.start_kill()
    }
}

impl BuildProcessFactory for SystemBuildProcessFactory {
    fn spawn(&self, spec: BuildProcessSpec) -> io::Result<Box<dyn BuildProcess>> {
        let mut command = Command::new(&spec.program);
        configure_command(&mut command, &spec);
        let child = command.spawn()?;
        Ok(Box::new(SystemBuildProcess { child }))
    }
}

fn configure_command(command: &mut Command, spec: &BuildProcessSpec) {
    command
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(&spec.env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        if spec.verbatim_command {
            if let Some((raw_command, leading_args)) = spec.args.split_last() {
                command.args(leading_args);
                command.as_std_mut().raw_arg(raw_command);
            }
        } else {
            command.args(&spec.args);
        }
        if spec.hide_window {
            command.as_std_mut().creation_flags(CREATE_NO_WINDOW);
        }
    }

    #[cfg(not(windows))]
    {
        command.args(&spec.args);
    }
}

#[derive(Debug, Default)]
pub struct SystemTreeKiller;

#[async_trait]
impl BuildTreeKiller for SystemTreeKiller {
    async fn kill_tree(&self, pid: u32, timeout: Duration) -> io::Result<()> {
        #[cfg(windows)]
        {
            let mut command = Command::new("taskkill.exe");
            command
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            use std::os::windows::process::CommandExt;
            command.as_std_mut().creation_flags(CREATE_NO_WINDOW);

            let output = tokio::time::timeout(timeout, command.output())
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "终止进程树超时"))??;
            if output.status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "taskkill 失败：{}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )))
            }
        }

        #[cfg(not(windows))]
        {
            let _ = (pid, timeout);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "process-tree cancellation is currently implemented for Windows",
            ))
        }
    }
}

#[derive(Clone)]
pub struct BuildRunner {
    inner: Arc<RunnerInner>,
}

struct RunnerInner {
    catalog: Arc<dyn BuildCatalog>,
    events: EventBus,
    process_factory: Arc<dyn BuildProcessFactory>,
    tree_killer: Arc<dyn BuildTreeKiller>,
    registry: Mutex<HashMap<String, RegistryEntry>>,
}

enum RegistryEntry {
    Preparing(Arc<PreparingBuild>),
    Session(Arc<BuildSession>),
}

struct PreparingBuild {
    cancel_requested: AtomicBool,
}

#[derive(Clone, Copy)]
enum CancellationCommand {
    Supervise,
    FallbackKill,
}

struct BuildSession {
    state: Mutex<SessionState>,
    pending_lines: Mutex<Vec<String>>,
    cancel_requested: AtomicBool,
    kill_in_progress: AtomicBool,
    cancellation_commands: mpsc::UnboundedSender<CancellationCommand>,
    pid: Option<u32>,
    started: Instant,
}

struct SessionState {
    project_id: String,
    status: BuildStatus,
    command_line: String,
    work_dir: String,
    started_at: u64,
    duration_ms: Option<u64>,
    exit_code: Option<i32>,
    lines: VecDeque<String>,
}

impl SessionState {
    fn snapshot(&self) -> BuildState {
        BuildState {
            project_id: self.project_id.clone(),
            status: self.status,
            command_line: self.command_line.clone(),
            work_dir: self.work_dir.clone(),
            started_at: self.started_at,
            duration_ms: self.duration_ms,
            exit_code: self.exit_code,
            lines: self.lines.iter().cloned().collect(),
        }
    }
}

fn transfer_cancellation_at_publication(
    preparing: &PreparingBuild,
    session: &BuildSession,
) -> bool {
    let cancelled = session.cancel_requested.load(Ordering::SeqCst)
        || preparing.cancel_requested.load(Ordering::SeqCst);
    session.cancel_requested.store(cancelled, Ordering::SeqCst);
    cancelled
}

impl BuildRunner {
    pub fn new(
        catalog: Arc<dyn BuildCatalog>,
        events: EventBus,
        process_factory: Arc<dyn BuildProcessFactory>,
        tree_killer: Arc<dyn BuildTreeKiller>,
    ) -> Self {
        Self {
            inner: Arc::new(RunnerInner {
                catalog,
                events,
                process_factory,
                tree_killer,
                registry: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub async fn run(&self, project_id: &str) -> AppResult<BuildState> {
        let preparing = self.reserve(project_id)?;
        match self.prepare(project_id, &preparing).await {
            Ok(prepared) => {
                let PreparedBuild {
                    session,
                    process,
                    cancellation_receiver,
                } = prepared;
                let cancelled_before_spawn = {
                    let mut registry = self.inner.registry.lock().unwrap();
                    let cancelled = transfer_cancellation_at_publication(&preparing, &session);
                    registry.insert(
                        project_id.to_owned(),
                        RegistryEntry::Session(session.clone()),
                    );
                    cancelled
                };
                if let Some(process) = process {
                    let inner = self.inner.clone();
                    let running_session = session.clone();
                    tokio::spawn(async move {
                        drive_build(inner, running_session, process, cancellation_receiver).await;
                    });
                    if cancelled_before_spawn {
                        self.stop(project_id).await?;
                    }
                } else {
                    finish_build(&self.inner, &session, -1);
                }
                let state = session.state.lock().unwrap().snapshot();
                Ok(state)
            }
            Err(error) => {
                self.inner.registry.lock().unwrap().remove(project_id);
                Err(error)
            }
        }
    }

    fn reserve(&self, project_id: &str) -> AppResult<Arc<PreparingBuild>> {
        let mut registry = self.inner.registry.lock().unwrap();
        let running = match registry.get(project_id) {
            Some(RegistryEntry::Preparing(_)) => true,
            Some(RegistryEntry::Session(session)) => {
                session.state.lock().unwrap().status == BuildStatus::Running
            }
            None => false,
        };
        if running {
            return Err(app_error(
                IpcErrorCode::Conflict,
                "该项目正在构建中，请等待完成或先取消",
            ));
        }
        let preparing = Arc::new(PreparingBuild {
            cancel_requested: AtomicBool::new(false),
        });
        registry.insert(
            project_id.to_owned(),
            RegistryEntry::Preparing(preparing.clone()),
        );
        Ok(preparing)
    }

    async fn prepare(
        &self,
        project_id: &str,
        preparing: &Arc<PreparingBuild>,
    ) -> AppResult<PreparedBuild> {
        let project = self
            .inner
            .catalog
            .get_project(project_id)
            .await?
            .ok_or_else(|| {
                app_error(IpcErrorCode::NotFound, format!("项目不存在：{project_id}"))
            })?;
        let maven_id = project.maven_id.as_deref().ok_or_else(|| {
            app_error(
                IpcErrorCode::ValidationError,
                "项目未配置构建信息（构建配置未绑定 Maven）",
            )
        })?;
        let (maven, jdk) = tokio::join!(
            self.inner.catalog.get_maven(maven_id),
            self.inner.catalog.get_jdk(&project.jdk_id)
        );
        let maven = maven?.ok_or_else(|| {
            app_error(
                IpcErrorCode::NotFound,
                "项目绑定的 Maven 已不存在，请到项目「构建配置」重新绑定",
            )
        })?;
        let jdk = jdk?.ok_or_else(|| {
            app_error(
                IpcErrorCode::NotFound,
                "项目绑定的 JDK 已不存在，请先在编辑页改绑 JDK",
            )
        })?;

        let work_dir = resolve_build_work_dir(&project);
        if project
            .build_dir
            .as_deref()
            .is_some_and(|path| !path.trim().is_empty())
        {
            let valid = tokio::fs::metadata(&work_dir)
                .await
                .is_ok_and(|metadata| metadata.is_dir());
            if !valid {
                return Err(app_error(
                    IpcErrorCode::ValidationError,
                    format!(
                        "构建目录不存在：{}（项目「构建配置」里的构建目录配置有误）",
                        work_dir.display()
                    ),
                ));
            }
        }

        let maven_script = maven_script(&maven);
        let valid = tokio::fs::metadata(&maven_script)
            .await
            .is_ok_and(|metadata| metadata.is_file());
        if !valid {
            return Err(app_error(
                IpcErrorCode::ValidationError,
                format!(
                    "Maven 脚本缺失：{}（目录被移动或损坏，请到 Maven 页修正路径）",
                    maven_script.display()
                ),
            ));
        }

        let command_line = build_command_line(&project, &maven, &maven_script);
        let spec = BuildProcessSpec {
            program: "cmd.exe".to_owned(),
            args: vec![
                "/d".to_owned(),
                "/s".to_owned(),
                "/c".to_owned(),
                command_line.clone(),
            ],
            cwd: work_dir.clone(),
            env: build_environment(&project, &jdk),
            hide_window: true,
            verbatim_command: true,
        };
        let process = if preparing.cancel_requested.load(Ordering::SeqCst) {
            None
        } else {
            Some(self.inner.process_factory.spawn(spec).map_err(|error| {
                app_error(IpcErrorCode::Internal, format!("构建进程启动失败：{error}"))
            })?)
        };
        let pid = process.as_ref().and_then(|process| process.pid());
        let (cancellation_sender, cancellation_receiver) = mpsc::unbounded_channel();
        let session = Arc::new(BuildSession {
            state: Mutex::new(SessionState {
                project_id: project_id.to_owned(),
                status: BuildStatus::Running,
                command_line,
                work_dir: work_dir.to_string_lossy().into_owned(),
                started_at: epoch_millis(),
                duration_ms: None,
                exit_code: None,
                lines: VecDeque::with_capacity(MAX_LINES),
            }),
            pending_lines: Mutex::new(Vec::new()),
            cancel_requested: AtomicBool::new(preparing.cancel_requested.load(Ordering::SeqCst)),
            kill_in_progress: AtomicBool::new(false),
            cancellation_commands: cancellation_sender,
            pid,
            started: Instant::now(),
        });
        Ok(PreparedBuild {
            session,
            process,
            cancellation_receiver,
        })
    }

    pub async fn stop(&self, project_id: &str) -> AppResult<()> {
        let session = {
            let registry = self.inner.registry.lock().unwrap();
            match registry.get(project_id) {
                Some(RegistryEntry::Preparing(preparing)) => {
                    preparing.cancel_requested.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                Some(RegistryEntry::Session(session)) => Some(session.clone()),
                None => None,
            }
        };
        let Some(session) = session else {
            return Ok(());
        };
        if session.state.lock().unwrap().status != BuildStatus::Running {
            return Ok(());
        }
        let first_cancellation = !session.cancel_requested.swap(true, Ordering::SeqCst);
        if first_cancellation {
            push_line(
                &self.inner,
                &session,
                "[javamgr] 正在取消构建（终止 mvn 进程树）…".to_owned(),
            );
        }
        if session.kill_in_progress.swap(true, Ordering::SeqCst) {
            return Ok(());
        }

        let _ = session
            .cancellation_commands
            .send(CancellationCommand::Supervise);
        if let Some(pid) = session.pid {
            if self
                .inner
                .tree_killer
                .kill_tree(pid, CANCEL_KILL_TIMEOUT)
                .await
                .is_err()
            {
                let _ = session
                    .cancellation_commands
                    .send(CancellationCommand::FallbackKill);
            }
        } else {
            let _ = session
                .cancellation_commands
                .send(CancellationCommand::FallbackKill);
        }
        session.kill_in_progress.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn get_state(&self, project_id: &str) -> Option<BuildState> {
        let registry = self.inner.registry.lock().unwrap();
        match registry.get(project_id) {
            Some(RegistryEntry::Session(session)) => Some(session.state.lock().unwrap().snapshot()),
            _ => None,
        }
    }
}

struct PreparedBuild {
    session: Arc<BuildSession>,
    process: Option<Box<dyn BuildProcess>>,
    cancellation_receiver: mpsc::UnboundedReceiver<CancellationCommand>,
}

/// Explicit buildDir wins; otherwise target/foo.jar means the Maven root above target.
pub fn resolve_build_work_dir(project: &Project) -> PathBuf {
    if let Some(build_dir) = project
        .build_dir
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let path = PathBuf::from(build_dir);
        if path.is_absolute() {
            return path;
        }
        return std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path);
    }

    let jar_dir = Path::new(&project.jar_path)
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if jar_dir
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("target"))
    {
        jar_dir.parent().unwrap_or(jar_dir).to_path_buf()
    } else {
        jar_dir.to_path_buf()
    }
}

pub fn build_command_line(project: &Project, maven: &Maven, maven_script: &Path) -> String {
    let goals = project
        .build_command
        .as_deref()
        .unwrap_or(DEFAULT_BUILD_COMMAND)
        .split_whitespace()
        .filter(|goal| !goal.is_empty());
    let mut parts = vec![quote_maven_script(maven_script), "-B".to_owned()];
    if let Some(settings) = &maven.settings_path {
        parts.push("-s".to_owned());
        parts.push(quote_argument(settings));
    }
    if let Some(repository) = &maven.local_repo_path {
        parts.push(quote_argument(&format!("-Dmaven.repo.local={repository}")));
    }
    parts.extend(goals.map(quote_argument));
    parts.join(" ")
}

fn quote_maven_script(maven_script: &Path) -> String {
    quote_argument_inner(&maven_script.to_string_lossy(), true)
}

fn quote_argument(argument: &str) -> String {
    quote_argument_inner(argument, false)
}

fn quote_argument_inner(argument: &str, force_quotes: bool) -> String {
    let quote_literals = force_quotes
        || argument.chars().any(|character| {
            character.is_whitespace() || matches!(character, '&' | '|' | '<' | '>' | '^')
        });
    if argument.contains('%') {
        if quote_literals {
            // Caret only escapes % outside quotes. Quoted fragments are concatenated without
            // separators so cmd still passes one argument and never sees an expandable %VAR%.
            argument
                .split('%')
                .map(|segment| {
                    if segment.is_empty() {
                        String::new()
                    } else {
                        format!("\"{segment}\"")
                    }
                })
                .collect::<Vec<_>>()
                .join("^%")
        } else {
            argument.replace('%', "^%")
        }
    } else if quote_literals {
        format!("\"{argument}\"")
    } else {
        argument.to_owned()
    }
}

fn build_environment(project: &Project, jdk: &Jdk) -> HashMap<String, String> {
    let mut environment: HashMap<String, String> = std::env::vars().collect();
    let inherited_path = environment
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    set_environment(&mut environment, "JAVA_HOME", jdk.home_path.clone());
    let separator = if cfg!(windows) { ";" } else { ":" };
    set_environment(
        &mut environment,
        "PATH",
        format!(
            "{}{separator}{inherited_path}",
            Path::new(&jdk.home_path).join("bin").display()
        ),
    );
    for (name, value) in &project.env_vars {
        set_environment(&mut environment, name, value.clone());
    }
    environment
}

fn set_environment(environment: &mut HashMap<String, String>, name: &str, value: String) {
    environment.retain(|existing, _| !existing.eq_ignore_ascii_case(name));
    environment.insert(name.to_owned(), value);
}

fn maven_script(maven: &Maven) -> PathBuf {
    let script = if cfg!(windows) { "mvn.cmd" } else { "mvn" };
    Path::new(&maven.home_path).join("bin").join(script)
}

fn epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn app_error(code: IpcErrorCode, message: impl Into<String>) -> AppError {
    AppError {
        code,
        message: message.into(),
        details: None,
    }
}

async fn drive_build(
    inner: Arc<RunnerInner>,
    session: Arc<BuildSession>,
    mut process: Box<dyn BuildProcess>,
    mut cancellation_receiver: mpsc::UnboundedReceiver<CancellationCommand>,
) {
    let mut stdout = process
        .take_stdout()
        .unwrap_or_else(|| Box::new(tokio::io::empty()));
    let mut stderr = process
        .take_stderr()
        .unwrap_or_else(|| Box::new(tokio::io::empty()));
    let mut stdout_open = true;
    let mut stderr_open = true;
    let mut stdout_buffer = [0_u8; 8_192];
    let mut stderr_buffer = [0_u8; 8_192];
    let mut stdout_pending = LineBuffer::default();
    let mut stderr_pending = LineBuffer::default();
    let mut flush_timer = tokio::time::interval(OUTPUT_FLUSH_INTERVAL);
    flush_timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    flush_timer.tick().await;
    let mut cancel_deadline = None;
    let mut cancel_timed_out = false;

    let exit = loop {
        tokio::select! {
            result = process.wait() => break result,
            result = stdout.read(&mut stdout_buffer), if stdout_open => {
                handle_read(&inner, &session, result, &stdout_buffer, &mut stdout_open, &mut stdout_pending, "stdout");
            }
            result = stderr.read(&mut stderr_buffer), if stderr_open => {
                handle_read(&inner, &session, result, &stderr_buffer, &mut stderr_open, &mut stderr_pending, "stderr");
            }
            Some(command) = cancellation_receiver.recv() => {
                match command {
                    CancellationCommand::Supervise => {
                        cancel_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now() + CANCEL_WAIT_TIMEOUT
                        });
                    }
                    CancellationCommand::FallbackKill => {
                        record_fallback_kill(&inner, &session, &mut process);
                    }
                }
            }
            _ = wait_for_cancellation(cancel_deadline) => {
                cancel_timed_out = true;
                push_line(
                    &inner,
                    &session,
                    "[javamgr] 取消构建等待超时，放弃等待进程退出".to_owned(),
                );
                break Ok(None);
            }
            _ = flush_timer.tick() => flush_pending(&inner, &session),
        }
    };
    if cancel_timed_out {
        stdout_open = false;
        stderr_open = false;
    }

    if let Err(error) = &exit {
        push_line(
            &inner,
            &session,
            format!("[javamgr] 构建进程等待失败：{error}"),
        );
    }
    let drain_deadline = tokio::time::Instant::now() + OUTPUT_DRAIN_TIMEOUT;
    while stdout_open || stderr_open {
        tokio::select! {
            result = stdout.read(&mut stdout_buffer), if stdout_open => {
                handle_read(&inner, &session, result, &stdout_buffer, &mut stdout_open, &mut stdout_pending, "stdout");
            }
            result = stderr.read(&mut stderr_buffer), if stderr_open => {
                handle_read(&inner, &session, result, &stderr_buffer, &mut stderr_open, &mut stderr_pending, "stderr");
            }
            Some(command) = cancellation_receiver.recv() => {
                if matches!(command, CancellationCommand::FallbackKill) {
                    record_fallback_kill(&inner, &session, &mut process);
                }
            }
            _ = tokio::time::sleep_until(drain_deadline) => {
                for (open, stream_name) in [(stdout_open, "stdout"), (stderr_open, "stderr")] {
                    if open {
                        push_line(
                            &inner,
                            &session,
                            format!("[javamgr] 构建 {stream_name} 在进程退出后仍被占用，停止等待残留输出"),
                        );
                    }
                }
                break;
            }
        }
    }
    for pending_bytes in [&mut stdout_pending, &mut stderr_pending] {
        let remaining = pending_bytes.take_remaining();
        if !remaining.is_empty() {
            push_line(&inner, &session, decode_line(&remaining));
        }
    }

    let exit_code = match exit {
        Ok(code) => code.unwrap_or(-1),
        Err(_) => -1,
    };
    finish_build(&inner, &session, exit_code);
}

async fn wait_for_cancellation(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

fn record_fallback_kill(
    inner: &RunnerInner,
    session: &Arc<BuildSession>,
    process: &mut Box<dyn BuildProcess>,
) {
    if let Err(error) = process.start_kill() {
        push_line(
            inner,
            session,
            format!("[javamgr] 直接终止构建进程失败：{error}；可再次停止以重试"),
        );
    }
}

fn handle_read(
    inner: &RunnerInner,
    session: &Arc<BuildSession>,
    result: io::Result<usize>,
    bytes: &[u8],
    open: &mut bool,
    pending_bytes: &mut LineBuffer,
    stream_name: &str,
) {
    match result {
        Ok(0) => *open = false,
        Ok(count) => absorb_bytes(inner, session, pending_bytes, &bytes[..count]),
        Err(error) => {
            *open = false;
            push_line(
                inner,
                session,
                format!("[javamgr] 读取构建 {stream_name} 失败：{error}"),
            );
        }
    }
}

#[derive(Default)]
struct LineBuffer {
    bytes: Vec<u8>,
    consumed: usize,
    suppress_empty_line: bool,
}

impl LineBuffer {
    fn take_remaining(&mut self) -> Vec<u8> {
        let remaining = self.bytes[self.consumed..].to_vec();
        self.bytes.clear();
        self.consumed = 0;
        self.suppress_empty_line = false;
        remaining
    }

    fn compact(&mut self) {
        if self.consumed == self.bytes.len() {
            self.bytes.clear();
            self.consumed = 0;
        } else if self.consumed >= MAX_LINE_BYTES && self.consumed * 2 >= self.bytes.len() {
            self.bytes.copy_within(self.consumed.., 0);
            self.bytes.truncate(self.bytes.len() - self.consumed);
            self.consumed = 0;
        }
    }
}

fn absorb_bytes(
    inner: &RunnerInner,
    session: &Arc<BuildSession>,
    pending_bytes: &mut LineBuffer,
    bytes: &[u8],
) {
    pending_bytes.bytes.extend_from_slice(bytes);
    loop {
        pending_bytes.compact();
        let newline = pending_bytes.bytes[pending_bytes.consumed..]
            .iter()
            .take(MAX_LINE_BYTES + 1)
            .position(|byte| *byte == b'\n')
            .map(|position| pending_bytes.consumed + position);
        if let Some(newline) = newline {
            let mut raw = pending_bytes.bytes[pending_bytes.consumed..newline].to_vec();
            pending_bytes.consumed = newline + 1;
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            let suppress = raw.is_empty() && pending_bytes.suppress_empty_line;
            pending_bytes.suppress_empty_line = false;
            if !suppress {
                push_line(inner, session, decode_line(&raw));
            }
            continue;
        }
        if pending_bytes.bytes.len() - pending_bytes.consumed >= MAX_LINE_BYTES {
            let chunk_length = bounded_chunk_length(
                &pending_bytes.bytes
                    [pending_bytes.consumed..pending_bytes.consumed + MAX_LINE_BYTES],
            );
            let end = pending_bytes.consumed + chunk_length;
            let raw = pending_bytes.bytes[pending_bytes.consumed..end].to_vec();
            pending_bytes.consumed = end;
            pending_bytes.suppress_empty_line = true;
            push_line(inner, session, decode_line(&raw));
            continue;
        }
        break;
    }
    pending_bytes.compact();
}

fn bounded_chunk_length(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(error) if error.error_len().is_none() && error.valid_up_to() > 0 => error.valid_up_to(),
        Err(_) => {
            let (decoded, _, had_errors) = encoding_rs::GBK.decode(bytes);
            if had_errors && decoded.ends_with(char::REPLACEMENT_CHARACTER) {
                bytes.len() - 1
            } else {
                bytes.len()
            }
        }
    }
}

fn decode_line(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(line) => line.to_owned(),
        Err(_) => encoding_rs::GBK.decode(bytes).0.into_owned(),
    }
}

fn push_line(inner: &RunnerInner, session: &Arc<BuildSession>, line: String) {
    {
        let mut state = session.state.lock().unwrap();
        if state.lines.len() == MAX_LINES {
            state.lines.pop_front();
        }
        state.lines.push_back(line.clone());
    }
    let batch = {
        let mut pending = session.pending_lines.lock().unwrap();
        pending.push(line);
        if pending.len() >= OUTPUT_BATCH_LINES {
            Some(pending.drain(..).collect::<Vec<_>>())
        } else {
            None
        }
    };
    if let Some(lines) = batch {
        emit_output(inner, session, lines);
    }
}

fn flush_pending(inner: &RunnerInner, session: &Arc<BuildSession>) {
    let lines = {
        let mut pending = session.pending_lines.lock().unwrap();
        if pending.is_empty() {
            return;
        }
        pending.drain(..).collect::<Vec<_>>()
    };
    emit_output(inner, session, lines);
}

fn emit_output(inner: &RunnerInner, session: &Arc<BuildSession>, lines: Vec<String>) {
    let project_id = session.state.lock().unwrap().project_id.clone();
    let _ = inner
        .events
        .emit(BUILD_OUTPUT, BuildOutputEvent { project_id, lines });
}

fn finish_build(inner: &RunnerInner, session: &Arc<BuildSession>, exit_code: i32) {
    flush_pending(inner, session);
    let cancelled = session.cancel_requested.load(Ordering::SeqCst);
    let duration_ms = session.started.elapsed().as_millis() as u64;
    let status = if cancelled {
        BuildStatus::Cancelled
    } else if exit_code == 0 {
        BuildStatus::Success
    } else {
        BuildStatus::Failure
    };
    {
        let mut state = session.state.lock().unwrap();
        if state.status != BuildStatus::Running {
            return;
        }
        state.status = status;
        state.duration_ms = Some(duration_ms);
        state.exit_code = if cancelled { None } else { Some(exit_code) };
    }
    let label = match status {
        BuildStatus::Success => "成功",
        BuildStatus::Failure => "失败",
        BuildStatus::Cancelled => "已取消",
        BuildStatus::Running => "未知",
    };
    let exit_label = if cancelled {
        String::new()
    } else {
        format!("（退出码 {exit_code}）")
    };
    push_line(
        inner,
        session,
        format!(
            "[javamgr] 构建结束：{label}{exit_label}，耗时 {:.1}s",
            duration_ms as f64 / 1_000.0
        ),
    );
    flush_pending(inner, session);
    let state = session.state.lock().unwrap().snapshot();
    let _ = inner.events.emit(
        BUILD_STATUS_CHANGED,
        BuildStatusEvent {
            project_id: state.project_id,
            status,
            exit_code: state.exit_code,
            duration_ms: Some(duration_ms),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_transfers_cancellation_from_the_exact_preparing_window() {
        let preparing = PreparingBuild {
            cancel_requested: AtomicBool::new(true),
        };
        let (fallback_kill, _) = mpsc::unbounded_channel();
        let session = BuildSession {
            state: Mutex::new(SessionState {
                project_id: "p1".to_owned(),
                status: BuildStatus::Running,
                command_line: "mvn -B clean package".to_owned(),
                work_dir: r"D:\proj".to_owned(),
                started_at: 0,
                duration_ms: None,
                exit_code: None,
                lines: VecDeque::new(),
            }),
            pending_lines: Mutex::new(Vec::new()),
            cancel_requested: AtomicBool::new(false),
            kill_in_progress: AtomicBool::new(false),
            cancellation_commands: fallback_kill,
            pid: Some(4_321),
            started: Instant::now(),
        };

        let cancelled = transfer_cancellation_at_publication(&preparing, &session);

        assert!(cancelled);
        assert!(session.cancel_requested.load(Ordering::SeqCst));
    }
}
