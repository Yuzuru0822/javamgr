use std::{
    collections::HashMap,
    ffi::OsString,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use async_trait::async_trait;
use java_mgr::{
    contracts::WebInfo,
    error::{AppError, AppResult, IpcErrorCode},
    events::EventBus,
    web::{WebBackend, WebHost},
};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    sync::{broadcast, Notify},
    time::timeout,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);
static ENV_LOCK: Mutex<()> = Mutex::new(());

#[derive(Default)]
struct DispatchGate {
    entered: Notify,
    release: Notify,
}

struct FakeBackend {
    events: EventBus,
    calls: Mutex<Vec<(String, Value)>>,
    enabled: AtomicBool,
    port: AtomicU16,
    info: Mutex<WebInfo>,
    dispatch_gate: Arc<DispatchGate>,
}

impl FakeBackend {
    fn new(port: u16) -> Self {
        Self {
            events: EventBus::new(32),
            calls: Mutex::new(Vec::new()),
            enabled: AtomicBool::new(true),
            port: AtomicU16::new(port),
            info: Mutex::new(WebInfo {
                enabled: false,
                port,
                url: String::new(),
                error: None,
            }),
            dispatch_gate: Arc::new(DispatchGate::default()),
        }
    }

    fn emit(&self, channel: &'static str, payload: Value) {
        self.events.emit(channel, payload).unwrap();
    }
}

