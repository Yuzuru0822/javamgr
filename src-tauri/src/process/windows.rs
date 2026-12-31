use std::collections::{BTreeSet, HashMap};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::DateTime;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::{KillResult, ProcessOps, ProcessPresence, ProcessSnapshot};

pub const PS_KILL_HARD_CAP_MS: u64 = 3_000;
pub const PS_WALK_BUDGET_MS: u64 = 1_000;
pub const PS_DEGRADED_CAP_MS: u64 = 2_000;
pub const PS_QUERY_TIMEOUT_MS: u64 = 2_500;
const CIM_OP_TIMEOUT_SEC: u32 = 1;
const WALK_MAX_DEPTH: u32 = 8;
/// Shared post-timeout budget for reaping the helper and collecting both pipes.
const COMMAND_CLEANUP_CAP: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    pub program: String,
    pub args: Vec<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

#[async_trait]
pub trait CommandRunner: Send + Sync {
    async fn run(&self, request: CommandRequest) -> CommandOutput;
}

pub trait ProcessProbe: Send + Sync {
    fn probe(&self, pid: u32) -> ProcessPresence;
}

#[async_trait]
pub trait Sleeper: Send + Sync {
    async fn sleep(&self, duration: Duration);
}

pub struct TokioSleep;

#[async_trait]
impl Sleeper for TokioSleep {
    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

pub struct NoopSleep;

#[async_trait]
impl Sleeper for NoopSleep {
    async fn sleep(&self, _duration: Duration) {}
}

pub struct NativeProcessProbe;

impl ProcessProbe for NativeProcessProbe {
    fn probe(&self, pid: u32) -> ProcessPresence {
        native_probe(pid)
    }
}

pub struct TokioCommandRunner;

impl TokioCommandRunner {
    pub fn new() -> Self {
        Self
    }
}

impl Default for TokioCommandRunner {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CommandRunner for TokioCommandRunner {
    async fn run(&self, request: CommandRequest) -> CommandOutput {
        let mut command = Command::new(&request.program);
        command
            .args(&request.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.as_std_mut().creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return CommandOutput {
                    code: None,
                    stdout: String::new(),
                    stderr: error.to_string(),
                    timed_out: false,
                };
            }
        };
        let mut stdout = child.stdout.take().map(|mut pipe| {
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let _ = pipe.read_to_end(&mut bytes).await;
                bytes
            })
        });
        let mut stderr = child.stderr.take().map(|mut pipe| {
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                let _ = pipe.read_to_end(&mut bytes).await;
                bytes
            })
        });

        let status = tokio::time::timeout(request.timeout, child.wait()).await;
        let timed_out = status.is_err();
        let code = match status {
            Ok(Ok(status)) => status.code(),
            Ok(Err(error)) => {
                return CommandOutput {
                    code: None,
                    stdout: String::new(),
                    stderr: error.to_string(),
                    timed_out: false,
                };
            }
            Err(_) => {
                // This kills only the bounded PowerShell helper, never a managed Java tree.
                let _ = child.start_kill();
                None
            }
        };
        let collect = async {
            if timed_out {
                let _ = child.wait().await;
            }
            let stdout = match &mut stdout {
                Some(task) => String::from_utf8_lossy(&task.await.unwrap_or_default()).into_owned(),
                None => String::new(),
            };
            let stderr = match &mut stderr {
                Some(task) => String::from_utf8_lossy(&task.await.unwrap_or_default()).into_owned(),
                None => String::new(),
            };
            (stdout, stderr)
        };
        let collected = tokio::time::timeout(COMMAND_CLEANUP_CAP, collect).await;
        let Ok((stdout_text, stderr_text)) = collected else {
            if let Some(task) = stdout {
                task.abort();
            }
            if let Some(task) = stderr {
                task.abort();
            }
            return CommandOutput {
                code: None,
                stdout: String::new(),
                stderr: "PowerShell helper reap/output collection exceeded 250ms".to_owned(),
                timed_out: true,
            };
        };
        CommandOutput {
            code,
            stdout: stdout_text,
            stderr: stderr_text,
            timed_out,
        }
    }
}

