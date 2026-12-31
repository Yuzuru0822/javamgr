use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};

use crate::error::AppError;

use super::{
    tools::{apply_tool_defaults, is_known_tool, tool_definitions, validate_tool_arguments},
    McpBackend,
};

pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

#[derive(Clone)]
struct ProtocolState {
    backend: Arc<dyn McpBackend>,
    host: String,
    origin: String,
}

pub fn router(backend: Arc<dyn McpBackend>, bound_port: u16) -> Router {
    let host = format!("127.0.0.1:{bound_port}");
    let state = ProtocolState {
        backend,
        origin: format!("http://{host}"),
        host,
    };
    Router::new()
        .route("/mcp", post(handle_post).fallback(method_not_allowed))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_check,
        ))
        .with_state(state)
}

async fn security_check(
    State(state): State<ProtocolState>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let hosts = headers.get_all(header::HOST);
    let mut host_values = hosts.iter();
    if host_values.next().and_then(|value| value.to_str().ok()) != Some(state.host.as_str())
        || host_values.next().is_some()
    {
        return json_response(
            StatusCode::FORBIDDEN,
            error_body(
                Value::Null,
                -32000,
                "Forbidden: Host must match the bound loopback endpoint",
            ),
        );
    }

    let origins = headers.get_all(header::ORIGIN);
    let mut origin_values = origins.iter();
    if let Some(origin) = origin_values.next() {
        if origin.to_str().ok() != Some(state.origin.as_str()) || origin_values.next().is_some() {
            return json_response(
                StatusCode::FORBIDDEN,
                error_body(
                    Value::Null,
                    -32000,
                    "Forbidden: cross-origin request rejected",
                ),
            );
        }
    }
    next.run(request).await
}

async fn handle_post(
    State(state): State<ProtocolState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Err(response) = validate_streamable_headers(&headers) {
        return response;
    }
    let request: Value = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                error_body(Value::Null, -32700, "Parse error: Invalid JSON"),
            );
        }
    };
    let Some(object) = request.as_object() else {
        return json_response(
            StatusCode::BAD_REQUEST,
            error_body(Value::Null, -32600, "Invalid Request"),
        );
    };
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return json_response(
            StatusCode::BAD_REQUEST,
            error_body(Value::Null, -32600, "Invalid Request"),
        );
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return json_response(
            StatusCode::BAD_REQUEST,
            error_body(Value::Null, -32600, "Invalid Request"),
        );
    };
    if !object.contains_key("id") {
        return StatusCode::ACCEPTED.into_response();
    }
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    match dispatch(state, method, &request).await {
        Ok(result) => json_response(StatusCode::OK, success_body(id, result)),
        Err(error) => json_response(StatusCode::OK, error_body(id, error.code, &error.message)),
    }
}

fn validate_streamable_headers(headers: &HeaderMap) -> Result<(), Response> {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !accept.contains("application/json") || !accept.contains("text/event-stream") {
        return Err(json_response(
            StatusCode::NOT_ACCEPTABLE,
            error_body(
                Value::Null,
                -32000,
                "Not Acceptable: Client must accept both application/json and text/event-stream",
            ),
        ));
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    if !content_type.eq_ignore_ascii_case("application/json") && !content_type.ends_with("+json") {
        return Err(json_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            error_body(
                Value::Null,
                -32000,
                "Unsupported Media Type: Content-Type must be application/json",
            ),
        ));
    }
    Ok(())
}

struct RpcError {
    code: i32,
    message: String,
}

