mod bridge;
mod port;
mod protocol;
mod tools;

use std::{io::ErrorKind, net::Ipv4Addr, path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use serde_json::Value;
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle};

use crate::{
    contracts::McpInfo,
    error::{AppError, AppResult, IpcErrorCode},
};

pub use bridge::{
    default_bridge_port_file, discover_main_instance_port, run_stdio_bridge,
    run_stdio_bridge_with_options, BridgeDiscoveryOptions,
};
pub use port::{
    probe_javamgr_server, McpPortControl, PortProbeResult, SystemPortControl, JAVAMGR_SERVER_NAME,
};
pub use protocol::{LATEST_PROTOCOL_VERSION, SUPPORTED_PROTOCOL_VERSIONS};
pub use tools::TOOL_NAMES;

#[async_trait]
pub trait McpBackend: Send + Sync + 'static {
    async fn call_tool(&self, name: &str, args: Value) -> AppResult<Value>;
    fn version(&self) -> String;
    fn mcp_enabled(&self) -> bool;
    fn mcp_port(&self) -> u16;
    fn mcp_port_file(&self) -> PathBuf;
    fn bridge_command(&self) -> String;
    fn mcp_info(&self) -> McpInfo;
    fn set_mcp_info(&self, info: McpInfo);
}

struct RunningHost {
    shutdown: tokio::sync::oneshot::Sender<()>,
    task: JoinHandle<()>,
}

pub struct McpHost {
    backend: Arc<dyn McpBackend>,
    port_control: Arc<dyn McpPortControl>,
    lifecycle: Mutex<()>,
    running: Mutex<Option<RunningHost>>,
}

impl McpHost {
    pub fn new(backend: Arc<dyn McpBackend>) -> Self {
        Self::with_port_control(backend, Arc::new(SystemPortControl))
    }

    /// Injectable process-control boundary: HTTP tests can prove both conflict branches
    /// without inspecting or terminating arbitrary machine processes.
    pub fn with_port_control(
        backend: Arc<dyn McpBackend>,
        port_control: Arc<dyn McpPortControl>,
    ) -> Self {
        Self {
            backend,
            port_control,
            lifecycle: Mutex::new(()),
            running: Mutex::new(None),
        }
    }

    pub fn info(&self) -> McpInfo {
        self.backend.mcp_info()
    }

