use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::protocol::LATEST_PROTOCOL_VERSION;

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
            "protocolVersion":LATEST_PROTOCOL_VERSION,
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
    let body = match read_probe_body(response).await {
        Ok(body) => body,
        Err(error) => return probe_failure(error),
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

async fn read_probe_body(mut response: reqwest::Response) -> Result<String, String> {
    const MAX_BODY_BYTES: usize = 1_048_576;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY_BYTES as u64)
    {
        return Err("响应体超过 1MiB，视为非 MCP 端点".to_owned());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if body.len().saturating_add(chunk.len()) > MAX_BODY_BYTES {
            return Err("响应体超过 1MiB，视为非 MCP 端点".to_owned());
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|error| format!("MCP 探测响应不是 UTF-8：{error}"))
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

    let mut command = Command::new(program);
    command.args(args).kill_on_drop(true);
    tokio::time::timeout(timeout, command.output())
        .await
        .ok()?
        .ok()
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

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use tokio::process::Command;

    #[tokio::test]
    async fn command_timeout_kills_child_process() {
        let temp = tempfile::tempdir().expect("command timeout temp dir");
        let pid_file = temp.path().join("child.pid");
        let escaped = pid_file.display().to_string().replace('\'', "''");
        let script =
            format!("Set-Content -LiteralPath '{escaped}' -Value $PID; Start-Sleep -Seconds 30");
        let output = command_output(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", &script],
            Duration::from_secs(2),
        )
        .await;
        assert!(output.is_none(), "command should time out");
        let pid: u32 = tokio::fs::read_to_string(&pid_file)
            .await
            .expect("child pid file")
            .trim()
            .parse()
            .expect("numeric child pid");

        let mut alive = true;
        for _ in 0..30 {
            alive = process_alive(pid).await;
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let pid_text = pid.to_string();
        let _ = Command::new("taskkill")
            .args(["/PID", &pid_text, "/T", "/F"])
            .output()
            .await;
        assert!(!alive, "timed-out child process survived");
    }

    async fn process_alive(pid: u32) -> bool {
        let filter = format!("PID eq {pid}");
        let output = tokio::time::timeout(
            Duration::from_secs(3),
            Command::new("tasklist")
                .args(["/FI", &filter, "/FO", "CSV", "/NH"])
                .output(),
        )
        .await
        .expect("tasklist timeout")
        .expect("tasklist output");
        parse_image_name(&String::from_utf8_lossy(&output.stdout), pid).is_some()
    }
}
