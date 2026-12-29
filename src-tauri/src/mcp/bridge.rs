use std::{path::PathBuf, sync::Arc, time::Duration};

use futures_util::StreamExt;
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::Mutex,
    task::JoinSet,
};

use crate::error::{AppError, AppResult, IpcErrorCode};

use super::port::probe_javamgr_server;

#[derive(Debug, Clone)]
pub struct BridgeDiscoveryOptions {
    pub port_file: PathBuf,
    pub probe_from: u16,
    pub probe_to: u16,
    pub probe_timeout: Duration,
}

impl Default for BridgeDiscoveryOptions {
    fn default() -> Self {
        Self {
            port_file: default_bridge_port_file(),
            probe_from: 7777,
            probe_to: 7786,
            probe_timeout: Duration::from_secs(2),
        }
    }
}

pub fn default_bridge_port_file() -> PathBuf {
    let app_data = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
                .join("AppData")
                .join("Roaming")
        });
    app_data.join("javamgr").join("mcp.port")
}

pub async fn discover_main_instance_port(options: &BridgeDiscoveryOptions) -> AppResult<u16> {
    let mut failures = Vec::new();
    match tokio::fs::read_to_string(&options.port_file).await {
        Ok(raw) => match raw.trim().parse::<u16>() {
            Ok(port) if port > 0 => {
                let result = probe_javamgr_server(port, options.probe_timeout).await;
                if result.ok {
                    return Ok(port);
                }
                failures.push(format!(
                    "mcp.port 指向 {port} 但校验未命中（{}）",
                    result.reason.unwrap_or_else(|| "未知原因".to_owned())
                ));
            }
            _ => failures.push(format!(
                "mcp.port 内容无效（{}）",
                raw.trim().chars().take(40).collect::<String>()
            )),
        },
        Err(_) => failures.push(format!(
            "mcp.port 读取失败（{}，主程序可能未运行过）",
            options.port_file.display()
        )),
    }

    for port in options.probe_from..=options.probe_to {
        let result = probe_javamgr_server(port, options.probe_timeout).await;
        if result.ok {
            return Ok(port);
        }
        if let Some(server_name) = result.server_name {
            failures.push(format!(
                "{port} 端口上是其他 MCP server（{server_name}），已跳过"
            ));
        }
    }
    Err(internal_error(format!(
        "未能发现 javamgr 主实例：主程序未运行或不可达（已尝试 {} 与端口 {}–{} 递增探测）。请先启动 javamgr 主程序后重试。失败明细：{}",
        options.port_file.display(),
        options.probe_from,
        options.probe_to,
        failures.join("；")
    )))
}

pub async fn run_stdio_bridge() -> AppResult<()> {
    run_stdio_bridge_with_options(
        tokio::io::stdin(),
        tokio::io::stdout(),
        BridgeDiscoveryOptions::default(),
    )
    .await
}

/// Generic full-duplex newline JSON-RPC forwarding. Requests are independent tasks;
/// responses can overtake each other, while one stdout mutex prevents byte interleaving.
pub async fn run_stdio_bridge_with_options<R, W>(
    stdin: R,
    stdout: W,
    options: BridgeDiscoveryOptions,
) -> AppResult<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let port = discover_main_instance_port(&options).await?;
    let client = reqwest::Client::new();
    let stdout = Arc::new(Mutex::new(stdout));
    let mut tasks = JoinSet::new();
    let mut lines = BufReader::new(stdin).lines();

    loop {
        tokio::select! {
            next = lines.next_line() => {
                let line = next
                    .map_err(|error| internal_error(format!("读取 stdio JSON-RPC 失败：{error}")))?;
                let Some(line) = line else {
                    break;
                };
                if line.trim().is_empty() {
                    continue;
                }
                let client = client.clone();
                let stdout = stdout.clone();
                tasks.spawn(async move {
                    forward_message(client, port, line, stdout).await
                });
            }
            completed = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(completed) = completed {
                    handle_forward_task(completed)?;
                }
            }
        }
    }

    // stdin EOF is a client shutdown signal: never wait for a peer that may hang forever.
    // Abort every unfinished task, then await each JoinHandle so sockets and writers are released.
    tasks.abort_all();
    while let Some(completed) = tasks.join_next().await {
        match completed {
            Err(error) if error.is_cancelled() => {}
            completed => handle_forward_task(completed)?,
        }
    }
    Ok(())
}

