use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::contracts::RunRecord;

use super::windows::matches_java_name;
use super::{ProcessOps, ProcessPresence, ProcessSnapshot};

pub const START_TIME_TOLERANCE_MS: u64 = 3_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeathReason {
    Exited,
    PidReused,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReidentifiedRun {
    pub record: RunRecord,
    pub presence: ProcessPresence,
    pub reason: Option<DeathReason>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PolledDeath {
    pub record: RunRecord,
    pub reason: DeathReason,
}

#[derive(Default)]
struct RegistryState {
    records: BTreeMap<String, RunRecord>,
    pool: BTreeMap<String, RunRecord>,
}

/// Serialized, atomic runs.json persistence plus conservative handle-less process polling.
pub struct PidRegistry {
    runs_file: PathBuf,
    state: Mutex<RegistryState>,
}

impl PidRegistry {
    pub fn new(runs_file: impl Into<PathBuf>) -> Self {
        Self {
            runs_file: runs_file.into(),
            state: Mutex::new(RegistryState::default()),
        }
    }

    pub fn runs_file(&self) -> &Path {
        &self.runs_file
    }

    pub async fn load(&self) -> io::Result<Vec<RunRecord>> {
        let raw = match tokio::fs::read(&self.runs_file).await {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "读取 runs.json 失败（{}）：{error}",
                        self.runs_file.display()
                    ),
                ));
            }
        };
        let parsed = if raw.is_empty() {
            Vec::new()
        } else {
            serde_json::from_slice::<Vec<RunRecord>>(&raw).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "解析 runs.json 失败（{}）：{error}",
                        self.runs_file.display()
                    ),
                )
            })?
        };
        let mut state = self.state.lock().await;
        state.records = parsed
            .iter()
            .cloned()
            .map(|record| (record.project_id.clone(), record))
            .collect();
        Ok(parsed)
    }

    pub async fn save(&self) -> io::Result<()> {
        let state = self.state.lock().await;
        self.save_locked(&state).await
    }

    async fn save_locked(&self, state: &RegistryState) -> io::Result<()> {
        if let Some(parent) = self.runs_file.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await?;
            }
        }
        let records: Vec<_> = state.records.values().cloned().collect();
        let mut raw = serde_json::to_vec_pretty(&records)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        raw.push(b'\n');

        let temporary = self.runs_file.with_file_name(format!(
            "{}.{}.tmp",
            self.runs_file
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("runs.json"),
            Uuid::new_v4().simple()
        ));
        tokio::fs::write(&temporary, raw).await?;

        let mut last_error = None;
        for attempt in 0..3 {
            match tokio::fs::rename(&temporary, &self.runs_file).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    last_error = Some(error);
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            }
        }
        let _ = tokio::fs::remove_file(&temporary).await;
        Err(last_error.unwrap_or_else(|| io::Error::other("atomic runs.json rename failed")))
    }

    pub async fn upsert(&self, record: RunRecord) -> io::Result<()> {
        let mut state = self.state.lock().await;
        state.records.insert(record.project_id.clone(), record);
        self.save_locked(&state).await
    }

    pub async fn remove(&self, project_id: &str) -> io::Result<()> {
        let mut state = self.state.lock().await;
        state.records.remove(project_id);
        state.pool.remove(project_id);
        self.save_locked(&state).await
    }

    pub async fn get_record(&self, project_id: &str) -> Option<RunRecord> {
        self.state.lock().await.records.get(project_id).cloned()
    }

    pub async fn add_to_pool(&self, record: RunRecord) {
        self.state
            .lock()
            .await
            .pool
            .insert(record.project_id.clone(), record);
    }

    pub async fn is_in_pool(&self, project_id: &str) -> bool {
        self.state.lock().await.pool.contains_key(project_id)
    }

    pub async fn pool_size(&self) -> usize {
        self.state.lock().await.pool.len()
    }

    pub async fn reidentify(
        self: &std::sync::Arc<Self>,
        ops: &dyn ProcessOps,
    ) -> io::Result<Vec<ReidentifiedRun>> {
        let records = self.load().await?;
        let mut results = Vec::with_capacity(records.len());
        let mut survivors = Vec::new();
        let mut screens = HashMap::new();

        for record in records {
            let presence = ops.probe_alive(record.pid);
            screens.insert(record.project_id.clone(), presence);
            if presence == ProcessPresence::Dead {
                results.push(ReidentifiedRun {
                    record,
                    presence: ProcessPresence::Dead,
                    reason: Some(DeathReason::Exited),
                });
            } else {
                survivors.push(record);
            }
        }

        if !survivors.is_empty() {
            let pids: Vec<_> = survivors.iter().map(|record| record.pid).collect();
            let batch = ops.query_processes(&pids).await;
            for record in survivors {
                let verdict = match &batch {
                    None => (ProcessPresence::Unknown, None),
                    Some(snapshots) => verdict(
                        &record,
                        screens
                            .get(&record.project_id)
                            .copied()
                            .unwrap_or(ProcessPresence::Unknown),
                        snapshots.get(&record.pid),
                    ),
                };
                if verdict.0 != ProcessPresence::Dead {
                    self.add_to_pool(record.clone()).await;
                }
                results.push(ReidentifiedRun {
                    record,
                    presence: verdict.0,
                    reason: verdict.1,
                });
            }
        }

        let dead: Vec<_> = results
            .iter()
            .filter(|result| result.presence == ProcessPresence::Dead)
            .map(|result| result.record.project_id.clone())
            .collect();
        if !dead.is_empty() {
            let mut state = self.state.lock().await;
            for project_id in dead {
                state.records.remove(&project_id);
                state.pool.remove(&project_id);
            }
            self.save_locked(&state).await?;
        }
        Ok(results)
    }

    /// Poll every handle-less process with one batch query. Timeout, contradictory signals,
    /// and inaccessible process metadata never cause a premature death transition.
    pub async fn poll_once(&self, ops: &dyn ProcessOps) -> io::Result<Vec<PolledDeath>> {
        let pool: Vec<_> = self.state.lock().await.pool.values().cloned().collect();
        if pool.is_empty() {
            return Ok(Vec::new());
        }

        let screens: HashMap<_, _> = pool
            .iter()
            .map(|record| (record.project_id.clone(), ops.probe_alive(record.pid)))
            .collect();
        let pids: Vec<_> = pool.iter().map(|record| record.pid).collect();
        let Some(snapshots) = ops.query_processes(&pids).await else {
            return Ok(Vec::new());
        };

        let mut deaths = Vec::new();
        for record in pool {
            let (presence, reason) = verdict(
                &record,
                screens
                    .get(&record.project_id)
                    .copied()
                    .unwrap_or(ProcessPresence::Unknown),
                snapshots.get(&record.pid),
            );
            if presence == ProcessPresence::Dead {
                deaths.push(PolledDeath {
                    record,
                    reason: reason.unwrap_or(DeathReason::Exited),
                });
            }
        }

        if !deaths.is_empty() {
            let mut state = self.state.lock().await;
            let mut dirty = false;
            for death in &deaths {
                let pool_matches =
                    state
                        .pool
                        .get(&death.record.project_id)
                        .is_some_and(|current| {
                            current.run_id.as_deref() == death.record.run_id.as_deref()
                        });
                if !pool_matches {
                    continue;
                }
                state.pool.remove(&death.record.project_id);
                let record_matches =
                    state
                        .records
                        .get(&death.record.project_id)
                        .is_some_and(|current| {
                            current.run_id.as_deref() == death.record.run_id.as_deref()
                        });
                if record_matches {
                    state.records.remove(&death.record.project_id);
                    dirty = true;
                }
            }
            if dirty {
                self.save_locked(&state).await?;
            }
        }
        Ok(deaths)
    }
}

fn verdict(
    record: &RunRecord,
    screen: ProcessPresence,
    snapshot: Option<&ProcessSnapshot>,
) -> (ProcessPresence, Option<DeathReason>) {
    if let Some(snapshot) = snapshot {
        if !matches_java_name(&snapshot.name) {
            return (ProcessPresence::Dead, Some(DeathReason::PidReused));
        }
        let Some(actual_start) = snapshot.start_time_ms else {
            return (ProcessPresence::Unknown, None);
        };
        if actual_start.abs_diff(record.start_time) <= START_TIME_TOLERANCE_MS {
            return (ProcessPresence::Alive, None);
        }
        return (ProcessPresence::Dead, Some(DeathReason::PidReused));
    }
    if screen == ProcessPresence::Dead {
        (ProcessPresence::Dead, Some(DeathReason::Exited))
    } else {
        (ProcessPresence::Unknown, None)
    }
}
