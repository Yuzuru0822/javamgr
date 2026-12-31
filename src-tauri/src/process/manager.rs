use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use chrono::Local;

use tokio::process::{Child, Command};
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::task::{JoinHandle, JoinSet};
use uuid::Uuid;

use crate::contracts::{
    BatchItemResult, BatchResult, ExitPolicy, Jdk, LogSource, OpResult, Project,
    ProjectRuntimeState, RunRecord, RunStatus, Settings, StatusChangedEvent,
};

use super::registry::{PidRegistry, PolledDeath};
use super::{
    ProcessExit, ProcessOps, ProcessPipe, ProcessPresence, SpawnRequest, SpawnedProcess, Spawner,
};

#[async_trait]
pub trait ProcessCatalog: Send + Sync {
    async fn get_project(&self, project_id: &str) -> Option<Project>;
    async fn get_jdk(&self, jdk_id: &str) -> Option<Jdk>;
    async fn settings(&self) -> Settings;
    async fn list_projects(&self) -> Vec<Project>;
}

pub type StatusBroadcaster = Arc<dyn Fn(StatusChangedEvent) + Send + Sync>;

/// Process-to-log handoff. The hook can synchronously take each pipe and spawn its reader.
/// Pipes left in the event are drained by ProcessManager after the callback returns or panics.
pub struct RunStartedEvent {
    pub project_id: String,
    pub run_id: String,
    pub log_source: LogSource,
    pub stdout: Option<ProcessPipe>,
    pub stderr: Option<ProcessPipe>,
}

pub type RunStartedHook = Arc<dyn Fn(&mut RunStartedEvent) + Send + Sync>;

#[derive(Clone)]
pub struct ProcessManagerOptions {
    pub batch_stagger: Duration,
    pub stop_timeout: Duration,
    pub broadcaster: Option<StatusBroadcaster>,
    pub run_started_hook: Option<RunStartedHook>,
}

impl Default for ProcessManagerOptions {
    fn default() -> Self {
        Self {
            batch_stagger: Duration::from_millis(500),
            stop_timeout: Duration::from_millis(8_000),
            broadcaster: None,
            run_started_hook: None,
        }
    }
}

#[derive(Debug, Clone)]
struct RuntimeEntry {
    status: RunStatus,
    pid: Option<u32>,
    start_time: Option<u64>,
    exit_code: Option<i32>,
    note: Option<String>,
    run_id: Option<String>,
    generation: u64,
    handled: bool,
    stopping: bool,
}

impl RuntimeEntry {
    fn public_state(&self) -> ProjectRuntimeState {
        ProjectRuntimeState {
            status: self.status,
            pid: self.pid,
            start_time: self.start_time,
            uptime_ms: (self.status == RunStatus::Running)
                .then(|| self.start_time.map(|start| now_ms().saturating_sub(start)))
                .flatten(),
            exit_code: self.exit_code,
            note: self.note.clone(),
        }
    }
}

struct PollingTask {
    stop: watch::Sender<bool>,
    join: JoinHandle<()>,
}

struct ManagerInner {
    catalog: Arc<dyn ProcessCatalog>,
    ops: Arc<dyn ProcessOps>,
    spawner: Arc<dyn Spawner>,
    registry: Arc<PidRegistry>,
    runtime: Mutex<BTreeMap<String, RuntimeEntry>>,
    project_locks: Mutex<BTreeMap<String, Arc<AsyncMutex<()>>>>,
    generation: AtomicU64,
    exit_initiated: AtomicBool,
    options: ProcessManagerOptions,
    polling: AsyncMutex<Option<PollingTask>>,
}

