use std::{
    collections::{BTreeSet, HashMap},
    net::Ipv4Addr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    body::{Body, Bytes},
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post as axum_post,
    Json, Router,
};
use futures_util::{stream, StreamExt};
use java_mgr::{
    contracts::McpInfo,
    error::{AppError, AppResult, IpcErrorCode},
    mcp::{
        discover_main_instance_port, probe_javamgr_server, run_stdio_bridge_with_options,
        BridgeDiscoveryOptions, McpBackend, McpHost, McpPortControl, PortProbeResult,
    },
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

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

fn info_for(port: u16) -> McpInfo {
    McpInfo {
        enabled: false,
        port,
        url: format!("http://127.0.0.1:{port}/mcp"),
        bridge_command: "javamgr.exe --mcp-stdio".to_owned(),
        error: None,
        occupant_name: None,
    }
}

struct FakeBackend {
    enabled: AtomicBool,
    port: AtomicU16,
    port_file: PathBuf,
    info: Mutex<McpInfo>,
    calls: Mutex<Vec<(String, Value)>>,
    next_result: Mutex<Option<AppResult<Value>>>,
}

impl FakeBackend {
    fn new(port: u16, port_file: PathBuf) -> Self {
        Self {
            enabled: AtomicBool::new(true),
            port: AtomicU16::new(port),
            port_file,
            info: Mutex::new(info_for(port)),
            calls: Mutex::new(Vec::new()),
            next_result: Mutex::new(None),
        }
    }

    fn set_port(&self, port: u16) {
        self.port.store(port, Ordering::SeqCst);
    }

    fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().expect("calls lock").clone()
    }

    fn fail_next(&self, error: AppError) {
        *self.next_result.lock().expect("result lock") = Some(Err(error));
    }

    fn return_next(&self, payload: Value) {
        *self.next_result.lock().expect("result lock") = Some(Ok(payload));
    }
}

#[async_trait]
impl McpBackend for FakeBackend {
    async fn call_tool(&self, name: &str, args: Value) -> AppResult<Value> {
        self.calls
            .lock()
            .expect("calls lock")
            .push((name.to_owned(), args.clone()));
        if let Some(result) = self.next_result.lock().expect("result lock").take() {
            return result;
        }
        Ok(json!({ "ok": true, "tool": name, "arguments": args }))
    }

    fn version(&self) -> String {
        "9.8.7-test".to_owned()
    }

    fn mcp_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    fn mcp_port(&self) -> u16 {
        self.port.load(Ordering::SeqCst)
    }

    fn mcp_port_file(&self) -> PathBuf {
        self.port_file.clone()
    }

    fn bridge_command(&self) -> String {
        "javamgr.exe --mcp-stdio".to_owned()
    }

    fn mcp_info(&self) -> McpInfo {
        self.info.lock().expect("info lock").clone()
    }

    fn set_mcp_info(&self, info: McpInfo) {
        *self.info.lock().expect("info lock") = info;
    }
}

struct FakePortControl {
    listener: Mutex<Option<TcpListener>>,
    javamgr: bool,
    pid: u32,
    image: String,
    kill_calls: AtomicUsize,
}

impl FakePortControl {
    fn new(listener: TcpListener, javamgr: bool, image: &str) -> Self {
        Self {
            listener: Mutex::new(Some(listener)),
            javamgr,
            pid: 4321,
            image: image.to_owned(),
            kill_calls: AtomicUsize::new(0),
        }
    }

    fn kill_calls(&self) -> usize {
        self.kill_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl McpPortControl for FakePortControl {
    async fn probe(&self, _port: u16, _timeout: Duration) -> PortProbeResult {
        let server_name = if self.javamgr { "javamgr" } else { "other-mcp" };
        PortProbeResult {
            ok: self.javamgr,
            server_name: Some(server_name.to_owned()),
            reason: (!self.javamgr).then(|| "other MCP server".to_owned()),
        }
    }

    async fn listening_pid(&self, _port: u16) -> Option<u32> {
        Some(self.pid)
    }

    async fn image_name(&self, pid: u32) -> Option<String> {
        (pid == self.pid).then(|| self.image.clone())
    }

    async fn kill_javamgr(&self, pid: u32) -> bool {
        assert_eq!(pid, self.pid);
        self.kill_calls.fetch_add(1, Ordering::SeqCst);
        self.listener.lock().expect("listener lock").take();
        true
    }
}

async fn free_port() -> u16 {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind ephemeral port")
        .local_addr()
        .expect("ephemeral local address")
        .port()
}

#[derive(Clone)]
enum DummyBehavior {
    OutOfOrder,
    Sse,
    SseMultiData,
    Hanging,
    HttpError,
    Probe,
    ProbeLarge,
}

#[derive(Clone)]
struct DummyHttpState {
    behavior: DummyBehavior,
    requests: Arc<Mutex<Vec<Value>>>,
}

struct DummyServer {
    port: u16,
    requests: Arc<Mutex<Vec<Value>>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl DummyServer {
    async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if tokio::time::timeout(Duration::from_secs(1), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = self.task.await;
        }
    }
}

async fn dummy_handler(State(state): State<DummyHttpState>, body: Bytes) -> Response {
    if matches!(state.behavior, DummyBehavior::ProbeLarge) {
        return Json(json!({
            "jsonrpc":"2.0",
            "id":1,
            "result":{
                "protocolVersion":"2025-11-25",
                "capabilities":{},
                "serverInfo":{"name":"javamgr","version":"1.0"},
                "padding":"x".repeat(1_048_600)
            }
        }))
        .into_response();
    }
    let request: Value = serde_json::from_slice(&body).expect("dummy request JSON");
    state
        .requests
        .lock()
        .expect("dummy requests lock")
        .push(request.clone());
    if request["method"] == "initialize" {
        let version = request
            .pointer("/params/protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("2025-11-25");
        return Json(json!({
            "jsonrpc":"2.0",
            "id":request["id"],
            "result":{
                "protocolVersion":version,
                "capabilities":{"tools":{"listChanged":true}},
                "serverInfo":{"name":"javamgr","version":"1.0"}
            }
        }))
        .into_response();
    }
    match state.behavior {
        DummyBehavior::OutOfOrder => {
            let id = request["id"].as_u64().expect("numeric request id");
            tokio::time::sleep(Duration::from_millis(if id == 20 { 250 } else { 25 })).await;
            Json(json!({"jsonrpc":"2.0","id":id,"result":{"delayed":id}})).into_response()
        }
        DummyBehavior::Sse => {
            let chunks = vec![
                (25, "data: {\"jsonrpc\":\"2.0\",\"id\":30,"),
                (50, "\"result\":{\"part\":1}}\n\n"),
                (
                    500,
                    "data: {\"jsonrpc\":\"2.0\",\"id\":31,\"result\":{\"part\":2}}\n\n",
                ),
            ];
            let events = stream::iter(chunks).then(|(delay, chunk)| async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                Ok::<Bytes, std::io::Error>(Bytes::from(chunk))
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(events))
                .expect("SSE response")
        }
        DummyBehavior::SseMultiData => {
            let events = stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from(
                "data: {\"jsonrpc\":\"2.0\",\ndata: \"id\":60,\ndata: \"result\":{\"ok\":true}}\n\n",
            ))]);
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(events))
                .expect("multi-data SSE response")
        }
        DummyBehavior::Hanging => std::future::pending::<Response>().await,
        DummyBehavior::HttpError => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"JSON error page must not reach stdout"})),
        )
            .into_response(),
        DummyBehavior::Probe | DummyBehavior::ProbeLarge => {
            unreachable!("probe behaviors only handle initialize")
        }
    }
}

