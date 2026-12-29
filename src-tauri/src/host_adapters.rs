//! Composition-only adapters from the shared application state to host backends.
//!
//! Keeping these impls outside `app`, `mcp` and `web` leaves their dependency
//! boundaries intact while allowing the same `Arc<AppState>` to serve all hosts.

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::{
    app::AppState,
    contracts::{McpInfo, WebInfo},
    error::AppResult,
    events::AppEvent,
    mcp::McpBackend,
    web::WebBackend,
};

#[async_trait]
impl McpBackend for AppState {
    async fn call_tool(&self, name: &str, args: Value) -> AppResult<Value> {
        self.call_mcp_tool(name, args).await
    }

    fn version(&self) -> String {
        AppState::version(self).to_owned()
    }

    fn mcp_enabled(&self) -> bool {
        self.store().settings_snapshot().mcp_enabled
    }

    fn mcp_port(&self) -> u16 {
        self.store().settings_snapshot().mcp_port
    }

    fn mcp_port_file(&self) -> std::path::PathBuf {
        AppState::mcp_port_file(self).to_path_buf()
    }

    fn bridge_command(&self) -> String {
        AppState::bridge_command(self)
    }

    fn mcp_info(&self) -> McpInfo {
        AppState::mcp_info(self)
    }

    fn set_mcp_info(&self, info: McpInfo) {
        AppState::set_mcp_info(self, info);
    }
}

#[async_trait]
impl WebBackend for AppState {
    async fn dispatch(&self, channel: &str, payload: Value) -> AppResult<Value> {
        AppState::dispatch(self, channel, payload).await
    }

    fn subscribe(&self) -> broadcast::Receiver<AppEvent> {
        self.events().subscribe()
    }

    fn web_enabled(&self) -> bool {
        self.store().settings_snapshot().web_enabled
    }

    fn web_port(&self) -> u16 {
        self.store().settings_snapshot().web_port
    }

    fn web_info(&self) -> WebInfo {
        AppState::web_info(self)
    }

    fn set_web_info(&self, info: WebInfo) {
        AppState::set_web_info(self, info);
    }

    fn web_root(&self) -> std::path::PathBuf {
        AppState::web_root(self).to_path_buf()
    }
}