impl ManagerInner {
    fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn project_lock(&self, project_id: &str) -> Arc<AsyncMutex<()>> {
        self.project_locks
            .lock()
            .unwrap()
            .entry(project_id.to_owned())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn state(&self, project_id: &str) -> Option<ProjectRuntimeState> {
        self.runtime
            .lock()
            .unwrap()
            .get(project_id)
            .map(RuntimeEntry::public_state)
    }

    fn broadcast(&self, project_id: &str) {
        let Some(broadcaster) = &self.options.broadcaster else {
            return;
        };
        let Some(state) = self.state(project_id) else {
            return;
        };
        broadcaster(StatusChangedEvent {
            project_id: project_id.to_owned(),
            status: state.status,
            pid: state.pid,
            exit_code: state.exit_code,
            start_time: state.start_time,
            note: state.note,
        });
    }

    fn report_registry_error(&self, operation: &str, project_id: &str, error: &io::Error) {
        eprintln!(
            "[process-registry] operation={operation} projectId={project_id} path={} kind={:?} error={error}",
            self.registry.runs_file().display(),
            error.kind()
        );
    }

    async fn do_start(self: &Arc<Self>, project_id: &str) -> OpResult {
        if self.exit_initiated.load(Ordering::SeqCst) {
            return failure("应用退出已开始，拒绝新的启动请求".to_owned());
        }
        let Some(project) = self.catalog.get_project(project_id).await else {
            return failure(format!("项目不存在：{project_id}"));
        };

        if let Some(current) = self.runtime.lock().unwrap().get(project_id).cloned() {
            if matches!(current.status, RunStatus::Running | RunStatus::Starting) {
                return OpResult {
                    ok: true,
                    pid: current.pid,
                    status: Some(current.status),
                    duration_ms: None,
                    error: None,
                    note: None,
                };
            }
        }

        let Some(jdk) = self.catalog.get_jdk(&project.jdk_id).await else {
            return failure(format!(
                "项目「{}」绑定的 JDK 已不存在（jdkId={}）。请编辑项目重新选择 JDK，或到 JDK 页重新添加",
                project.name, project.jdk_id
            ));
        };
        let java_exe = Path::new(&jdk.home_path).join("bin").join("java.exe");
        if !is_file(&java_exe).await {
            return failure(format!(
                "JDK 路径无效：找不到 {}（JDK「{}」的安装目录可能已被移动或删除）。请到 JDK 页修正该 JDK 路径，或为项目改绑其他 JDK",
                java_exe.display(),
                jdk.name
            ));
        }
        let jar_path = PathBuf::from(&project.jar_path);
        if !is_file(&jar_path).await {
            return failure(format!(
                "jar 文件不存在：{}。文件可能已被移动或删除——请编辑项目「{}」重新选择 jar 路径",
                project.jar_path, project.name
            ));
        }

        let args = project
            .jvm_args
            .iter()
            .cloned()
            .chain(["-jar".to_owned(), project.jar_path.clone()])
            .chain(project.program_args.iter().cloned())
            .collect();
        let cwd = jar_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        env.insert("JAVA_HOME".to_owned(), jdk.home_path.clone());
        env.extend(project.env_vars.clone());
        let request = SpawnRequest {
            program: java_exe,
            args,
            cwd,
            env,
            detached: true,
            windows_hide: true,
        };

        let mut child = match self.spawner.spawn(request).await {
            Ok(child) => child,
            Err(error) => return failure(format!("启动失败（spawn 异常）：{error}")),
        };
        let Some(pid) = child.pid() else {
            return failure("启动失败：spawn 未返回 pid，请确认 java.exe 有效".to_owned());
        };
        let stdout = child.take_stdout();
        let stderr = child.take_stderr();

        let generation = self.next_generation();
        let run_id = make_run_id();
        let start_time = now_ms();
        let log_source = if project.log_file_path.is_some() {
            LogSource::File
        } else {
            LogSource::Stdout
        };
        let entry = RuntimeEntry {
            status: RunStatus::Starting,
            pid: Some(pid),
            start_time: Some(start_time),
            exit_code: None,
            note: None,
            run_id: Some(run_id.clone()),
            generation,
            handled: true,
            stopping: false,
        };
        self.runtime
            .lock()
            .unwrap()
            .insert(project_id.to_owned(), entry);

        let waiter = self.clone();
        let waited_project = project_id.to_owned();
        tokio::spawn(async move {
            let result = child.wait().await;
            waiter
                .finish_handled(&waited_project, generation, result)
                .await;
        });

        let grace = self.catalog.settings().await.startup_grace_seconds;
        let grace_inner = self.clone();
        let grace_project = project_id.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(u64::from(grace))).await;
            let changed = {
                let mut runtime = grace_inner.runtime.lock().unwrap();
                let Some(entry) = runtime.get_mut(&grace_project) else {
                    return;
                };
                if entry.generation != generation || entry.status != RunStatus::Starting {
                    return;
                }
                entry.status = RunStatus::Running;
                true
            };
            if changed {
                grace_inner.broadcast(&grace_project);
            }
        });

        let mut run_started = RunStartedEvent {
            project_id: project_id.to_owned(),
            run_id: run_id.clone(),
            log_source,
            stdout,
            stderr,
        };
        if let Some(hook) = &self.options.run_started_hook {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                hook(&mut run_started);
            }));
            if result.is_err() {
                eprintln!(
                    "[process-run-started] projectId={project_id} runId={run_id} hook panicked; draining remaining pipes"
                );
            }
        }
        drain_pipe(run_started.stdout.take());
        drain_pipe(run_started.stderr.take());

        // Persistence failure is non-fatal: listeners are already attached and the detached
        // process remains observable for this manager's lifetime.
        if let Err(error) = self
            .registry
            .upsert(RunRecord {
                project_id: project_id.to_owned(),
                pid,
                start_time,
                log_source,
                run_id: Some(run_id),
            })
            .await
        {
            self.report_registry_error("upsert-after-start", project_id, &error);
        }

        // A very short-lived child can finish while upsert awaits the registry lock. Re-check
        // so that a late upsert cannot resurrect a record already removed by its exit event.
        let finished = self
            .runtime
            .lock()
            .unwrap()
            .get(project_id)
            .is_some_and(|entry| {
                entry.generation == generation
                    && matches!(entry.status, RunStatus::Stopped | RunStatus::AbnormalExit)
            });
        if finished {
            if let Err(error) = self.registry.remove(project_id).await {
                self.report_registry_error("remove", project_id, &error);
            }
        }

        self.broadcast(project_id);
        let latest_status = self
            .runtime
            .lock()
            .unwrap()
            .get(project_id)
            .filter(|entry| entry.generation == generation)
            .map(|entry| entry.status)
            .unwrap_or(RunStatus::Starting);
        OpResult {
            ok: true,
            pid: Some(pid),
            status: Some(latest_status),
            duration_ms: None,
            error: None,
            note: None,
        }
    }

    async fn finish_handled(
        self: &Arc<Self>,
        project_id: &str,
        generation: u64,
        result: io::Result<ProcessExit>,
    ) {
        let changed = {
            let mut runtime = self.runtime.lock().unwrap();
            let Some(entry) = runtime.get_mut(project_id) else {
                return;
            };
            if entry.generation != generation
                || matches!(entry.status, RunStatus::Stopped | RunStatus::AbnormalExit)
            {
                return;
            }
            entry.exit_code = None;
            entry.note = None;
            match result {
                _ if entry.stopping => entry.status = RunStatus::Stopped,
                Ok(ProcessExit { code: Some(0) }) => entry.status = RunStatus::Stopped,
                Ok(ProcessExit { code }) => {
                    entry.status = RunStatus::AbnormalExit;
                    entry.exit_code = code;
                    if code.is_none() {
                        entry.note = Some("进程被信号终止，退出码不可得".to_owned());
                    }
                }
                Err(error) => {
                    entry.status = RunStatus::AbnormalExit;
                    entry.note = Some(format!("进程错误：{error}"));
                }
            }
            true
        };
        if changed {
            if let Err(error) = self.registry.remove(project_id).await {
                self.report_registry_error("remove", project_id, &error);
            }
            self.broadcast(project_id);
        }
    }

    async fn do_stop(self: &Arc<Self>, project_id: &str, timeout: Option<Duration>) -> OpResult {
        let Some(snapshot) = self.runtime.lock().unwrap().get(project_id).cloned() else {
            return stopped_idempotently();
        };
        if matches!(
            snapshot.status,
            RunStatus::Stopped | RunStatus::AbnormalExit
        ) {
            return stopped_idempotently();
        }
        let Some(pid) = snapshot.pid else {
            if let Err(error) = self.registry.remove(project_id).await {
                self.report_registry_error("remove-without-pid", project_id, &error);
            }
            return stopped_idempotently();
        };

        if let Some(entry) = self.runtime.lock().unwrap().get_mut(project_id) {
            if entry.generation == snapshot.generation {
                entry.stopping = true;
            }
        }
        let started = std::time::Instant::now();
        let kill = self
            .ops
            .kill_tree(pid, timeout.unwrap_or(self.options.stop_timeout))
            .await;
        if !kill.ok {
            if let Some(entry) = self.runtime.lock().unwrap().get_mut(project_id) {
                if entry.generation == snapshot.generation
                    && !matches!(entry.status, RunStatus::Stopped | RunStatus::AbnormalExit)
                {
                    entry.stopping = false;
                }
            }
            return OpResult {
                ok: false,
                pid: None,
                status: None,
                duration_ms: Some(kill.duration_ms),
                error: kill.error.or_else(|| Some("停止失败".to_owned())),
                note: kill.degraded_reason,
            };
        }

        let note = kill.degraded.then(|| {
            kill.degraded_reason
                .clone()
                .unwrap_or_else(|| "WMI 子进程枚举不可用，仅终止主进程".to_owned())
        });
        {
            let mut runtime = self.runtime.lock().unwrap();
            if let Some(entry) = runtime.get_mut(project_id) {
                if entry.generation == snapshot.generation {
                    entry.status = RunStatus::Stopped;
                    entry.exit_code = None;
                    entry.note = note.clone();
                }
            }
        }
        if let Err(error) = self.registry.remove(project_id).await {
            self.report_registry_error("remove", project_id, &error);
        }
        self.broadcast(project_id);
        OpResult {
            ok: true,
            pid: None,
            status: None,
            duration_ms: Some(elapsed_ms(started)),
            error: None,
            note,
        }
    }

    async fn apply_polled_deaths(&self, deaths: Vec<PolledDeath>) {
        for death in deaths {
            let project_id = death.record.project_id;
            let changed = {
                let mut runtime = self.runtime.lock().unwrap();
                let Some(entry) = runtime.get_mut(&project_id) else {
                    continue;
                };
                if entry.handled
                    || entry.run_id != death.record.run_id
                    || !matches!(entry.status, RunStatus::Running | RunStatus::Starting)
                {
                    continue;
                }
                entry.status = RunStatus::Stopped;
                entry.exit_code = None;
                entry.note = Some("外部退出，退出码未知".to_owned());
                true
            };
            if changed {
                self.broadcast(&project_id);
            }
        }
    }

    async fn stop_polling(&self) {
        let task = self.polling.lock().await.take();
        if let Some(task) = task {
            let _ = task.stop.send(true);
            let _ = task.join.await;
        }
    }
}

