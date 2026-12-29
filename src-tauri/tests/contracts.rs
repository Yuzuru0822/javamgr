use std::any::type_name;

use java_mgr::{
    contracts::{
        BatchResult, BuildOutputEvent, BuildState, BuildStatus, BuildStatusEvent, DiscoverySource,
        EncodingOverride, EventLoopMetrics, ExitPolicy, JarScanEntry, JarScanResult, Jdk,
        JdkValidation, LogAppendedEvent, LogChunk, LogCleanupResult, LogCleanupScope, LogLevel,
        LogLine, LogMatch, LogSource, LogSourceChoice, LogStorageInfo, Maven, MavenValidation,
        McpInfo, McpProjectSummary, OpResult, PortChangeReason, PortChangedEvent, Project,
        ProjectInput, ProjectRuntimeState, ProjectWithRuntime, ReadHistoryParams,
        ReadHistoryResult, RunRecord, RunStatus, ScanProgressEvent, SearchLevel, SearchParams,
        SearchResult, Settings, StatusChangedEvent, UpdaterState, UpdaterStatus, WebInfo,
    },
    error::{AppError, AppResult, IpcErrorCode},
    events::{
        EventBus, BUILD_OUTPUT, BUILD_STATUS_CHANGED, JDK_SCAN_PROGRESS, LOG_APPENDED,
        MCP_PORT_CHANGED, PROC_STATUS_CHANGED, UPDATER_STATUS,
    },
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

fn assert_wire_json<T>(expected: Value)
where
    T: DeserializeOwned + Serialize,
{
    let decoded: T = serde_json::from_value(expected.clone())
        .unwrap_or_else(|error| panic!("{} deserialization failed: {error}", type_name::<T>()));
    let actual = serde_json::to_value(decoded)
        .unwrap_or_else(|error| panic!("{} serialization failed: {error}", type_name::<T>()));
    assert_eq!(actual, expected, "{} wire shape changed", type_name::<T>());
}

fn minimal_project_json() -> Value {
    json!({
        "id": "p1",
        "name": "Demo",
        "jarPath": "C:\\apps\\demo.jar",
        "jdkId": "jdk1",
        "jvmArgs": ["-Xmx512m"],
        "programArgs": ["--server"],
        "envVars": { "APP_ENV": "test" }
    })
}

#[test]
fn run_status_uses_legacy_uppercase_wire_values() {
    assert_wire_json::<Vec<RunStatus>>(json!(["STARTING", "RUNNING", "STOPPED", "ABNORMAL_EXIT"]));
    assert_eq!(
        serde_json::to_value(RunStatus::AbnormalExit).unwrap(),
        json!("ABNORMAL_EXIT")
    );
}

#[test]
fn project_uses_jar_path_and_omits_optional_fields() {
    let project: Project = serde_json::from_value(minimal_project_json()).unwrap();
    let value = serde_json::to_value(project).unwrap();

    assert_eq!(value, minimal_project_json());
    assert_eq!(value["jarPath"], json!("C:\\apps\\demo.jar"));
    assert!(value.get("jar_path").is_none());
    for field in [
        "logFilePath",
        "encodingOverride",
        "mavenId",
        "buildCommand",
        "buildDir",
    ] {
        assert!(value.get(field).is_none(), "{field} must be omitted");
    }
}

#[test]
fn runtime_state_omits_every_unset_optional_field() {
    let state = ProjectRuntimeState {
        status: RunStatus::Stopped,
        pid: None,
        start_time: None,
        uptime_ms: None,
        exit_code: None,
        note: None,
    };
    assert_eq!(
        serde_json::to_value(state).unwrap(),
        json!({"status": "STOPPED"})
    );
}

#[test]
fn settings_defaults_match_the_legacy_store() {
    let expected = json!({
        "mcpEnabled": true,
        "mcpPort": 7777,
        "exitPolicy": "keep",
        "startupGraceSeconds": 5,
        "pollIntervalSeconds": 5,
        "tailInitialLines": 200,
        "logMaxFileMb": 10,
        "logMaxRotations": 3,
        "logRunsToKeep": 10,
        "logRetentionDays": 7,
        "logMaxTotalMb": 512,
        "stdoutLogDir": "",
        "scanRoots": [],
        "closeToTray": true,
        "webEnabled": true,
        "webPort": 7790
    });
    let defaults = Settings::default();

    assert_eq!(defaults.mcp_port, 7777);
    assert_eq!(defaults.web_port, 7790);
    assert_eq!(defaults.startup_grace_seconds, 5);
    assert_eq!(defaults.poll_interval_seconds, 5);
    assert_eq!(defaults.tail_initial_lines, 200);
    assert_eq!(defaults.log_max_file_mb, 10);
    assert_eq!(defaults.log_max_rotations, 3);
    assert_eq!(defaults.log_runs_to_keep, 10);
    assert_eq!(defaults.log_retention_days, 7);
    assert_eq!(defaults.log_max_total_mb, 512);
    assert_eq!(serde_json::to_value(&defaults).unwrap(), expected);

    let from_empty_object: Settings = serde_json::from_value(json!({})).unwrap();
    assert_eq!(from_empty_object, defaults);
}

#[test]
fn every_named_enum_preserves_its_wire_values() {
    assert_wire_json::<Vec<ExitPolicy>>(json!(["keep", "stopAll"]));
    assert_wire_json::<Vec<LogSource>>(json!(["file", "stdout"]));
    assert_wire_json::<Vec<LogSourceChoice>>(json!(["auto", "file", "stdout"]));
    assert_wire_json::<Vec<LogLevel>>(json!([
        "TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL", "UNKNOWN"
    ]));
    assert_wire_json::<Vec<EncodingOverride>>(json!(["auto", "utf8", "gbk"]));
    assert_wire_json::<Vec<DiscoverySource>>(json!(["scan", "manual"]));
    assert_wire_json::<Vec<BuildStatus>>(json!(["running", "success", "failure", "cancelled"]));
    assert_wire_json::<Vec<LogCleanupScope>>(json!(["current", "legacyDefault"]));
    assert_wire_json::<Vec<SearchLevel>>(json!([
        "TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"
    ]));
    assert_wire_json::<Vec<PortChangeReason>>(json!(["user-changed", "bind-failed"]));
    assert_wire_json::<Vec<UpdaterState>>(json!([
        "idle",
        "checking",
        "available",
        "downloading",
        "downloaded",
        "not-available",
        "error"
    ]));
    assert_wire_json::<Vec<IpcErrorCode>>(json!([
        "VALIDATION_ERROR",
        "NOT_FOUND",
        "CONFLICT",
        "NOT_IMPLEMENTED",
        "INTERNAL"
    ]));
    assert!(serde_json::from_value::<SearchLevel>(json!("UNKNOWN")).is_err());
}

#[test]
fn project_jdk_and_maven_dtos_round_trip_all_fields() {
    let mut full_project = minimal_project_json();
    let object = full_project.as_object_mut().unwrap();
    object.insert("logFilePath".into(), json!("C:\\logs\\demo.log"));
    object.insert("encodingOverride".into(), json!("gbk"));
    object.insert("mavenId".into(), json!("maven1"));
    object.insert("buildCommand".into(), json!("clean package -DskipTests"));
    object.insert("buildDir".into(), json!("C:\\apps"));
    assert_wire_json::<Project>(full_project.clone());

    let mut project_input = full_project.clone();
    project_input
        .as_object_mut()
        .unwrap()
        .insert("id".into(), json!("p1"));
    assert_wire_json::<ProjectInput>(project_input);

    assert_wire_json::<ProjectRuntimeState>(json!({
        "status": "ABNORMAL_EXIT",
        "pid": 42,
        "startTime": 1700000000000u64,
        "uptimeMs": 1234,
        "exitCode": 1,
        "note": "外部退出"
    }));

    let mut with_runtime = full_project;
    with_runtime.as_object_mut().unwrap().extend([
        ("status".into(), json!("RUNNING")),
        ("pid".into(), json!(42)),
        ("startTime".into(), json!(1700000000000u64)),
        ("uptimeMs".into(), json!(1234)),
        ("exitCode".into(), json!(0)),
        ("note".into(), json!("重识别")),
    ]);
    assert_wire_json::<ProjectWithRuntime>(with_runtime);

    let jdk = json!({
        "id": "jdk1",
        "name": "Temurin 17.0.9",
        "homePath": "C:\\jdk17",
        "version": "17.0.9",
        "vendor": "Eclipse Adoptium",
        "source": "manual"
    });
    assert_wire_json::<Jdk>(jdk.clone());
    assert_wire_json::<JdkValidation>(json!({
        "ok": true,
        "jdk": jdk,
        "error": "warning"
    }));

    let maven = json!({
        "id": "maven1",
        "name": "Apache Maven 3.9.9",
        "homePath": "C:\\maven",
        "version": "3.9.9",
        "settingsPath": "C:\\maven\\conf\\settings.xml",
        "localRepoPath": "D:\\m2\\repository",
        "source": "scan"
    });
    assert_wire_json::<Maven>(maven.clone());
    assert_wire_json::<MavenValidation>(json!({
        "ok": true,
        "maven": maven,
        "error": "warning",
        "settingsLocalRepo": "D:\\m2\\repository",
        "defaultSettingsPath": "C:\\maven\\conf\\settings.xml"
    }));
}

#[test]
fn build_log_and_search_dtos_round_trip_all_fields() {
    assert_wire_json::<BuildState>(json!({
        "projectId": "p1",
        "status": "success",
        "commandLine": "mvn clean package",
        "workDir": "C:\\apps",
        "startedAt": 1700000000000u64,
        "durationMs": 55,
        "exitCode": 0,
        "lines": ["BUILD SUCCESS"]
    }));
    assert_wire_json::<BuildOutputEvent>(json!({
        "projectId": "p1",
        "lines": ["one", "two"]
    }));
    assert_wire_json::<BuildStatusEvent>(json!({
        "projectId": "p1",
        "status": "failure",
        "exitCode": 1,
        "durationMs": 55
    }));
    assert_wire_json::<LogLine>(json!({
        "lineNo": 7,
        "text": "ERROR failed",
        "level": "ERROR",
        "timestamp": 1700000000000u64
    }));
    assert_wire_json::<LogChunk>(json!({
        "projectId": "p1",
        "source": "stdout",
        "lines": ["one", "two"]
    }));
    assert_wire_json::<LogCleanupResult>(json!({
        "scope": "legacyDefault",
        "logsDir": "C:\\logs",
        "freedBytes": 100,
        "deletedFiles": 2,
        "remainingBytes": 50,
        "activeBytes": 20,
        "errors": ["locked"],
        "cleanedAt": "2026-12-29T00:00:00Z"
    }));
    assert_wire_json::<LogStorageInfo>(json!({
        "logsDir": "D:\\logs",
        "defaultLogsDir": "C:\\logs",
        "totalBytes": 100,
        "activeBytes": 20,
        "lastCleanupAt": "2026-12-29T00:00:00Z",
        "errors": ["locked"],
        "storageError": "unavailable"
    }));
    assert_wire_json::<SearchParams>(json!({
        "projectId": "p1",
        "keyword": "failed",
        "level": "FATAL",
        "startTime": "2026-12-29T00:00:00Z",
        "endTime": "2026-12-29T01:00:00Z",
        "maxResults": 50,
        "contextLines": 2
    }));
    assert_wire_json::<LogMatch>(json!({
        "lineNo": 7,
        "text": "FATAL failed",
        "timestamp": "2026-12-29T00:00:00Z"
    }));
    assert_wire_json::<SearchResult>(json!({
        "matches": [{ "lineNo": 7, "text": "hit", "timestamp": "2026-12-29T00:00:00Z" }],
        "truncated": true
    }));
    assert_wire_json::<ReadHistoryParams>(json!({
        "projectId": "p1",
        "lines": 200,
        "source": "auto"
    }));
    assert_wire_json::<ReadHistoryResult>(json!({
        "source": "file",
        "lines": ["one", "two"]
    }));
}

#[test]
fn operation_event_and_service_dtos_round_trip_all_fields() {
    assert_wire_json::<OpResult>(json!({
        "ok": false,
        "pid": 42,
        "status": "ABNORMAL_EXIT",
        "durationMs": 10,
        "error": "failed",
        "note": "degraded"
    }));
    assert_wire_json::<BatchResult>(json!({
        "results": [
            { "id": "p1", "ok": false, "error": "failed" },
            { "id": "p2", "ok": true }
        ]
    }));
    assert_wire_json::<StatusChangedEvent>(json!({
        "projectId": "p1",
        "status": "STOPPED",
        "pid": 42,
        "exitCode": 0,
        "startTime": 1700000000000u64,
        "note": "外部退出"
    }));
    assert_wire_json::<LogAppendedEvent>(json!({
        "projectId": "p1",
        "source": "stdout",
        "lines": ["one"]
    }));
    assert_wire_json::<ScanProgressEvent>(json!({"scanned": 10, "found": 2}));
    assert_wire_json::<PortChangedEvent>(json!({
        "port": 7777,
        "reason": "bind-failed",
        "occupantName": "java.exe"
    }));
    assert_wire_json::<McpInfo>(json!({
        "enabled": false,
        "port": 7777,
        "url": "http://127.0.0.1:7777/mcp",
        "bridgeCommand": "javamgr --mcp-stdio",
        "error": "occupied",
        "occupantName": "java.exe"
    }));
    assert_wire_json::<WebInfo>(json!({
        "enabled": true,
        "port": 7790,
        "url": "http://127.0.0.1:7790",
        "error": "warning"
    }));
    assert_wire_json::<EventLoopMetrics>(json!({
        "lastMs": 1.5,
        "p95Ms": 2.5,
        "samples": 30,
        "windowMs": 30000,
        "sustainedHigh": false
    }));
    assert_wire_json::<McpProjectSummary>(json!({
        "id": "p1",
        "name": "Demo",
        "status": "RUNNING",
        "pid": 42,
        "jarPath": "C:\\apps\\demo.jar",
        "jdkName": "Temurin 17",
        "uptimeMs": 100,
        "exitCode": 0
    }));
}

#[test]
fn jar_updater_and_run_record_dtos_round_trip_all_fields() {
    assert_wire_json::<JarScanEntry>(json!({
        "path": "C:\\apps\\demo.jar",
        "suggestedName": "demo",
        "sizeBytes": 1024,
        "mtimeIso": "2026-12-29T00:00:00Z",
        "alreadyManaged": false
    }));
    assert_wire_json::<JarScanResult>(json!({
        "jars": [{
            "path": "C:\\apps\\demo.jar",
            "suggestedName": "demo",
            "sizeBytes": 1024,
            "mtimeIso": "2026-12-29T00:00:00Z",
            "alreadyManaged": true
        }],
        "truncated": true,
        "skippedDirs": ["C:\\denied"]
    }));
    assert_wire_json::<UpdaterStatus>(json!({
        "state": "downloading",
        "version": "0.9.0",
        "percent": 12.5,
        "transferred": 100,
        "total": 800,
        "bytesPerSecond": 25.5,
        "error": "warning"
    }));
    assert_wire_json::<RunRecord>(json!({
        "projectId": "p1",
        "pid": 42,
        "startTime": 1700000000000u64,
        "logSource": "stdout",
        "runId": "run1"
    }));
}

#[test]
fn every_optional_dto_field_is_omitted_when_unset() {
    let mut input = minimal_project_json();
    input.as_object_mut().unwrap().remove("id");
    assert_wire_json::<ProjectInput>(input);
    assert_wire_json::<ProjectRuntimeState>(json!({"status": "STOPPED"}));

    let mut with_runtime = minimal_project_json();
    with_runtime
        .as_object_mut()
        .unwrap()
        .insert("status".into(), json!("STARTING"));
    assert_wire_json::<ProjectWithRuntime>(with_runtime);

    assert_wire_json::<JdkValidation>(json!({"ok": false}));
    assert_wire_json::<MavenValidation>(json!({"ok": false}));
    assert_wire_json::<BuildState>(json!({
        "projectId": "p1",
        "status": "running",
        "commandLine": "mvn package",
        "workDir": "C:\\apps",
        "startedAt": 1700000000000u64,
        "lines": []
    }));
    assert_wire_json::<BuildStatusEvent>(json!({"projectId": "p1", "status": "running"}));
    assert_wire_json::<LogLine>(json!({"lineNo": 1, "text": "plain", "level": "UNKNOWN"}));
    assert_wire_json::<LogStorageInfo>(json!({
        "logsDir": "D:\\logs",
        "defaultLogsDir": "C:\\logs",
        "totalBytes": 0,
        "activeBytes": 0,
        "errors": []
    }));
    assert_wire_json::<SearchParams>(json!({"projectId": "p1"}));
    assert_wire_json::<LogMatch>(json!({"lineNo": 1, "text": "plain"}));
    assert_wire_json::<ReadHistoryParams>(json!({"projectId": "p1"}));
    assert_wire_json::<OpResult>(json!({"ok": true}));
    assert_wire_json::<BatchResult>(json!({"results": [{"id": "p1", "ok": true}]}));
    assert_wire_json::<StatusChangedEvent>(json!({"projectId": "p1", "status": "STARTING"}));
    assert_wire_json::<PortChangedEvent>(json!({"port": 7777, "reason": "user-changed"}));
    assert_wire_json::<McpInfo>(json!({
        "enabled": true,
        "port": 7777,
        "url": "http://127.0.0.1:7777/mcp",
        "bridgeCommand": "javamgr --mcp-stdio"
    }));
    assert_wire_json::<WebInfo>(json!({
        "enabled": true,
        "port": 7790,
        "url": "http://127.0.0.1:7790"
    }));
    assert_wire_json::<McpProjectSummary>(json!({
        "id": "p1",
        "name": "Demo",
        "status": "STOPPED",
        "jarPath": "C:\\apps\\demo.jar",
        "jdkName": "Temurin 17"
    }));
    assert_wire_json::<UpdaterStatus>(json!({"state": "idle"}));
    assert_wire_json::<RunRecord>(json!({
        "projectId": "p1",
        "pid": 42,
        "startTime": 1700000000000u64,
        "logSource": "file"
    }));
}

#[test]
fn app_error_matches_the_structured_ipc_error_shape() {
    let error = AppError {
        code: IpcErrorCode::ValidationError,
        message: "invalid project".into(),
        details: Some(json!({"field": "jarPath"})),
    };
    assert_eq!(error.to_string(), "invalid project");
    assert_wire_json::<AppError>(json!({
        "code": "VALIDATION_ERROR",
        "message": "invalid project",
        "details": {"field": "jarPath"}
    }));
    assert_wire_json::<AppError>(json!({
        "code": "NOT_FOUND",
        "message": "missing"
    }));
}

#[test]
fn app_error_round_trips_explicit_null_details() {
    let expected = json!({
        "code": "INTERNAL",
        "message": "failed",
        "details": null
    });
    let decoded: AppError = serde_json::from_value(expected.clone()).unwrap();

    assert_eq!(decoded.details, Some(Value::Null));
    assert_eq!(serde_json::to_value(decoded).unwrap(), expected);
}

#[test]
fn event_channel_names_match_the_legacy_contract() {
    assert_eq!(
        [
            PROC_STATUS_CHANGED,
            LOG_APPENDED,
            JDK_SCAN_PROGRESS,
            MCP_PORT_CHANGED,
            BUILD_OUTPUT,
            BUILD_STATUS_CHANGED,
            UPDATER_STATUS,
        ],
        [
            "proc:statusChanged",
            "log:appended",
            "jdk:scanProgress",
            "mcp:portChanged",
            "build:output",
            "build:statusChanged",
            "updater:status",
        ]
    );
}

#[test]
fn event_bus_broadcasts_channel_and_json_payload() {
    let bus = EventBus::new(8);
    let mut receiver = bus.subscribe();
    let result: AppResult<()> = bus.emit(
        PROC_STATUS_CHANGED,
        json!({"projectId": "p1", "status": "RUNNING"}),
    );
    result.unwrap();

    let frame = receiver.try_recv().unwrap();
    assert_eq!(frame.channel, PROC_STATUS_CHANGED);
    assert_eq!(
        serde_json::to_value(frame).unwrap(),
        json!({
            "channel": "proc:statusChanged",
            "payload": {"projectId": "p1", "status": "RUNNING"}
        })
    );
}

#[test]
fn event_bus_ignores_missing_subscribers_but_reports_serialization_errors() {
    struct FailingPayload;

    impl Serialize for FailingPayload {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            Err(serde::ser::Error::custom("payload boom"))
        }
    }

    let bus = EventBus::new(8);
    bus.emit(LOG_APPENDED, json!({"lines": []})).unwrap();
    let error = bus.emit(LOG_APPENDED, FailingPayload).unwrap_err();
    assert_eq!(error.code, IpcErrorCode::Internal);
    assert!(error.message.contains("payload boom"));
}
