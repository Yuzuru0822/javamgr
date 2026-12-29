use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::RwLock;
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

/// Async, clone-returning facade over the four atomically persisted JSON stores.
#[derive(Debug)]
pub struct ConfigStore {
    paths: AppPaths,
    state: RwLock<State>,
}

impl ConfigStore {
    pub async fn init(paths: AppPaths) -> AppResult<Arc<Self>> {
        let projects = load_list(&paths.projects_file).await?;
        let jdks = load_list(&paths.jdks_file).await?;
        let mavens = load_list(&paths.mavens_file).await?;
        let settings = load_settings(&paths.settings_file).await?;
        Ok(Arc::new(Self {
            paths,
            state: RwLock::new(State {
                projects,
                jdks,
                mavens,
                settings,
            }),
        }))
    }

    pub async fn list_projects(&self) -> Vec<Project> {
        self.state.read().await.projects.clone()
    }

    pub async fn create_project(&self, input: ProjectInput) -> AppResult<Project> {
        let project = project_from_input(Uuid::new_v4().to_string(), input);
        let mut state = self.state.write().await;
        let mut next = state.projects.clone();
        next.push(project.clone());
        persist(&self.paths.projects_file, &next).await?;
        state.projects = next;
        Ok(project)
    }

    pub async fn update_project(&self, input: ProjectInput) -> AppResult<Project> {
        let id = input.id.clone().ok_or_else(|| AppError {
            code: IpcErrorCode::ValidationError,
            message: "更新项目时必须提供 id".to_owned(),
            details: None,
        })?;
        let updated = project_from_input(id.clone(), input);
        let mut state = self.state.write().await;
        let Some(index) = state.projects.iter().position(|project| project.id == id) else {
            return Err(not_found(format!("项目不存在：{id}")));
        };
        let mut next = state.projects.clone();
        next[index] = updated.clone();
        persist(&self.paths.projects_file, &next).await?;
        state.projects = next;
        Ok(updated)
    }

    pub async fn delete_project(&self, id: &str) -> AppResult<Project> {
        let mut state = self.state.write().await;
        let Some(index) = state.projects.iter().position(|project| project.id == id) else {
            return Err(not_found(format!("项目不存在：{id}")));
        };
        let removed = state.projects[index].clone();
        let mut next = state.projects.clone();
        next.remove(index);
        persist(&self.paths.projects_file, &next).await?;
        state.projects = next;
        Ok(removed)
    }

    pub async fn list_jdks(&self) -> Vec<Jdk> {
        self.state.read().await.jdks.clone()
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
        let mut state = self.state.write().await;
        let mut next = state.jdks.clone();
        next.push(jdk.clone());
        persist(&self.paths.jdks_file, &next).await?;
        state.jdks = next;
        Ok(jdk)
    }

    pub async fn update_jdk(&self, jdk: Jdk) -> AppResult<Jdk> {
        let mut state = self.state.write().await;
        let Some(index) = state.jdks.iter().position(|item| item.id == jdk.id) else {
            return Err(not_found(format!("JDK 不存在：{}", jdk.id)));
        };
        let mut next = state.jdks.clone();
        next[index] = jdk.clone();
        persist(&self.paths.jdks_file, &next).await?;
        state.jdks = next;
        Ok(jdk)
    }

    pub async fn replace_jdks(&self, jdks: Vec<Jdk>) -> AppResult<Vec<Jdk>> {
        let mut state = self.state.write().await;
        persist(&self.paths.jdks_file, &jdks).await?;
        state.jdks = jdks.clone();
        Ok(jdks)
    }

    pub async fn remove_jdk(&self, id: &str) -> AppResult<Jdk> {
        let mut state = self.state.write().await;
        let Some(index) = state.jdks.iter().position(|jdk| jdk.id == id) else {
            return Err(not_found(format!("JDK 不存在：{id}")));
        };
        let target = state.jdks[index].clone();
        let referrers: Vec<&str> = state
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
        let mut next = state.jdks.clone();
        next.remove(index);
        persist(&self.paths.jdks_file, &next).await?;
        state.jdks = next;
        Ok(target)
    }

    pub async fn list_mavens(&self) -> Vec<Maven> {
        self.state.read().await.mavens.clone()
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
        let mut state = self.state.write().await;
        let mut next = state.mavens.clone();
        next.push(maven.clone());
        persist(&self.paths.mavens_file, &next).await?;
        state.mavens = next;
        Ok(maven)
    }

    pub async fn update_maven(&self, maven: Maven) -> AppResult<Maven> {
        let mut state = self.state.write().await;
        let Some(index) = state.mavens.iter().position(|item| item.id == maven.id) else {
            return Err(not_found(format!("Maven 不存在：{}", maven.id)));
        };
        let mut next = state.mavens.clone();
        next[index] = maven.clone();
        persist(&self.paths.mavens_file, &next).await?;
        state.mavens = next;
        Ok(maven)
    }

    pub async fn replace_mavens(&self, mavens: Vec<Maven>) -> AppResult<Vec<Maven>> {
        let mut state = self.state.write().await;
        persist(&self.paths.mavens_file, &mavens).await?;
        state.mavens = mavens.clone();
        Ok(mavens)
    }

    pub async fn remove_maven(&self, id: &str) -> AppResult<Maven> {
        let mut state = self.state.write().await;
        let Some(index) = state.mavens.iter().position(|maven| maven.id == id) else {
            return Err(not_found(format!("Maven 不存在：{id}")));
        };
        let target = state.mavens[index].clone();
        let referrers: Vec<&str> = state
            .projects
            .iter()
            .filter(|project| project.maven_id.as_deref() == Some(id))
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
        let mut next = state.mavens.clone();
        next.remove(index);
        persist(&self.paths.mavens_file, &next).await?;
        state.mavens = next;
        Ok(target)
    }

    pub async fn get_settings(&self) -> Settings {
        self.state.read().await.settings.clone()
    }

    pub async fn set_settings(&self, patch: SettingsPatch) -> AppResult<Settings> {
        let mut state = self.state.write().await;
        let mut next = state.settings.clone();
        macro_rules! apply_patch {
            ($($field:ident),+ $(,)?) => {
                $(if let Some(value) = patch.$field {
                    next.$field = value;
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
        sanitize_log_ranges(&mut next);
        persist(&self.paths.settings_file, &next).await?;
        state.settings = next.clone();
        Ok(next)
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
    let _ = rename_with_retry(file, &backup).await;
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
}