pub struct WindowsProcessOps {
    runner: Arc<dyn CommandRunner>,
    probe: Arc<dyn ProcessProbe>,
    sleeper: Arc<dyn Sleeper>,
}

impl WindowsProcessOps {
    pub fn new() -> Self {
        Self::with_dependencies(
            Arc::new(TokioCommandRunner::new()),
            Arc::new(NativeProcessProbe),
            Arc::new(TokioSleep),
        )
    }

    pub fn with_dependencies(
        runner: Arc<dyn CommandRunner>,
        probe: Arc<dyn ProcessProbe>,
        sleeper: Arc<dyn Sleeper>,
    ) -> Self {
        Self {
            runner,
            probe,
            sleeper,
        }
    }

    async fn run_powershell(&self, script: String, timeout: Duration) -> CommandOutput {
        self.runner
            .run(CommandRequest {
                program: "powershell".to_owned(),
                args: vec![
                    "-NoProfile".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-WindowStyle".to_owned(),
                    "Hidden".to_owned(),
                    "-Command".to_owned(),
                    script,
                ],
                timeout,
            })
            .await
    }

    fn success(&self, started: Instant, degraded: bool, reason: Option<String>) -> KillResult {
        KillResult {
            ok: true,
            duration_ms: elapsed_ms(started),
            error: None,
            degraded,
            degraded_reason: reason,
        }
    }
}

impl Default for WindowsProcessOps {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ProcessOps for WindowsProcessOps {
    fn probe_alive(&self, pid: u32) -> ProcessPresence {
        self.probe.probe(pid)
    }

    async fn query_processes(&self, pids: &[u32]) -> Option<HashMap<u32, ProcessSnapshot>> {
        if pids.is_empty() {
            return Some(HashMap::new());
        }
        let output = self
            .run_powershell(
                build_batch_query_script(pids),
                Duration::from_millis(PS_QUERY_TIMEOUT_MS),
            )
            .await;
        if output.timed_out || output.code != Some(0) {
            return None;
        }
        Some(parse_process_lines(&output.stdout).into_iter().collect())
    }