#[derive(Clone)]
pub struct ProcessManager {
    inner: Arc<ManagerInner>,
}

impl ProcessManager {
    pub fn new(
        catalog: Arc<dyn ProcessCatalog>,
        ops: Arc<dyn ProcessOps>,
        spawner: Arc<dyn Spawner>,
        runs_file: impl Into<PathBuf>,
    ) -> Self {
        Self::with_options(
            catalog,
            ops,
            spawner,
            runs_file,
            ProcessManagerOptions::default(),
        )
    }

    pub fn with_options(
        catalog: Arc<dyn ProcessCatalog>,
        ops: Arc<dyn ProcessOps>,
        spawner: Arc<dyn Spawner>,
        runs_file: impl Into<PathBuf>,
        options: ProcessManagerOptions,
    ) -> Self {
        Self {
            inner: Arc::new(ManagerInner {
                catalog,
                ops,
                spawner,
                registry: Arc::new(PidRegistry::new(runs_file)),
                runtime: Mutex::new(BTreeMap::new()),
                project_locks: Mutex::new(BTreeMap::new()),
                generation: AtomicU64::new(0),
                exit_initiated: AtomicBool::new(false),
                options,
                polling: AsyncMutex::new(None),
            }),
        }
    }

    pub fn registry(&self) -> Arc<PidRegistry> {
        self.inner.registry.clone()
    }

