//! Loopback-only browser adapter for the shared application dispatcher.

use std::{
    convert::Infallible,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::State,
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    middleware::{self, Next},
    response::Response,
    Router,
};
use hyper::body::Incoming;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
    service::TowerToHyperService,
};
use percent_encoding::percent_decode_str;
use serde_json::{json, Value};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{broadcast, mpsc, watch},
    task::{JoinHandle, JoinSet},
    time::{interval_at, timeout, Instant, MissedTickBehavior},
};
use tokio_stream::wrappers::ReceiverStream;
use tower::ServiceExt;

use crate::{
    contracts::WebInfo,
    error::{AppError, AppResult, IpcErrorCode},
    events::AppEvent,
};

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;
const MAX_JSON_BODY: usize = 1024 * 1024;
const SSE_HEARTBEAT: Duration = Duration::from_secs(15);
const STOP_GRACE: Duration = Duration::from_secs(2);

/// Dependency boundary implemented by `AppState` during application assembly.
#[async_trait]
pub trait WebBackend: Send + Sync + 'static {
    async fn dispatch(&self, channel: &str, payload: Value) -> AppResult<Value>;
    fn subscribe(&self) -> broadcast::Receiver<AppEvent>;
    fn web_enabled(&self) -> bool;
    fn web_port(&self) -> u16;
    fn web_info(&self) -> WebInfo;
    fn set_web_info(&self, info: WebInfo);

    fn web_root(&self) -> PathBuf {
        std::env::var_os("JAVAMGR_WEB_ROOT")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("out/renderer"))
    }
}

struct RunningServer {
    shutdown: watch::Sender<bool>,
    force_shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

pub struct WebHost {
    backend: Arc<dyn WebBackend>,
    root_override: Option<PathBuf>,
    running: tokio::sync::Mutex<Option<RunningServer>>,
}

impl WebHost {
    pub fn new(backend: Arc<dyn WebBackend>) -> Self {
        Self {
            backend,
            root_override: None,
            running: tokio::sync::Mutex::new(None),
        }
    }

    /// Override the renderer root for isolated tests or packaged assembly.
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root_override = Some(root.into());
        self
    }

    pub fn info(&self) -> WebInfo {
        self.backend.web_info()
    }

    pub async fn start(&self) -> AppResult<()> {
        let mut slot = self.running.lock().await;
        if let Some(running) = slot.take() {
            if let Err(error) = stop_server(running).await {
                eprintln!("failed to stop previous Web server: {error}");
            }
        }

        let configured_port = self.backend.web_port();
        if !self.backend.web_enabled() {
            self.backend.set_web_info(WebInfo {
                enabled: false,
                port: configured_port,
                url: web_url(configured_port),
                error: None,
            });
            return Ok(());
        }

        let listener = match TcpListener::bind((HOST, configured_port)).await {
            Ok(listener) => listener,
            Err(error) => {
                let message = format!(
                    "端口 {configured_port} 绑定失败：{error}。可在设置中更改浏览器访问端口；其余功能不受影响。"
                );
                self.backend.set_web_info(WebInfo {
                    enabled: false,
                    port: configured_port,
                    url: web_url(configured_port),
                    error: Some(message.clone()),
                });
                return Err(internal_error(message));
            }
        };
        // Port zero is reserved for tests; production never probes another port.
        let actual_port = listener
            .local_addr()
            .map_err(|error| internal_error(format!("failed to read bound Web port: {error}")))?
            .port();
        let root = self
            .root_override
            .clone()
            .unwrap_or_else(|| self.backend.web_root());
        let (shutdown, _) = watch::channel(false);
        let (force_shutdown, _) = watch::channel(false);
        let state = Arc::new(RouterState {
            backend: self.backend.clone(),
            root,
            shutdown: shutdown.clone(),
        });
        let app = Router::new()
            .fallback(route)
            .layer(middleware::from_fn(security_check))
            .with_state(state);
        let task = tokio::spawn(run_server(
            listener,
            app,
            shutdown.clone(),
            force_shutdown.clone(),
        ));
        *slot = Some(RunningServer {
            shutdown,
            force_shutdown,
            task,
        });

        self.backend.set_web_info(WebInfo {
            enabled: true,
            port: actual_port,
            url: web_url(actual_port),
            error: None,
        });
        Ok(())
    }

    pub async fn stop(&self) -> AppResult<()> {
        // Keep the lifecycle lock until status is final: a later start cannot race this stop.
        let mut slot = self.running.lock().await;
        let result = match slot.take() {
            Some(running) => stop_server(running).await,
            None => Ok(()),
        };
        let configured_port = self.backend.web_port();
        self.backend.set_web_info(WebInfo {
            enabled: false,
            port: configured_port,
            url: web_url(configured_port),
            error: None,
        });
        drop(slot);
        result
    }
}

