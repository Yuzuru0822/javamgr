use std::any::Any;
use std::ffi::OsString;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::AppPaths;
use crate::contracts::{DiscoverySource, ExitPolicy, Jdk, Maven, Project, ProjectInput, Settings};
use crate::error::{AppError, AppResult, IpcErrorCode};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JdkInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub home_path: String,
    pub version: String,
    pub vendor: String,
    pub source: DiscoverySource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MavenInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub home_path: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_repo_path: Option<String>,
    pub source: DiscoverySource,
}

/// A None field is not patched; numeric log-retention fields are range checked.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SettingsPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_policy: Option<ExitPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub startup_grace_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poll_interval_seconds: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tail_initial_lines: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_max_file_mb: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_max_rotations: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_runs_to_keep: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_retention_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_max_total_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdout_log_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan_roots: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_to_tray: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_port: Option<u16>,
}

#[derive(Debug, Clone)]
struct State {
    projects: Vec<Project>,
    jdks: Vec<Jdk>,
    mavens: Vec<Maven>,
    settings: Settings,
}

#[derive(Clone, Copy)]
enum StoreFile {
    Projects,
    Jdks,
    Mavens,
    Settings,
}

type BoxedWriteResult = Box<dyn Any + Send>;
type WriteOperation = Box<dyn FnOnce(&State) -> AppResult<WriteOutcome> + Send + 'static>;

struct WriteOutcome {
    next: State,
    file: StoreFile,
    result: BoxedWriteResult,
}

struct WriteCommand {
    operation_name: &'static str,
    operation: WriteOperation,
    response: oneshot::Sender<AppResult<BoxedWriteResult>>,
}

enum WriterCommand {
    Write(WriteCommand),
    Shutdown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShutdownPhase {
    Open,
    Closing,
    Closed,
}

struct ActorState {
    phase: ShutdownPhase,
    handle: Option<JoinHandle<()>>,
}

/// A single writer actor serializes mutations; reads clone a committed watch snapshot.
pub struct ConfigStore {
    writer: mpsc::Sender<WriterCommand>,
    snapshot: watch::Receiver<Arc<State>>,
    actor: Mutex<ActorState>,
}

impl fmt::Debug for ConfigStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfigStore")
            .finish_non_exhaustive()
    }
}

impl ConfigStore {
    pub async fn init(paths: AppPaths) -> AppResult<Arc<Self>> {
        let projects = load_list(&paths.projects_file).await?;
        let jdks = load_list(&paths.jdks_file).await?;
        let mavens = load_list(&paths.mavens_file).await?;
        let settings = load_settings(&paths.settings_file).await?;
        let initial = Arc::new(State {
            projects,
            jdks,
            mavens,
            settings,
        });
        let (writer, commands) = mpsc::channel(32);
        let (snapshot_writer, snapshot) = watch::channel(Arc::clone(&initial));
        let actor = tokio::spawn(run_writer(paths, commands, snapshot_writer, initial));
        Ok(Arc::new(Self {
            writer,
            snapshot,
            actor: Mutex::new(ActorState {
                phase: ShutdownPhase::Open,
                handle: Some(actor),
            }),
        }))
    }

