//! Opt-in Windows acceptance smoke; see docs/verification/rust-rewrite-live-smoke.md.
#![cfg(windows)]

use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    net::{Ipv4Addr, TcpListener},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use futures_util::FutureExt;
use java_mgr::{
    app::AppState,
    commands::MCP_TOOLS,
    config::AppPaths,
    contracts::{DiscoverySource, ExitPolicy, Jdk, ReadHistoryResult, RunRecord, Settings},
    events::{AppEvent, LOG_APPENDED, PROC_STATUS_CHANGED},
    mcp::{McpHost, McpPortControl, PortProbeResult, LATEST_PROTOCOL_VERSION},
    web::WebHost,
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::{process::Command, sync::broadcast, time::timeout};
use windows_sys::Win32::{
    Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    },
};

const STEP_TIMEOUT: Duration = Duration::from_secs(12);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(100);

// A bind race must fail the smoke, never reclaim any user's existing manager.
struct NeverReclaim;

#[async_trait]
impl McpPortControl for NeverReclaim {
    async fn probe(&self, _port: u16, _timeout: Duration) -> PortProbeResult {
        PortProbeResult {
            ok: false,
            server_name: None,
            reason: Some("live smoke forbids port reclamation".to_owned()),
        }
    }

    async fn listening_pid(&self, _port: u16) -> Option<u32> {
        None
    }

    async fn image_name(&self, _pid: u32) -> Option<String> {
        None
    }

    async fn kill_javamgr(&self, _pid: u32) -> bool {
        false
    }
}

// Retained native handles identify these exact processes even if a numeric PID is reused.
#[derive(Default)]
struct TestProcesses(HashMap<u32, OwnedHandle>);

impl TestProcesses {
    fn capture(&mut self, pid: u32) {
        if self.0.contains_key(&pid) {
            return;
        }
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        assert!(
            !handle.is_null(),
            "cannot retain fixture PID {pid}: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: OpenProcess returned a unique owned handle; OwnedHandle closes it once.
        self.0
            .insert(pid, unsafe { OwnedHandle::from_raw_handle(handle) });
    }

    fn dead(&self, pid: u32) -> bool {
        let handle = self
            .0
            .get(&pid)
            .expect("only test-owned PIDs may be inspected");
        // SAFETY: the retained handle remains valid for this nonblocking wait.
        unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }

    fn assert_alive(&self, pid: u32, label: &str) {
        let handle = self
            .0
            .get(&pid)
            .expect("only test-owned PIDs may be inspected");
        // SAFETY: the retained handle identifies this exact fixture process.
        let wait = unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) };
        assert_eq!(
            wait, WAIT_TIMEOUT,
            "{label}: fixture PID {pid} must still be alive immediately before the operation"
        );
    }

    fn terminate_survivors(&self) {
        for (pid, handle) in &self.0 {
            if !self.dead(*pid) {
                // SAFETY: terminate only the exact fixture process retained by this test.
                unsafe { TerminateProcess(handle.as_raw_handle(), 1) };
            }
        }
    }
}

impl Drop for TestProcesses {
    fn drop(&mut self) {
        self.terminate_survivors();
    }
}

async fn within<T>(label: &str, work: impl Future<Output = T>) -> T {
    timeout(STEP_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| panic!("{label} exceeded {STEP_TIMEOUT:?}"))
}

