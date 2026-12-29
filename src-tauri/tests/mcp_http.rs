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
use java_mgr::{
    contracts::McpInfo,
    error::{AppError, AppResult, IpcErrorCode},
    mcp::{
        discover_main_instance_port, run_stdio_bridge_with_options, BridgeDiscoveryOptions,
        McpBackend, McpHost, McpPortControl, PortProbeResult,
    },
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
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
    assert_eq!(body["result"]["isError"], false);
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
    assert_eq!(payload["code"], "CONFLICT");
    assert_eq!(payload["message"], "项目正在运行");
    assert_eq!(payload["details"]["project"], "demo");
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