async fn stop_server(running: RunningServer) -> AppResult<()> {
    let RunningServer {
        shutdown,
        force_shutdown,
        mut task,
    } = running;
    shutdown.send_replace(true);
    match timeout(STOP_GRACE, &mut task).await {
        Ok(result) => result.map_err(|error| {
            internal_error(format!("Web server task failed during stop: {error}"))
        }),
        Err(_) => {
            // Dropping the server also drops its JoinSet, aborting every connection task.
            force_shutdown.send_replace(true);
            task.abort();
            match task.await {
                Ok(()) => Ok(()),
                Err(error) if error.is_cancelled() => Ok(()),
                Err(error) => Err(internal_error(format!(
                    "Web server task failed during forced stop: {error}"
                ))),
            }
        }
    }
}

fn web_url(port: u16) -> String {
    format!("http://{HOST}:{port}")
}

fn internal_error(message: String) -> AppError {
    AppError {
        code: IpcErrorCode::Internal,
        message,
        details: None,
    }
}

async fn run_server(
    listener: TcpListener,
    app: Router,
    shutdown: watch::Sender<bool>,
    force_shutdown: watch::Sender<bool>,
) {
    let mut server_shutdown = shutdown.subscribe();
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = server_shutdown.changed() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        connections.spawn(serve_connection(
                            stream,
                            app.clone(),
                            shutdown.clone(),
                            force_shutdown.clone(),
                        ));
                    }
                    Err(error) => {
                        eprintln!("Web listener failed: {error}");
                        break;
                    }
                }
            }
            result = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = result {
                    if !error.is_cancelled() {
                        eprintln!("Web connection task failed: {error}");
                    }
                }
            }
        }
    }
    drop(listener);

    // Graceful stop waits here; the outer two-second timeout owns forced cancellation.
    while let Some(result) = connections.join_next().await {
        if let Err(error) = result {
            if !error.is_cancelled() {
                eprintln!("Web connection task failed: {error}");
            }
        }
    }
}

async fn serve_connection(
    stream: TcpStream,
    app: Router,
    shutdown: watch::Sender<bool>,
    force_shutdown: watch::Sender<bool>,
) {
    let service = app.map_request(|request: Request<Incoming>| request.map(Body::new));
    let service = TowerToHyperService::new(service);
    let builder = Builder::new(TokioExecutor::new());
    let mut connection =
        Box::pin(builder.serve_connection_with_upgrades(TokioIo::new(stream), service));
    let mut shutdown = shutdown.subscribe();
    let mut force_shutdown = force_shutdown.subscribe();

    tokio::select! {
        biased;
        result = &mut connection => {
            if let Err(error) = result {
                eprintln!("Web connection failed: {error}");
            }
        }
        _ = force_shutdown.changed() => {}
        _ = shutdown.changed() => {
            connection.as_mut().graceful_shutdown();
            tokio::select! {
                result = &mut connection => {
                    if let Err(error) = result {
                        eprintln!("Web connection failed during graceful stop: {error}");
                    }
                }
                _ = force_shutdown.changed() => {}
            }
        }
    }
}

struct RouterState {
    backend: Arc<dyn WebBackend>,
    root: PathBuf,
    shutdown: watch::Sender<bool>,
}

async fn security_check(request: Request<Body>, next: Next) -> Response {
    let headers = request.headers();
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_ascii_lowercase)
    else {
        return json_error(
            StatusCode::FORBIDDEN,
            "Forbidden: Host must be loopback literal",
        );
    };
    let Some((hostname, port)) = host.rsplit_once(':') else {
        return json_error(
            StatusCode::FORBIDDEN,
            "Forbidden: Host must be loopback literal",
        );
    };
    if port.is_empty() || !matches!(hostname, "127.0.0.1" | "localhost") {
        return json_error(
            StatusCode::FORBIDDEN,
            "Forbidden: Host must be loopback literal",
        );
    }

    if let Some(origin) = headers.get(header::ORIGIN) {
        let origin = origin
            .to_str()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let allowed = [
            format!("http://{host}"),
            format!("http://127.0.0.1:{port}"),
            format!("http://localhost:{port}"),
        ];
        if !allowed.contains(&origin) {
            return json_error(
                StatusCode::FORBIDDEN,
                "Forbidden: cross-origin request rejected",
            );
        }
    }
    next.run(request).await
}