impl RpcError {
    fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

async fn dispatch(state: ProtocolState, method: &str, request: &Value) -> Result<Value, RpcError> {
    match method {
        "initialize" => {
            let requested_version = request
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(LATEST_PROTOCOL_VERSION);
            let protocol_version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested_version) {
                requested_version
            } else {
                LATEST_PROTOCOL_VERSION
            };
            Ok(json!({
                "protocolVersion":protocol_version,
                "capabilities":{"tools":{"listChanged":true}},
                "serverInfo":{"name":"javamgr","version":state.backend.version()},
                "instructions":"Windows Java 进程管理器：纳管预构建 jar 项目的启停/状态/日志，支持新建/编辑/删除项目与全部启动/停止（与 GUI 面板同源等价）；批量导入流程：scan_jars 扫描目录 → batch_create_projects 批量纳管。project 参数支持 id、精确名称、大小写不敏感名称或唯一前缀；jdkId 用 list_jdks 查询，构建配置 mavenId 用 list_mavens 查询。"
            }))
        }
        "notifications/initialized" | "notifications/cancelled" => Ok(Value::Null),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools":tool_definitions()})),
        "tools/call" => call_tool(state, request).await,
        _ => Err(RpcError::new(-32601, format!("Method not found: {method}"))),
    }
}

async fn call_tool(state: ProtocolState, request: &Value) -> Result<Value, RpcError> {
    let Some(params) = request.get("params").and_then(Value::as_object) else {
        return Err(RpcError::new(-32602, "Invalid tools/call params"));
    };
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return Err(RpcError::new(-32602, "Tool name is required"));
    };
    if !is_known_tool(name) {
        return Err(RpcError::new(-32602, format!("Tool {name} not found")));
    }
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let arguments = apply_tool_defaults(name, arguments).map_err(|error| {
        RpcError::new(
            -32602,
            format!("Invalid arguments for tool {name}: {error}"),
        )
    })?;
    validate_tool_arguments(name, &arguments).map_err(|error| {
        RpcError::new(
            -32602,
            format!("Invalid arguments for tool {name}: {error}"),
        )
    })?;
    let (payload, is_error) = match state.backend.call_tool(name, arguments.clone()).await {
        Ok(payload) => {
            let is_error = payload_is_error(name, &payload);
            (payload, is_error)
        }
        Err(error) => (app_error_payload(name, &error, &arguments), true),
    };
    let text = serde_json::to_string(&payload)
        .unwrap_or_else(|_| "{\"error\":\"JSON serialization failed\"}".to_owned());
    let mut result = json!({"content":[{"type":"text","text":text}]});
    if is_error {
        result["isError"] = Value::Bool(true);
    }
    Ok(result)
}

fn app_error_payload(name: &str, error: &AppError, arguments: &Value) -> Value {
    let mut payload = json!({"error":error.message});
    match name {
        "delete_project" => {
            payload["code"] = serde_json::to_value(error.code).unwrap_or(json!("INTERNAL"));
        }
        "scan_jars" => {
            payload["rootDir"] = arguments.get("rootDir").cloned().unwrap_or(Value::Null);
        }
        "read_logs" => {
            payload["source"] = arguments
                .get("source")
                .cloned()
                .unwrap_or_else(|| json!("auto"));
            payload["lines"] = arguments
                .get("lines")
                .cloned()
                .unwrap_or_else(|| json!(200));
        }
        _ => {}
    }
    payload
}

fn payload_is_error(name: &str, payload: &Value) -> bool {
    if payload.get("error").and_then(Value::as_str).is_some() {
        return true;
    }
    match name {
        "start_project" | "stop_project" | "restart_project" => {
            payload.get("ok").and_then(Value::as_bool) == Some(false)
        }
        "batch_create_projects" => {
            payload.get("failed").and_then(Value::as_u64).unwrap_or(0) > 0
                && payload.get("created").and_then(Value::as_u64) == Some(0)
        }
        _ => false,
    }
}

fn success_body(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn error_body(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","error":{"code":code,"message":message},"id":id})
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

async fn method_not_allowed() -> Response {
    json_response(
        StatusCode::METHOD_NOT_ALLOWED,
        error_body(Value::Null, -32000, "Method not allowed."),
    )
}

async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"error":"Not Found"}))).into_response()
}