async fn assert_dead(processes: &TestProcesses, pid: u32, label: &str) {
    timeout(Duration::from_secs(3), async {
        while !processes.dead(pid) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{label}: fixture PID {pid} is still alive after 3s"));
}

fn injected_directory(name: &str) -> PathBuf {
    let value = std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| panic!("explicit {name} is required; no machine defaults are used"));
    let path = PathBuf::from(value);
    assert!(
        path.is_absolute() && path.is_dir(),
        "{name} must name an absolute existing directory"
    );
    path.canonicalize()
        .expect("canonicalize injected directory")
}

fn reserve_high_port() -> TcpListener {
    const FIRST_PORT: u32 = 49_152;
    const PORT_COUNT: u32 = u16::MAX as u32 - FIRST_PORT + 1;
    let start = (uuid::Uuid::new_v4().as_u128() % u128::from(PORT_COUNT)) as u32;
    for offset in 0..PORT_COUNT {
        let port = (FIRST_PORT + (start + offset) % PORT_COUNT) as u16;
        match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(listener) => return listener,
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(error) => panic!("cannot reserve loopback port 127.0.0.1:{port}: {error}"),
        }
    }
    panic!("all loopback ports 49152..65535 were in use during reservation; no occupied port will be reclaimed");
}

async fn fixture_jar(root: &Path, jdk: &Path) -> PathBuf {
    for executable in ["java.exe", "javac.exe", "jar.exe"] {
        assert!(
            jdk.join("bin").join(executable).is_file(),
            "missing injected JDK binary: {executable}"
        );
    }
    let source = root.join("SmokeStreams.java");
    let classes = root.join("classes");
    let app_dir = root.join("fixture app 中文");
    std::fs::create_dir_all(&classes).unwrap();
    std::fs::create_dir_all(&app_dir).unwrap();
    std::fs::write(
        &source,
        include_bytes!("../../scripts/fixtures/SmokeStreams.java"),
    )
    .unwrap();
    let jar = app_dir.join("smoke-streams.jar");
    let mut javac = Command::new(jdk.join("bin/javac.exe"));
    javac
        .args(["-encoding", "UTF-8", "--release", "11", "-d"])
        .arg(&classes)
        .arg(&source)
        .kill_on_drop(true)
        .creation_flags(0x0800_0000);
    let output = timeout(Duration::from_secs(30), javac.output())
        .await
        .expect("javac exceeded 30s")
        .expect("spawn injected javac");
    assert!(
        output.status.success(),
        "javac failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut archive = Command::new(jdk.join("bin/jar.exe"));
    archive
        .arg("--create")
        .arg("--file")
        .arg(&jar)
        .args(["--main-class", "SmokeStreams", "-C"])
        .arg(&classes)
        .arg(".")
        .kill_on_drop(true)
        .creation_flags(0x0800_0000);
    let output = timeout(Duration::from_secs(30), archive.output())
        .await
        .expect("jar exceeded 30s")
        .expect("spawn injected jar");
    assert!(
        output.status.success(),
        "jar failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    jar
}

async fn dispatch(state: &AppState, channel: &str, payload: Value) -> Value {
    let report_progress = channel != "logs:readHistory";
    if report_progress {
        eprintln!("[live-smoke] dispatch {channel}: begin");
    }
    let result = within(channel, Box::pin(state.dispatch(channel, payload))).await;
    if report_progress {
        eprintln!("[live-smoke] dispatch {channel}: end");
    }
    result.unwrap_or_else(|error| panic!("{channel} failed: {error:?}"))
}

async fn mcp_rpc(client: &reqwest::Client, port: u16, request: Value) -> Value {
    let response = client
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("accept", "application/json, text/event-stream")
        .json(&request)
        .send()
        .await
        .expect("MCP HTTP request");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("MCP JSON response");
    assert!(body.get("error").is_none(), "MCP RPC failure: {body}");
    assert_eq!(body["id"], request["id"]);
    body["result"].clone()
}

async fn mcp_tool(client: &reqwest::Client, port: u16, name: &str, arguments: Value) -> Value {
    let result = mcp_rpc(
        client,
        port,
        json!({
            "jsonrpc":"2.0", "id":10, "method":"tools/call",
            "params":{"name":name, "arguments":arguments}
        }),
    )
    .await;
    assert_ne!(result["isError"], true, "MCP tool failed: {result}");
    serde_json::from_str(
        result["content"][0]["text"]
            .as_str()
            .expect("MCP text content"),
    )
    .expect("MCP tool payload JSON")
}

async fn web_api(client: &reqwest::Client, port: u16, channel: &str, payload: Value) -> Value {
    let response = client
        .post(format!("http://127.0.0.1:{port}/web/api/{channel}"))
        .json(&payload)
        .send()
        .await
        .expect("Web API request");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("Web API JSON");
    assert_eq!(body["ok"], true, "Web API failure: {body}");
    body["data"].clone()
}

async fn next_sse(response: &mut reqwest::Response, pending: &mut Vec<u8>) -> AppEvent {
    within("Web SSE event", async {
        loop {
            if let Some(end) = pending.windows(2).position(|bytes| bytes == b"\n\n") {
                let frame: Vec<u8> = pending.drain(..end + 2).collect();
                if let Some(data) = frame.strip_prefix(b"data: ") {
                    return serde_json::from_slice(data).expect("complete SSE AppEvent JSON");
                }
                continue;
            }
            let chunk = response
                .chunk()
                .await
                .expect("read SSE stream")
                .expect("SSE closed early");
            pending.extend_from_slice(&chunk);
            assert!(pending.len() <= 1024 * 1024, "SSE frame exceeded 1 MiB");
        }
    })
    .await
}

fn contains_stream(lines: &[String], stream: &str, pid: u32, chinese: &str) -> bool {
    lines
        .iter()
        .any(|line| line.contains(&format!("{stream} pid={pid} {chinese}")))
}

async fn event_bus_evidence(
    events: &mut broadcast::Receiver<AppEvent>,
    project_id: &str,
    pid: u32,
    jar: &Path,
    processes: &mut TestProcesses,
    spawn_child: bool,
) -> Option<u32> {
    within("EventBus RUNNING and UTF-8 pipes", async {
        let mut lines = Vec::new();
        let mut running = false;
        let mut child = None;
        loop {
            let event = events.recv().await.expect("EventBus closed or lagged");
            if event.payload["projectId"] != project_id {
                continue;
            }
            if event.channel == PROC_STATUS_CHANGED
                && event.payload["pid"] == pid
                && event.payload["status"] == "RUNNING"
            {
                running = true;
            }
            if event.channel == LOG_APPENDED {
                assert_eq!(event.payload["source"], "stdout");
                for line in event.payload["lines"].as_array().expect("log chunk lines") {
                    let line = line.as_str().expect("log chunk text");
                    if let Some(raw) = line.strip_prefix("SMOKE_CHILD_PID=") {
                        let child_pid = raw.trim().parse::<u32>().expect("fixture child PID");
                        processes.capture(child_pid);
                        assert!(
                            !processes.dead(child_pid),
                            "fixture child was not alive before tree termination"
                        );
                        child = Some(child_pid);
                    }
                    lines.push(line.to_owned());
                }
            }
            let Some(cwd) = lines
                .iter()
                .find_map(|line| line.strip_prefix("SMOKE_CWD="))
            else {
                continue;
            };
            if running
                && (!spawn_child || child.is_some())
                && contains_stream(&lines, "SMOKE_STDOUT", pid, "中文标准输出")
                && contains_stream(&lines, "SMOKE_STDERR", pid, "中文错误输出")
            {
                assert_eq!(
                    Path::new(cwd).canonicalize().unwrap(),
                    jar.parent().unwrap().canonicalize().unwrap()
                );
                return child;
            }
        }
    })
    .await
}

async fn sse_evidence(
    response: &mut reqwest::Response,
    pending: &mut Vec<u8>,
    project_id: &str,
    pid: u32,
) {
    within("Web SSE RUNNING and real pipe logs", async {
        let mut lines = Vec::new();
        let mut running = false;
        loop {
            let event = next_sse(response, pending).await;
            if event.payload["projectId"] != project_id {
                continue;
            }
            running |= event.channel == PROC_STATUS_CHANGED
                && event.payload["pid"] == pid
                && event.payload["status"] == "RUNNING";
            if event.channel == LOG_APPENDED {
                lines.extend(
                    event.payload["lines"]
                        .as_array()
                        .expect("SSE log lines")
                        .iter()
                        .map(|line| line.as_str().unwrap().to_owned()),
                );
            }
            if running
                && contains_stream(&lines, "SMOKE_STDOUT", pid, "中文标准输出")
                && contains_stream(&lines, "SMOKE_STDERR", pid, "中文错误输出")
            {
                return;
            }
        }
    })
    .await;
}

fn records(paths: &AppPaths) -> Vec<RunRecord> {
    serde_json::from_slice(&std::fs::read(&paths.runs_file).expect("isolated runs.json"))
        .expect("runs.json records")
}

async fn history(state: &AppState, id: &str, pid: u32) -> Vec<String> {
    within("UTF-8 readHistory persistence", async {
        loop {
            let result: ReadHistoryResult = serde_json::from_value(
                dispatch(
                    state,
                    "logs:readHistory",
                    json!({"projectId":id,"lines":1000,"source":"stdout"}),
                )
                .await,
            )
            .unwrap();
            if contains_stream(&result.lines, "SMOKE_STDOUT", pid, "中文标准输出")
                && contains_stream(&result.lines, "SMOKE_STDERR", pid, "中文错误输出")
            {
                return result.lines;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
}

async fn verify_logs(
    state: &AppState,
    paths: &AppPaths,
    id: &str,
    pid: u32,
    run_id: &str,
) -> Vec<String> {
    eprintln!("[live-smoke] verify_logs pid={pid} run={run_id}: begin history");
    let lines = history(state, id, pid).await;
    eprintln!("[live-smoke] verify_logs pid={pid} run={run_id}: disk and search");
    let disk = std::fs::read_to_string(paths.logs_dir.join(id).join(format!("{run_id}.log")))
        .expect("UTF-8 run log on disk");
    for (stream, chinese) in [
        ("SMOKE_STDOUT", "中文标准输出"),
        ("SMOKE_STDERR", "中文错误输出"),
    ] {
        let keyword = format!("{stream} pid={pid} {chinese}");
        assert!(disk.contains(&keyword), "missing disk line: {keyword}");
        let found = dispatch(
            state,
            "logs:search",
            json!({
                "projectId":id,"keyword":keyword,"maxResults":20,"contextLines":0
            }),
        )
        .await;
        assert!(
            !found["matches"].as_array().unwrap().is_empty(),
            "missing search result: {keyword}"
        );
        assert!(found["matches"]
            .as_array()
            .unwrap()
            .iter()
            .all(|line| line["text"].as_str().unwrap().contains(&keyword)));
    }
    eprintln!("[live-smoke] verify_logs pid={pid} run={run_id}: end");
    lines
}

async fn smoke(
    state: &Arc<AppState>,
    paths: &AppPaths,
    jar: &Path,
    web_root: &Path,
    hosts: (&McpHost, &WebHost, (TcpListener, TcpListener)),
    processes: &mut TestProcesses,
    spawn_child: bool,
) {
    let (mcp, web, (mcp_reservation, web_reservation)) = hosts;
    let mcp_port = mcp_reservation.local_addr().unwrap().port();
    let web_port = web_reservation.local_addr().unwrap().port();
    drop(mcp_reservation);
    let mcp_info = within("MCP bind", mcp.start())
        .await
        .expect("start isolated MCP");
    assert!(
        mcp_info.enabled,
        "MCP bind failed without reclaiming occupants: {mcp_info:?}"
    );
    drop(web_reservation);
    within("Web bind", web.start())
        .await
        .expect("start isolated Web");
    assert!(web.info().enabled);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STEP_TIMEOUT)
        .build()
        .unwrap();
    let init = mcp_rpc(
        &client,
        mcp_port,
        json!({
            "jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":LATEST_PROTOCOL_VERSION,"capabilities":{},
                "clientInfo":{"name":"javamgr-live-smoke","version":"1"}}
        }),
    )
    .await;
    assert_eq!(init["serverInfo"]["name"], "javamgr");
    assert_eq!(init["serverInfo"]["version"], state.version());
    assert_eq!(init["protocolVersion"], LATEST_PROTOCOL_VERSION);
    let tools = mcp_rpc(
        &client,
        mcp_port,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await;
    let names: BTreeSet<_> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    let expected: BTreeSet<_> = MCP_TOOLS.iter().copied().collect();
    assert_eq!(tools["tools"].as_array().unwrap().len(), 16);
    assert_eq!(names, expected);

    let response = client
        .get(format!("http://127.0.0.1:{web_port}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "text/html; charset=utf-8"
    );
    let index = response.bytes().await.unwrap();
    assert_eq!(
        index.as_ref(),
        std::fs::read(web_root.join("index.html")).unwrap()
    );
    let html = std::str::from_utf8(&index).expect("built index UTF-8");
    let assets: BTreeSet<_> = html
        .split('"')
        .filter(|value| {
            value.starts_with("/assets/") && (value.ends_with(".js") || value.ends_with(".css"))
        })
        .collect();
    assert!(
        assets.iter().any(|asset| asset.ends_with(".js")),
        "injected Web root is not a Vite production build"
    );
    for asset in assets {
        let response = client
            .get(format!("http://127.0.0.1:{web_port}{asset}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "built asset {asset}");
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            std::fs::read(web_root.join(&asset[1..])).unwrap()
        );
    }

    let project = dispatch(
        state,
        "projects:create",
        json!({
            "name":"Rust live smoke","jarPath":jar,"jdkId":"live-jdk",
            "jvmArgs":[],"programArgs":if spawn_child {vec!["--spawn-child"]} else {vec![]},
            "envVars":{}
        }),
    )
    .await;
    let id = project["id"].as_str().unwrap();
    let projects = mcp_tool(&client, mcp_port, "list_projects", json!({})).await;
    assert_eq!(projects["projects"].as_array().unwrap().len(), 1);
    assert_eq!(projects["projects"][0]["id"], id);
    assert_eq!(
        web_api(&client, web_port, "projects:list", json!({})).await[0]["id"],
        id
    );

    // No whole-response timeout on the long-lived SSE connection; every read is bounded.
    let sse_client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let mut sse = within(
        "open Web SSE",
        sse_client
            .get(format!("http://127.0.0.1:{web_port}/web/events"))
            .header("accept", "text/event-stream")
            .send(),
    )
    .await
    .unwrap();
    assert_eq!(sse.status(), 200);
    assert_eq!(sse.headers()["content-type"], "text/event-stream");
    let mut pending = Vec::new();
    let mut events = state.events().subscribe();
    let started = dispatch(state, "projects:start", json!({"id":id})).await;
    if let Some(pid) = started["pid"].as_u64() {
        processes.capture(pid as u32);
    }
    assert_eq!(started["ok"], true, "real Java start: {started}");
    let first_pid = started["pid"].as_u64().unwrap() as u32;
    let first_child =
        event_bus_evidence(&mut events, id, first_pid, jar, processes, spawn_child).await;
    sse_evidence(&mut sse, &mut pending, id, first_pid).await;
    let first = records(paths);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].project_id, id);
    assert_eq!(first[0].pid, first_pid);
    let first_run = first[0].run_id.as_deref().expect("first run ID");
    verify_logs(state, paths, id, first_pid, first_run).await;
    let status = mcp_tool(&client, mcp_port, "get_status", json!({"project":id})).await;
    assert_eq!(status["status"], "RUNNING");
    assert_eq!(status["pid"], first_pid);
    let web_status = web_api(&client, web_port, "projects:list", json!({})).await;
    assert_eq!(web_status[0]["status"], "RUNNING");
    assert_eq!(web_status[0]["pid"], first_pid);

    let mut events = state.events().subscribe();
    processes.assert_alive(first_pid, "restart main JVM");
    if let Some(child) = first_child {
        processes.assert_alive(child, "restart child JVM");
    }
    let restarted = dispatch(state, "projects:restart", json!({"id":id})).await;
    if let Some(pid) = restarted["pid"].as_u64() {
        processes.capture(pid as u32);
    }
    assert_eq!(restarted["ok"], true, "real Java restart: {restarted}");
    let second_pid = restarted["pid"].as_u64().unwrap() as u32;
    assert_ne!(first_pid, second_pid);
    assert_dead(processes, first_pid, "restart old JVM").await;
    if let Some(child) = first_child {
        assert_dead(processes, child, "restart child JVM").await;
    }
    let second_child =
        event_bus_evidence(&mut events, id, second_pid, jar, processes, spawn_child).await;
    sse_evidence(&mut sse, &mut pending, id, second_pid).await;
    let second = records(paths);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].pid, second_pid);
    let second_run = second[0].run_id.as_deref().expect("second run ID");
    assert_ne!(first_run, second_run);
    let lines = verify_logs(state, paths, id, second_pid, second_run).await;
    assert!(
        lines
            .iter()
            .all(|line| !line.contains(&format!("pid={first_pid} "))),
        "old pipe entered new run history"
    );
    let first_file = paths.logs_dir.join(id).join(format!("{first_run}.log"));
    let old_bytes = std::fs::read(&first_file).unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    let new_lines = history(state, id, second_pid).await;
    assert!(
        new_lines
            .iter()
            .all(|line| !line.contains(&format!("pid={first_pid} "))),
        "delayed old pipe entered new run"
    );
    assert_eq!(
        std::fs::read(&first_file).unwrap(),
        old_bytes,
        "closed run changed after restart"
    );
    let new_disk =
        std::fs::read_to_string(paths.logs_dir.join(id).join(format!("{second_run}.log"))).unwrap();
    assert!(
        !new_disk.contains(&format!("pid={first_pid} ")),
        "old pipe persisted in new run"
    );

    let runtime = dispatch(state, "projects:list", json!({})).await;
    assert_eq!(runtime[0]["id"], id);
    assert_eq!(runtime[0]["status"], "RUNNING");
    assert_eq!(runtime[0]["pid"], second_pid);
    processes.assert_alive(second_pid, "stop main JVM");
    if let Some(child) = second_child {
        processes.assert_alive(child, "stop child JVM");
    }
    let stopped = web_api(&client, web_port, "projects:stop", json!({"id":id})).await;
    assert_eq!(stopped["ok"], true, "real Java stop through Web: {stopped}");
    assert_dead(processes, second_pid, "stop JVM").await;
    if let Some(child) = second_child {
        assert_dead(processes, child, "stop child JVM").await;
    }
    assert!(
        records(paths).is_empty(),
        "stopped JVM remains in runs.json"
    );
    let status = mcp_tool(&client, mcp_port, "get_status", json!({"project":id})).await;
    assert_eq!(status["status"], "STOPPED");
    assert!(status["pid"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires explicit JAVAMGR_TEST_JDK_HOME and JAVAMGR_TEST_WEB_ROOT; launches bounded real JVMs"]
async fn real_java_mcp_web_smoke() {
    let jdk = injected_directory("JAVAMGR_TEST_JDK_HOME");
    let web_root = injected_directory("JAVAMGR_TEST_WEB_ROOT");
    assert!(
        web_root.join("index.html").is_file(),
        "build renderer before running live smoke"
    );
    let spawn_child = match std::env::var("JAVAMGR_TEST_CHILD").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("0") => false,
        Ok("1") => true,
        _ => panic!("JAVAMGR_TEST_CHILD must be unset, 0 or 1"),
    };
    let root = TempDir::new().unwrap();
    let jar = fixture_jar(root.path(), &jdk).await;
    let paths = AppPaths::new(root.path().join("isolated-user-data"));
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    let ports = (reserve_high_port(), reserve_high_port());
    let settings = Settings {
        mcp_port: ports.0.local_addr().unwrap().port(),
        web_port: ports.1.local_addr().unwrap().port(),
        exit_policy: ExitPolicy::StopAll,
        startup_grace_seconds: 1,
        ..Settings::default()
    };
    std::fs::write(&paths.settings_file, serde_json::to_vec(&settings).unwrap()).unwrap();
    let jdk = Jdk {
        id: "live-jdk".to_owned(),
        name: "Explicit live-smoke JDK".to_owned(),
        home_path: jdk.to_string_lossy().into_owned(),
        version: "injected".to_owned(),
        vendor: "injected".to_owned(),
        source: DiscoverySource::Manual,
    };
    std::fs::write(&paths.jdks_file, serde_json::to_vec(&[jdk]).unwrap()).unwrap();
    let state = within(
        "isolated AppState init",
        AppState::init_with_paths(paths.clone()),
    )
    .await
    .unwrap();
    let mcp = McpHost::with_port_control(state.clone(), Arc::new(NeverReclaim));
    let web = WebHost::new(state.clone()).with_root(web_root.clone());
    let mut processes = TestProcesses::default();
    let outcome = timeout(
        TOTAL_TIMEOUT,
        AssertUnwindSafe(smoke(
            &state,
            &paths,
            &jar,
            &web_root,
            (&mcp, &web, ports),
            &mut processes,
            spawn_child,
        ))
        .catch_unwind(),
    )
    .await;

    // Always run cleanup after assertion panics and cancellation of the timed smoke body.
    let mut cleanup_errors = Vec::new();
    for (label, result) in [
        (
            "MCP stop",
            timeout(Duration::from_secs(5), mcp.stop()).await,
        ),
        (
            "Web stop",
            timeout(Duration::from_secs(5), web.stop()).await,
        ),
        (
            "AppState shutdown(stopAll)",
            timeout(Duration::from_secs(20), state.shutdown()).await,
        ),
    ] {
        if !matches!(result, Ok(Ok(()))) {
            cleanup_errors.push(format!("{label}: {result:?}"));
        }
    }
    processes.terminate_survivors();
    if timeout(Duration::from_secs(3), async {
        while processes.0.keys().any(|pid| !processes.dead(*pid)) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .is_err()
    {
        cleanup_errors.push("test-owned process did not exit after cleanup".to_owned());
    }
    match outcome {
        Ok(Ok(())) => assert!(
            cleanup_errors.is_empty(),
            "cleanup failed: {cleanup_errors:?}"
        ),
        Ok(Err(panic)) => {
            eprintln!("live smoke cleanup: {cleanup_errors:?}");
            std::panic::resume_unwind(panic);
        }
        Err(_) => panic!("live smoke exceeded {TOTAL_TIMEOUT:?}; cleanup: {cleanup_errors:?}"),
    }
}

// Temporary diagnostic: factories supply only future types and are never invoked.
#[test]
fn diagnostic_live_smoke_future_sizes() {
    fn future_bytes<A, F: Future>(_: impl FnOnce(A) -> F) -> usize {
        std::mem::size_of::<F>()
    }

    let app_dispatch = future_bytes(|state: &'static AppState| {
        state.dispatch("logs:readHistory", json!({"projectId":"diagnostic"}))
    });
    let helper_dispatch = future_bytes(|state: &'static AppState| {
        dispatch(state, "logs:readHistory", json!({"projectId":"diagnostic"}))
    });
    let history = future_bytes(|state: &'static AppState| history(state, "diagnostic", 1));
    let logs = future_bytes(|(state, paths): (&'static AppState, &'static AppPaths)| {
        verify_logs(state, paths, "diagnostic", 1, "diagnostic")
    });
    eprintln!(
        "[live-smoke-size] AppState::dispatch={app_dispatch} dispatch={helper_dispatch} history={history} verify_logs={logs} bytes"
    );
}