    async fn kill_tree(&self, pid: u32, timeout: Duration) -> KillResult {
        if pid == 0 {
            return KillResult {
                ok: false,
                duration_ms: 0,
                error: Some("无效 PID：0".to_owned()),
                degraded: false,
                degraded_reason: None,
            };
        }
        let started = Instant::now();
        let remaining = || timeout.saturating_sub(started.elapsed());
        let timeout_ms = timeout.as_millis() as u64;
        let hard_cap = Duration::from_millis(PS_KILL_HARD_CAP_MS.min(timeout_ms.max(200)));
        let walk_budget = PS_WALK_BUDGET_MS.min(
            hard_cap
                .as_millis()
                .saturating_sub(PS_DEGRADED_CAP_MS.into()) as u64,
        );
        let first = self
            .run_powershell(build_tree_kill_script(pid, walk_budget), hard_cap)
            .await;

        let mut degraded = false;
        let mut degraded_reason = None;
        let mut last_error = None;
        if first.timed_out || first.code != Some(0) {
            degraded = true;
            let reason = if first.timed_out {
                "WMI 子进程枚举不可用（PowerShell 助手超时被终止），仅终止主进程".to_owned()
            } else {
                format!(
                    "WMI 子进程枚举不可用（PowerShell 调用失败），仅终止主进程：{}",
                    first.stderr.trim()
                )
            };
            degraded_reason = Some(reason);
            if !remaining().is_zero() {
                let second = self
                    .run_powershell(
                        build_main_kill_script(pid),
                        remaining().min(Duration::from_millis(PS_DEGRADED_CAP_MS)),
                    )
                    .await;
                if second.timed_out {
                    last_error = Some("主进程终止调用亦超时".to_owned());
                } else if parse_kill_markers(&second.stdout).1 == Some(false) {
                    last_error =
                        Some("Stop-Process 无法终止主进程（权限不足或受保护进程）".to_owned());
                }
            }
        } else {
            let (walk_ok, main_ok, children_ok) = parse_kill_markers(&first.stdout);
            if walk_ok == Some(false) {
                degraded = true;
                degraded_reason = Some("WMI 子进程枚举不可用，仅终止主进程".to_owned());
            }
            if children_ok == Some(false) {
                degraded = true;
                degraded_reason = Some("部分后代进程终止失败，可能仍有后代残留".to_owned());
            }
            if main_ok == Some(false) {
                last_error = Some("Stop-Process 无法终止主进程（权限不足或受保护进程）".to_owned());
            }
        }

        while matches!(
            self.probe.probe(pid),
            ProcessPresence::Alive | ProcessPresence::Unknown
        ) && remaining() > Duration::from_millis(PS_DEGRADED_CAP_MS)
        {
            self.sleeper
                .sleep(
                    Duration::from_millis(500)
                        .min(remaining().saturating_sub(Duration::from_millis(PS_DEGRADED_CAP_MS))),
                )
                .await;
        }
        if self.probe.probe(pid) == ProcessPresence::Dead {
            return self.success(started, degraded, degraded_reason);
        }

        if !remaining().is_zero() {
            let _ = self
                .run_powershell(
                    build_main_kill_script(pid),
                    remaining().min(Duration::from_millis(PS_DEGRADED_CAP_MS)),
                )
                .await;
            while matches!(
                self.probe.probe(pid),
                ProcessPresence::Alive | ProcessPresence::Unknown
            ) && !remaining().is_zero()
            {
                self.sleeper
                    .sleep(Duration::from_millis(500).min(remaining()))
                    .await;
            }
            if self.probe.probe(pid) == ProcessPresence::Dead {
                return self.success(started, degraded, degraded_reason);
            }
        }

        let detail = last_error.unwrap_or_else(|| "存活状态未确认或进程仍在运行".to_owned());
        KillResult {
            ok: false,
            duration_ms: elapsed_ms(started),
            error: Some(format!(
                "进程 {pid} 在 {}ms 内未能终止（{detail}）",
                timeout.as_millis()
            )),
            degraded,
            degraded_reason,
        }
    }
}

pub fn matches_java_name(name: &str) -> bool {
    name.trim()
        .to_ascii_lowercase()
        .strip_suffix(".exe")
        .map_or_else(|| name.trim().to_ascii_lowercase(), str::to_owned)
        .starts_with("java")
}

fn build_batch_query_script(pids: &[u32]) -> String {
    let unique: BTreeSet<_> = pids.iter().copied().collect();
    let list = unique
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "Get-Process -Id {list} -ErrorAction SilentlyContinue | ForEach-Object {{ $s=''; try {{ $s=$_.StartTime.ToString('o') }} catch {{}}; \"$($_.Id)|$($_.ProcessName)|$s\" }}"
    )
}

fn build_tree_kill_script(main_pid: u32, walk_budget_ms: u64) -> String {
    [
        format!("$main = {main_pid}"),
        format!(
            "$deadline = [DateTime]::UtcNow.AddMilliseconds({walk_budget_ms})"
        ),
        "$all = New-Object 'System.Collections.Generic.HashSet[int]'".to_owned(),
        "[void]$all.Add($main)".to_owned(),
        "$queue = @($main)".to_owned(),
        "$depth = 0".to_owned(),
        "$walkFailed = $false".to_owned(),
        format!("while ($queue.Count -gt 0 -and $depth -lt {WALK_MAX_DEPTH} -and [DateTime]::UtcNow -lt $deadline) {{"),
        "  $next = @()".to_owned(),
        "  foreach ($id in $queue) {".to_owned(),
        "    try {".to_owned(),
        format!("      $kids = Get-CimInstance Win32_Process -Filter \"ParentProcessId=$id\" -OperationTimeoutSec {CIM_OP_TIMEOUT_SEC} -ErrorAction Stop"),
        "      foreach ($k in $kids) { $cpid = [int]$k.ProcessId; if ($cpid -gt 0 -and $all.Add($cpid)) { $next += $cpid } }".to_owned(),
        "    } catch { $walkFailed = $true }".to_owned(),
        "  }".to_owned(),
        "  $queue = $next".to_owned(),
        "  $depth++".to_owned(),
        "}".to_owned(),
        "if ($queue.Count -gt 0) { $walkFailed = $true }".to_owned(),
        "$childFailed = $false".to_owned(),
        "foreach ($c in @($all | Where-Object { $_ -ne $main })) { try { Stop-Process -Id $c -Force -ErrorAction Stop } catch { $childFailed = $true } }".to_owned(),
        "$mainStatus = 'OK'".to_owned(),
        "try { Stop-Process -Id $main -Force -ErrorAction Stop } catch {".to_owned(),
        "  try { Get-Process -Id $main -ErrorAction Stop | Out-Null; $mainStatus = 'ERR' } catch { }".to_owned(),
        "}".to_owned(),
        "if ($walkFailed) { Write-Output 'WALK=DEGRADED' } else { Write-Output 'WALK=OK' }".to_owned(),
        "Write-Output (\"TREE=\" + (@($all) -join ','))".to_owned(),
        "if ($childFailed) { Write-Output 'CHILD=ERR' } else { Write-Output 'CHILD=OK' }".to_owned(),
        "Write-Output (\"MAIN=\" + $mainStatus)".to_owned(),
    ]
    .join("\n")
}

