use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::error::{AppError, AppResult, IpcErrorCode};

pub const PROC_STATUS_CHANGED: &str = "proc:statusChanged";
pub const LOG_APPENDED: &str = "log:appended";
pub const JDK_SCAN_PROGRESS: &str = "jdk:scanProgress";
pub const MCP_PORT_CHANGED: &str = "mcp:portChanged";
pub const BUILD_OUTPUT: &str = "build:output";
pub const BUILD_STATUS_CHANGED: &str = "build:statusChanged";
pub const UPDATER_STATUS: &str = "updater:status";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppEvent {
    pub channel: String,
    pub payload: Value,
}

#[derive(Debug, Clone)]
pub struct EventBus {
    sender: broadcast::Sender<AppEvent>,
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity);
        Self { sender }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AppEvent> {
        self.sender.subscribe()
    }

    pub fn emit(&self, channel: &'static str, payload: impl Serialize) -> AppResult<()> {
        let payload = serde_json::to_value(payload).map_err(|error| AppError {
            code: IpcErrorCode::Internal,
            message: format!("failed to serialize event payload: {error}"),
            details: None,
        })?;
        let event = AppEvent {
            channel: channel.to_owned(),
            payload,
        };

        // No subscriber is a valid state during startup and shutdown.
        let _ = self.sender.send(event);
        Ok(())
    }
}
