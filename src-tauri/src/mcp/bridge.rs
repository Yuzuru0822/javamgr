use std::{path::PathBuf, time::Duration};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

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

/// Generic newline-delimited JSON-RPC to Streamable HTTP forwarding. No method-name
/// routing or logging is permitted on stdout; the caller receives only peer messages.
pub async fn run_stdio_bridge_with_options<R, W>(
    stdin: R,
    mut stdout: W,
    options: BridgeDiscoveryOptions,
) -> AppResult<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let port = discover_main_instance_port(&options).await?;
    let client = reqwest::Client::new();
    let mut lines = BufReader::new(stdin).lines();
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|error| internal_error(format!("读取 stdio JSON-RPC 失败：{error}")))?
    {
        if line.trim().is_empty() {
            continue;
        }
        let response = client
            .post(format!("http://127.0.0.1:{port}/mcp"))
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(line)
            .send()
            .await
            .map_err(|error| internal_error(format!("转发至 javamgr 主实例失败：{error}")))?;
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let body = response
            .text()
            .await
            .map_err(|error| internal_error(format!("读取主实例响应失败：{error}")))?;
        if body.trim().is_empty() {
            continue;
        }
        if content_type.contains("text/event-stream") {
            let mut forwarded = false;
            for line in body.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    let data = data.trim();
                    if !data.is_empty() {
                        write_protocol_line(&mut stdout, data).await?;
                        forwarded = true;
                    }
                }
            }
            if !forwarded {
                return Err(internal_error(
                    "主实例 SSE 响应不含 JSON-RPC data".to_owned(),
                ));
            }
        } else {
            serde_json::from_str::<Value>(&body)
                .map_err(|error| internal_error(format!("主实例返回非 JSON-RPC 响应：{error}")))?;
            write_protocol_line(&mut stdout, body.trim()).await?;
        }
    }
    Ok(())
}

async fn write_protocol_line<W>(stdout: &mut W, message: &str) -> AppResult<()>
where
    W: AsyncWrite + Unpin,
{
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