#[async_trait]
impl WebBackend for FakeBackend {
    async fn dispatch(&self, channel: &str, payload: Value) -> AppResult<Value> {
        self.calls
            .lock()
            .unwrap()
            .push((channel.to_owned(), payload));
        if channel == "stuck:dispatch" {
            self.dispatch_gate.entered.notify_one();
            self.dispatch_gate.release.notified().await;
        }
        match channel {
            "projects:list" => Ok(json!([{ "id": "p1", "name": "demo" }])),
            "projects:boom" => Err(AppError {
                code: IpcErrorCode::ValidationError,
                message: "参数校验失败".to_owned(),
                details: Some(json!({ "field": "name" })),
            }),
            "crash:internal" => Err(AppError {
                code: IpcErrorCode::Internal,
                message: "内部错误".to_owned(),
                details: None,
            }),
            _ => Ok(Value::Null),
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<java_mgr::events::AppEvent> {
        self.events.subscribe()
    }

    fn web_enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    fn web_port(&self) -> u16 {
        self.port.load(Ordering::SeqCst)
    }

    fn web_info(&self) -> WebInfo {
        self.info.lock().unwrap().clone()
    }

    fn set_web_info(&self, info: WebInfo) {
        *self.info.lock().unwrap() = info;
    }
}

struct TestResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl TestResponse {
    fn text(self) -> String {
        String::from_utf8(self.body).unwrap()
    }

    fn json(self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

async fn request(
    port: u16,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> TestResponse {
    timeout(TEST_TIMEOUT, async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let mut wire = format!("{method} {target} HTTP/1.1\r\nConnection: close\r\n");
        for (name, value) in headers {
            wire.push_str(&format!("{name}: {value}\r\n"));
        }
        wire.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        stream.write_all(wire.as_bytes()).await.unwrap();
        // 超限请求可能由服务端提前结束连接；仍应读取已返回的 413。
        let _ = stream.write_all(body).await;

        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        parse_response(&bytes)
    })
    .await
    .expect("HTTP request timed out")
}

fn parse_response(bytes: &[u8]) -> TestResponse {
    let header_end = find(bytes, b"\r\n\r\n").unwrap_or_else(|| {
        panic!(
            "incomplete HTTP response ({} bytes): {:?}",
            bytes.len(),
            String::from_utf8_lossy(bytes)
        )
    });
    let head = std::str::from_utf8(&bytes[..header_end]).unwrap();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: HashMap<String, String> = lines
        .map(|line| {
            let (name, value) = line.split_once(':').unwrap();
            (name.to_ascii_lowercase(), value.trim().to_owned())
        })
        .collect();
    let raw_body = &bytes[header_end + 4..];
    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
    {
        decode_chunked(raw_body)
    } else if let Some(length) = headers.get("content-length") {
        let length: usize = length.parse().unwrap();
        raw_body[..length].to_vec()
    } else {
        raw_body.to_vec()
    };
    TestResponse {
        status,
        headers,
        body,
    }
}

fn decode_chunked(mut bytes: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::new();
    loop {
        let line_end = find(bytes, b"\r\n").expect("chunk size line");
        let size = usize::from_str_radix(
            std::str::from_utf8(&bytes[..line_end])
                .unwrap()
                .split(';')
                .next()
                .unwrap(),
            16,
        )
        .unwrap();
        bytes = &bytes[line_end + 2..];
        if size == 0 {
            break;
        }
        decoded.extend_from_slice(&bytes[..size]);
        bytes = &bytes[size + 2..];
    }
    decoded
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn loopback_host(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

async fn get(port: u16, target: &str) -> TestResponse {
    request(port, "GET", target, &[("Host", &loopback_host(port))], &[]).await
}

fn fixture_root() -> (TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("renderer");
    std::fs::create_dir_all(root.join("assets")).unwrap();
    std::fs::write(root.join("index.html"), "<html>panel</html>").unwrap();
    std::fs::write(root.join("assets/app.js"), "console.log(1)").unwrap();
    std::fs::write(root.join("assets/app.css"), "body{}").unwrap();
    std::fs::write(temp.path().join("secret.txt"), "do-not-serve").unwrap();
    (temp, root)
}

async fn running_host() -> (WebHost, Arc<FakeBackend>, TempDir, u16) {
    let (temp, root) = fixture_root();
    let backend = Arc::new(FakeBackend::new(0));
    let host = WebHost::new(backend.clone()).with_root(&root);
    host.start().await.unwrap();
    let port = host.info().port;
    assert_ne!(port, 0);
    (host, backend, temp, port)
}

#[tokio::test]
async fn static_files_have_correct_mime_and_no_cache() {
    let (host, _, _temp, port) = running_host().await;

    let index = get(port, "/").await;
    assert_eq!(index.status, 200);
    assert_eq!(index.headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(index.headers["cache-control"], "no-cache");
    assert_eq!(index.text(), "<html>panel</html>");

    let script = get(port, "/assets/app.js").await;
    assert_eq!(script.status, 200);
    assert_eq!(
        script.headers["content-type"],
        "text/javascript; charset=utf-8"
    );
    assert_eq!(script.text(), "console.log(1)");

    let style = get(port, "/assets/app.css").await;
    assert_eq!(style.status, 200);
    assert_eq!(style.headers["content-type"], "text/css; charset=utf-8");
    host.stop().await.unwrap();
}

#[tokio::test]
async fn missing_files_and_spa_routes_return_404() {
    let (host, _, _temp, port) = running_host().await;

    for target in ["/nope.js", "/projects/p1", "/assets"] {
        let response = get(port, target).await;
        assert_eq!(response.status, 404, "target: {target}");
        assert!(!response.text().contains("panel"));
    }
    host.stop().await.unwrap();
}

#[tokio::test]
async fn encoded_traversal_cannot_escape_web_root() {
    let (host, _, _temp, port) = running_host().await;

    for target in [
        "/..%2fsecret.txt",
        "/assets/%2e%2e/%2e%2e/secret.txt",
        "/..%5csecret.txt",
    ] {
        let response = get(port, target).await;
        assert!(
            response.status == 403 || response.status == 404,
            "target: {target}, status: {}",
            response.status
        );
        assert!(!response.text().contains("do-not-serve"));
    }
    host.stop().await.unwrap();
}

async fn post(port: u16, target: &str, content_type: Option<&str>, body: &[u8]) -> TestResponse {
    let host = loopback_host(port);
    let mut headers = vec![("Host", host.as_str())];
    if let Some(content_type) = content_type {
        headers.push(("Content-Type", content_type));
    }
    request(port, "POST", target, &headers, body).await
}

#[tokio::test]
async fn api_dispatches_json_to_the_shared_backend() {
    let (host, backend, _temp, port) = running_host().await;

    let response = post(
        port,
        "/web/api/projects:list",
        Some("application/json; charset=utf-8"),
        br#"{"x":1}"#,
    )
    .await;
    assert_eq!(response.status, 200);
    assert_eq!(response.headers["content-type"], "application/json");
    assert_eq!(
        response.json(),
        json!({ "ok": true, "data": [{ "id": "p1", "name": "demo" }] })
    );
    assert_eq!(
        backend.calls.lock().unwrap().as_slice(),
        &[("projects:list".to_owned(), json!({ "x": 1 }))]
    );

    let empty = post(port, "/web/api/unknown", Some("application/json"), b"").await;
    assert_eq!(empty.status, 200);
    assert_eq!(empty.json(), json!({ "ok": true, "data": null }));
    assert_eq!(
        backend.calls.lock().unwrap().last().unwrap(),
        &("unknown".to_owned(), json!({}))
    );
    host.stop().await.unwrap();
}

#[tokio::test]
async fn api_maps_domain_and_internal_errors_to_ipc_shapes() {
    let (host, _, _temp, port) = running_host().await;

    let domain = post(
        port,
        "/web/api/projects:boom",
        Some("application/json"),
        b"{}",
    )
    .await;
    assert_eq!(domain.status, 400);
    assert_eq!(
        domain.json(),
        json!({
            "ok": false,
            "code": "VALIDATION_ERROR",
            "message": "参数校验失败",
            "details": { "field": "name" }
        })
    );

    let internal = post(
        port,
        "/web/api/crash:internal",
        Some("application/json"),
        b"{}",
    )
    .await;
    assert_eq!(internal.status, 500);
    assert_eq!(
        internal.json(),
        json!({ "ok": false, "code": "INTERNAL", "message": "内部错误" })
    );
    host.stop().await.unwrap();
}

#[tokio::test]
async fn api_rejects_invalid_content_type_channel_and_json() {
    let (host, backend, _temp, port) = running_host().await;

    for content_type in [Some("text/plain"), None] {
        let response = post(port, "/web/api/projects:list", content_type, b"{}").await;
        assert_eq!(response.status, 415);
        assert_eq!(
            response.json(),
            json!({ "error": "Content-Type must be application/json" })
        );
    }

    for target in ["/web/api/", "/web/api/a/b", "/web/api/a%2fb"] {
        let response = post(port, target, Some("application/json"), b"{}").await;
        assert_eq!(response.status, 404, "target: {target}");
        assert_eq!(response.json(), json!({ "error": "Unknown channel" }));
    }

    let malformed = post(
        port,
        "/web/api/projects:list",
        Some("application/json"),
        b"not-json",
    )
    .await;
    assert_eq!(malformed.status, 400);
    assert_eq!(
        malformed.json(),
        json!({ "error": "Request body is not valid JSON" })
    );
    assert!(backend.calls.lock().unwrap().is_empty());
    host.stop().await.unwrap();
}

#[tokio::test]
async fn api_enforces_the_one_mib_body_limit() {
    let (host, backend, _temp, port) = running_host().await;

    let oversized = vec![b'x'; 1024 * 1024 + 1];
    let response = post(
        port,
        "/web/api/projects:list",
        Some("application/json"),
        &oversized,
    )
    .await;
    assert_eq!(response.status, 413);
    assert_eq!(
        response.json(),
        json!({ "error": "Request body too large" })
    );
    assert!(backend.calls.lock().unwrap().is_empty());
    host.stop().await.unwrap();
}

#[tokio::test]
async fn non_get_routes_outside_the_api_return_405() {
    let (host, _, _temp, port) = running_host().await;
    let response = request(port, "PUT", "/", &[("Host", &loopback_host(port))], b"{}").await;
    assert_eq!(response.status, 405);
    assert_eq!(response.json(), json!({ "error": "Method not allowed" }));
    host.stop().await.unwrap();
}

#[tokio::test]
async fn host_header_must_be_a_loopback_literal_with_port() {
    let (host, _, _temp, port) = running_host().await;

    for hostile in ["evil.example.com:7790", "127.0.0.1.evil:7790", "localhost"] {
        let response = request(port, "GET", "/", &[("Host", hostile)], &[]).await;
        assert_eq!(response.status, 403, "Host: {hostile}");
        assert_eq!(
            response.json(),
            json!({ "error": "Forbidden: Host must be loopback literal" })
        );
    }

    let localhost = loopback_host(port).replace("127.0.0.1", "LOCALHOST");
    let response = request(port, "GET", "/", &[("Host", &localhost)], &[]).await;
    assert_eq!(response.status, 200);
    host.stop().await.unwrap();
}

#[tokio::test]
async fn origin_must_match_the_loopback_host_and_port() {
    let (host, _, _temp, port) = running_host().await;

    let evil = request(
        port,
        "POST",
        "/web/api/projects:list",
        &[
            ("Host", &loopback_host(port)),
            ("Origin", "https://evil.example.com"),
            ("Content-Type", "application/json"),
        ],
        b"{}",
    )
    .await;
    assert_eq!(evil.status, 403);
    assert_eq!(
        evil.json(),
        json!({ "error": "Forbidden: cross-origin request rejected" })
    );

    for origin in [
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
    ] {
        let response = request(
            port,
            "POST",
            "/web/api/projects:list",
            &[
                ("Host", &loopback_host(port)),
                ("Origin", &origin),
                ("Content-Type", "application/json"),
            ],
            b"{}",
        )
        .await;
        assert_eq!(response.status, 200, "Origin: {origin}");
    }
    host.stop().await.unwrap();
}

struct SseClient {
    reader: BufReader<TcpStream>,
    headers: HashMap<String, String>,
    chunked: bool,
}

async fn open_sse(port: u16) -> SseClient {
    timeout(TEST_TIMEOUT, async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let wire = format!(
            "GET /web/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: text/event-stream\r\n\r\n"
        );
        stream.write_all(wire.as_bytes()).await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).await.unwrap();
        assert!(status.contains(" 200 "), "status: {status}");
        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.trim_end().split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let chunked = headers
            .get("transfer-encoding")
            .is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
        SseClient {
            reader,
            headers,
            chunked,
        }
    })
    .await
    .expect("SSE connection timed out")
}

async fn read_sse_bytes(client: &mut SseClient, buffer: &mut [u8]) -> Option<usize> {
    if !client.chunked {
        return match client.reader.read(buffer).await.unwrap() {
            0 => None,
            read => Some(read),
        };
    }

    let mut size_line = String::new();
    if client.reader.read_line(&mut size_line).await.unwrap() == 0 {
        return None;
    }
    let size = usize::from_str_radix(
        size_line.trim_end().split(';').next().expect("chunk size"),
        16,
    )
    .unwrap();
    if size == 0 {
        loop {
            let mut trailer = String::new();
            if client.reader.read_line(&mut trailer).await.unwrap() == 0 || trailer == "\r\n" {
                return None;
            }
        }
    }
    assert!(size <= buffer.len(), "chunk too large for test buffer");
    client.reader.read_exact(&mut buffer[..size]).await.unwrap();
    let mut crlf = [0_u8; 2];
    client.reader.read_exact(&mut crlf).await.unwrap();
    assert_eq!(&crlf, b"\r\n");
    Some(size)
}

async fn read_sse_through(client: &mut SseClient, marker: &str) -> String {
    timeout(TEST_TIMEOUT, async {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = read_sse_bytes(client, &mut buffer)
                .await
                .unwrap_or_else(|| panic!("SSE ended before {marker:?}"));
            bytes.extend_from_slice(&buffer[..read]);
            if bytes.ends_with(marker.as_bytes()) {
                return String::from_utf8(bytes).unwrap();
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for SSE marker {marker:?}"))
}

async fn read_sse_to_end(client: &mut SseClient) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 1024];
    while let Some(read) = read_sse_bytes(client, &mut buffer).await {
        bytes.extend_from_slice(&buffer[..read]);
    }
    bytes
}

#[tokio::test]
async fn sse_sends_retry_broadcast_frames_and_ends_on_stop() {
    let (host, backend, _temp, port) = running_host().await;
    let mut client = open_sse(port).await;
    assert_eq!(client.headers["content-type"], "text/event-stream");
    assert_eq!(client.headers["cache-control"], "no-cache");
    assert_eq!(client.headers["x-accel-buffering"], "no");
    assert_eq!(
        read_sse_through(&mut client, "retry: 3000\n\n").await,
        "retry: 3000\n\n"
    );

    backend.emit(
        "proc:statusChanged",
        json!({ "projectId": "p1", "status": "RUNNING" }),
    );
    let frame = read_sse_through(&mut client, "\n\n").await;
    assert_eq!(
        frame,
        format!(
            "data: {}\n\n",
            json!({
                "channel": "proc:statusChanged",
                "payload": { "projectId": "p1", "status": "RUNNING" }
            })
        )
    );

    host.stop().await.unwrap();
    let remainder = timeout(TEST_TIMEOUT, read_sse_to_end(&mut client))
        .await
        .expect("SSE did not end on stop");
    assert!(remainder.is_empty());
    assert!(!host.info().enabled);
}

#[tokio::test(start_paused = true)]
async fn sse_heartbeat_uses_the_fifteen_second_interval() {
    let (host, _, _temp, port) = running_host().await;
    let mut client = open_sse(port).await;
    assert_eq!(
        read_sse_through(&mut client, "retry: 3000\n\n").await,
        "retry: 3000\n\n"
    );

    tokio::time::advance(Duration::from_secs(15)).await;
    assert_eq!(read_sse_through(&mut client, ":hb\n\n").await, ":hb\n\n");
    host.stop().await.unwrap();
}

// Graceful-stop regression tests use real TCP connections and a gated dispatcher.

#[tokio::test]
async fn stop_is_bounded_when_dispatcher_is_stuck() {
    let (host, backend, _temp, port) = running_host().await;
    let request = tokio::spawn(post(
        port,
        "/web/api/stuck:dispatch",
        Some("application/json"),
        b"{}",
    ));
    timeout(TEST_TIMEOUT, backend.dispatch_gate.entered.notified())
        .await
        .expect("dispatcher did not start");

    let started = std::time::Instant::now();
    timeout(Duration::from_secs(4), host.stop())
        .await
        .expect("stop waited indefinitely for a stuck dispatcher")
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(1_800),
        "stop did not preserve a graceful shutdown window"
    );
    let request_result = timeout(Duration::from_secs(1), request)
        .await
        .expect("stuck request connection did not close");
    if let Ok(response) = request_result {
        assert_eq!(response.status, 503);
    }
    assert!(!host.info().enabled);
    assert_eq!(host.info().url, "http://127.0.0.1:0");
}

#[tokio::test]
async fn start_waits_for_stop_and_cannot_be_overwritten_as_disabled() {
    let (host, backend, _temp, port) = running_host().await;
    let host = Arc::new(host);
    let request = tokio::spawn(post(
        port,
        "/web/api/stuck:dispatch",
        Some("application/json"),
        b"{}",
    ));
    timeout(TEST_TIMEOUT, backend.dispatch_gate.entered.notified())
        .await
        .expect("dispatcher did not start");

    let stop_task = tokio::spawn({
        let host = host.clone();
        async move { host.stop().await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let start_task = tokio::spawn({
        let host = host.clone();
        async move { host.start().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    if start_task.is_finished() {
        let stop_finished = stop_task.is_finished();
        let result = start_task.await.unwrap();
        panic!(
            "start completed while stop was still waiting: {result:?}, stop_finished={stop_finished}, info={:?}",
            host.info()
        );
    }

    backend.dispatch_gate.release.notify_one();
    let response = timeout(TEST_TIMEOUT, request)
        .await
        .expect("released request did not finish")
        .unwrap();
    assert_eq!(response.status, 200);
    timeout(TEST_TIMEOUT, stop_task)
        .await
        .expect("stop did not finish")
        .unwrap()
        .unwrap();
    timeout(TEST_TIMEOUT, start_task)
        .await
        .expect("serialized start did not finish")
        .unwrap()
        .unwrap();

    let info = host.info();
    assert!(info.enabled, "new server state was overwritten as disabled");
    assert!(info.error.is_none());
    let active_port = info.port;
    assert_eq!(get(active_port, "/").await.status, 200);
    host.stop().await.unwrap();
}

struct RestoreEnv(Option<OsString>);

impl Drop for RestoreEnv {
    fn drop(&mut self) {
        match self.0.take() {
            Some(value) => std::env::set_var("JAVAMGR_WEB_ROOT", value),
            None => std::env::remove_var("JAVAMGR_WEB_ROOT"),
        }
    }
}

#[test]
fn web_root_uses_environment_then_renderer_default() {
    let _lock = ENV_LOCK.lock().unwrap();
    let _restore = RestoreEnv(std::env::var_os("JAVAMGR_WEB_ROOT"));
    let backend = FakeBackend::new(0);

    std::env::remove_var("JAVAMGR_WEB_ROOT");
    assert_eq!(backend.web_root(), PathBuf::from("out/renderer"));

    std::env::set_var("JAVAMGR_WEB_ROOT", Path::new("custom").join("renderer"));
    assert_eq!(backend.web_root(), PathBuf::from("custom").join("renderer"));
}

#[tokio::test]
async fn disabled_web_backend_does_not_bind_a_port() {
    let (_temp, root) = fixture_root();
    let backend = Arc::new(FakeBackend::new(45_679));
    backend.enabled.store(false, Ordering::SeqCst);
    let host = WebHost::new(backend).with_root(root);

    host.start().await.unwrap();
    let info = host.info();
    assert!(!info.enabled);
    assert_eq!(info.port, 45_679);
    assert_eq!(info.url, "http://127.0.0.1:45679");
    assert!(info.error.is_none());
    host.stop().await.unwrap();
}

#[tokio::test]
async fn occupied_port_is_reported_without_port_drift() {
    let blocker = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = blocker.local_addr().unwrap().port();
    let (_temp, root) = fixture_root();
    let backend = Arc::new(FakeBackend::new(port));
    let host = WebHost::new(backend.clone()).with_root(root);

    let error = host.start().await.unwrap_err();
    assert_eq!(error.code, IpcErrorCode::Internal);
    let info = host.info();
    assert!(!info.enabled);
    assert_eq!(info.port, port);
    assert_eq!(info.url, format!("http://127.0.0.1:{port}"));
    assert!(info.error.is_some());

    drop(blocker);
    host.start().await.unwrap();
    assert_eq!(host.info().port, port);
    assert_eq!(host.info().url, format!("http://127.0.0.1:{port}"));
    host.stop().await.unwrap();
    assert!(!host.info().enabled);
    assert_eq!(host.info().port, port);
    assert_eq!(host.info().url, format!("http://127.0.0.1:{port}"));
}