    pub fn get_runtime_state(&self, project_id: &str) -> Option<ProjectRuntimeState> {
        self.inner.state(project_id)
    }

    pub fn list_runtime_states(&self) -> Vec<(String, ProjectRuntimeState)> {
        self.inner
            .runtime
            .lock()
            .unwrap()
            .iter()
            .map(|(id, entry)| (id.clone(), entry.public_state()))
            .collect()
    }

    pub fn current_run_id(&self, project_id: &str) -> Option<String> {
        self.inner
            .runtime
            .lock()
            .unwrap()
            .get(project_id)
            .and_then(|entry| entry.run_id.clone())
    }

    pub async fn initialize(&self) -> io::Result<()> {
        let known: std::collections::HashSet<_> = self
            .inner
            .catalog
            .list_projects()
            .await
            .into_iter()
            .map(|project| project.id)
            .collect();
        let results = self
            .inner
            .registry
            .reidentify(self.inner.ops.as_ref())
            .await?;
        for result in results {
            let project_id = result.record.project_id;
            if !known.contains(&project_id) {
                self.inner.registry.remove(&project_id).await?;
                continue;
            }
            let generation = self.inner.next_generation();
            let alive = result.presence != ProcessPresence::Dead;
            let entry = RuntimeEntry {
                status: if alive {
                    RunStatus::Running
                } else {
                    RunStatus::Stopped
                },
                pid: Some(result.record.pid),
                start_time: Some(result.record.start_time),
                exit_code: None,
                note: Some(if alive {
                    if result.presence == ProcessPresence::Unknown {
                        "重识别（存活状态未完全验证）".to_owned()
                    } else {
                        "重识别".to_owned()
                    }
                } else {
                    "工具离线期间退出，退出码未知".to_owned()
                }),
                run_id: result.record.run_id,
                generation,
                handled: false,
                stopping: false,
            };
            self.inner
                .runtime
                .lock()
                .unwrap()
                .insert(project_id.clone(), entry);
            self.inner.broadcast(&project_id);
        }

        let mut polling = self.inner.polling.lock().await;
        if polling.is_none() {
            let (stop, mut stopped) = watch::channel(false);
            let inner = self.inner.clone();
            let join = tokio::spawn(async move {
                loop {
                    let seconds = inner
                        .catalog
                        .settings()
                        .await
                        .poll_interval_seconds
                        .clamp(5, 10);
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(u64::from(seconds))) => {
                            match inner.registry.poll_once(inner.ops.as_ref()).await {
                                Ok(deaths) => inner.apply_polled_deaths(deaths).await,
                                Err(error) => inner.report_registry_error("poll", "*", &error),
                            }
                        }
                        _ = stopped.changed() => break,
                    }
                }
            });
            *polling = Some(PollingTask { stop, join });
        }
        Ok(())
    }

    pub async fn poll_once(&self) -> io::Result<()> {
        let deaths = self
            .inner
            .registry
            .poll_once(self.inner.ops.as_ref())
            .await?;
        self.inner.apply_polled_deaths(deaths).await;
        Ok(())
    }

    /// Promote only the currently registered generation. A log line from an older run must
    /// never mark a replacement process as RUNNING.
    pub fn mark_running_for_run(&self, project_id: &str, run_id: &str) -> bool {
        let changed = {
            let mut runtime = self.inner.runtime.lock().unwrap();
            let Some(entry) = runtime.get_mut(project_id) else {
                return false;
            };
            if entry.status != RunStatus::Starting || entry.run_id.as_deref() != Some(run_id) {
                return false;
            }
            entry.status = RunStatus::Running;
            true
        };
        if changed {
            self.inner.broadcast(project_id);
        }
        changed
    }

    pub async fn start_project(&self, project_id: &str) -> OpResult {
        let lock = self.inner.project_lock(project_id);
        let _guard = lock.lock().await;
        self.inner.do_start(project_id).await
    }

    pub async fn stop_project(&self, project_id: &str, timeout: Option<Duration>) -> OpResult {
        let lock = self.inner.project_lock(project_id);
        let _guard = lock.lock().await;
        self.inner.do_stop(project_id, timeout).await
    }

    pub async fn restart_project(&self, project_id: &str, timeout: Option<Duration>) -> OpResult {
        let lock = self.inner.project_lock(project_id);
        let _guard = lock.lock().await;
        let stopped = self.inner.do_stop(project_id, timeout).await;
        if !stopped.ok {
            return stopped;
        }
        let mut started = self.inner.do_start(project_id).await;
        if started.note.is_none() {
            started.note = stopped.note;
        }
        started
    }

    pub async fn start_all_projects(&self) -> BatchResult {
        self.run_batch(true).await
    }

    pub async fn stop_all_projects(&self) -> BatchResult {
        self.run_batch(false).await
    }

    async fn run_batch(&self, start: bool) -> BatchResult {
        let ids: Vec<_> = self
            .inner
            .catalog
            .list_projects()
            .await
            .into_iter()
            .map(|project| project.id)
            .collect();
        let mut tasks = JoinSet::new();
        for (index, id) in ids.into_iter().enumerate() {
            let manager = self.clone();
            tasks.spawn(async move {
                if index > 0 && !manager.inner.options.batch_stagger.is_zero() {
                    tokio::time::sleep(manager.inner.options.batch_stagger * index as u32).await;
                }
                let result = if start {
                    manager.start_project(&id).await
                } else {
                    manager.stop_project(&id, None).await
                };
                BatchItemResult {
                    id,
                    ok: result.ok,
                    error: result.error,
                }
            });
        }
        let mut results = Vec::new();
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(item) => results.push(item),
                Err(error) => results.push(BatchItemResult {
                    id: "unknown".to_owned(),
                    ok: false,
                    error: Some(error.to_string()),
                }),
            }
        }
        results.sort_by(|left, right| left.id.cmp(&right.id));
        BatchResult { results }
    }

    pub async fn kill_all_for_exit(&self) -> Vec<String> {
        self.inner.exit_initiated.store(true, Ordering::SeqCst);
        let mut project_ids: std::collections::BTreeSet<String> = self
            .inner
            .catalog
            .list_projects()
            .await
            .into_iter()
            .map(|project| project.id)
            .collect();
        project_ids.extend(self.inner.runtime.lock().unwrap().keys().cloned());

        let mut tasks = JoinSet::new();
        for project_id in project_ids {
            let inner = self.inner.clone();
            tasks.spawn(async move {
                let lock = inner.project_lock(&project_id);
                let _guard = lock.lock().await;
                let snapshot = inner.runtime.lock().unwrap().get(&project_id).cloned();
                let snapshot = snapshot.filter(|entry| {
                    matches!(entry.status, RunStatus::Running | RunStatus::Starting)
                        && entry.pid.is_some()
                })?;

                let kill = inner
                    .ops
                    .kill_tree(snapshot.pid.unwrap(), inner.options.stop_timeout)
                    .await;
                if !kill.ok {
                    let current = {
                        let mut runtime = inner.runtime.lock().unwrap();
                        let Some(entry) = runtime.get_mut(&project_id) else {
                            return Some(project_id);
                        };
                        if entry.generation == snapshot.generation {
                            entry.note = Some(format!(
                                "退出时终止失败：{}",
                                kill.error.unwrap_or_else(|| "未知错误".to_owned())
                            ));
                            true
                        } else {
                            false
                        }
                    };
                    if current {
                        inner.broadcast(&project_id);
                    }
                    return Some(project_id);
                }

                let note = kill.degraded.then(|| {
                    kill.degraded_reason
                        .unwrap_or_else(|| "WMI 子进程枚举不可用，仅终止主进程".to_owned())
                });
                let current = {
                    let mut runtime = inner.runtime.lock().unwrap();
                    let Some(entry) = runtime.get_mut(&project_id) else {
                        return Some(project_id);
                    };
                    if entry.generation == snapshot.generation {
                        entry.status = RunStatus::Stopped;
                        entry.exit_code = None;
                        entry.note = note;
                        true
                    } else {
                        false
                    }
                };
                if current {
                    if let Err(error) = inner.registry.remove(&project_id).await {
                        inner.report_registry_error("remove-after-exit-kill", &project_id, &error);
                    }
                    inner.broadcast(&project_id);
                }
                Some(project_id)
            });
        }
        let mut attempted = Vec::new();
        while let Some(result) = tasks.join_next().await {
            if let Ok(Some(project_id)) = result {
                attempted.push(project_id);
            }
        }
        attempted.sort();
        attempted
    }

    pub async fn prepare_for_exit(&self) -> io::Result<()> {
        self.inner.exit_initiated.store(true, Ordering::SeqCst);
        self.inner.stop_polling().await;
        self.inner.registry.save().await
    }

    pub async fn prepare_exit(&self, policy: ExitPolicy) -> ExitOutcome {
        let attempted = if policy == ExitPolicy::StopAll {
            self.kill_all_for_exit().await
        } else {
            Vec::new()
        };
        let failed = if policy == ExitPolicy::StopAll {
            self.list_runtime_states()
                .into_iter()
                .filter(|(_, state)| {
                    state
                        .note
                        .as_deref()
                        .is_some_and(|note| note.starts_with("退出时终止失败"))
                })
                .map(|(id, _)| id)
                .collect()
        } else {
            Vec::new()
        };
        let prepare_error = match self.prepare_for_exit().await {
            Ok(()) => None,
            Err(error) => {
                self.inner
                    .report_registry_error("save-before-exit", "*", &error);
                Some(error.to_string())
            }
        };
        ExitOutcome {
            policy,
            attempted: attempted.len(),
            failed,
            prepare_error,
        }
    }
}