fn build_main_kill_script(main_pid: u32) -> String {
    [
        format!("$main = {main_pid}"),
        "$mainStatus = 'OK'".to_owned(),
        "try { Stop-Process -Id $main -Force -ErrorAction Stop } catch {".to_owned(),
        "  try { Get-Process -Id $main -ErrorAction Stop | Out-Null; $mainStatus = 'ERR' } catch { }".to_owned(),
        "}".to_owned(),
        "Write-Output (\"MAIN=\" + $mainStatus)".to_owned(),
    ]
    .join("\n")
}

fn parse_kill_markers(stdout: &str) -> (Option<bool>, Option<bool>, Option<bool>) {
    let mut walk = None;
    let mut main = None;
    let mut children = None;
    for line in stdout.lines() {
        match line.trim() {
            "WALK=OK" => walk = Some(true),
            "WALK=DEGRADED" => walk = Some(false),
            "MAIN=OK" => main = Some(true),
            "MAIN=ERR" => main = Some(false),
            "CHILD=OK" => children = Some(true),
            "CHILD=ERR" => children = Some(false),
            _ => {}
        }
    }
    (walk, main, children)
}

fn parse_process_lines(stdout: &str) -> Vec<(u32, ProcessSnapshot)> {
    stdout
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim().split_once('|')?;
            let (name, raw_start) = rest.split_once('|')?;
            let pid = pid.parse::<u32>().ok()?;
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            let start_time_ms = if raw_start.trim().is_empty() {
                None
            } else {
                DateTime::parse_from_rfc3339(raw_start.trim())
                    .ok()
                    .and_then(|date| u64::try_from(date.timestamp_millis()).ok())
            };
            Some((
                pid,
                ProcessSnapshot {
                    name: name.to_owned(),
                    start_time_ms,
                },
            ))
        })
        .collect()
}

#[cfg(windows)]
fn native_probe(pid: u32) -> ProcessPresence {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };

    if pid == 0 {
        return ProcessPresence::Dead;
    }
    unsafe {
        let handle = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if !handle.is_null() {
            let state = WaitForSingleObject(handle, 0);
            CloseHandle(handle);
            return match state {
                WAIT_OBJECT_0 => ProcessPresence::Dead,
                WAIT_TIMEOUT => ProcessPresence::Alive,
                _ => ProcessPresence::Unknown,
            };
        }
        match GetLastError() {
            ERROR_ACCESS_DENIED => ProcessPresence::Alive,
            ERROR_INVALID_PARAMETER => ProcessPresence::Dead,
            _ => ProcessPresence::Unknown,
        }
    }
}

#[cfg(not(windows))]
fn native_probe(pid: u32) -> ProcessPresence {
    if pid == 0 {
        ProcessPresence::Dead
    } else {
        ProcessPresence::Unknown
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}