    async fn write<T, F>(&self, operation_name: &'static str, operation: F) -> AppResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&State) -> AppResult<(State, StoreFile, T)> + Send + 'static,
    {
        let (response, result) = oneshot::channel();
        self.writer
            .send(WriterCommand::Write(WriteCommand {
                operation_name,
                operation: Box::new(move |current| {
                    let (next, file, value) = operation(current)?;
                    Ok(WriteOutcome {
                        next,
                        file,
                        result: Box::new(value),
                    })
                }),
                response,
            }))
            .await
            .map_err(|_| internal("config writer is unavailable"))?;
        let result = result
            .await
            .map_err(|_| internal("config writer stopped"))??;
        result
            .downcast::<T>()
            .map(|value| *value)
            .map_err(|_| internal("config writer returned an unexpected result type"))
    }

    /// Close the shared queue once, drain accepted commands, and wait for actor exit.
    /// Cancelling a caller cannot lose the Closing state: every Arc retry waits
    /// the same retained JoinHandle instead of sending another control command.
    pub async fn shutdown(&self) -> AppResult<()> {
        let mut actor = self.actor.lock().await;
        if actor.phase == ShutdownPhase::Closed {
            return Ok(());
        }
        if actor.phase == ShutdownPhase::Open {
            match self.writer.reserve().await {
                Ok(permit) => {
                    // Permit::send is synchronous. No cancellation point exists
                    // between queueing the command and recording Closing.
                    permit.send(WriterCommand::Shutdown);
                }
                Err(_) => {
                    // A closed channel still requires waiting for the actor;
                    // reserve errors must not bypass the retained JoinHandle.
                }
            }
            actor.phase = ShutdownPhase::Closing;
        }
        let result = match actor.handle.as_mut() {
            Some(handle) => handle.await,
            None => {
                actor.phase = ShutdownPhase::Closed;
                return Ok(());
            }
        };
        actor.handle.take();
        actor.phase = ShutdownPhase::Closed;
        result.map_err(|error| internal(format!("config writer failed during shutdown: {error}")))
    }

    /// Committed, lock-free read snapshots for synchronous service adapters.
    /// The watch receiver never waits for the filesystem writer actor.
    pub fn projects_snapshot(&self) -> Vec<Project> {
        self.snapshot.borrow().projects.clone()
    }

    pub fn project_snapshot(&self, project_id: &str) -> Option<Project> {
        self.snapshot
            .borrow()
            .projects
            .iter()
            .find(|project| project.id == project_id)
            .cloned()
    }

    pub fn jdks_snapshot(&self) -> Vec<Jdk> {
        self.snapshot.borrow().jdks.clone()
    }

    pub fn jdk_snapshot(&self, jdk_id: &str) -> Option<Jdk> {
        self.snapshot
            .borrow()
            .jdks
            .iter()
            .find(|jdk| jdk.id == jdk_id)
            .cloned()
    }

    pub fn mavens_snapshot(&self) -> Vec<Maven> {
        self.snapshot.borrow().mavens.clone()
    }

    pub fn maven_snapshot(&self, maven_id: &str) -> Option<Maven> {
        self.snapshot
            .borrow()
            .mavens
            .iter()
            .find(|maven| maven.id == maven_id)
            .cloned()
    }

    pub fn settings_snapshot(&self) -> Settings {
        self.snapshot.borrow().settings.clone()
    }

    pub async fn list_projects(&self) -> Vec<Project> {
        self.snapshot.borrow().projects.clone()
    }

    pub async fn create_project(&self, input: ProjectInput) -> AppResult<Project> {
        let project = project_from_input(Uuid::new_v4().to_string(), input);
        self.write("create_project", move |current| {
            let mut next = current.clone();
            next.projects.push(project.clone());
            Ok((next, StoreFile::Projects, project))
        })
        .await
    }

    pub async fn update_project(&self, input: ProjectInput) -> AppResult<Project> {
        let id = input.id.clone().ok_or_else(|| AppError {
            code: IpcErrorCode::ValidationError,
            message: "更新项目时必须提供 id".to_owned(),
            details: None,
        })?;
        let updated = project_from_input(id.clone(), input);
        self.write("update_project", move |current| {
            let Some(index) = current.projects.iter().position(|project| project.id == id) else {
                return Err(not_found(format!("项目不存在：{id}")));
            };
            let mut next = current.clone();
            next.projects[index] = updated.clone();
            Ok((next, StoreFile::Projects, updated))
        })
        .await
    }

    pub async fn delete_project(&self, id: &str) -> AppResult<Project> {
        let id = id.to_owned();
        self.write("delete_project", move |current| {
            let Some(index) = current.projects.iter().position(|project| project.id == id) else {
                return Err(not_found(format!("项目不存在：{id}")));
            };
            let removed = current.projects[index].clone();
            let mut next = current.clone();
            next.projects.remove(index);
            Ok((next, StoreFile::Projects, removed))
        })
        .await
    }

    pub async fn list_jdks(&self) -> Vec<Jdk> {
        self.snapshot.borrow().jdks.clone()
    }

    pub async fn add_jdk(&self, input: JdkInput) -> AppResult<Jdk> {
        let jdk = Jdk {
            id: input.id.unwrap_or_else(|| Uuid::new_v4().to_string()),
            name: input.name,
            home_path: input.home_path,
            version: input.version,
            vendor: input.vendor,
            source: input.source,
        };
        self.write("add_jdk", move |current| {
            let mut next = current.clone();
            next.jdks.push(jdk.clone());
            Ok((next, StoreFile::Jdks, jdk))
        })
        .await
    }

    pub async fn update_jdk(&self, jdk: Jdk) -> AppResult<Jdk> {
        self.write("update_jdk", move |current| {
            let Some(index) = current.jdks.iter().position(|item| item.id == jdk.id) else {
                return Err(not_found(format!("JDK 不存在：{}", jdk.id)));
            };
            let mut next = current.clone();
            next.jdks[index] = jdk.clone();
            Ok((next, StoreFile::Jdks, jdk))
        })
        .await
    }

    pub async fn replace_jdks(&self, jdks: Vec<Jdk>) -> AppResult<Vec<Jdk>> {
        self.write("replace_jdks", move |current| {
            let mut next = current.clone();
            next.jdks = jdks.clone();
            Ok((next, StoreFile::Jdks, jdks))
        })
        .await
    }

    pub async fn remove_jdk(&self, id: &str) -> AppResult<Jdk> {
        let id = id.to_owned();
        self.write("remove_jdk", move |current| {
            let Some(index) = current.jdks.iter().position(|jdk| jdk.id == id) else {
                return Err(not_found(format!("JDK 不存在：{id}")));
            };
            let target = current.jdks[index].clone();
            let referrers: Vec<&str> = current
                .projects
                .iter()
                .filter(|project| project.jdk_id == id)
                .map(|project| project.name.as_str())
                .collect();
            if !referrers.is_empty() {
                return Err(AppError {
                    code: IpcErrorCode::Conflict,
                    message: format!(
                        "JDK「{}」正被 {} 个项目引用：{}；请先删除这些项目或改绑其他 JDK",
                        target.name,
                        referrers.len(),
                        referrers.join("、")
                    ),
                    details: None,
                });
            }
            let mut next = current.clone();
            next.jdks.remove(index);
            Ok((next, StoreFile::Jdks, target))
        })
        .await
    }

    pub async fn list_mavens(&self) -> Vec<Maven> {
        self.snapshot.borrow().mavens.clone()
    }

    pub async fn add_maven(&self, input: MavenInput) -> AppResult<Maven> {
        let maven = Maven {
            id: input.id.unwrap_or_else(|| Uuid::new_v4().to_string()),
            name: input.name,
            home_path: input.home_path,
            version: input.version,
            settings_path: input.settings_path,
            local_repo_path: input.local_repo_path,
            source: input.source,
        };
        self.write("add_maven", move |current| {
            let mut next = current.clone();
            next.mavens.push(maven.clone());
            Ok((next, StoreFile::Mavens, maven))
        })
        .await
    }

    pub async fn update_maven(&self, maven: Maven) -> AppResult<Maven> {
        self.write("update_maven", move |current| {
            let Some(index) = current.mavens.iter().position(|item| item.id == maven.id) else {
                return Err(not_found(format!("Maven 不存在：{}", maven.id)));
            };
            let mut next = current.clone();
            next.mavens[index] = maven.clone();
            Ok((next, StoreFile::Mavens, maven))
        })
        .await
    }

    pub async fn replace_mavens(&self, mavens: Vec<Maven>) -> AppResult<Vec<Maven>> {
        self.write("replace_mavens", move |current| {
            let mut next = current.clone();
            next.mavens = mavens.clone();
            Ok((next, StoreFile::Mavens, mavens))
        })
        .await
    }

    pub async fn remove_maven(&self, id: &str) -> AppResult<Maven> {
        let id = id.to_owned();
        self.write("remove_maven", move |current| {
            let Some(index) = current.mavens.iter().position(|maven| maven.id == id) else {
                return Err(not_found(format!("Maven 不存在：{id}")));
            };
            let target = current.mavens[index].clone();
            let referrers: Vec<&str> = current
                .projects
                .iter()
                .filter(|project| project.maven_id.as_deref() == Some(id.as_str()))
                .map(|project| project.name.as_str())
                .collect();
            if !referrers.is_empty() {
                return Err(AppError {
                    code: IpcErrorCode::Conflict,
                    message: format!(
                        "Maven「{}」正被 {} 个项目引用：{}；请先在这些项目的构建配置中改绑或清除 Maven",
                        target.name,
                        referrers.len(),
                        referrers.join("、")
                    ),
                    details: None,
                });
            }
            let mut next = current.clone();
            next.mavens.remove(index);
            Ok((next, StoreFile::Mavens, target))
        })
        .await
    }

    pub async fn get_settings(&self) -> Settings {
        self.snapshot.borrow().settings.clone()
    }

    pub async fn set_settings(&self, patch: SettingsPatch) -> AppResult<Settings> {
        self.write("set_settings", move |current| {
            let mut settings = current.settings.clone();
            macro_rules! apply_patch {
                ($($field:ident),+ $(,)?) => {
                    $(if let Some(value) = patch.$field {
                        settings.$field = value;
                    })+
                };
            }
            apply_patch!(
                mcp_enabled,
                mcp_port,
                exit_policy,
                startup_grace_seconds,
                poll_interval_seconds,
                tail_initial_lines,
                log_max_file_mb,
                log_max_rotations,
                log_runs_to_keep,
                log_retention_days,
                log_max_total_mb,
                stdout_log_dir,
                scan_roots,
                close_to_tray,
                web_enabled,
                web_port,
            );
            sanitize_log_ranges(&mut settings);
            let mut next = current.clone();
            next.settings = settings.clone();
            Ok((next, StoreFile::Settings, settings))
        })
        .await
    }
}

async fn run_writer(
    paths: AppPaths,
    mut commands: mpsc::Receiver<WriterCommand>,
    snapshot: watch::Sender<Arc<State>>,
    mut current: Arc<State>,
) {
    while let Some(command) = commands.recv().await {
        let command = match command {
            WriterCommand::Write(command) => command,
            WriterCommand::Shutdown => {
                // Closing the receiver side closes the shared channel for all
                // Arc holders. recv() still yields every already-accepted item.
                commands.close();
                continue;
            }
        };
        let WriteCommand {
            operation_name,
            operation,
            response,
        } = command;
        let outcome = operation(current.as_ref());
        let result = match outcome {
            Ok(WriteOutcome { next, file, result }) => {
                let persisted = match file {
                    StoreFile::Projects => persist(&paths.projects_file, &next.projects).await,
                    StoreFile::Jdks => persist(&paths.jdks_file, &next.jdks).await,
                    StoreFile::Mavens => persist(&paths.mavens_file, &next.mavens).await,
                    StoreFile::Settings => persist(&paths.settings_file, &next.settings).await,
                };
                match persisted {
                    Ok(()) => {
                        current = Arc::new(next);
                        snapshot.send_replace(Arc::clone(&current));
                        Ok(result)
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        // A dropped caller must not cancel the accepted mutation. If it also
        // hides an error, retain a diagnostic instead of losing both pieces.
        if let Err(Err(error)) = response.send(result) {
            eprintln!(
                "[config-store] 写操作 {operation_name} 失败且调用方已丢弃：code={:?}, message={error}",
                error.code
            );
        }
    }
}

fn project_from_input(id: String, input: ProjectInput) -> Project {
    Project {
        id,
        name: input.name,
        jar_path: input.jar_path,
        jdk_id: input.jdk_id,
        jvm_args: input.jvm_args,
        program_args: input.program_args,
        env_vars: input.env_vars,
        log_file_path: input.log_file_path,
        encoding_override: input.encoding_override,
        maven_id: input.maven_id,
        build_command: input.build_command,
        build_dir: input.build_dir,
    }
}

fn not_found(message: String) -> AppError {
    AppError {
        code: IpcErrorCode::NotFound,
        message,
        details: None,
    }
}

fn internal(message: impl Into<String>) -> AppError {
    AppError {
        code: IpcErrorCode::Internal,
        message: message.into(),
        details: None,
    }
}

async fn read_optional(file: &Path) -> AppResult<Option<String>> {
    match tokio::fs::read(file).await {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(internal(format!(
            "failed to read {}: {error}",
            file.display()
        ))),
    }
}

async fn load_list<T>(file: &Path) -> AppResult<Vec<T>>
where
    T: DeserializeOwned + Serialize,
{
    match read_optional(file).await? {
        None => {
            let default = Vec::new();
            persist(file, &default).await?;
            Ok(default)
        }
        Some(text) => match serde_json::from_str::<Vec<T>>(&text) {
            Ok(value) => Ok(value),
            Err(_) => recover_corrupt(file, Vec::new()).await,
        },
    }
}

async fn load_settings(file: &Path) -> AppResult<Settings> {
    match read_optional(file).await? {
        None => {
            let default = Settings::default();
            persist(file, &default).await?;
            Ok(default)
        }
        Some(text) => match parse_settings(&text) {
            Ok(value) => Ok(value),
            Err(()) => recover_corrupt(file, Settings::default()).await,
        },
    }
}

async fn recover_corrupt<T>(file: &Path, default: T) -> AppResult<T>
where
    T: Serialize,
{
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let backup = with_suffix(file, &format!(".corrupt-{timestamp}"));
    // Preserve legacy startup behavior: a backup failure is non-fatal; the atomic
    // default write below still replaces the unreadable active file.
    if let Err(error) = rename_with_retry(file, &backup).await {
        eprintln!(
            "[config-store] 损坏文件备份失败（{} → {}）：{}",
            file.display(),
            backup.display(),
            error
        );
    }
    persist(file, &default).await?;
    Ok(default)
}

fn parse_settings(text: &str) -> Result<Settings, ()> {
    let mut raw: Value = serde_json::from_str(text).map_err(|_| ())?;
    let object = raw.as_object_mut().ok_or(())?;
    let defaults = Settings::default();
    let ranges: [(&str, f64, f64, Value); 5] = [
        ("logMaxFileMb", 1.0, 1024.0, json!(defaults.log_max_file_mb)),
        (
            "logMaxRotations",
            1.0,
            10.0,
            json!(defaults.log_max_rotations),
        ),
        (
            "logRunsToKeep",
            1.0,
            100.0,
            json!(defaults.log_runs_to_keep),
        ),
        (
            "logRetentionDays",
            1.0,
            365.0,
            json!(defaults.log_retention_days),
        ),
        (
            "logMaxTotalMb",
            1.0,
            1_048_576.0,
            json!(defaults.log_max_total_mb),
        ),
    ];
    for (key, min, max, fallback) in ranges {
        let Some(value) = object.get(key) else {
            continue;
        };
        // Wrong JSON types are corruption, not range fallbacks. Numeric values
        // outside the accepted integer range fall back independently.
        if !value.is_number() {
            continue;
        }
        let valid = value.as_f64().is_some_and(|number| {
            number.is_finite() && number.fract() == 0.0 && number >= min && number <= max
        });
        if !valid {
            object.insert(key.to_owned(), fallback);
        }
    }
    serde_json::from_value(raw).map_err(|_| ())
}

fn sanitize_log_ranges(settings: &mut Settings) {
    let defaults = Settings::default();
    if !(1..=1024).contains(&settings.log_max_file_mb) {
        settings.log_max_file_mb = defaults.log_max_file_mb;
    }
    if !(1..=10).contains(&settings.log_max_rotations) {
        settings.log_max_rotations = defaults.log_max_rotations;
    }
    if !(1..=100).contains(&settings.log_runs_to_keep) {
        settings.log_runs_to_keep = defaults.log_runs_to_keep;
    }
    if !(1..=365).contains(&settings.log_retention_days) {
        settings.log_retention_days = defaults.log_retention_days;
    }
    if !(1..=1_048_576).contains(&settings.log_max_total_mb) {
        settings.log_max_total_mb = defaults.log_max_total_mb;
    }
}

fn with_suffix(file: &Path, suffix: &str) -> PathBuf {
    let mut value: OsString = file.as_os_str().to_owned();
    value.push(suffix);
    PathBuf::from(value)
}

async fn persist<T>(file: &Path, value: &T) -> AppResult<()>
where
    T: Serialize + ?Sized,
{
    let parent = file
        .parent()
        .ok_or_else(|| internal(format!("config file has no parent: {}", file.display())))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|error| internal(format!("failed to create {}: {error}", parent.display())))?;
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| internal(format!("failed to serialize {}: {error}", file.display())))?;
    let temp = with_suffix(file, ".tmp");
    tokio::fs::write(&temp, format!("{text}\n"))
        .await
        .map_err(|error| internal(format!("failed to write {}: {error}", temp.display())))?;
    rename_with_retry(&temp, file).await
}

async fn rename_with_retry(source: &Path, destination: &Path) -> AppResult<()> {
    let retry_delays = [20, 40, 80, 160];
    for attempt in 0..=retry_delays.len() {
        match tokio::fs::rename(source, destination).await {
            Ok(()) => return Ok(()),
            Err(error) if attempt < retry_delays.len() && is_retryable_rename_error(&error) => {
                tokio::time::sleep(Duration::from_millis(retry_delays[attempt])).await;
            }
            Err(error) => {
                return Err(internal(format!(
                    "failed to rename {} to {}: {error}",
                    source.display(),
                    destination.display()
                )));
            }
        }
    }
    unreachable!("rename retry loop always returns")
}

fn is_retryable_rename_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::PermissionDenied | ErrorKind::WouldBlock | ErrorKind::ResourceBusy
    ) || matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::contracts::EncodingOverride;

    #[test]
    fn project_conversion_owns_all_collections_and_optional_fields() {
        let input = ProjectInput {
            id: Some("ignored".to_owned()),
            name: "demo".to_owned(),
            jar_path: "demo.jar".to_owned(),
            jdk_id: "jdk".to_owned(),
            jvm_args: vec!["-Xmx1g".to_owned()],
            program_args: vec![],
            env_vars: HashMap::from([("A".to_owned(), "B".to_owned())]),
            log_file_path: None,
            encoding_override: Some(EncodingOverride::Utf8),
            maven_id: None,
            build_command: None,
            build_dir: None,
        };
        let project = project_from_input("actual".to_owned(), input);
        assert_eq!(project.id, "actual");
        assert_eq!(project.encoding_override, Some(EncodingOverride::Utf8));
    }

    #[test]
    fn windows_sharing_and_lock_errors_are_retryable() {
        assert!(is_retryable_rename_error(
            &std::io::Error::from_raw_os_error(32)
        ));
        assert!(is_retryable_rename_error(
            &std::io::Error::from_raw_os_error(33)
        ));
        assert!(!is_retryable_rename_error(
            &std::io::Error::from_raw_os_error(2)
        ));
    }

    async fn queue_settings_write(
        store: &ConfigStore,
        operation_name: &'static str,
        update_mcp: bool,
        value: u16,
    ) -> oneshot::Receiver<AppResult<BoxedWriteResult>> {
        let (response, result) = oneshot::channel();
        store
            .writer
            .send(WriterCommand::Write(WriteCommand {
                operation_name,
                operation: Box::new(move |current| {
                    let mut next = current.clone();
                    if update_mcp {
                        next.settings.mcp_port = value;
                    } else {
                        next.settings.web_port = value;
                    }
                    Ok(WriteOutcome {
                        next,
                        file: StoreFile::Settings,
                        result: Box::new(()),
                    })
                }),
                response,
            }))
            .await
            .unwrap();
        result
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shutdown_drains_accepted_writes_with_arc_clones() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::new(root.path());
        let store = ConfigStore::init(paths.clone()).await.unwrap();
        let destination_guard = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&paths.settings_file)
            .unwrap();
        let first = queue_settings_write(&store, "queued_mcp", true, 7788).await;
        let temp = with_suffix(&paths.settings_file, ".tmp");
        for _ in 0..100 {
            if temp.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(temp.exists(), "first write never reached persistence");
        // Awaiting mpsc send proves this command is accepted before shutdown.
        let second = queue_settings_write(&store, "queued_web", false, 7791).await;
        let surviving_clone = Arc::clone(&store);
        let shutdown = tokio::spawn({
            let store = Arc::clone(&store);
            async move { store.shutdown().await }
        });
        // Let shutdown enqueue its control command while the first write is
        // still blocked; the actor closes the channel when it reaches it.
        tokio::task::yield_now().await;
        drop(destination_guard);
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        shutdown.await.unwrap().unwrap();
        assert!(store.writer.is_closed());

        let settings = store.get_settings().await;
        assert_eq!(settings.mcp_port, 7788);
        assert_eq!(settings.web_port, 7791);
        let disk: Value = serde_json::from_str(
            &tokio::fs::read_to_string(&paths.settings_file)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(disk["mcpPort"], 7788);
        assert_eq!(disk["webPort"], 7791);
        let rejected = surviving_clone
            .set_settings(SettingsPatch {
                close_to_tray: Some(false),
                ..SettingsPatch::default()
            })
            .await
            .unwrap_err();
        assert!(rejected.message.contains("unavailable"));
        surviving_clone.shutdown().await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cancelled_shutdown_retry_waits_for_existing_actor() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tempfile::TempDir::new().unwrap();
        let paths = AppPaths::new(root.path());
        let store = ConfigStore::init(paths.clone()).await.unwrap();
        let settings_guard = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&paths.settings_file)
            .unwrap();
        let projects_guard = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&paths.projects_file)
            .unwrap();
        let settings_write = queue_settings_write(&store, "before_shutdown", true, 7788).await;
        let settings_temp = with_suffix(&paths.settings_file, ".tmp");
        for _ in 0..100 {
            if settings_temp.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(settings_temp.exists());

        let first_shutdown = tokio::spawn({
            let store = Arc::clone(&store);
            async move { store.shutdown().await }
        });
        // The actor is blocked in persistence, so reduced sender capacity
        // proves the first shutdown control command is queued.
        for _ in 0..100 {
            if store.writer.capacity() < 32 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(store.writer.capacity() < 32);
        first_shutdown.abort();
        assert!(first_shutdown.await.unwrap_err().is_cancelled());

        // This command is accepted after the shutdown marker but before the
        // actor closes the channel. It keeps the actor busy after closure.
        let (project_response, project_result) = oneshot::channel();
        store
            .writer
            .send(WriterCommand::Write(WriteCommand {
                operation_name: "after_shutdown_marker",
                operation: Box::new(|current| {
                    let project = project_from_input(
                        "queued-before-close".to_owned(),
                        ProjectInput {
                            id: None,
                            name: "QueuedBeforeClose".to_owned(),
                            jar_path: "queued.jar".to_owned(),
                            jdk_id: "jdk".to_owned(),
                            jvm_args: vec![],
                            program_args: vec![],
                            env_vars: HashMap::new(),
                            log_file_path: None,
                            encoding_override: None,
                            maven_id: None,
                            build_command: None,
                            build_dir: None,
                        },
                    );
                    let mut next = current.clone();
                    next.projects.push(project);
                    Ok(WriteOutcome {
                        next,
                        file: StoreFile::Projects,
                        result: Box::new(()),
                    })
                }),
                response: project_response,
            }))
            .await
            .unwrap();
        drop(settings_guard);

        let projects_temp = with_suffix(&paths.projects_file, ".tmp");
        for _ in 0..100 {
            if store.writer.is_closed() && projects_temp.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(store.writer.is_closed());
        assert!(projects_temp.exists());

        let retry = tokio::spawn({
            let store = Arc::clone(&store);
            async move { store.shutdown().await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let retry_finished_early = retry.is_finished();
        drop(projects_guard);

        settings_write.await.unwrap().unwrap();
        project_result.await.unwrap().unwrap();
        let retry_result = retry.await.unwrap();
        assert!(
            !retry_finished_early,
            "retry returned before the already-closing actor finished"
        );
        retry_result.unwrap();
        assert_eq!(store.list_projects().await.len(), 1);
        store.shutdown().await.unwrap();
    }
}