async fn route(State(state): State<Arc<RouterState>>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let raw_path = request.uri().path();
    let path = match percent_decode_str(raw_path).decode_utf8() {
        Ok(path) => path.into_owned(),
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid URL encoding"),
    };

    if method == Method::GET && path == "/web/events" {
        return event_stream(state);
    }
    if method == Method::POST {
        if let Some(channel) = path.strip_prefix("/web/api/") {
            return handle_api(
                state,
                channel,
                request.headers().clone(),
                request.into_body(),
            )
            .await;
        }
    }
    if method == Method::GET {
        return serve_static(state, &path).await;
    }
    json_error(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed")
}

async fn handle_api(
    state: Arc<RouterState>,
    channel: &str,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if channel.is_empty() || channel.contains('/') {
        return json_error(StatusCode::NOT_FOUND, "Unknown channel");
    }
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be application/json",
        );
    }

    let body = match to_bytes(body, MAX_JSON_BODY).await {
        Ok(body) => body,
        Err(_) => return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"),
    };
    let payload = if body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(payload) => payload,
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "Request body is not valid JSON"),
        }
    };

    match state.backend.dispatch(channel, payload).await {
        Ok(data) => json_response(StatusCode::OK, json!({ "ok": true, "data": data })),
        Err(error) => {
            let status = if error.code == IpcErrorCode::Internal {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::BAD_REQUEST
            };
            let mut payload = json!({ "ok": false, "code": error.code, "message": error.message });
            if let Some(details) = error.details {
                payload["details"] = details;
            }
            json_response(status, payload)
        }
    }
}

async fn serve_static(state: Arc<RouterState>, path: &str) -> Response {
    let relative = if path == "/" {
        "index.html"
    } else {
        path.trim_start_matches('/')
    };
    if relative.contains('\0')
        || relative
            .split(['/', '\\'])
            .any(|component| component == "..")
    {
        return text_response(StatusCode::FORBIDDEN, "Forbidden");
    }

    let root = match tokio::fs::canonicalize(&state.root).await {
        Ok(root) => root,
        Err(_) => return not_found(),
    };
    let full_path = match tokio::fs::canonicalize(state.root.join(relative)).await {
        Ok(path) => path,
        Err(_) => return not_found(),
    };
    if !full_path.starts_with(&root) {
        return text_response(StatusCode::FORBIDDEN, "Forbidden");
    }
    let metadata = match tokio::fs::metadata(&full_path).await {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return not_found(),
    };
    let contents = match tokio::fs::read(&full_path).await {
        Ok(contents) => contents,
        Err(_) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime_type(&full_path))
        .header(header::CONTENT_LENGTH, metadata.len())
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(contents))
        .expect("static response headers are valid")
}

fn mime_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "map" => "application/json",
        _ => "application/octet-stream",
    }
}

async fn send_sse_frame(
    sender: &mpsc::Sender<Result<Bytes, Infallible>>,
    frame: Bytes,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        biased;
        _ = shutdown.changed() => false,
        result = sender.send(Ok(frame)) => result.is_ok(),
    }
}

fn event_stream(state: Arc<RouterState>) -> Response {
    let mut events = state.backend.subscribe();
    let mut shutdown = state.shutdown.subscribe();
    let (sender, receiver) = mpsc::channel::<Result<Bytes, Infallible>>(16);
    tokio::spawn(async move {
        if !send_sse_frame(
            &sender,
            Bytes::from_static(b"retry: 3000\n\n"),
            &mut shutdown,
        )
        .await
        {
            return;
        }
        let mut heartbeat = interval_at(Instant::now() + SSE_HEARTBEAT, SSE_HEARTBEAT);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                _ = heartbeat.tick() => {
                    if !send_sse_frame(&sender, Bytes::from_static(b":hb\n\n"), &mut shutdown).await {
                        break;
                    }
                }
                event = events.recv() => {
                    match event {
                        Ok(event) => {
                            let mut frame = b"data: ".to_vec();
                            match serde_json::to_vec(&event) {
                                Ok(payload) => frame.extend_from_slice(&payload),
                                Err(error) => {
                                    eprintln!("failed to serialize Web event: {error}");
                                    continue;
                                }
                            }
                            frame.extend_from_slice(b"\n\n");
                            if !send_sse_frame(&sender, Bytes::from(frame), &mut shutdown).await {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            eprintln!("Web event consumer lagged; skipped {skipped} events");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .header("x-accel-buffering", HeaderValue::from_static("no"))
        .body(Body::from_stream(ReceiverStream::new(receiver)))
        .expect("SSE response headers are valid")
}

fn json_response(status: StatusCode, value: Value) -> Response {
    let body = serde_json::to_vec(&value).expect("JSON values are serializable");
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("JSON response headers are valid")
}

fn json_error(status: StatusCode, message: &str) -> Response {
    json_response(status, json!({ "error": message }))
}

fn text_response(status: StatusCode, message: &'static str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(message))
        .expect("text response headers are valid")
}

fn not_found() -> Response {
    text_response(StatusCode::NOT_FOUND, "Not Found")
}
