use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncRead;

pub mod manager;
pub mod registry;
pub mod windows;

pub use manager::{
    ExitOutcome, ProcessCatalog, ProcessManager, ProcessManagerOptions, RunSpawner,
    RunStartedEvent, RunStartedHook, StatusBroadcaster,
};
pub use registry::{DeathReason, PidRegistry, PolledDeath, ReidentifiedRun};
pub use windows::{
    matches_java_name, CommandOutput, CommandRequest, CommandRunner, NativeProcessProbe, NoopSleep,
    ProcessProbe, Sleeper, TokioCommandRunner, TokioSleep, WindowsProcessOps, PS_KILL_HARD_CAP_MS,
    PS_QUERY_TIMEOUT_MS,
};

/// Process probing is deliberately tri-state: lack of evidence is not evidence of death.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProcessPresence {
    Alive,
    Dead,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessSnapshot {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KillResult {
    pub ok: bool,
    pub duration_ms: u64,
    pub error: Option<String>,
    pub degraded: bool,
    pub degraded_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRequest {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub detached: bool,
    pub windows_hide: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessExit {
    /// `None` means the platform could not supply an exit code (for example, a signal).
    pub code: Option<i32>,
}

pub type ProcessPipe = Box<dyn AsyncRead + Unpin + Send>;

#[async_trait]
pub trait SpawnedProcess: Send + 'static {
    fn pid(&self) -> Option<u32>;

    /// Take the stdout pipe once. Fakes without real pipes keep the default `None`.
    fn take_stdout(&mut self) -> Option<ProcessPipe> {
        None
    }

    /// Take the stderr pipe once. Fakes without real pipes keep the default `None`.
    fn take_stderr(&mut self) -> Option<ProcessPipe> {
        None
    }

    async fn wait(self: Box<Self>) -> io::Result<ProcessExit>;
}

#[async_trait]
pub trait Spawner: Send + Sync {
    async fn spawn(&self, request: SpawnRequest) -> io::Result<Box<dyn SpawnedProcess>>;
}

#[async_trait]
pub trait ProcessOps: Send + Sync {
    fn probe_alive(&self, pid: u32) -> ProcessPresence;

    /// `None` means the batch query timed out or failed and therefore proves nothing.
    async fn query_processes(&self, pids: &[u32]) -> Option<HashMap<u32, ProcessSnapshot>>;

    /// Terminate descendants and the main process. Implementations must not substitute
    /// `Child::kill` for tree termination.
    async fn kill_tree(&self, pid: u32, timeout: Duration) -> KillResult;
}