async fn spawn_dummy_server(behavior: DummyBehavior) -> DummyServer {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("dummy HTTP listener");
    let port = listener.local_addr().expect("dummy HTTP address").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let state = DummyHttpState {
        behavior,
        requests: requests.clone(),
    };
    let app = Router::new()
        .route("/mcp", axum_post(dummy_handler))
        .with_state(state);
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
        {
            eprintln!("dummy HTTP server failed: {error}");
        }
    });
    DummyServer {
        port,
        requests,
        shutdown: Some(shutdown),
        task,
    }
}

async fn running_host() -> (McpHost, Arc<FakeBackend>, u16, TempDir) {
    let temp = tempfile::tempdir().expect("temp dir");
    let port = free_port().await;
    let backend = Arc::new(FakeBackend::new(port, temp.path().join("mcp.port")));
    let host = McpHost::new(backend.clone());
    let info = host.start().await.expect("start MCP host");
    assert!(info.enabled, "host should start: {info:?}");
    (host, backend, port, temp)
}

async fn post(port: u16, body: Value) -> reqwest::Response {
    post_raw(port, body.to_string()).await
}

async fn post_raw(port: u16, body: String) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(body)
        .send()
        .await
        .expect("POST /mcp")
}

fn initialize(id: i32) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "rust-test", "version": "1.0" }
        }
    })
}

async fn call_tool(port: u16, id: i32, name: &str, arguments: Value) -> Value {
    post(
        port,
        json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":"tools/call",
            "params":{"name":name,"arguments":arguments}
        }),
    )
    .await
    .json()
    .await
    .expect("tools/call JSON")
}