    pub async fn start(&self) -> AppResult<McpInfo> {
        let _lifecycle = self.lifecycle.lock().await;
        self.stop_running().await?;
        let port = self.backend.mcp_port();
        if !self.backend.mcp_enabled() {
            remove_port_file(&self.backend.mcp_port_file()).await?;
            let info = self.inactive_info(port);
            self.backend.set_mcp_info(info.clone());
            return Ok(info);
        }

        let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
            Ok(listener) => listener,
            Err(error) if error.kind() == ErrorKind::AddrInUse => {
                match self.reclaim_contract_port(port).await {
                    Ok(listener) => listener,
                    Err(info) => return Ok(info),
                }
            }
            Err(error) => {
                let info = self.failed_info(
                    port,
                    format!("MCP 服务绑定 127.0.0.1:{port} 失败：{error}"),
                    None,
                );
                return Ok(info);
            }
        };
        self.on_bound(port, listener).await
    }

    pub async fn stop(&self) -> AppResult<()> {
        let _lifecycle = self.lifecycle.lock().await;
        let stop_result = self.stop_running().await;
        let port_result = if self.backend.mcp_enabled() {
            Ok(())
        } else {
            remove_port_file(&self.backend.mcp_port_file()).await
        };
        let info = self.inactive_info(self.backend.mcp_port());
        self.backend.set_mcp_info(info);
        stop_result.and(port_result)
    }

    async fn reclaim_contract_port(&self, port: u16) -> Result<TcpListener, McpInfo> {
        let probe = self.port_control.probe(port, Duration::from_secs(3)).await;
        if probe.ok {
            let pid = self.port_control.listening_pid(port).await;
            let killed = match pid {
                Some(pid) => self.port_control.kill_javamgr(pid).await,
                None => false,
            };
            if killed {
                tokio::time::sleep(Duration::from_millis(500)).await;
                return match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
                    Ok(listener) => Ok(listener),
                    Err(error) => {
                        let pid_text = pid.map(|pid| format!("（pid={pid}）")).unwrap_or_default();
                        Err(self.failed_info(
                            port,
                            format!("端口 {port} 被本工具残留实例{pid_text}占用：残留实例已终止，但端口重新绑定仍失败：{error}"),
                            Some("javamgr 残留实例".to_owned()),
                        ))
                    }
                };
            }
            let pid_text = pid.map(|pid| format!("（pid={pid}）")).unwrap_or_default();
            return Err(self.failed_info(
                port,
                format!("端口 {port} 被本工具残留实例{pid_text}占用，自动终止失败。请手动结束该 javamgr 进程后重启应用，或在设置中更改 MCP 端口。"),
                Some("javamgr 残留实例".to_owned()),
            ));
        }

        let pid = self.port_control.listening_pid(port).await;
        let image = match pid {
            Some(pid) => self.port_control.image_name(pid).await,
            None => None,
        };
        let occupant_name = image
            .clone()
            .or_else(|| pid.map(|pid| format!("pid={pid}")))
            .unwrap_or_else(|| "未知进程".to_owned());
        let display = match (&image, pid) {
            (Some(image), Some(pid)) => format!("{image}（pid={pid}）"),
            _ => occupant_name.clone(),
        };
        Err(self.failed_info(
            port,
            format!("端口 {port} 被 {display} 占用，MCP 服务启动失败（其余功能不受影响）。请释放该端口或在设置中更改 MCP 端口；Agent 也可改用 stdio 桥接接入。不会递增端口，也不会终止外部进程。"),
            Some(occupant_name),
        ))
    }

    async fn on_bound(&self, port: u16, listener: TcpListener) -> AppResult<McpInfo> {
        let port_file = self.backend.mcp_port_file();
        if let Some(parent) = port_file.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| internal_error(format!("创建 MCP 端口文件目录失败：{error}")))?;
        }
        tokio::fs::write(&port_file, format!("{port}\n"))
            .await
            .map_err(|error| internal_error(format!("写入 MCP 端口文件失败：{error}")))?;

        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let bound_port = listener
            .local_addr()
            .map_err(|error| internal_error(format!("读取 MCP 监听端口失败：{error}")))?
            .port();
        let app = protocol::router(self.backend.clone(), bound_port);
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
            {
                eprintln!("MCP HTTP server failed: {error}");
            }
        });
        *self.running.lock().await = Some(RunningHost { shutdown, task });
        let info = McpInfo {
            enabled: true,
            port,
            url: format!("http://127.0.0.1:{port}/mcp"),
            bridge_command: self.backend.bridge_command(),
            error: None,
            occupant_name: None,
        };
        self.backend.set_mcp_info(info.clone());
        Ok(info)
    }

    async fn stop_running(&self) -> AppResult<()> {
        let Some(mut running) = self.running.lock().await.take() else {
            return Ok(());
        };
        let _ = running.shutdown.send(());
        match tokio::time::timeout(Duration::from_secs(2), &mut running.task).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) if error.is_cancelled() => Ok(()),
            Ok(Err(error)) => Err(internal_error(format!("MCP HTTP 任务结束失败：{error}"))),
            Err(_) => {
                running.task.abort();
                match running.task.await {
                    Ok(()) => Ok(()),
                    Err(error) if error.is_cancelled() => Ok(()),
                    Err(error) => Err(internal_error(format!(
                        "MCP HTTP 强制停止任务失败：{error}"
                    ))),
                }
            }
        }
    }

    fn inactive_info(&self, port: u16) -> McpInfo {
        McpInfo {
            enabled: false,
            port,
            url: format!("http://127.0.0.1:{port}/mcp"),
            bridge_command: self.backend.bridge_command(),
            error: None,
            occupant_name: None,
        }
    }

    fn failed_info(&self, port: u16, message: String, occupant_name: Option<String>) -> McpInfo {
        let info = McpInfo {
            enabled: false,
            port,
            url: format!("http://127.0.0.1:{port}/mcp"),
            bridge_command: self.backend.bridge_command(),
            error: Some(message),
            occupant_name,
        };
        self.backend.set_mcp_info(info.clone());
        info
    }
}

async fn remove_port_file(path: &PathBuf) -> AppResult<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(internal_error(format!("删除 MCP 端口文件失败：{error}"))),
    }
}

fn internal_error(message: String) -> AppError {
    AppError {
        code: IpcErrorCode::Internal,
        message,
        details: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestBackend {
        port: u16,
        port_file: PathBuf,
        info: std::sync::Mutex<McpInfo>,
    }

    impl TestBackend {
        fn new(port: u16, port_file: PathBuf) -> Self {
            let info = McpInfo {
                enabled: false,
                port,
                url: format!("http://127.0.0.1:{port}/mcp"),
                bridge_command: "javamgr.exe --mcp-stdio".to_owned(),
                error: None,
                occupant_name: None,
            };
            Self {
                port,
                port_file,
                info: std::sync::Mutex::new(info),
            }
        }
    }

    #[async_trait]
    impl McpBackend for TestBackend {
        async fn call_tool(&self, _name: &str, _args: Value) -> AppResult<Value> {
            Ok(Value::Null)
        }

        fn version(&self) -> String {
            "test".to_owned()
        }

        fn mcp_enabled(&self) -> bool {
            true
        }

        fn mcp_port(&self) -> u16 {
            self.port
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

    struct HoldListener {
        _listener: TcpListener,
    }

    impl Drop for HoldListener {
        fn drop(&mut self) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    #[tokio::test]
    async fn reentrant_start_waits_for_aborted_listener_task_to_finish() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("held listener");
        let port = listener.local_addr().expect("held port").port();
        let temp = tempfile::tempdir().expect("abort test temp dir");
        let backend = Arc::new(TestBackend::new(port, temp.path().join("mcp.port")));
        let host = McpHost::new(backend);
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _listener = HoldListener {
                _listener: listener,
            };
            let _shutdown_rx = shutdown_rx;
            std::future::pending::<()>().await;
        });
        *host.running.lock().await = Some(RunningHost { shutdown, task });

        let info = host.start().await.expect("reentrant start result");
        assert!(
            info.enabled,
            "old aborted listener was still bound during restart: {info:?}"
        );
        host.stop().await.expect("stop restarted host");
    }
}