fn handle_forward_task(completed: Result<AppResult<()>, tokio::task::JoinError>) -> AppResult<()> {
    match completed {
        Ok(result) => result,
        Err(error) => Err(internal_error(format!("HTTP 转发任务失败：{error}"))),
    }
}

async fn forward_message<W>(
    client: reqwest::Client,
    port: u16,
    line: String,
    stdout: Arc<Mutex<W>>,
) -> AppResult<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let response = client
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(line)
        .send()
        .await
        .map_err(|error| internal_error(format!("转发至 javamgr 主实例失败：{error}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(internal_error(format!(
            "javamgr 主实例返回 HTTP {status}，已丢弃响应正文"
        )));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if content_type.contains("text/event-stream") {
        return forward_sse(response, stdout).await;
    }

    let body = response
        .text()
        .await
        .map_err(|error| internal_error(format!("读取主实例响应失败：{error}")))?;
    if body.trim().is_empty() {
        return Ok(());
    }
    serde_json::from_str::<Value>(&body)
        .map_err(|error| internal_error(format!("主实例返回非 JSON-RPC 响应：{error}")))?;
    write_protocol_line(&stdout, body.trim()).await
}

async fn forward_sse<W>(response: reqwest::Response, stdout: Arc<Mutex<W>>) -> AppResult<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut stream = response.bytes_stream();
    let mut buffered = Vec::new();
    let mut event_data = Vec::new();
    let mut forwarded = false;
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|error| internal_error(format!("读取主实例 SSE 流失败：{error}")))?;
        buffered.extend_from_slice(&chunk);
        while let Some(newline) = buffered.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffered.drain(..=newline).collect();
            forwarded |= forward_sse_line(&line, &mut event_data, &stdout).await?;
        }
    }
    if !buffered.is_empty() {
        forwarded |= forward_sse_line(&buffered, &mut event_data, &stdout).await?;
    }
    forwarded |= flush_sse_event(&mut event_data, &stdout).await?;
    if !forwarded {
        return Err(internal_error(
            "主实例 SSE 响应不含 JSON-RPC data".to_owned(),
        ));
    }
    Ok(())
}

async fn forward_sse_line<W>(
    line: &[u8],
    event_data: &mut Vec<String>,
    stdout: &Arc<Mutex<W>>,
) -> AppResult<bool>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let line = std::str::from_utf8(line)
        .map_err(|error| internal_error(format!("主实例 SSE 不是 UTF-8：{error}")))?;
    let line = line.trim_end();
    if line.is_empty() {
        return flush_sse_event(event_data, stdout).await;
    }
    if let Some(data) = line.strip_prefix("data:") {
        event_data.push(data.trim().to_owned());
    }
    Ok(false)
}

async fn flush_sse_event<W>(event_data: &mut Vec<String>, stdout: &Arc<Mutex<W>>) -> AppResult<bool>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    if event_data.is_empty() {
        return Ok(false);
    }
    let data = event_data.join("\n");
    event_data.clear();
    let value = serde_json::from_str::<Value>(&data)
        .map_err(|error| internal_error(format!("主实例 SSE data 不是 JSON-RPC：{error}")))?;
    let compact = serde_json::to_string(&value)
        .map_err(|error| internal_error(format!("序列化 SSE JSON-RPC 失败：{error}")))?;
    write_protocol_line(stdout, &compact).await?;
    Ok(true)
}

async fn write_protocol_line<W>(stdout: &Mutex<W>, message: &str) -> AppResult<()>
where
    W: AsyncWrite + Unpin,
{
    let mut stdout = stdout.lock().await;
    stdout
        .write_all(message.as_bytes())
        .await
        .map_err(|error| internal_error(format!("写入 stdio JSON-RPC 失败：{error}")))?;
    stdout
        .write_all(b"\n")
        .await
        .map_err(|error| internal_error(format!("写入 stdio JSON-RPC 换行失败：{error}")))?;
    stdout
        .flush()
        .await
        .map_err(|error| internal_error(format!("刷新 stdio JSON-RPC 失败：{error}")))
}

fn internal_error(message: String) -> AppError {
    AppError {
        code: IpcErrorCode::Internal,
        message,
        details: None,
    }
}