#[tokio::test]
async fn initialize_is_stateless_and_reports_javamgr() {
    let (host, _backend, port, _temp) = running_host().await;
    let response = post(port, initialize(1)).await;
    assert_eq!(response.status(), 200);
    assert!(response.headers().get("mcp-session-id").is_none());
    let body: Value = response.json().await.expect("initialize JSON");
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 1);
    assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(body["result"]["serverInfo"]["name"], "javamgr");
    assert_eq!(body["result"]["serverInfo"]["version"], "9.8.7-test");
    assert_eq!(body["result"]["capabilities"]["tools"]["listChanged"], true);
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn tools_list_has_exact_names_and_versioned_input_schemas() {
    let (host, _backend, port, _temp) = running_host().await;
    let body: Value = post(port, json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
        .await
        .json()
        .await
        .expect("tools/list JSON");
    let tools: HashMap<String, Value> = body["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().expect("tool name").to_owned(),
                tool.clone(),
            )
        })
        .collect();
    let actual: BTreeSet<String> = tools.keys().cloned().collect();
    let expected: BTreeSet<String> = TOOL_NAMES.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(actual, expected);
    assert_eq!(tools.len(), 16);

    for name in ["list_projects", "list_jdks", "list_mavens"] {
        assert_eq!(
            tools[name]["inputSchema"],
            json!({"type":"object","properties":{}}),
            "no-argument schema for {name}"
        );
    }
    for name in [
        "get_status",
        "start_project",
        "stop_project",
        "restart_project",
        "read_logs",
        "search_logs",
        "create_project",
        "update_project",
        "delete_project",
        "start_all_projects",
        "stop_all_projects",
        "scan_jars",
        "batch_create_projects",
    ] {
        assert_eq!(tools[name]["inputSchema"]["type"], "object", "{name}");
        assert_eq!(
            tools[name]["inputSchema"]["additionalProperties"], false,
            "{name}"
        );
        assert_eq!(
            tools[name]["inputSchema"]["$schema"], "http://json-schema.org/draft-07/schema#",
            "{name}"
        );
    }

    let stop = &tools["stop_project"]["inputSchema"];
    assert_eq!(stop["required"], json!(["project"]));
    assert_eq!(stop["properties"]["project"]["type"], "string");
    assert_eq!(stop["properties"]["project"]["minLength"], 1);
    assert_eq!(stop["properties"]["timeoutMs"]["type"], "integer");
    assert_eq!(stop["properties"]["timeoutMs"]["minimum"], 100);
    assert_eq!(stop["properties"]["timeoutMs"]["maximum"], 120000);
    assert_eq!(stop["properties"]["timeoutMs"]["default"], 8000);
    assert_eq!(
        tools["restart_project"]["inputSchema"]["properties"]["stopTimeoutMs"]["default"],
        8000
    );

    let read = &tools["read_logs"]["inputSchema"]["properties"];
    assert_eq!(read["lines"]["default"], 200);
    assert_eq!(read["lines"]["minimum"], 1);
    assert_eq!(read["lines"]["maximum"], 10000);
    assert_eq!(read["source"]["default"], "auto");
    assert_eq!(read["source"]["enum"], json!(["auto", "file", "stdout"]));

    let search = &tools["search_logs"]["inputSchema"]["properties"];
    assert_eq!(search["maxResults"]["default"], 200);
    assert_eq!(search["contextLines"]["default"], 0);
    assert_eq!(search["contextLines"]["maximum"], 50);
    assert_eq!(
        search["level"]["enum"],
        json!(["TRACE", "DEBUG", "INFO", "WARN", "ERROR", "FATAL"])
    );

    let create = &tools["create_project"]["inputSchema"];
    assert_eq!(create["required"], json!(["name", "jarPath", "jdkId"]));
    assert_eq!(create["properties"]["jvmArgs"]["default"], json!([]));
    assert_eq!(create["properties"]["programArgs"]["default"], json!([]));
    assert_eq!(create["properties"]["envVars"]["default"], json!({}));
    assert_eq!(
        create["properties"]["encodingOverride"]["enum"],
        json!(["auto", "utf8", "gbk"])
    );

    let update = &tools["update_project"]["inputSchema"]["properties"];
    assert_eq!(update["logFilePath"]["anyOf"][1]["type"], "null");
    assert_eq!(update["mavenId"]["anyOf"][1]["type"], "null");
    assert_eq!(update["buildCommand"]["anyOf"][1]["type"], "null");
    assert_eq!(
        tools["delete_project"]["inputSchema"]["required"],
        json!(["project", "confirm"])
    );
    assert_eq!(
        tools["delete_project"]["inputSchema"]["properties"]["confirm"]["type"],
        "boolean"
    );
    assert_eq!(
        tools["scan_jars"]["inputSchema"]["required"],
        json!(["rootDir"])
    );

    let batch = &tools["batch_create_projects"]["inputSchema"]["properties"];
    assert_eq!(batch["skipExisting"]["default"], true);
    assert_eq!(batch["projects"]["minItems"], 1);
    assert_eq!(batch["projects"]["maxItems"], 200);
    let item = &batch["projects"]["items"];
    assert_eq!(item["required"], json!(["name", "jarPath", "jdkId"]));
    assert_eq!(item["properties"]["jvmArgs"]["default"], json!([]));
    assert_eq!(item["properties"]["envVars"]["default"], json!({}));
    assert_eq!(
        item["properties"]["encodingOverride"]["description"],
        "可选：stdout 编码覆盖"
    );
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn tools_call_returns_json_text_and_applies_schema_defaults() {
    let (host, backend, port, _temp) = running_host().await;
    let body: Value = post(
        port,
        json!({
            "jsonrpc":"2.0",
            "id":3,
            "method":"tools/call",
            "params":{"name":"stop_project","arguments":{"project":"demo"}}
        }),
    )
    .await
    .json()
    .await
    .expect("tools/call JSON");
    assert!(body.get("error").is_none());
    assert!(body["result"].get("isError").is_none());
    assert_eq!(body["result"]["content"][0]["type"], "text");
    let text = body["result"]["content"][0]["text"]
        .as_str()
        .expect("JSON text payload");
    let payload: Value = serde_json::from_str(text).expect("structured text JSON");
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["tool"], "stop_project");
    assert_eq!(payload["arguments"]["timeoutMs"], 8000);
    assert_eq!(
        backend.calls(),
        vec![(
            "stop_project".to_owned(),
            json!({"project":"demo","timeoutMs":8000})
        )]
    );
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn domain_errors_are_tool_results_not_json_rpc_errors() {
    let (host, backend, port, _temp) = running_host().await;
    backend.fail_next(AppError {
        code: IpcErrorCode::Conflict,
        message: "项目正在运行".to_owned(),
        details: Some(json!({"project":"demo"})),
    });
    let body: Value = post(
        port,
        json!({
            "jsonrpc":"2.0","id":4,"method":"tools/call",
            "params":{"name":"delete_project","arguments":{"project":"demo","confirm":false}}
        }),
    )
    .await
    .json()
    .await
    .expect("domain error JSON");
    assert!(body.get("error").is_none());
    assert_eq!(body["result"]["isError"], true);
    let payload: Value = serde_json::from_str(
        body["result"]["content"][0]["text"]
            .as_str()
            .expect("error JSON text"),
    )
    .expect("domain error payload");
    assert_eq!(payload, json!({"error":"项目正在运行","code":"CONFLICT"}));
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn schema_invalid_arguments_are_rejected_before_backend() {
    let (host, backend, port, _temp) = running_host().await;
    let valid_batch_item = json!({"name":"demo","jarPath":"D:\\demo.jar","jdkId":"jdk-17"});
    let cases = vec![
        ("get_status", json!({})),
        ("get_status", json!({"project":"demo","extra":true})),
        ("get_status", json!({"project":7})),
        ("stop_project", json!({"project":"demo","timeoutMs":99})),
        ("stop_project", json!({"project":"demo","timeoutMs":120001})),
        ("stop_project", json!({"project":"demo","timeoutMs":8000.5})),
        ("read_logs", json!({"project":"","source":"auto"})),
        ("read_logs", json!({"project":"demo","source":"invalid"})),
        (
            "update_project",
            json!({"project":"demo","logFilePath":false}),
        ),
        ("delete_project", json!({"project":"demo"})),
        ("delete_project", json!({"project":"demo","confirm":"yes"})),
        ("batch_create_projects", json!({"projects":[]})),
        (
            "batch_create_projects",
            json!({"projects":vec![valid_batch_item.clone();201]}),
        ),
        (
            "batch_create_projects",
            json!({"projects":[{"name":"demo","jarPath":"D:\\demo.jar"}]}),
        ),
        (
            "batch_create_projects",
            json!({"projects":[{"name":"demo","jarPath":"D:\\demo.jar","jdkId":"jdk-17","jvmArgs":"bad"}]}),
        ),
        (
            "create_project",
            json!({"name":"demo","jarPath":"D:\\demo.jar","jdkId":"jdk-17","envVars":{"A":1}}),
        ),
    ];

    for (index, (name, arguments)) in cases.into_iter().enumerate() {
        let body = call_tool(port, 100 + index as i32, name, arguments).await;
        assert_eq!(body["error"]["code"], -32602, "case {index}: {name}");
        assert!(body.get("result").is_none(), "case {index}: {name}");
    }
    assert!(backend.calls().is_empty(), "invalid input reached backend");
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn nullable_update_fields_remain_valid_and_reach_backend() {
    let (host, backend, port, _temp) = running_host().await;
    let arguments = json!({
        "project":"demo",
        "logFilePath":null,
        "encodingOverride":null,
        "mavenId":null,
        "buildCommand":null,
        "buildDir":null
    });
    let body = call_tool(port, 120, "update_project", arguments.clone()).await;
    assert!(body.get("error").is_none());
    assert!(body["result"].get("isError").is_none());
    assert_eq!(
        backend.calls(),
        vec![("update_project".to_owned(), arguments)]
    );
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn operation_ok_false_payloads_are_tool_errors() {
    let (host, backend, port, _temp) = running_host().await;
    for (index, name) in ["start_project", "stop_project", "restart_project"]
        .into_iter()
        .enumerate()
    {
        backend.return_next(json!({"ok":false,"error":"operation failed"}));
        let body = call_tool(port, 130 + index as i32, name, json!({"project":"demo"})).await;
        assert_eq!(body["result"]["isError"], true, "{name}");
        let payload: Value = serde_json::from_str(
            body["result"]["content"][0]["text"]
                .as_str()
                .expect("operation error text"),
        )
        .expect("operation error JSON");
        assert_eq!(payload["error"], "operation failed");
    }
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn batch_create_is_error_only_when_every_creation_fails() {
    let (host, backend, port, _temp) = running_host().await;
    let arguments = json!({
        "projects":[{"name":"demo","jarPath":"D:\\demo.jar","jdkId":"jdk-17"}]
    });
    for (index, (payload, expect_error)) in [
        (json!({"created":1,"skipped":0,"failed":1}), false),
        (json!({"created":0,"skipped":0,"failed":2}), true),
        (json!({"created":2,"skipped":0,"failed":0}), false),
    ]
    .into_iter()
    .enumerate()
    {
        backend.return_next(payload);
        let body = call_tool(
            port,
            140 + index as i32,
            "batch_create_projects",
            arguments.clone(),
        )
        .await;
        assert_eq!(
            body["result"].get("isError").and_then(Value::as_bool),
            expect_error.then_some(true),
            "batch case {index}"
        );
    }
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn log_error_payloads_are_tool_errors_even_when_backend_returns_ok() {
    let (host, backend, port, _temp) = running_host().await;
    for (index, name) in ["read_logs", "search_logs"].into_iter().enumerate() {
        backend.return_next(json!({"error":"log unavailable"}));
        let body = call_tool(port, 150 + index as i32, name, json!({"project":"demo"})).await;
        assert_eq!(body["result"]["isError"], true, "{name}");
        let payload: Value = serde_json::from_str(
            body["result"]["content"][0]["text"]
                .as_str()
                .expect("log error text"),
        )
        .expect("log error JSON");
        assert_eq!(payload, json!({"error":"log unavailable"}));
    }
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn every_tool_preserves_ok_error_payload_and_marks_it_as_error() {
    let (host, backend, port, _temp) = running_host().await;
    let cases = [
        ("get_status", json!({"project":"demo"})),
        (
            "create_project",
            json!({"name":"demo","jarPath":"D:\\demo.jar","jdkId":"jdk-17"}),
        ),
        ("update_project", json!({"project":"demo","name":"renamed"})),
        ("delete_project", json!({"project":"demo","confirm":true})),
        ("scan_jars", json!({"rootDir":"D:\\bad"})),
        ("list_projects", json!({})),
        ("start_project", json!({"project":"demo"})),
    ];
    for (index, (name, arguments)) in cases.into_iter().enumerate() {
        let original = json!({
            "error":"domain failure",
            "code":"PAYLOAD_CODE",
            "context":{"preserve":true},
            "items":[1,2,3]
        });
        backend.return_next(original.clone());
        let body = call_tool(port, 160 + index as i32, name, arguments).await;
        assert_eq!(body["result"]["isError"], true, "{name}");
        let payload: Value = serde_json::from_str(
            body["result"]["content"][0]["text"]
                .as_str()
                .expect("original error text"),
        )
        .expect("original error JSON");
        assert_eq!(
            payload, original,
            "{name} dropped or changed payload fields"
        );
    }
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn null_and_non_string_error_fields_do_not_set_generic_is_error() {
    let (host, backend, port, _temp) = running_host().await;
    for (index, error) in [Value::Null, Value::from(42)].into_iter().enumerate() {
        backend.return_next(json!({"error":error,"ok":true}));
        let body = call_tool(
            port,
            170 + index as i32,
            "get_status",
            json!({"project":"demo"}),
        )
        .await;
        assert!(body["result"].get("isError").is_none());
    }
    backend.return_next(json!({"error":null,"lines":[]}));
    let body = call_tool(port, 172, "read_logs", json!({"project":"demo"})).await;
    assert!(body["result"].get("isError").is_none());
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn tool_specific_err_context_is_preserved() {
    let (host, backend, port, _temp) = running_host().await;

    backend.fail_next(AppError {
        code: IpcErrorCode::Conflict,
        message: "创建失败".to_owned(),
        details: None,
    });
    let created = call_tool(
        port,
        180,
        "create_project",
        json!({"name":"demo","jarPath":"D:\\demo.jar","jdkId":"jdk-17"}),
    )
    .await;
    let created_payload: Value = serde_json::from_str(
        created["result"]["content"][0]["text"]
            .as_str()
            .expect("create error text"),
    )
    .expect("create error JSON");
    assert_eq!(created_payload, json!({"error":"创建失败"}));

    backend.fail_next(AppError {
        code: IpcErrorCode::NotFound,
        message: "扫描失败".to_owned(),
        details: None,
    });
    let scanned = call_tool(port, 181, "scan_jars", json!({"rootDir":"D:\\bad"})).await;
    assert_eq!(scanned["result"]["isError"], true);
    let scanned_payload: Value = serde_json::from_str(
        scanned["result"]["content"][0]["text"]
            .as_str()
            .expect("scan error text"),
    )
    .expect("scan error JSON");
    assert_eq!(
        scanned_payload,
        json!({"error":"扫描失败","rootDir":"D:\\bad"})
    );

    backend.fail_next(AppError {
        code: IpcErrorCode::NotFound,
        message: "读取失败".to_owned(),
        details: None,
    });
    let read = call_tool(
        port,
        182,
        "read_logs",
        json!({"project":"demo","source":"file","lines":50}),
    )
    .await;
    assert_eq!(read["result"]["isError"], true);
    let read_payload: Value = serde_json::from_str(
        read["result"]["content"][0]["text"]
            .as_str()
            .expect("read error text"),
    )
    .expect("read error JSON");
    assert_eq!(
        read_payload,
        json!({"error":"读取失败","source":"file","lines":50})
    );

    backend.fail_next(AppError {
        code: IpcErrorCode::NotFound,
        message: "默认读取失败".to_owned(),
        details: None,
    });
    let read_default = call_tool(port, 183, "read_logs", json!({"project":"demo"})).await;
    assert_eq!(read_default["result"]["isError"], true);
    let read_default_payload: Value = serde_json::from_str(
        read_default["result"]["content"][0]["text"]
            .as_str()
            .expect("default read error text"),
    )
    .expect("default read error JSON");
    assert_eq!(
        read_default_payload,
        json!({"error":"默认读取失败","source":"auto","lines":200})
    );
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn malformed_requests_and_routes_keep_protocol_error_contract() {
    let (host, _backend, port, _temp) = running_host().await;
    let malformed = post_raw(port, "{not-json".to_owned()).await;
    assert_eq!(malformed.status(), 400);
    let malformed: Value = malformed.json().await.expect("parse error JSON");
    assert_eq!(malformed["error"]["code"], -32700);
    assert_eq!(malformed["id"], Value::Null);

    let invalid: Value = post(port, json!({"jsonrpc":"2.0","id":5}))
        .await
        .json()
        .await
        .expect("invalid JSON");
    assert_eq!(invalid["error"]["code"], -32600);
    let unknown: Value = post(
        port,
        json!({"jsonrpc":"2.0","id":6,"method":"unknown/method"}),
    )
    .await
    .json()
    .await
    .expect("method error JSON");
    assert_eq!(unknown["error"]["code"], -32601);
    let unknown_tool: Value = post(
        port,
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"not_a_tool","arguments":{}}}),
    )
    .await
    .json()
    .await
    .expect("tool params error JSON");
    assert_eq!(unknown_tool["error"]["code"], -32602);

    let get = reqwest::get(format!("http://127.0.0.1:{port}/mcp"))
        .await
        .expect("GET /mcp");
    assert_eq!(get.status(), 405);
    assert_eq!(
        get.json::<Value>().await.expect("405 JSON")["error"]["code"],
        -32000
    );
    let missing = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/other"))
        .body("{}")
        .send()
        .await
        .expect("POST unknown route");
    assert_eq!(missing.status(), 404);
    assert_eq!(
        missing.json::<Value>().await.expect("404 JSON")["error"],
        "Not Found"
    );
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn streamable_post_requires_accept_and_json_content_type() {
    let (host, _backend, port, _temp) = running_host().await;
    let unacceptable = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json")
        .body(initialize(9).to_string())
        .send()
        .await
        .expect("missing SSE accept");
    assert_eq!(unacceptable.status(), 406);
    assert_eq!(
        unacceptable.json::<Value>().await.expect("406 JSON")["error"]["code"],
        -32000
    );

    let unsupported = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("content-type", "text/plain")
        .header("accept", "application/json, text/event-stream")
        .body(initialize(10).to_string())
        .send()
        .await
        .expect("plain text content type");
    assert_eq!(unsupported.status(), 415);
    assert_eq!(
        unsupported.json::<Value>().await.expect("415 JSON")["error"]["code"],
        -32000
    );
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn security_rejects_untrusted_host_before_tool_dispatch() {
    let (host, backend, port, _temp) = running_host().await;
    let other_port = port.wrapping_add(1);
    let client = reqwest::Client::new();
    for authority in [
        format!("evil.example:{port}"),
        format!("127.0.0.1.evil.example:{port}"),
        format!("127.0.0.10:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
        format!("127.0.0.1:{other_port}"),
        format!("127.0.0.1:0{port}"),
        format!("evil.example@127.0.0.1:{port}"),
        format!("127.0.0.1:{port}@evil.example"),
        format!("127.0.0.1:{port}.evil.example"),
        format!("127.0.0.1:{port}/mcp"),
        format!("127.0.0.1:{port}?query"),
        format!("127.0.0.1:{port}#fragment"),
        format!("127.0.0.1:{port}, evil.example"),
        "127.0.0.1".to_owned(),
        "127.0.0.1:".to_owned(),
        String::new(),
    ] {
        let response = client
            .post(format!("http://127.0.0.1:{port}/mcp"))
            .header("host", authority.as_str())
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_projects","arguments":{}}}))
            .send()
            .await
            .expect("untrusted Host response");
        assert_eq!(response.status(), 403, "Host: {authority:?}");
        let error: Value = response.json().await.expect("Host rejection JSON");
        assert_eq!(error["error"]["code"], -32000);
        assert!(
            backend.calls().is_empty(),
            "Host reached backend: {authority:?}"
        );
    }
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn security_rejects_untrusted_origin_before_tool_dispatch() {
    let (host, backend, port, _temp) = running_host().await;
    let other_port = port.wrapping_add(1);
    let client = reqwest::Client::new();
    for origin in [
        "null".to_owned(),
        "https://evil.example".to_owned(),
        format!("http://127.0.0.1:{other_port}"),
        format!("https://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
        format!("http://127.0.0.1.evil.example:{port}"),
        format!("http://evil.example@127.0.0.1:{port}"),
        format!("http://127.0.0.1:{port}@evil.example"),
        format!("http://127.0.0.1:{port}/"),
        format!("http://127.0.0.1:{port}?query"),
        format!("http://127.0.0.1:{port}#fragment"),
        format!("http://127.0.0.1:{port} http://evil.example"),
        String::new(),
    ] {
        let response = client
            .post(format!("http://127.0.0.1:{port}/mcp"))
            .header("origin", origin.as_str())
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_projects","arguments":{}}}))
            .send()
            .await
            .expect("untrusted Origin response");
        assert_eq!(response.status(), 403, "Origin: {origin:?}");
        let error: Value = response.json().await.expect("Origin rejection JSON");
        assert_eq!(error["error"]["code"], -32000);
        assert!(
            backend.calls().is_empty(),
            "Origin reached backend: {origin:?}"
        );
    }
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn security_allows_native_clients_and_same_origin_with_bound_port_snapshot() {
    let (host, backend, port, _temp) = running_host().await;
    // A settings save must not change an already-bound listener's authority before reload.
    let configured_port = port.wrapping_add(1);
    backend.set_port(configured_port);
    let request = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_projects","arguments":{}}});
    let native = post(port, request.clone()).await;
    assert_eq!(native.status(), 200);
    let client = reqwest::Client::new();
    let same_origin = client
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("origin", format!("http://127.0.0.1:{port}"))
        .header("accept", "application/json, text/event-stream")
        .json(&request)
        .send()
        .await
        .expect("same Origin response");
    assert_eq!(same_origin.status(), 200);
    assert_eq!(backend.calls().len(), 2);

    let configured_host = client
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("host", format!("127.0.0.1:{configured_port}"))
        .header("accept", "application/json, text/event-stream")
        .json(&request)
        .send()
        .await
        .expect("changed settings Host response");
    assert_eq!(configured_host.status(), 403);
    assert_eq!(backend.calls().len(), 2);
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn security_rejects_missing_and_duplicate_headers_in_http_middleware() {
    let (host, backend, port, _temp) = running_host().await;
    for headers in [
        String::new(),
        format!("Host: 127.0.0.1:{port}\r\nHost: 127.0.0.1:{port}\r\n"),
        format!("Host: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\n"),
    ] {
        let body = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_projects","arguments":{}}}"#;
        let request = format!("POST /mcp HTTP/1.1\r\n{headers}Connection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        let response = tokio::time::timeout(Duration::from_secs(2), async {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .expect("connect MCP");
            stream.write_all(request.as_bytes()).await.expect("write request");
            let mut response = String::new();
            stream.read_to_string(&mut response).await.expect("read response");
            response
        })
        .await
        .expect("raw MCP request timeout");
        assert!(response.starts_with("HTTP/1.1 403"), "unexpected HTTP response: {response}");
        // A JSON-RPC security error proves middleware rejected this, rather than a parser-only 400.
        assert!(response.contains("Forbidden:"), "middleware error missing: {response}");
        assert!(backend.calls().is_empty(), "invalid headers reached backend");
    }
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn security_rejects_host_before_extracting_request_body() {
    let (host, backend, port, _temp) = running_host().await;
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("connect MCP");
    stream
        .write_all(b"POST /mcp HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: 1024\r\n\r\n")
        .await
        .expect("write headers without body");
    let mut response = BufReader::new(stream);
    let mut status = String::new();
    tokio::time::timeout(Duration::from_secs(1), response.read_line(&mut status))
        .await
        .expect("security must reject without waiting for the body")
        .expect("read security status");
    assert!(
        status.starts_with("HTTP/1.1 403"),
        "unexpected status: {status}"
    );
    assert!(backend.calls().is_empty());
    drop(response);
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn port_file_is_written_preserved_and_removed_when_disabled() {
    let (host, backend, port, _temp) = running_host().await;
    let port_file = backend.mcp_port_file();
    assert_eq!(
        tokio::fs::read_to_string(&port_file)
            .await
            .expect("port file"),
        format!("{port}\n")
    );
    host.stop().await.expect("stop host");
    assert!(!host.info().enabled);
    assert_eq!(
        tokio::fs::read_to_string(&port_file)
            .await
            .expect("preserved port file"),
        format!("{port}\n")
    );

    backend.set_enabled(false);
    host.stop().await.expect("disabled stop");
    assert!(!port_file.exists());
    tokio::fs::write(&port_file, format!("{port}\n"))
        .await
        .expect("seed stale port file");
    let info = host.start().await.expect("disabled start");
    assert!(!info.enabled);
    assert!(!port_file.exists());
}

#[tokio::test]
async fn start_reentry_stops_old_listener_and_never_drifts() {
    let (host, backend, first_port, _temp) = running_host().await;
    let second_port = free_port().await;
    backend.set_port(second_port);
    let info = host.start().await.expect("reentrant start");
    assert!(info.enabled);
    assert_eq!(info.port, second_port);
    assert_eq!(info.url, format!("http://127.0.0.1:{second_port}/mcp"));
    assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, first_port))
        .await
        .is_err());
    assert_eq!(
        tokio::fs::read_to_string(backend.mcp_port_file())
            .await
            .expect("new port file"),
        format!("{second_port}\n")
    );
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn external_occupant_is_named_and_is_never_killed() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("occupant listener");
    let port = listener.local_addr().expect("occupant address").port();
    let control = Arc::new(FakePortControl::new(listener, false, "other.exe"));
    let temp = tempfile::tempdir().expect("temp dir");
    let backend = Arc::new(FakeBackend::new(port, temp.path().join("mcp.port")));
    let host = McpHost::with_port_control(backend, control.clone());
    let info = host.start().await.expect("conflict is host status");
    assert!(!info.enabled);
    assert_eq!(info.port, port);
    assert_eq!(info.occupant_name.as_deref(), Some("other.exe"));
    let error = info.error.expect("bind error");
    assert!(error.contains(&port.to_string()));
    assert!(error.contains("other.exe"));
    assert!(error.contains("pid=4321"));
    assert_eq!(control.kill_calls(), 0);
}

#[tokio::test]
async fn javamgr_leftover_is_reclaimed_once_on_the_same_port() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("leftover listener");
    let port = listener.local_addr().expect("leftover address").port();
    let control = Arc::new(FakePortControl::new(listener, true, "javamgr.exe"));
    let temp = tempfile::tempdir().expect("temp dir");
    let backend = Arc::new(FakeBackend::new(port, temp.path().join("mcp.port")));
    let host = McpHost::with_port_control(backend.clone(), control.clone());
    let info = host.start().await.expect("reclaim leftover");
    assert!(info.enabled);
    assert_eq!(info.port, port);
    assert_eq!(control.kill_calls(), 1);
    let initialized: Value = post(port, initialize(8))
        .await
        .json()
        .await
        .expect("replacement host JSON");
    assert_eq!(initialized["result"]["serverInfo"]["name"], "javamgr");
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn stdio_discovers_port_file_and_forwards_newline_json_rpc_only() {
    let (host, backend, _port, _temp) = running_host().await;
    let dead_port = free_port().await;
    let options = BridgeDiscoveryOptions {
        port_file: backend.mcp_port_file(),
        probe_from: dead_port,
        probe_to: dead_port,
        probe_timeout: Duration::from_millis(500),
    };
    let (agent, bridge_side) = tokio::io::duplex(16 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_side);
    let bridge = tokio::spawn(run_stdio_bridge_with_options(
        bridge_read,
        bridge_write,
        options,
    ));
    let (agent_read, mut agent_write) = tokio::io::split(agent);
    let mut responses = BufReader::new(agent_read).lines();

    agent_write
        .write_all(format!("{}\n", initialize(20)).as_bytes())
        .await
        .expect("write initialize");
    let line = responses
        .next_line()
        .await
        .expect("read initialize")
        .expect("initialize line");
    let initialized: Value = serde_json::from_str(&line).expect("stdout is JSON only");
    assert_eq!(initialized["id"], 20);
    assert_eq!(initialized["result"]["serverInfo"]["name"], "javamgr");

    agent_write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":21,\"method\":\"tools/list\"}\n")
        .await
        .expect("write tools/list");
    let line = responses
        .next_line()
        .await
        .expect("read tools/list")
        .expect("tools line");
    let listed: Value = serde_json::from_str(&line).expect("second stdout JSON only");
    assert_eq!(listed["id"], 21);
    assert_eq!(
        listed["result"]["tools"].as_array().expect("tools").len(),
        16
    );

    agent_write
        .shutdown()
        .await
        .expect("close stdio write side");
    drop(agent_write);
    tokio::time::timeout(Duration::from_secs(3), bridge)
        .await
        .expect("bridge exits on EOF")
        .expect("bridge task")
        .expect("bridge result");
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn stdio_discovery_falls_back_to_scan_after_stale_port_file() {
    let (host, _backend, port, _temp) = running_host().await;
    let stale_port = free_port().await;
    let port_file = _backend.mcp_port_file();
    tokio::fs::write(&port_file, format!("{stale_port}\n"))
        .await
        .expect("stale port file");
    let options = BridgeDiscoveryOptions {
        port_file,
        probe_from: port,
        probe_to: port,
        probe_timeout: Duration::from_millis(500),
    };
    assert_eq!(
        discover_main_instance_port(&options)
            .await
            .expect("fallback discovery"),
        port
    );
    let defaults = BridgeDiscoveryOptions::default();
    assert_eq!(defaults.probe_from, 7777);
    assert_eq!(defaults.probe_to, 7786);
    host.stop().await.expect("stop host");
}

async fn dummy_bridge_options(port: u16) -> (TempDir, BridgeDiscoveryOptions) {
    let temp = tempfile::tempdir().expect("dummy bridge temp dir");
    let port_file = temp.path().join("mcp.port");
    tokio::fs::write(&port_file, format!("{port}\n"))
        .await
        .expect("dummy bridge port file");
    let options = BridgeDiscoveryOptions {
        port_file,
        probe_from: port,
        probe_to: port,
        probe_timeout: Duration::from_millis(500),
    };
    (temp, options)
}

#[tokio::test]
async fn initialize_unsupported_version_returns_server_latest() {
    let (host, _backend, port, _temp) = running_host().await;
    let mut request = initialize(160);
    request["params"]["protocolVersion"] = json!("2099-01-01");
    let body: Value = post(port, request)
        .await
        .json()
        .await
        .expect("unsupported version response");
    assert_eq!(body["result"]["protocolVersion"], "2025-11-25");
    host.stop().await.expect("stop host");
}

#[tokio::test]
async fn port_probe_uses_latest_protocol_version() {
    let server = spawn_dummy_server(DummyBehavior::Probe).await;
    let result = probe_javamgr_server(server.port, Duration::from_secs(1)).await;
    assert!(result.ok, "probe failed: {result:?}");
    let requests = server.requests.lock().expect("requests lock").clone();
    assert_eq!(requests[0]["params"]["protocolVersion"], "2025-11-25");
    server.stop().await;
}

#[tokio::test]
async fn port_probe_rejects_response_larger_than_one_mib() {
    let server = spawn_dummy_server(DummyBehavior::ProbeLarge).await;
    let result = probe_javamgr_server(server.port, Duration::from_secs(2)).await;
    assert!(!result.ok, "oversized probe response was accepted");
    let reason = result.reason.expect("oversized response reason");
    assert!(reason.contains("1MiB"), "unexpected reason: {reason}");
    server.stop().await;
}

#[tokio::test]
async fn stdio_pipelines_requests_and_allows_out_of_order_responses() {
    let server = spawn_dummy_server(DummyBehavior::OutOfOrder).await;
    let (_temp, options) = dummy_bridge_options(server.port).await;
    let (agent, bridge_side) = tokio::io::duplex(16 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_side);
    let bridge = tokio::spawn(run_stdio_bridge_with_options(
        bridge_read,
        bridge_write,
        options,
    ));
    let (agent_read, mut agent_write) = tokio::io::split(agent);
    let mut responses = BufReader::new(agent_read).lines();
    agent_write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":20,\"method\":\"test/slow\"}\n")
        .await
        .expect("write slow request");
    agent_write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":21,\"method\":\"test/fast\"}\n")
        .await
        .expect("write fast request");

    let first = tokio::time::timeout(Duration::from_secs(2), responses.next_line())
        .await
        .expect("first response timeout")
        .expect("first response IO")
        .expect("first response line");
    let second = tokio::time::timeout(Duration::from_secs(2), responses.next_line())
        .await
        .expect("second response timeout")
        .expect("second response IO")
        .expect("second response line");
    let first: Value = serde_json::from_str(&first).expect("first JSON");
    let second: Value = serde_json::from_str(&second).expect("second JSON");
    assert_eq!(first["id"], 21, "fast response must overtake slow response");
    assert_eq!(second["id"], 20);
    agent_write.shutdown().await.expect("close requests");
    tokio::time::timeout(Duration::from_secs(2), bridge)
        .await
        .expect("EOF drain timeout")
        .expect("bridge task")
        .expect("bridge result");
    server.stop().await;
}

#[tokio::test]
async fn stdio_streams_sse_data_frames_across_arbitrary_chunks() {
    let server = spawn_dummy_server(DummyBehavior::Sse).await;
    let (_temp, options) = dummy_bridge_options(server.port).await;
    let (agent, bridge_side) = tokio::io::duplex(16 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_side);
    let bridge = tokio::spawn(run_stdio_bridge_with_options(
        bridge_read,
        bridge_write,
        options,
    ));
    let (agent_read, mut agent_write) = tokio::io::split(agent);
    let mut responses = BufReader::new(agent_read).lines();
    agent_write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":30,\"method\":\"test/sse\"}\n")
        .await
        .expect("write SSE request");

    let first = tokio::time::timeout(Duration::from_millis(250), responses.next_line())
        .await
        .expect("first SSE frame was buffered until stream EOF")
        .expect("first SSE IO");
    let Some(first) = first else {
        let result = bridge.await.expect("early SSE bridge task");
        panic!("bridge ended before first SSE frame: {result:?}");
    };
    let first: Value = serde_json::from_str(&first).expect("first SSE JSON");
    assert_eq!(first["id"], 30);
    let second = tokio::time::timeout(Duration::from_secs(2), responses.next_line())
        .await
        .expect("second SSE timeout")
        .expect("second SSE IO")
        .expect("second SSE line");
    let second: Value = serde_json::from_str(&second).expect("second SSE JSON");
    assert_eq!(second["id"], 31);
    agent_write.shutdown().await.expect("close SSE request");
    tokio::time::timeout(Duration::from_secs(2), bridge)
        .await
        .expect("SSE EOF timeout")
        .expect("SSE bridge task")
        .expect("SSE bridge result");
    server.stop().await;
}

#[tokio::test]
async fn stdio_http_error_status_is_not_forwarded_to_stdout() {
    let server = spawn_dummy_server(DummyBehavior::HttpError).await;
    let (_temp, options) = dummy_bridge_options(server.port).await;
    let (agent, bridge_side) = tokio::io::duplex(16 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_side);
    let bridge = tokio::spawn(run_stdio_bridge_with_options(
        bridge_read,
        bridge_write,
        options,
    ));
    let (agent_read, mut agent_write) = tokio::io::split(agent);
    let mut responses = BufReader::new(agent_read).lines();
    agent_write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":40,\"method\":\"test/error\"}\n")
        .await
        .expect("write error request");
    let result = tokio::time::timeout(Duration::from_secs(2), bridge)
        .await
        .expect("HTTP error bridge timeout")
        .expect("HTTP error bridge task");
    assert!(result.is_err(), "HTTP 500 must fail the bridge");
    let line = tokio::time::timeout(Duration::from_millis(200), responses.next_line())
        .await
        .expect("stdout check timeout")
        .expect("stdout check IO");
    assert!(line.is_none(), "HTTP error page reached stdout: {line:?}");
    server.stop().await;
}

#[tokio::test]
async fn stdio_eof_cancels_hanging_http_tasks_without_stdout_errors() {
    let server = spawn_dummy_server(DummyBehavior::Hanging).await;
    let (_temp, options) = dummy_bridge_options(server.port).await;
    let (agent, bridge_side) = tokio::io::duplex(16 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_side);
    let mut bridge = tokio::spawn(run_stdio_bridge_with_options(
        bridge_read,
        bridge_write,
        options,
    ));
    let (agent_read, mut agent_write) = tokio::io::split(agent);
    let mut responses = BufReader::new(agent_read).lines();
    agent_write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":50,\"method\":\"test/hanging\"}\n")
        .await
        .expect("write hanging request");
    let mut request_started = false;
    for _ in 0..20 {
        if server.requests.lock().expect("requests lock").len() >= 2 {
            request_started = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(request_started, "hanging HTTP request did not start");
    agent_write.shutdown().await.expect("close hanging request");

    let outcome = tokio::time::timeout(Duration::from_millis(500), &mut bridge).await;
    let result = match outcome {
        Ok(joined) => joined.expect("hanging bridge task"),
        Err(_) => {
            bridge.abort();
            let _ = bridge.await;
            server.stop().await;
            panic!("bridge waited for a hanging HTTP response after stdin EOF");
        }
    };
    server.stop().await;
    assert!(
        result.is_ok(),
        "EOF cancellation returned an error: {result:?}"
    );
    let line = tokio::time::timeout(Duration::from_millis(200), responses.next_line())
        .await
        .expect("hanging stdout check timeout")
        .expect("hanging stdout check IO");
    assert!(
        line.is_none(),
        "hanging HTTP error reached stdout: {line:?}"
    );
}

#[tokio::test]
async fn stdio_sse_aggregates_multiple_data_lines_per_event() {
    let server = spawn_dummy_server(DummyBehavior::SseMultiData).await;
    let (_temp, options) = dummy_bridge_options(server.port).await;
    let (agent, bridge_side) = tokio::io::duplex(16 * 1024);
    let (bridge_read, bridge_write) = tokio::io::split(bridge_side);
    let bridge = tokio::spawn(run_stdio_bridge_with_options(
        bridge_read,
        bridge_write,
        options,
    ));
    let (agent_read, mut agent_write) = tokio::io::split(agent);
    let mut responses = BufReader::new(agent_read).lines();
    agent_write
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":60,\"method\":\"test/sse-multi\"}\n")
        .await
        .expect("write multi-data SSE request");
    let first = tokio::time::timeout(Duration::from_secs(1), responses.next_line())
        .await
        .expect("multi-data SSE timeout")
        .expect("multi-data SSE IO");
    agent_write
        .shutdown()
        .await
        .expect("close multi-data request");
    let result = bridge.await.expect("multi-data bridge task");
    server.stop().await;
    assert!(result.is_ok(), "multi-data SSE failed: {result:?}");
    let first = first.expect("missing aggregated SSE response");
    let first: Value = serde_json::from_str(&first).expect("aggregated SSE JSON");
    assert_eq!(first["id"], 60);
    assert_eq!(first["result"]["ok"], true);
}
