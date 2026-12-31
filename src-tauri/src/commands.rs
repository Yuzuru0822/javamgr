use std::{
    collections::{HashMap, HashSet},
    io,
    sync::Arc,
    time::Duration,
};

use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize};
use serde_json::{json, Map, Value};

use crate::{
    app::{
        normalize_stdout_log_parent, resolve_stdout_log_dir, validate_stdout_log_dir, AppState,
        PickFileOptions,
    },
    config::{JdkInput, MavenInput, SettingsPatch},
    contracts::{
        BuildState, EncodingOverride, Jdk, LogCleanupScope, McpProjectSummary, Project,
        ProjectInput, ProjectRuntimeState, ProjectWithRuntime, ReadHistoryParams, RunStatus,
        SearchParams, SearchResult,
    },
    error::{AppError, AppResult, IpcErrorCode},
    events::JDK_SCAN_PROGRESS,
    scanner::{
        default_scan_roots, managed_jar_set, merge_jdks, merge_mavens, normalize_home_path,
        normalize_jar_path, scan_jars, scan_jdks, scan_mavens, validate_jdk_path,
        validate_maven_path, JdkScanOptions, MavenScanOptions, ScanJarsOptions, ScanRootSpec,
    },
};

pub const CHANNELS: [&str; 39] = [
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

pub const MCP_TOOLS: [&str; 16] = [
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

const SETTINGS_KEYS: [&str; 16] = [
    "mcpEnabled",
    "mcpPort",
    "exitPolicy",
    "startupGraceSeconds",
    "pollIntervalSeconds",
    "tailInitialLines",
    "logMaxFileMb",
    "logMaxRotations",
    "logRunsToKeep",
    "logRetentionDays",
    "logMaxTotalMb",
    "stdoutLogDir",
    "scanRoots",
    "closeToTray",
    "webEnabled",
    "webPort",
];

fn error(code: IpcErrorCode, message: impl Into<String>, details: Option<Value>) -> AppError {
    AppError {
        code,
        message: message.into(),
        details,
    }
}

fn validation(message: impl Into<String>) -> AppError {
    error(IpcErrorCode::ValidationError, message, None)
}

fn not_implemented(message: impl Into<String>) -> AppError {
    error(IpcErrorCode::NotImplemented, message, None)
}

fn internal(message: impl Into<String>) -> AppError {
    error(IpcErrorCode::Internal, message, None)
}

fn parse<T: DeserializeOwned>(scope: &str, payload: Value) -> AppResult<T> {
    serde_json::from_value(payload).map_err(|cause| {
        error(
            IpcErrorCode::ValidationError,
            format!("参数校验失败（{scope}）：{cause}"),
            Some(json!([{ "message": cause.to_string() }])),
        )
    })
}

fn reject_null_fields(payload: &Value, fields: &[&str]) -> AppResult<()> {
    let Some(object) = payload.as_object() else {
        return Ok(());
    };
    for field in fields {
        if object.get(*field).is_some_and(Value::is_null) {
            return Err(validation(format!("字段 {field} 不能为 null")));
        }
    }
    Ok(())
}

fn require_non_empty(value: &str, field: &str) -> AppResult<()> {
    if value.is_empty() {
        Err(validation(format!("字段 {field} 不能为空")))
    } else {
        Ok(())
    }
}

fn ensure_allowed_keys(payload: &Value, allowed: &[&str]) -> AppResult<()> {
    let object = payload
        .as_object()
        .ok_or_else(|| validation("参数必须是 JSON 对象"))?;
    if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(validation(format!("未知字段：{unknown}")));
    }
    Ok(())
}

fn to_json(value: impl Serialize) -> AppResult<Value> {
    serde_json::to_value(value).map_err(|cause| internal(format!("返回序列化失败：{cause}")))
}

fn io_error(cause: io::Error) -> AppError {
    let code = match cause.kind() {
        io::ErrorKind::NotFound => IpcErrorCode::NotFound,
        io::ErrorKind::InvalidInput => IpcErrorCode::ValidationError,
        _ => IpcErrorCode::Internal,
    };
    error(code, cause.to_string(), None)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ProjectPayload {
    id: Option<String>,
    name: String,
    jar_path: String,
    jdk_id: String,
    jvm_args: Vec<String>,
    program_args: Vec<String>,
    env_vars: HashMap<String, String>,
    log_file_path: Option<String>,
    encoding_override: Option<EncodingOverride>,
    maven_id: Option<String>,
    build_command: Option<String>,
    build_dir: Option<String>,
}

impl ProjectPayload {
    fn validate(&self) -> AppResult<()> {
        require_non_empty(&self.name, "name")?;
        require_non_empty(&self.jar_path, "jarPath")?;
        require_non_empty(&self.jdk_id, "jdkId")?;
        for (field, value) in [
            ("logFilePath", &self.log_file_path),
            ("mavenId", &self.maven_id),
            ("buildCommand", &self.build_command),
            ("buildDir", &self.build_dir),
        ] {
            if let Some(value) = value {
                require_non_empty(value, field)?;
            }
        }
        Ok(())
    }

    fn into_input(self) -> ProjectInput {
        ProjectInput {
            id: self.id,
            name: self.name,
            jar_path: self.jar_path,
            jdk_id: self.jdk_id,
            jvm_args: self.jvm_args,
            program_args: self.program_args,
            env_vars: self.env_vars,
            log_file_path: self.log_file_path,
            encoding_override: self.encoding_override,
            maven_id: self.maven_id,
            build_command: self.build_command,
            build_dir: self.build_dir,
        }
    }
}

fn parse_project(scope: &str, payload: Value) -> AppResult<ProjectPayload> {
    reject_null_fields(
        &payload,
        &[
            "id",
            "logFilePath",
            "encodingOverride",
            "mavenId",
            "buildCommand",
            "buildDir",
        ],
    )?;
    let input: ProjectPayload = parse(scope, payload)?;
    input.validate()?;
    Ok(input)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RootDirPayload {
    root_dir: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdPayload {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeletePayload {
    id: String,
    confirm: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ProjectIdPayload {
    project_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct HomePathPayload {
    home_path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct JdkAddPayload {
    home_path: String,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct JdkUpdatePayload {
    id: String,
    home_path: String,
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct MavenAddPayload {
    home_path: String,
    name: Option<String>,
    settings_path: Option<String>,
    local_repo_path: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct MavenUpdatePayload {
    id: String,
    home_path: String,
    name: Option<String>,
    #[serde(default)]
    settings_path: TriState<String>,
    #[serde(default)]
    local_repo_path: TriState<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReadHistoryPayload {
    project_id: String,
    lines: Option<u32>,
    source: Option<crate::contracts::LogSourceChoice>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SearchPayload {
    project_id: String,
    keyword: Option<String>,
    level: Option<crate::contracts::SearchLevel>,
    start_time: Option<String>,
    end_time: Option<String>,
    max_results: Option<u32>,
    context_lines: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CleanupPayload {
    scope: Option<LogCleanupScope>,
}

#[derive(Debug, Clone, Default)]
enum TriState<T> {
    #[default]
    Missing,
    Null,
    Value(T),
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for TriState<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(deserializer).map(|value| match value {
            Some(value) => Self::Value(value),
            None => Self::Null,
        })
    }
}

fn parse_read_history(scope: &str, payload: Value) -> AppResult<ReadHistoryPayload> {
    reject_null_fields(&payload, &["lines", "source"])?;
    let input: ReadHistoryPayload = parse(scope, payload)?;
    require_non_empty(&input.project_id, "projectId")?;
    if input
        .lines
        .is_some_and(|value| !(1..=10_000).contains(&value))
    {
        return Err(validation("lines 必须在 1–10000 之间"));
    }
    Ok(input)
}

fn parse_search(scope: &str, payload: Value) -> AppResult<SearchPayload> {
    reject_null_fields(
        &payload,
        &[
            "keyword",
            "level",
            "startTime",
            "endTime",
            "maxResults",
            "contextLines",
        ],
    )?;
    let input: SearchPayload = parse(scope, payload)?;
    require_non_empty(&input.project_id, "projectId")?;
    if input.start_time.as_deref() == Some("") || input.end_time.as_deref() == Some("") {
        return Err(validation("startTime/endTime 不能为空"));
    }
    if input
        .max_results
        .is_some_and(|value| !(1..=10_000).contains(&value))
    {
        return Err(validation("maxResults 必须在 1–10000 之间"));
    }
    if input.context_lines.is_some_and(|value| value > 50) {
        return Err(validation("contextLines 必须在 0–50 之间"));
    }
    Ok(input)
}

pub async fn dispatch(state: &AppState, channel: &str, payload: Value) -> AppResult<Value> {
    match channel {
        "projects:list" => {
            let projects = state
                .store()
                .projects_snapshot()
                .into_iter()
                .map(|project| {
                    let runtime = state.runtime(&project.id);
                    ProjectWithRuntime { project, runtime }
                })
                .collect::<Vec<_>>();
            to_json(projects)
        }
        "projects:create" => {
            let input = parse_project(channel, payload)?;
            if input.id.is_some() {
                return Err(validation("projects:create 不允许客户端提供 id"));
            }
            to_json(state.store().create_project(input.into_input()).await?)
        }
        "projects:scanJars" => scan_jars_ipc(state, payload).await,
        "projects:update" => {
            let input = parse_project(channel, payload)?;
            let id = input
                .id
                .as_deref()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| validation("projects:update 必须提供非空 id"))?
                .to_owned();
            let before = state.store().project_snapshot(&id);
            let updated = state.store().update_project(input.into_input()).await?;
            let updated_json = to_json(&updated)?;
            if before
                .as_ref()
                .and_then(|project| project.log_file_path.as_deref())
                != updated.log_file_path.as_deref()
            {
                switch_route_after_save(state, &id, updated_json.clone())?;
            }
            Ok(updated_json)
        }
        "projects:delete" => {
            let input: DeletePayload = parse(channel, payload)?;
            require_non_empty(&input.id, "id")?;
            delete_project(state, &input.id, input.confirm).await?;
            Ok(Value::Null)
        }
        "projects:start" => {
            let input: IdPayload = parse(channel, payload)?;
            require_non_empty(&input.id, "id")?;
            to_json(state.process().start_project(&input.id).await)
        }
        "projects:stop" => {
            let input: IdPayload = parse(channel, payload)?;
            require_non_empty(&input.id, "id")?;
            to_json(state.process().stop_project(&input.id, None).await)
        }
        "projects:restart" => {
            let input: IdPayload = parse(channel, payload)?;
            require_non_empty(&input.id, "id")?;
            to_json(state.process().restart_project(&input.id, None).await)
        }
        "projects:startAll" => to_json(state.process().start_all_projects().await),
        "projects:stopAll" => to_json(state.process().stop_all_projects().await),
        "jdk:list" => to_json(state.store().jdks_snapshot()),
        "jdk:scan" => {
            let settings = state.store().settings_snapshot();
            let mut roots = default_scan_roots();
            roots.extend(settings.scan_roots.into_iter().map(ScanRootSpec::new));
            let events = state.events().clone();
            let scanned = scan_jdks(JdkScanOptions {
                roots: Some(roots),
                on_progress: Some(Arc::new(move |progress| {
                    if let Err(error) = events.emit(JDK_SCAN_PROGRESS, progress) {
                        eprintln!("failed to publish JDK scan progress: {error}");
                    }
                })),
                ..JdkScanOptions::default()
            })
            .await;
            let merged = merge_jdks(state.store().jdks_snapshot(), scanned);
            to_json(state.store().replace_jdks(merged).await?)
        }
        "jdk:validate" => {
            let input: HomePathPayload = parse(channel, payload)?;
            require_non_empty(&input.home_path, "homePath")?;
            to_json(validate_jdk_path(input.home_path, JdkScanOptions::default()).await)
        }
        "jdk:add" => {
            reject_null_fields(&payload, &["name"])?;
            let input: JdkAddPayload = parse(channel, payload)?;
            require_non_empty(&input.home_path, "homePath")?;
            if let Some(name) = &input.name {
                require_non_empty(name, "name")?;
            }
            let validation = validate_jdk_path(&input.home_path, JdkScanOptions::default()).await;
            let mut draft = validation.jdk.ok_or_else(|| {
                error(
                    IpcErrorCode::ValidationError,
                    format!(
                        "JDK 添加失败：{}",
                        validation.error.unwrap_or_else(|| "未知错误".to_owned())
                    ),
                    Some(json!({"homePath": input.home_path})),
                )
            })?;
            if let Some(duplicate) = state.store().jdks_snapshot().into_iter().find(|jdk| {
                normalize_home_path(&jdk.home_path) == normalize_home_path(&draft.home_path)
            }) {
                return Err(error(
                    IpcErrorCode::Conflict,
                    format!(
                        "该路径已存在（{}）：{}",
                        duplicate.name, duplicate.home_path
                    ),
                    Some(json!({"id": duplicate.id})),
                ));
            }
            if let Some(name) = input.name {
                draft.name = name;
            }
            state.store().add_jdk(jdk_input(draft)).await?;
            to_json(state.store().jdks_snapshot())
        }
        "jdk:update" => {
            reject_null_fields(&payload, &["name"])?;
            let input: JdkUpdatePayload = parse(channel, payload)?;
            require_non_empty(&input.id, "id")?;
            require_non_empty(&input.home_path, "homePath")?;
            if let Some(name) = &input.name {
                require_non_empty(name, "name")?;
            }
            let existing = state.store().jdk_snapshot(&input.id).ok_or_else(|| {
                error(
                    IpcErrorCode::NotFound,
                    format!("JDK 不存在：{}", input.id),
                    None,
                )
            })?;
            let mut base = if normalize_home_path(&input.home_path)
                == normalize_home_path(&existing.home_path)
            {
                existing
            } else {
                let validation =
                    validate_jdk_path(&input.home_path, JdkScanOptions::default()).await;
                let mut draft = validation.jdk.ok_or_else(|| {
                    error(
                        IpcErrorCode::ValidationError,
                        format!(
                            "JDK 路径校验失败：{}",
                            validation.error.unwrap_or_else(|| "未知错误".to_owned())
                        ),
                        Some(json!({"id": input.id, "homePath": input.home_path})),
                    )
                })?;
                draft.id = input.id.clone();
                draft
            };
            if let Some(duplicate) = state.store().jdks_snapshot().into_iter().find(|jdk| {
                jdk.id != input.id
                    && normalize_home_path(&jdk.home_path) == normalize_home_path(&base.home_path)
            }) {
                return Err(error(
                    IpcErrorCode::Conflict,
                    format!(
                        "该路径已被「{}」使用：{}",
                        duplicate.name, duplicate.home_path
                    ),
                    Some(json!({"id": duplicate.id})),
                ));
            }
            if let Some(name) = input.name {
                base.name = name;
            }
            state.store().update_jdk(base).await?;
            to_json(state.store().jdks_snapshot())
        }
        "jdk:remove" => {
            let input: IdPayload = parse(channel, payload)?;
            require_non_empty(&input.id, "id")?;
            state.store().remove_jdk(&input.id).await?;
            to_json(state.store().jdks_snapshot())
        }
        "maven:list" => to_json(state.store().mavens_snapshot()),
        "maven:scan" => {
            let scanned = scan_mavens(MavenScanOptions::default()).await;
            let merged = merge_mavens(state.store().mavens_snapshot(), scanned);
            to_json(state.store().replace_mavens(merged).await?)
        }
        "maven:validate" => {
            let input: HomePathPayload = parse(channel, payload)?;
            require_non_empty(&input.home_path, "homePath")?;
            to_json(validate_maven_path(input.home_path).await)
        }
        "maven:add" => {
            reject_null_fields(&payload, &["name", "settingsPath", "localRepoPath"])?;
            let input: MavenAddPayload = parse(channel, payload)?;
            require_non_empty(&input.home_path, "homePath")?;
            validate_maven_options(
                input.name.as_deref(),
                input.settings_path.as_deref(),
                input.local_repo_path.as_deref(),
            )?;
            let validation = validate_maven_path(&input.home_path).await;
            let mut draft = validation.maven.ok_or_else(|| {
                error(
                    IpcErrorCode::ValidationError,
                    format!(
                        "Maven 添加失败：{}",
                        validation.error.unwrap_or_else(|| "未知错误".to_owned())
                    ),
                    Some(json!({"homePath": input.home_path})),
                )
            })?;
            if let Some(duplicate) = state.store().mavens_snapshot().into_iter().find(|maven| {
                normalize_home_path(&maven.home_path) == normalize_home_path(&draft.home_path)
            }) {
                return Err(error(
                    IpcErrorCode::Conflict,
                    format!(
                        "该路径已存在（{}）：{}",
                        duplicate.name, duplicate.home_path
                    ),
                    Some(json!({"id": duplicate.id})),
                ));
            }
            if let Some(path) = &input.settings_path {
                assert_settings_file(path).await?;
            }
            if let Some(name) = input.name {
                draft.name = name;
            }
            draft.settings_path = input.settings_path;
            draft.local_repo_path = input.local_repo_path;
            state.store().add_maven(maven_input(draft)).await?;
            to_json(state.store().mavens_snapshot())
        }
        "maven:update" => {
            reject_null_fields(&payload, &["name"])?;
            let input: MavenUpdatePayload = parse(channel, payload)?;
            require_non_empty(&input.id, "id")?;
            require_non_empty(&input.home_path, "homePath")?;
            if let Some(name) = &input.name {
                require_non_empty(name, "name")?;
            }
            for (field, value) in [
                ("settingsPath", &input.settings_path),
                ("localRepoPath", &input.local_repo_path),
            ] {
                if let TriState::Value(value) = value {
                    require_non_empty(value, field)?;
                }
            }
            let existing = state.store().maven_snapshot(&input.id).ok_or_else(|| {
                error(
                    IpcErrorCode::NotFound,
                    format!("Maven 不存在：{}", input.id),
                    None,
                )
            })?;
            let mut base = if normalize_home_path(&input.home_path)
                == normalize_home_path(&existing.home_path)
            {
                existing
            } else {
                let validation = validate_maven_path(&input.home_path).await;
                let mut draft = validation.maven.ok_or_else(|| {
                    error(
                        IpcErrorCode::ValidationError,
                        format!(
                            "Maven 路径校验失败：{}",
                            validation.error.unwrap_or_else(|| "未知错误".to_owned())
                        ),
                        Some(json!({"id": input.id, "homePath": input.home_path})),
                    )
                })?;
                draft.id = input.id.clone();
                draft
            };
            if let Some(duplicate) = state.store().mavens_snapshot().into_iter().find(|maven| {
                maven.id != input.id
                    && normalize_home_path(&maven.home_path) == normalize_home_path(&base.home_path)
            }) {
                return Err(error(
                    IpcErrorCode::Conflict,
                    format!(
                        "该路径已被「{}」使用：{}",
                        duplicate.name, duplicate.home_path
                    ),
                    Some(json!({"id": duplicate.id})),
                ));
            }
            let provided_settings = match &input.settings_path {
                TriState::Value(path) => Some(path.clone()),
                TriState::Missing | TriState::Null => None,
            };
            base.settings_path = merge_optional(input.settings_path, base.settings_path);
            base.local_repo_path = merge_optional(input.local_repo_path, base.local_repo_path);
            if let Some(path) = provided_settings {
                assert_settings_file(&path).await?;
            }
            if let Some(name) = input.name {
                base.name = name;
            }
            state.store().update_maven(base).await?;
            to_json(state.store().mavens_snapshot())
        }
        "maven:remove" => {
            let input: IdPayload = parse(channel, payload)?;
            require_non_empty(&input.id, "id")?;
            state.store().remove_maven(&input.id).await?;
            to_json(state.store().mavens_snapshot())
        }
        "build:run" => {
            let input: ProjectIdPayload = parse(channel, payload)?;
            require_non_empty(&input.project_id, "projectId")?;
            let result: BuildState =
                state
                    .build()
                    .run(&input.project_id)
                    .await
                    .map_err(|cause| {
                        error(
                            IpcErrorCode::ValidationError,
                            cause.message,
                            Some(json!({"projectId": input.project_id})),
                        )
                    })?;
            to_json(result)
        }
        "build:stop" => {
            let input: ProjectIdPayload = parse(channel, payload)?;
            require_non_empty(&input.project_id, "projectId")?;
            state.build().stop(&input.project_id).await?;
            Ok(Value::Null)
        }
        "build:getState" => {
            let input: ProjectIdPayload = parse(channel, payload)?;
            require_non_empty(&input.project_id, "projectId")?;
            to_json(state.build().get_state(&input.project_id))
        }
        "logs:readHistory" => {
            let input = parse_read_history(channel, payload)?;
            to_json(
                state
                    .logs()
                    .read_history(&ReadHistoryParams {
                        project_id: input.project_id,
                        lines: input.lines,
                        source: input.source,
                    })
                    .map_err(io_error)?,
            )
        }
        "logs:search" => {
            let input = parse_search(channel, payload)?;
            let result: SearchResult = state
                .logs()
                .search(&SearchParams {
                    project_id: input.project_id,
                    keyword: input.keyword,
                    level: input.level,
                    start_time: input.start_time,
                    end_time: input.end_time,
                    max_results: input.max_results,
                    context_lines: input.context_lines,
                })
                .map_err(io_error)?;
            to_json(result)
        }
        "logs:getStorageInfo" => to_json(state.logs().get_storage_info().map_err(io_error)?),
        "logs:cleanup" => {
            reject_null_fields(&payload, &["scope"])?;
            let input: CleanupPayload = parse(channel, payload)?;
            to_json(
                state
                    .logs()
                    .cleanup_now(input.scope.unwrap_or(LogCleanupScope::Current))
                    .map_err(io_error)?,
            )
        }
        "settings:get" => to_json(state.store().settings_snapshot()),
        "settings:set" => set_settings(state, payload).await,
        "app:getMcpInfo" => to_json(state.mcp_info()),
        "app:getVersion" => Ok(Value::String(state.version().to_owned())),
        "app:getEventLoopMetrics" => to_json(state.event_loop_metrics()),
        "app:pickFile" => {
            reject_null_fields(&payload, &["title", "directory", "filters"])?;
            let options: PickFileOptions = parse(channel, payload)?;
            validate_pick_file(&options)?;
            let host = state
                .native_host()
                .ok_or_else(|| not_implemented("原生文件选择器未注册"))?;
            to_json(host.pick_file(options).await?)
        }
        "updater:check" => {
            let updater = state
                .updater()
                .ok_or_else(|| not_implemented("更新模块未注册"))?;
            to_json(updater.check().await?)
        }
        "updater:installNow" => {
            let updater = state
                .updater()
                .ok_or_else(|| not_implemented("更新模块未注册"))?;
            // Web stop 会等待当前请求结束；安装触发的 shutdown 不能反向等待本 dispatch。
            tokio::spawn(async move {
                if let Err(error) = updater.install().await {
                    eprintln!("更新安装失败：{error}");
                }
            });
            Ok(Value::Null)
        }
        "updater:getState" => {
            let updater = state
                .updater()
                .ok_or_else(|| not_implemented("更新模块未注册"))?;
            to_json(updater.state())
        }
        "web:getInfo" => to_json(state.web_info()),
        _ => Err(not_implemented(format!("通道 {channel} 未注册"))),
    }
}

fn jdk_input(jdk: Jdk) -> JdkInput {
    JdkInput {
        id: Some(jdk.id),
        name: jdk.name,
        home_path: jdk.home_path,
        version: jdk.version,
        vendor: jdk.vendor,
        source: jdk.source,
    }
}

fn maven_input(maven: crate::contracts::Maven) -> MavenInput {
    MavenInput {
        id: Some(maven.id),
        name: maven.name,
        home_path: maven.home_path,
        version: maven.version,
        settings_path: maven.settings_path,
        local_repo_path: maven.local_repo_path,
        source: maven.source,
    }
}

fn merge_optional<T>(provided: TriState<T>, current: Option<T>) -> Option<T> {
    match provided {
        TriState::Missing => current,
        TriState::Null => None,
        TriState::Value(value) => Some(value),
    }
}

fn validate_maven_options(
    name: Option<&str>,
    settings_path: Option<&str>,
    local_repo_path: Option<&str>,
) -> AppResult<()> {
    for (field, value) in [
        ("name", name),
        ("settingsPath", settings_path),
        ("localRepoPath", local_repo_path),
    ] {
        if let Some(value) = value {
            require_non_empty(value, field)?;
        }
    }
    Ok(())
}

async fn assert_settings_file(path: &str) -> AppResult<()> {
    let valid = tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_file());
    if valid {
        Ok(())
    } else {
        Err(validation(format!("settings.xml 不存在或不是文件：{path}")))
    }
}

fn validate_pick_file(options: &PickFileOptions) -> AppResult<()> {
    if let Some(title) = &options.title {
        require_non_empty(title, "title")?;
    }
    if let Some(filters) = &options.filters {
        for filter in filters {
            require_non_empty(&filter.name, "filters.name")?;
            if filter
                .extensions
                .iter()
                .any(|extension| extension.is_empty())
            {
                return Err(validation("filters.extensions 不能包含空字符串"));
            }
        }
    }
    Ok(())
}

async fn scan_jars_ipc(state: &AppState, payload: Value) -> AppResult<Value> {
    let input: RootDirPayload = parse("projects:scanJars", payload)?;
    require_non_empty(&input.root_dir, "rootDir")?;
    scan_jars_result(state, &input.root_dir).await
}

async fn scan_jars_result(state: &AppState, root_dir: &str) -> AppResult<Value> {
    let managed = managed_jar_set(
        state
            .store()
            .projects_snapshot()
            .iter()
            .map(|project| project.jar_path.as_str())
            .collect::<Vec<_>>(),
    );
    let result = scan_jars(root_dir, &managed, ScanJarsOptions::default())
        .await
        .map_err(|cause| {
            error(
                IpcErrorCode::ValidationError,
                format!("目录扫描失败：{}", cause.message),
                Some(json!({"rootDir": root_dir})),
            )
        })?;
    to_json(result)
}

async fn set_settings(state: &AppState, payload: Value) -> AppResult<Value> {
    ensure_allowed_keys(&payload, &SETTINGS_KEYS)?;
    reject_null_fields(&payload, &SETTINGS_KEYS)?;
    let mut patch: SettingsPatch = parse("settings:set", payload)?;
    validate_settings_patch(&patch)?;
    let previous = state.store().settings_snapshot();
    if let Some(value) = patch.stdout_log_dir.clone() {
        let normalized = normalize_stdout_log_parent(&value);
        if normalized != previous.stdout_log_dir {
            let directory = resolve_stdout_log_dir(&normalized, &state.paths().logs_dir)?;
            validate_stdout_log_dir(&directory).await?;
        }
        patch.stdout_log_dir = Some(normalized);
    }
    let apply_retention = patch.log_max_file_mb.is_some()
        || patch.log_max_rotations.is_some()
        || patch.log_runs_to_keep.is_some()
        || patch.log_retention_days.is_some()
        || patch.log_max_total_mb.is_some();
    let saved = state.store().set_settings(patch).await?;
    if apply_retention {
        if let Err(error) = state.logs().cleanup_now(LogCleanupScope::Current) {
            eprintln!("日志保留设置已保存，但立即清理失败：{error}");
        }
    }
    let reload = previous.mcp_enabled != saved.mcp_enabled
        || previous.mcp_port != saved.mcp_port
        || previous.web_enabled != saved.web_enabled
        || previous.web_port != saved.web_port;
    if reload {
        if let Some(reloader) = state.host_reloader() {
            let current = saved.clone();
            // 配置已落盘；响应后异步重载，避免 Web.stop 与当前 HTTP 请求相互等待。
            tokio::spawn(async move {
                if let Err(error) = reloader.reload(previous, current).await {
                    eprintln!("设置已保存，但 MCP/Web 重载失败：{error}");
                }
            });
        }
    }
    to_json(saved)
}

fn validate_settings_patch(patch: &SettingsPatch) -> AppResult<()> {
    for (field, value, min, max) in [
        ("mcpPort", patch.mcp_port.map(u64::from), 1, 65_535),
        ("webPort", patch.web_port.map(u64::from), 1, 65_535),
        (
            "startupGraceSeconds",
            patch.startup_grace_seconds.map(u64::from),
            1,
            600,
        ),
        (
            "pollIntervalSeconds",
            patch.poll_interval_seconds.map(u64::from),
            5,
            10,
        ),
        (
            "tailInitialLines",
            patch.tail_initial_lines.map(u64::from),
            1,
            10_000,
        ),
        (
            "logMaxFileMb",
            patch.log_max_file_mb.map(u64::from),
            1,
            1024,
        ),
        (
            "logMaxRotations",
            patch.log_max_rotations.map(u64::from),
            1,
            10,
        ),
        (
            "logRunsToKeep",
            patch.log_runs_to_keep.map(u64::from),
            1,
            100,
        ),
        (
            "logRetentionDays",
            patch.log_retention_days.map(u64::from),
            1,
            365,
        ),
        ("logMaxTotalMb", patch.log_max_total_mb, 1, 1_048_576),
    ] {
        if value.is_some_and(|value| value < min || value > max) {
            return Err(validation(format!("{field} 必须在 {min}–{max} 之间")));
        }
    }
    if patch
        .stdout_log_dir
        .as_ref()
        .is_some_and(|value| value.chars().count() > 1024)
    {
        return Err(validation("stdoutLogDir 最长 1024 个字符"));
    }
    if patch
        .scan_roots
        .as_ref()
        .is_some_and(|roots| roots.iter().any(|root| root.is_empty()))
    {
        return Err(validation("scanRoots 不能包含空字符串"));
    }
    Ok(())
}

fn switch_route_after_save(state: &AppState, project_id: &str, updated: Value) -> AppResult<()> {
    state.logs().switch_route(project_id).map_err(|cause| {
        let mut error = io_error(cause);
        error.message = format!("项目配置已保存，但日志路由切换失败：{}", error.message);
        error.details = Some(json!({
            "saved": true,
            "updated": updated,
        }));
        error
    })
}

async fn delete_project(state: &AppState, id: &str, confirm: bool) -> AppResult<Project> {
    let runtime = state.runtime(id);
    let running = matches!(runtime.status, RunStatus::Running | RunStatus::Starting);
    if running && !confirm {
        return Err(error(
            IpcErrorCode::Conflict,
            format!(
                "项目正在运行（{:?}），拒绝删除；确认删除将先停止进程并移除纳管，请携带 confirm=true 重试",
                runtime.status
            ),
            Some(json!({"id": id, "status": runtime.status})),
        ));
    }
    if running {
        let stopped = state.process().stop_project(id, None).await;
        if !stopped.ok {
            return Err(error(
                IpcErrorCode::Internal,
                format!(
                    "停止进程失败，已取消删除：{}",
                    stopped.error.unwrap_or_else(|| "未知错误".to_owned())
                ),
                Some(json!({"id": id})),
            ));
        }
    }
    state.store().delete_project(id).await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyToolArgs {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectToolArg {
    project: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StopToolArgs {
    project: String,
    #[serde(default = "default_stop_timeout")]
    timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RestartToolArgs {
    project: String,
    #[serde(default = "default_stop_timeout")]
    stop_timeout_ms: u64,
}

const fn default_stop_timeout() -> u64 {
    8_000
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ReadLogsToolArgs {
    project: String,
    #[serde(default = "default_log_lines")]
    lines: u32,
    #[serde(default = "default_log_source")]
    source: crate::contracts::LogSourceChoice,
}

const fn default_log_source() -> crate::contracts::LogSourceChoice {
    crate::contracts::LogSourceChoice::Auto
}

const fn default_log_lines() -> u32 {
    200
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SearchLogsToolArgs {
    project: String,
    keyword: Option<String>,
    level: Option<crate::contracts::SearchLevel>,
    start_time: Option<String>,
    end_time: Option<String>,
    #[serde(default = "default_max_results")]
    max_results: u32,
    #[serde(default)]
    context_lines: u32,
}

const fn default_max_results() -> u32 {
    200
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CreateProjectToolArgs {
    name: String,
    jar_path: String,
    jdk_id: String,
    #[serde(default)]
    jvm_args: Vec<String>,
    #[serde(default)]
    program_args: Vec<String>,
    #[serde(default)]
    env_vars: HashMap<String, String>,
    log_file_path: Option<String>,
    encoding_override: Option<EncodingOverride>,
    maven_id: Option<String>,
    build_command: Option<String>,
    build_dir: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UpdateProjectToolArgs {
    project: String,
    name: Option<String>,
    jar_path: Option<String>,
    jdk_id: Option<String>,
    jvm_args: Option<Vec<String>>,
    program_args: Option<Vec<String>>,
    env_vars: Option<HashMap<String, String>>,
    #[serde(default)]
    log_file_path: TriState<String>,
    #[serde(default)]
    encoding_override: TriState<EncodingOverride>,
    #[serde(default)]
    maven_id: TriState<String>,
    #[serde(default)]
    build_command: TriState<String>,
    #[serde(default)]
    build_dir: TriState<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeleteProjectToolArgs {
    project: String,
    confirm: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BatchProjectToolArgs {
    name: String,
    jar_path: String,
    jdk_id: String,
    #[serde(default)]
    jvm_args: Vec<String>,
    #[serde(default)]
    program_args: Vec<String>,
    #[serde(default)]
    env_vars: HashMap<String, String>,
    log_file_path: Option<String>,
    encoding_override: Option<EncodingOverride>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct BatchCreateToolArgs {
    projects: Vec<BatchProjectToolArgs>,
    #[serde(default = "default_skip_existing")]
    skip_existing: bool,
}

const fn default_skip_existing() -> bool {
    true
}

fn validate_timeout(value: u64, field: &str) -> AppResult<Duration> {
    if !(100..=120_000).contains(&value) {
        Err(validation(format!("{field} 必须在 100–120000 毫秒之间")))
    } else {
        Ok(Duration::from_millis(value))
    }
}

fn validate_create_tool(input: &CreateProjectToolArgs) -> AppResult<()> {
    require_non_empty(&input.name, "name")?;
    require_non_empty(&input.jar_path, "jarPath")?;
    require_non_empty(&input.jdk_id, "jdkId")?;
    for (field, value) in [
        ("logFilePath", &input.log_file_path),
        ("mavenId", &input.maven_id),
        ("buildCommand", &input.build_command),
        ("buildDir", &input.build_dir),
    ] {
        if let Some(value) = value {
            require_non_empty(value, field)?;
        }
    }
    Ok(())
}

fn create_tool_input(input: CreateProjectToolArgs) -> ProjectInput {
    ProjectInput {
        id: None,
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

pub async fn call_mcp_tool(state: &AppState, name: &str, args: Value) -> AppResult<Value> {
    match name {
        "list_projects" => {
            parse::<EmptyToolArgs>(name, args)?;
            let jdks: HashMap<_, _> = state
                .store()
                .jdks_snapshot()
                .into_iter()
                .map(|jdk| (jdk.id, jdk.name))
                .collect();
            let projects = state
                .store()
                .projects_snapshot()
                .into_iter()
                .map(|project| {
                    let runtime = state.runtime(&project.id);
                    McpProjectSummary {
                        id: project.id.clone(),
                        name: project.name,
                        status: runtime.status,
                        pid: runtime.pid,
                        jar_path: project.jar_path,
                        jdk_name: jdks
                            .get(&project.jdk_id)
                            .cloned()
                            .unwrap_or_else(|| "（JDK 已缺失）".to_owned()),
                        uptime_ms: runtime.uptime_ms,
                        exit_code: runtime.exit_code,
                    }
                })
                .collect::<Vec<_>>();
            to_json(json!({"projects": projects}))
        }
        "get_status" => {
            let input: ProjectToolArg = parse(name, args)?;
            let project = state.resolve_project(&input.project)?;
            let runtime = state.runtime(&project.id);
            status_payload(&project, &runtime)
        }
        "start_project" => {
            let input: ProjectToolArg = parse(name, args)?;
            let project = state.resolve_project(&input.project)?;
            to_json(state.process().start_project(&project.id).await)
        }
        "stop_project" => {
            let input: StopToolArgs = parse(name, args)?;
            let timeout = validate_timeout(input.timeout_ms, "timeoutMs")?;
            let project = state.resolve_project(&input.project)?;
            to_json(
                state
                    .process()
                    .stop_project(&project.id, Some(timeout))
                    .await,
            )
        }
        "restart_project" => {
            let input: RestartToolArgs = parse(name, args)?;
            let timeout = validate_timeout(input.stop_timeout_ms, "stopTimeoutMs")?;
            let project = state.resolve_project(&input.project)?;
            to_json(
                state
                    .process()
                    .restart_project(&project.id, Some(timeout))
                    .await,
            )
        }
        "read_logs" => {
            let input: ReadLogsToolArgs = parse(name, args)?;
            if !(1..=10_000).contains(&input.lines) {
                return Err(validation("lines 必须在 1–10000 之间"));
            }
            let project = state.resolve_project(&input.project)?;
            to_json(
                state
                    .logs()
                    .read_history(&ReadHistoryParams {
                        project_id: project.id,
                        lines: Some(input.lines),
                        source: Some(input.source),
                    })
                    .map_err(io_error)?,
            )
        }
        "search_logs" => {
            reject_null_fields(&args, &["keyword", "level", "startTime", "endTime"])?;
            let input: SearchLogsToolArgs = parse(name, args)?;
            if input.keyword.as_deref() == Some("") {
                return Err(validation("keyword 不能为空"));
            }
            if !(1..=10_000).contains(&input.max_results) || input.context_lines > 50 {
                return Err(validation("maxResults/contextLines 超出允许范围"));
            }
            let project = state.resolve_project(&input.project)?;
            to_json(
                state
                    .logs()
                    .search(&SearchParams {
                        project_id: project.id,
                        keyword: input.keyword,
                        level: input.level,
                        start_time: input.start_time,
                        end_time: input.end_time,
                        max_results: Some(input.max_results),
                        context_lines: Some(input.context_lines),
                    })
                    .map_err(io_error)?,
            )
        }
        "list_jdks" => {
            parse::<EmptyToolArgs>(name, args)?;
            to_json(json!({"jdks": state.store().jdks_snapshot()}))
        }
        "list_mavens" => {
            parse::<EmptyToolArgs>(name, args)?;
            to_json(json!({"mavens": state.store().mavens_snapshot()}))
        }
        "create_project" => {
            reject_null_fields(
                &args,
                &[
                    "logFilePath",
                    "encodingOverride",
                    "mavenId",
                    "buildCommand",
                    "buildDir",
                ],
            )?;
            let input: CreateProjectToolArgs = parse(name, args)?;
            validate_create_tool(&input)?;
            ensure_jdk(state, &input.jdk_id)?;
            if let Some(maven_id) = &input.maven_id {
                ensure_maven(state, maven_id)?;
            }
            let created = state
                .store()
                .create_project(create_tool_input(input))
                .await?;
            to_json(json!({"created": created, "hint": "可用 start_project 启动"}))
        }
        "update_project" => {
            reject_null_fields(
                &args,
                &[
                    "name",
                    "jarPath",
                    "jdkId",
                    "jvmArgs",
                    "programArgs",
                    "envVars",
                ],
            )?;
            let input: UpdateProjectToolArgs = parse(name, args)?;
            for (field, value) in [
                ("name", &input.name),
                ("jarPath", &input.jar_path),
                ("jdkId", &input.jdk_id),
            ] {
                if let Some(value) = value {
                    require_non_empty(value, field)?;
                }
            }
            validate_tri_state_strings(&input)?;
            let existing = state.resolve_project(&input.project)?;
            if let Some(jdk_id) = &input.jdk_id {
                if jdk_id != &existing.jdk_id {
                    ensure_jdk(state, jdk_id)?;
                }
            }
            if let TriState::Value(maven_id) = &input.maven_id {
                if Some(maven_id) != existing.maven_id.as_ref() {
                    ensure_maven(state, maven_id)?;
                }
            }
            let updated = state
                .store()
                .update_project(ProjectInput {
                    id: Some(existing.id.clone()),
                    name: input.name.unwrap_or_else(|| existing.name.clone()),
                    jar_path: input.jar_path.unwrap_or_else(|| existing.jar_path.clone()),
                    jdk_id: input.jdk_id.unwrap_or_else(|| existing.jdk_id.clone()),
                    jvm_args: input.jvm_args.unwrap_or_else(|| existing.jvm_args.clone()),
                    program_args: input
                        .program_args
                        .unwrap_or_else(|| existing.program_args.clone()),
                    env_vars: input.env_vars.unwrap_or_else(|| existing.env_vars.clone()),
                    log_file_path: merge_optional(
                        input.log_file_path,
                        existing.log_file_path.clone(),
                    ),
                    encoding_override: merge_optional(
                        input.encoding_override,
                        existing.encoding_override,
                    ),
                    maven_id: merge_optional(input.maven_id, existing.maven_id.clone()),
                    build_command: merge_optional(
                        input.build_command,
                        existing.build_command.clone(),
                    ),
                    build_dir: merge_optional(input.build_dir, existing.build_dir.clone()),
                })
                .await?;
            let updated_json = to_json(&updated)?;
            if existing.log_file_path != updated.log_file_path {
                switch_route_after_save(state, &existing.id, updated_json.clone())?;
            }
            Ok(json!({"updated": updated_json}))
        }
        "delete_project" => {
            let input: DeleteProjectToolArgs = parse(name, args)?;
            let project = state.resolve_project(&input.project)?;
            let deleted = delete_project(state, &project.id, input.confirm).await?;
            to_json(json!({"deleted": deleted}))
        }
        "start_all_projects" => {
            parse::<EmptyToolArgs>(name, args)?;
            to_json(state.process().start_all_projects().await)
        }
        "stop_all_projects" => {
            parse::<EmptyToolArgs>(name, args)?;
            to_json(state.process().stop_all_projects().await)
        }
        "scan_jars" => {
            let input: RootDirPayload = parse(name, args)?;
            require_non_empty(&input.root_dir, "rootDir")?;
            scan_jars_result(state, &input.root_dir).await
        }
        "batch_create_projects" => batch_create_projects(state, args).await,
        _ => Err(not_implemented(format!("MCP 工具 {name} 未注册"))),
    }
}

fn status_payload(project: &Project, runtime: &ProjectRuntimeState) -> AppResult<Value> {
    let mut payload = Map::new();
    payload.insert("id".to_owned(), json!(project.id));
    payload.insert("name".to_owned(), json!(project.name));
    payload.insert("status".to_owned(), json!(runtime.status));
    if let Some(pid) = runtime.pid {
        payload.insert("pid".to_owned(), json!(pid));
    }
    if let Some(start_time) = runtime.start_time {
        payload.insert("startTime".to_owned(), json!(start_time));
    }
    if let Some(uptime) = runtime.uptime_ms {
        payload.insert("uptimeMs".to_owned(), json!(uptime));
    }
    if let Some(exit_code) = runtime.exit_code {
        payload.insert("exitCode".to_owned(), json!(exit_code));
    }
    Ok(Value::Object(payload))
}

fn validate_tri_state_strings(input: &UpdateProjectToolArgs) -> AppResult<()> {
    for (field, value) in [
        ("logFilePath", &input.log_file_path),
        ("mavenId", &input.maven_id),
        ("buildCommand", &input.build_command),
        ("buildDir", &input.build_dir),
    ] {
        if let TriState::Value(value) = value {
            require_non_empty(value, field)?;
        }
    }
    Ok(())
}

fn ensure_jdk(state: &AppState, jdk_id: &str) -> AppResult<()> {
    if state.store().jdk_snapshot(jdk_id).is_some() {
        return Ok(());
    }
    let candidates = candidate_list_jdk(state);
    Err(error(
        IpcErrorCode::NotFound,
        format!("jdkId「{jdk_id}」未注册。{candidates}"),
        None,
    ))
}

fn candidate_list_jdk(state: &AppState) -> String {
    let jdks = state.store().jdks_snapshot();
    if jdks.is_empty() {
        "当前没有已注册 JDK，请先在面板 JDK 页添加。".to_owned()
    } else {
        format!(
            "可用 JDK：{}",
            jdks.iter()
                .map(|jdk| format!("{}（id={}）", jdk.name, jdk.id))
                .collect::<Vec<_>>()
                .join("、")
        )
    }
}

fn ensure_maven(state: &AppState, maven_id: &str) -> AppResult<()> {
    if state.store().maven_snapshot(maven_id).is_some() {
        return Ok(());
    }
    let mavens = state.store().mavens_snapshot();
    let candidates = if mavens.is_empty() {
        "当前没有已注册 Maven，请先在面板 Maven 页添加。".to_owned()
    } else {
        format!(
            "可用 Maven：{}",
            mavens
                .iter()
                .map(|maven| format!("{}（id={}）", maven.name, maven.id))
                .collect::<Vec<_>>()
                .join("、")
        )
    };
    Err(error(
        IpcErrorCode::NotFound,
        format!("mavenId「{maven_id}」未注册。{candidates}"),
        None,
    ))
}

async fn batch_create_projects(state: &AppState, args: Value) -> AppResult<Value> {
    if let Some(projects) = args.get("projects").and_then(Value::as_array) {
        for project in projects {
            reject_null_fields(project, &["logFilePath", "encodingOverride"])?;
        }
    }
    let input: BatchCreateToolArgs = parse("batch_create_projects", args)?;
    if input.projects.is_empty() || input.projects.len() > 200 {
        return Err(validation("projects 必须包含 1–200 条"));
    }
    for project in &input.projects {
        require_non_empty(&project.name, "projects.name")?;
        require_non_empty(&project.jar_path, "projects.jarPath")?;
        require_non_empty(&project.jdk_id, "projects.jdkId")?;
        if let Some(path) = &project.log_file_path {
            require_non_empty(path, "projects.logFilePath")?;
        }
    }

    let valid_jdk_ids: HashSet<_> = state
        .store()
        .jdks_snapshot()
        .into_iter()
        .map(|jdk| jdk.id)
        .collect();
    let mut managed = managed_jar_set(
        state
            .store()
            .projects_snapshot()
            .iter()
            .map(|project| project.jar_path.as_str())
            .collect::<Vec<_>>(),
    );
    let mut created = 0_u64;
    let mut skipped = 0_u64;
    let mut failed = 0_u64;
    let mut results = Vec::with_capacity(input.projects.len());
    for (index, item) in input.projects.into_iter().enumerate() {
        let normalized = normalize_jar_path(&item.jar_path);
        if input.skip_existing && managed.contains(&normalized) {
            skipped += 1;
            results.push(json!({
                "index": index,
                "name": item.name,
                "ok": true,
                "skipped": true
            }));
            continue;
        }
        if !valid_jdk_ids.contains(&item.jdk_id) {
            failed += 1;
            results.push(json!({
                "index": index,
                "name": item.name,
                "ok": false,
                "error": format!("jdkId「{}」未注册（可用 list_jdks 查询候选）", item.jdk_id)
            }));
            continue;
        }
        let name = item.name.clone();
        let jar_path = item.jar_path.clone();
        let project_input = ProjectInput {
            id: None,
            name: item.name,
            jar_path: item.jar_path,
            jdk_id: item.jdk_id,
            jvm_args: item.jvm_args,
            program_args: item.program_args,
            env_vars: item.env_vars,
            log_file_path: item.log_file_path,
            encoding_override: item.encoding_override,
            maven_id: None,
            build_command: None,
            build_dir: None,
        };
        match state.store().create_project(project_input).await {
            Ok(project) => {
                managed.insert(normalize_jar_path(jar_path));
                created += 1;
                results.push(json!({
                    "index": index,
                    "name": name,
                    "ok": true,
                    "id": project.id
                }));
            }
            Err(cause) => {
                failed += 1;
                results.push(json!({
                    "index": index,
                    "name": name,
                    "ok": false,
                    "error": cause.message
                }));
            }
        }
    }
    Ok(json!({
        "created": created,
        "skipped": skipped,
        "failed": failed,
        "results": results
    }))
}

fn candidate_list(projects: &[Project]) -> String {
    projects
        .iter()
        .map(|project| format!("{}（id={}）", project.name, project.id))
        .collect::<Vec<_>>()
        .join("、")
}

pub fn resolve_project(projects: &[Project], input: &str) -> AppResult<Project> {
    let query = input.trim();
    if query.is_empty() {
        let candidates = if projects.is_empty() {
            "当前没有纳管任何项目，请先在面板中添加。".to_owned()
        } else {
            format!("可用项目：{}", candidate_list(projects))
        };
        return Err(validation(format!("项目参数为空。{candidates}")));
    }
    if let Some(project) = projects.iter().find(|project| project.id == query) {
        return Ok(project.clone());
    }
    let exact: Vec<_> = projects
        .iter()
        .filter(|project| project.name == query)
        .collect();
    match exact.as_slice() {
        [project] => return Ok((*project).clone()),
        [] => {}
        matches => {
            let projects: Vec<_> = matches.iter().map(|project| (*project).clone()).collect();
            return Err(error(
                IpcErrorCode::Conflict,
                format!(
                    "「{query}」匹配多个同名项目：{}。请改用项目 id。",
                    candidate_list(&projects)
                ),
                None,
            ));
        }
    }
    let lower = query.to_lowercase();
    let insensitive: Vec<_> = projects
        .iter()
        .filter(|project| project.name.to_lowercase() == lower)
        .collect();
    match insensitive.as_slice() {
        [project] => return Ok((*project).clone()),
        [] => {}
        matches => {
            let projects: Vec<_> = matches.iter().map(|project| (*project).clone()).collect();
            return Err(error(
                IpcErrorCode::Conflict,
                format!(
                    "「{query}」匹配多个项目（大小写不敏感）：{}。请使用完整名称或项目 id。",
                    candidate_list(&projects)
                ),
                None,
            ));
        }
    }
    let prefix: Vec<_> = projects
        .iter()
        .filter(|project| project.name.to_lowercase().starts_with(&lower))
        .collect();
    match prefix.as_slice() {
        [project] => return Ok((*project).clone()),
        [] => {}
        matches => {
            let projects: Vec<_> = matches.iter().map(|project| (*project).clone()).collect();
            return Err(error(
                IpcErrorCode::Conflict,
                format!(
                    "「{query}」是 {} 个项目的公共前缀：{}。请提供更长的前缀、完整名称或项目 id。",
                    projects.len(),
                    candidate_list(&projects)
                ),
                None,
            ));
        }
    }
    let candidates = if projects.is_empty() {
        "当前没有纳管任何项目，请先在面板中添加。".to_owned()
    } else {
        format!("可用项目：{}", candidate_list(projects))
    };
    Err(error(
        IpcErrorCode::NotFound,
        format!("未找到匹配的项目「{query}」。{candidates}"),
        None,
    ))
}