#[derive(Debug)]
pub struct ExitOutcome {
    pub policy: ExitPolicy,
    pub attempted: usize,
    pub failed: Vec<String>,
    /// Registry/polling preparation failure, retained for the application shutdown result.
    pub prepare_error: Option<String>,
}

pub struct RunSpawner;

impl RunSpawner {
    pub fn new() -> Self {
        Self
    }
}

impl Default for RunSpawner {
    fn default() -> Self {
        Self::new()
    }
}

struct TokioSpawnedProcess {
    child: Child,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
}

#[async_trait]
impl SpawnedProcess for TokioSpawnedProcess {
    fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    fn take_stdout(&mut self) -> Option<ProcessPipe> {
        self.stdout.take().map(|pipe| Box::new(pipe) as ProcessPipe)
    }

    fn take_stderr(&mut self) -> Option<ProcessPipe> {
        self.stderr.take().map(|pipe| Box::new(pipe) as ProcessPipe)
    }

    async fn wait(mut self: Box<Self>) -> io::Result<ProcessExit> {
        let status = self.child.wait().await?;
        Ok(ProcessExit {
            code: status.code(),
        })
    }
}

#[async_trait]
impl Spawner for RunSpawner {
    async fn spawn(&self, request: SpawnRequest) -> io::Result<Box<dyn SpawnedProcess>> {
        let mut command = Command::new(&request.program);
        command
            .args(&request.args)
            .current_dir(&request.cwd)
            .envs(&request.env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut flags = 0;
            if request.detached {
                flags |= DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
            }
            if request.windows_hide {
                flags |= CREATE_NO_WINDOW;
            }
            command.as_std_mut().creation_flags(flags);
        }
        #[cfg(unix)]
        if request.detached {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }

        let mut child = command.spawn()?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        Ok(Box::new(TokioSpawnedProcess {
            child,
            stdout,
            stderr,
        }))
    }
}

fn drain_pipe(pipe: Option<ProcessPipe>) {
    if let Some(mut pipe) = pipe {
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
        });
    }
}

async fn is_file(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file())
}

fn failure(error: String) -> OpResult {
    OpResult {
        ok: false,
        pid: None,
        status: None,
        duration_ms: None,
        error: Some(error),
        note: None,
    }
}

fn stopped_idempotently() -> OpResult {
    OpResult {
        ok: true,
        pid: None,
        status: None,
        duration_ms: Some(0),
        error: None,
        note: None,
    }
}

fn make_run_id() -> String {
    format!(
        "{}-{}",
        Local::now().format("%Y%m%d-%H%M%S"),
        &Uuid::new_v4().simple().to_string()[..8]
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn elapsed_ms(started: std::time::Instant) -> u64 {
    started.elapsed().as_millis() as u64
}
