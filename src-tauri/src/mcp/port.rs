use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

pub const JAVAMGR_SERVER_NAME: &str = "javamgr";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortProbeResult {
    pub ok: bool,
    pub server_name: Option<String>,
    pub reason: Option<String>,
}

#[async_trait]
pub trait McpPortControl: Send + Sync + 'static {
    async fn probe(&self, port: u16, timeout: Duration) -> PortProbeResult;
    async fn listening_pid(&self, port: u16) -> Option<u32>;
    async fn image_name(&self, pid: u32) -> Option<String>;
    async fn kill_javamgr(&self, pid: u32) -> bool;
}

#[derive(Debug, Default)]
pub struct SystemPortControl;

#[async_trait]
impl McpPortControl for SystemPortControl {
    async fn probe(&self, port: u16, timeout: Duration) -> PortProbeResult {
        probe_javamgr_server(port, timeout).await
    }

    async fn listening_pid(&self, port: u16) -> Option<u32> {
        #[cfg(windows)]
        {
            let output =
                command_output("netstat", &["-ano", "-p", "tcp"], Duration::from_secs(10)).await?;
            return parse_listening_pid(&String::from_utf8_lossy(&output.stdout), port);
        }
        #[cfg(not(windows))]
        {
            let _ = port;
            None
        }
    }

    async fn image_name(&self, pid: u32) -> Option<String> {
        #[cfg(windows)]
        {
            let filter = format!("PID eq {pid}");
            let output = command_output(
                "tasklist",
                &["/FI", &filter, "/FO", "CSV", "/NH"],
                Duration::from_secs(10),
            )
            .await?;
            return parse_image_name(&String::from_utf8_lossy(&output.stdout), pid);
        }
        #[cfg(not(windows))]
        {
            let _ = pid;
            None
        }
    }

    async fn kill_javamgr(&self, pid: u32) -> bool {
        #[cfg(windows)]
        {
            let pid = pid.to_string();
            return command_output(
                "taskkill",
                &["/PID", &pid, "/T", "/F"],
                Duration::from_secs(15),
            )
            .await
            .and_then(|output| output.status.code())
            .is_some_and(|code| code == 0 || code == 128);
        }
        #[cfg(not(windows))]
        {
            let _ = pid;
            false
        }
    }
}

pub async fn probe_javamgr_server(port: u16, timeout: Duration) -> PortProbeResult {
    let client = match reqwest::Client::builder().timeout(timeout).build() {
        Ok(client) => client,
        Err(error) => return probe_failure(error.to_string()),
    };
    let body = json!({
        "jsonrpc":"2.0",
        "id":1,
        "method":"initialize",
        "params":{
            "protocolVersion":"2025-03-26",
            "capabilities":{},
            "clientInfo":{"name":"javamgr-port-probe","version":"0.1.0"}
        }
    });
    let response = match client
        .post(format!("http://127.0.0.1:{port}/mcp"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => return probe_failure(error.to_string()),
    };
    if !response.status().is_success() {
        return probe_failure(format!("HTTP {}", response.status()));
    }
    let body = match response.text().await {
        Ok(body) => body,
        Err(error) => return probe_failure(error.to_string()),
    };
    match extract_server_name(&body) {
        Some(name) if name == JAVAMGR_SERVER_NAME => PortProbeResult {
            ok: true,
            server_name: Some(name),
            reason: None,
        },
        Some(name) => PortProbeResult {
            ok: false,
            reason: Some(format!("其他 MCP server（{name}）")),
            server_name: Some(name),
        },
        None => probe_failure("响应不含 MCP serverInfo（非 MCP 端点）".to_owned()),
    }
}

fn probe_failure(reason: String) -> PortProbeResult {
    PortProbeResult {
        ok: false,
        server_name: None,
        reason: Some(reason),
    }
}

fn extract_server_name(body: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        return value
            .pointer("/result/serverInfo/name")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        if let Ok(value) = serde_json::from_str::<Value>(data.trim()) {
            if let Some(name) = value
                .pointer("/result/serverInfo/name")
                .and_then(Value::as_str)
            {
                return Some(name.to_owned());
            }
        }
    }
    None
}

#[cfg(windows)]
async fn command_output(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<std::process::Output> {
    use tokio::process::Command;

    let command = Command::new(program).args(args).output();
    tokio::time::timeout(timeout, command).await.ok()?.ok()
}

#[cfg(windows)]
fn parse_listening_pid(output: &str, port: u16) -> Option<u32> {
    for line in output.lines() {
        let columns: Vec<&str> = line.split_whitespace().collect();
        if columns.len() != 5
            || !columns[0].eq_ignore_ascii_case("TCP")
            || !columns[3].eq_ignore_ascii_case("LISTENING")
        {
            continue;
        }
        let Some((_, local_port)) = columns[1].rsplit_once(':') else {
            continue;
        };
        if local_port.parse::<u16>().ok() != Some(port) {
            continue;
        }
        if let Ok(pid) = columns[4].parse::<u32>() {
            if pid > 0 {
                return Some(pid);
            }
        }
    }
    None
}

#[cfg(windows)]
fn parse_image_name(output: &str, pid: u32) -> Option<String> {
    for line in output.lines().map(str::trim) {
        if !line.starts_with('"') {
            continue;
        }
        let fields: Vec<&str> = line.trim_matches('"').split("\",\"").collect();
        if fields.len() < 2 || fields[1].parse::<u32>().ok() != Some(pid) {
            continue;
        }
        if !fields[0].is_empty() {
            return Some(fields[0].to_owned());
        }
    }
    None
}
