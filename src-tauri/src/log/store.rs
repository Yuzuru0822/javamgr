use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::contracts::{EncodingOverride, LogCleanupResult, LogCleanupScope};

use super::{format::timestamp_to_iso, tailer::tail_file_lines};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogStoreLimits {
    pub max_file_bytes: u64,
    pub max_rotations: u32,
    pub runs_to_keep: usize,
    pub retention_ms: u64,
    pub max_total_bytes: u64,
}

impl Default for LogStoreLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 10 * 1024 * 1024,
            max_rotations: 3,
            runs_to_keep: 10,
            retention_ms: 7 * 24 * 60 * 60 * 1000,
            max_total_bytes: 512 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSummary {
    pub run_id: String,
    pub files: Vec<PathBuf>,
    pub last_modified_ms: i64,
    pub size_bytes: u64,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailResult {
    pub lines: Vec<String>,
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogStorageStats {
    pub total_bytes: u64,
    pub active_bytes: u64,
    pub errors: Vec<String>,
}

type LimitsCallback = dyn Fn() -> LogStoreLimits + Send + Sync + 'static;
type NowCallback = dyn Fn() -> i64 + Send + Sync + 'static;
type ClosedCallback = dyn Fn(&Arc<RunLogWriterInner>) -> io::Result<()> + Send + Sync + 'static;

struct LogStoreInner {
    logs_dir: PathBuf,
    get_limits: Arc<LimitsCallback>,
    now: Arc<NowCallback>,
    allow_purge: bool,
    writers: Mutex<HashMap<String, Weak<RunLogWriterInner>>>,
}

impl LogStoreInner {
    fn project_dir(&self, project_id: &str) -> PathBuf {
        self.logs_dir.join(project_id)
    }

    fn is_active(&self, project_id: &str, run_id: &str) -> bool {
        self.writers
            .lock()
            .expect("log writers poisoned")
            .get(&writer_key(project_id, run_id))
            .and_then(Weak::upgrade)
            .is_some_and(|writer| !writer.is_closed())
    }

    fn scan_project(&self, project_id: &str, directory: &Path) -> ScanProject {
        let mut result = ScanProject::default();
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) if is_missing(&error) => return result,
            Err(error) => {
                result.errors.push(format!(
                    "读取日志目录 {} 失败：{error}",
                    directory.display()
                ));
                return result;
            }
        };
        let mut by_run: HashMap<String, Vec<ScannedFile>> = HashMap::new();
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() || file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((run_id, rotation)) = parse_log_file_name(&name) else {
                continue;
            };
            let path = entry.path();
            match fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    by_run.entry(run_id).or_default().push(ScannedFile {
                        path,
                        size_bytes: metadata.len(),
                        mtime_ms: modified_ms(&metadata),
                        rotation,
                    });
                }
                Ok(_) => {}
                Err(error) if is_missing(&error) => {}
                Err(error) => result
                    .errors
                    .push(format!("读取日志文件 {} 状态失败：{error}", path.display())),
            }
        }
        for (run_id, mut files) in by_run {
            files.sort_by(|left, right| right.rotation.sort_key().cmp(&left.rotation.sort_key()));
            let last_modified_ms = files.iter().map(|file| file.mtime_ms).max().unwrap_or(0);
            let size_bytes = files.iter().map(|file| file.size_bytes).sum();
            let active = self.is_active(project_id, &run_id);
            result.runs.push(ScannedRun {
                project_id: project_id.to_owned(),
                run_id,
                files,
                last_modified_ms,
                size_bytes,
                active,
            });
        }
        result
    }

    fn scan_all(&self) -> io::Result<ScanResult> {
        let mut result = ScanResult::default();
        let entries = match fs::read_dir(&self.logs_dir) {
            Ok(entries) => entries,
            Err(error) if is_missing(&error) => return Ok(result),
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("读取日志根目录 {} 失败：{error}", self.logs_dir.display()),
                ));
            }
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let project_id = entry.file_name().to_string_lossy().into_owned();
            if !file_type.is_dir()
                || file_type.is_symlink()
                || !valid_project_directory(&project_id)
            {
                continue;
            }
            let directory = entry.path();
            result.project_dirs.push(directory.clone());
            let mut project = self.scan_project(&project_id, &directory);
            result.runs.append(&mut project.runs);
            result.errors.append(&mut project.errors);
        }
        Ok(result)
    }

    fn cleanup(&self, scope: LogCleanupScope) -> io::Result<LogCleanupResult> {
        if scope == LogCleanupScope::LegacyDefault && !self.allow_purge {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "当前日志目录实例不允许 legacyDefault 全量清理",
            ));
        }
        let now = (self.now)();
        let limits = (self.get_limits)();
        let cutoff = now.saturating_sub(limits.retention_ms as i64);
        let mut result = LogCleanupResult {
            scope,
            logs_dir: self.logs_dir.to_string_lossy().into_owned(),
            freed_bytes: 0,
            deleted_files: 0,
            remaining_bytes: 0,
            active_bytes: 0,
            errors: Vec::new(),
            cleaned_at: timestamp_to_iso(now),
        };
        let initial = self.scan_all()?;
        result.errors.extend(initial.errors.iter().cloned());

        if scope == LogCleanupScope::LegacyDefault {
            for run in &initial.runs {
                if run.active || self.is_active(&run.project_id, &run.run_id) {
                    continue;
                }
                delete_files(&run.files, &mut result);
            }
        } else {
            let mut by_project: HashMap<String, Vec<&ScannedRun>> = HashMap::new();
            for run in &initial.runs {
                by_project
                    .entry(run.project_id.clone())
                    .or_default()
                    .push(run);
            }
            for mut runs in by_project.into_values() {
                runs.sort_by(|left, right| sort_runs_newest(left, right));
                let mut kept_history = 0;
                for run in runs {
                    if run.active || self.is_active(&run.project_id, &run.run_id) {
                        continue;
                    }
                    if run.last_modified_ms <= cutoff {
                        delete_files(&run.files, &mut result);
                        continue;
                    }
                    if kept_history < limits.runs_to_keep.max(1) {
                        kept_history += 1;
                        let excess: Vec<ScannedFile> = run
                            .files
                            .iter()
                            .filter(|file| {
                                file.rotation.number().is_some_and(|rotation| {
                                    rotation > limits.max_rotations.max(1) as u64
                                })
                            })
                            .cloned()
                            .collect();
                        delete_files(&excess, &mut result);
                    } else {
                        delete_files(&run.files, &mut result);
                    }
                }
            }

            let after_retention = self.scan_all()?;
            result.errors.extend(after_retention.errors.iter().cloned());
            let mut remaining = storage_totals(self, &after_retention.runs).0;
            let mut oldest_first: Vec<&ScannedRun> = after_retention.runs.iter().collect();
            oldest_first.sort_by(|left, right| {
                left.last_modified_ms
                    .cmp(&right.last_modified_ms)
                    .then_with(|| left.run_id.cmp(&right.run_id))
            });
            for run in oldest_first {
                if remaining <= limits.max_total_bytes {
                    break;
                }
                if run.active || self.is_active(&run.project_id, &run.run_id) {
                    continue;
                }
                let freed_before = result.freed_bytes;
                delete_files(&run.files, &mut result);
                remaining = remaining.saturating_sub(result.freed_bytes - freed_before);
            }
        }

        remove_empty_project_dirs(&initial.project_dirs, &mut result);
        let final_scan = self.scan_all()?;
        result.errors.extend(final_scan.errors.iter().cloned());
        let (total, active) = storage_totals(self, &final_scan.runs);
        result.remaining_bytes = total;
        result.active_bytes = active;
        result.cleaned_at = timestamp_to_iso((self.now)());
        Ok(result)
    }
}

#[derive(Clone)]
pub struct LogStore {
    inner: Arc<LogStoreInner>,
}

impl LogStore {
    pub fn new(
        logs_dir: impl Into<PathBuf>,
        get_limits: impl Fn() -> LogStoreLimits + Send + Sync + 'static,
    ) -> Self {
        Self::with_clock_and_purge(logs_dir, get_limits, current_epoch_ms, false)
    }

    pub fn with_clock(
        logs_dir: impl Into<PathBuf>,
        get_limits: impl Fn() -> LogStoreLimits + Send + Sync + 'static,
        now: impl Fn() -> i64 + Send + Sync + 'static,
    ) -> Self {
        Self::with_clock_and_purge(logs_dir, get_limits, now, false)
    }

    pub fn with_clock_and_purge(
        logs_dir: impl Into<PathBuf>,
        get_limits: impl Fn() -> LogStoreLimits + Send + Sync + 'static,
        now: impl Fn() -> i64 + Send + Sync + 'static,
        allow_purge: bool,
    ) -> Self {
        Self {
            inner: Arc::new(LogStoreInner {
                logs_dir: logs_dir.into(),
                get_limits: Arc::new(get_limits),
                now: Arc::new(now),
                allow_purge,
                writers: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn open_run(&self, project_id: &str, run_id: &str) -> io::Result<RunLogWriter> {
        let key = writer_key(project_id, run_id);
        let mut writers = self.inner.writers.lock().expect("log writers poisoned");
        if let Some(existing) = writers.get(&key).and_then(Weak::upgrade) {
            if existing.is_closed() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("日志 writer 正在关闭，不能复用：{key}"),
                ));
            }
            return Ok(RunLogWriter { inner: existing });
        }
        writers.remove(&key);

        let weak_store = Arc::downgrade(&self.inner);
        let closed_key = key.clone();
        let on_closed: Arc<ClosedCallback> = Arc::new(move |closed| {
            let Some(store) = weak_store.upgrade() else {
                return Ok(());
            };
            let mut writers = store.writers.lock().expect("log writers poisoned");
            let same_writer = writers
                .get(&closed_key)
                .and_then(Weak::upgrade)
                .is_some_and(|current| Arc::ptr_eq(&current, closed));
            if same_writer {
                writers.remove(&closed_key);
            }
            drop(writers);
            store.cleanup(LogCleanupScope::Current).map(|_| ())
        });
        let writer = Arc::new(RunLogWriterInner {
            directory: self.inner.project_dir(project_id),
            run_id: run_id.to_owned(),
            get_limits: Arc::clone(&self.inner.get_limits),
            on_closed,
            state: Mutex::new(WriterState {
                size: None,
                closed: false,
                recovered: false,
            }),
        });
        writers.insert(key, Arc::downgrade(&writer));
        Ok(RunLogWriter { inner: writer })
    }

    pub fn has_run(&self, project_id: &str, run_id: &str) -> bool {
        self.inner.is_active(project_id, run_id)
    }

    pub fn list_runs(&self, project_id: &str) -> io::Result<Vec<RunSummary>> {
        let directory = self.inner.project_dir(project_id);
        let scan = self.inner.scan_project(project_id, &directory);
        if !scan.errors.is_empty() {
            return Err(io::Error::other(scan.errors.join("；")));
        }
        let mut runs = scan.runs;
        runs.sort_by(sort_runs_newest);
        Ok(runs.into_iter().map(ScannedRun::summary).collect())
    }

    pub fn latest_run_files(&self, project_id: &str) -> io::Result<Vec<PathBuf>> {
        let Some(latest) = self.list_runs(project_id)?.into_iter().next() else {
            return Ok(Vec::new());
        };
        let mut files = Vec::new();
        for file in latest.files {
            if file_size(&file)?.is_some() {
                files.push(file);
            }
        }
        Ok(files)
    }

    pub fn read_tail(&self, project_id: &str, lines: usize) -> io::Result<TailResult> {
        let Some(latest) = self.list_runs(project_id)?.into_iter().next() else {
            return Ok(TailResult {
                lines: Vec::new(),
                run_id: None,
            });
        };
        let mut collected = Vec::new();
        for file in latest.files.iter().rev() {
            if collected.len() >= lines {
                break;
            }
            let mut part =
                tail_file_lines(file, lines - collected.len() + 1, EncodingOverride::Utf8);
            collected.splice(0..0, part.drain(..));
        }
        if collected.len() > lines {
            collected.drain(..collected.len() - lines);
        }
        Ok(TailResult {
            lines: collected,
            run_id: Some(latest.run_id),
        })
    }

    pub fn get_storage_stats(&self) -> io::Result<LogStorageStats> {
        let scan = self.inner.scan_all()?;
        let (total_bytes, active_bytes) = storage_totals(&self.inner, &scan.runs);
        Ok(LogStorageStats {
            total_bytes,
            active_bytes,
            errors: scan.errors,
        })
    }

    pub fn cleanup(&self, scope: LogCleanupScope) -> io::Result<LogCleanupResult> {
        self.inner.cleanup(scope)
    }

    pub fn cleanup_project(&self, _project_id: &str) -> io::Result<LogCleanupResult> {
        self.cleanup(LogCleanupScope::Current)
    }
}

#[derive(Clone)]
pub struct RunLogWriter {
    inner: Arc<RunLogWriterInner>,
}

struct RunLogWriterInner {
    directory: PathBuf,
    run_id: String,
    get_limits: Arc<LimitsCallback>,
    on_closed: Arc<ClosedCallback>,
    state: Mutex<WriterState>,
}

struct WriterState {
    size: Option<u64>,
    closed: bool,
    recovered: bool,
}

impl RunLogWriter {
    pub fn append(&self, lines: &[String]) -> io::Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        let mut state = self.inner.state.lock().expect("log writer poisoned");
        if state.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                format!("日志 writer 已关闭：{}", self.inner.run_id),
            ));
        }
        let data = format!("{}\n", lines.join("\n")).into_bytes();
        let limits = (self.inner.get_limits)();
        fs::create_dir_all(&self.inner.directory)?;
        if !state.recovered {
            self.inner.recover_pending_rotation()?;
            state.recovered = true;
        }
        if self.inner.finish_committed_rotation()? {
            state.size = Some(0);
        }
        let base = self.inner.base();
        if state.size.is_none() {
            state.size = Some(file_size(&base)?.unwrap_or(0));
        }
        let size = state.size.unwrap_or(0);
        if size > 0 && size.saturating_add(data.len() as u64) > limits.max_file_bytes {
            self.inner.rotate(limits.max_rotations.max(1))?;
            state.size = Some(0);
        }
        let mut file = OpenOptions::new().create(true).append(true).open(&base)?;
        file.write_all(&data)?;
        *state.size.get_or_insert(0) += data.len() as u64;
        Ok(())
    }

    pub fn drain(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn close(&self) -> io::Result<()> {
        {
            let mut state = self.inner.state.lock().expect("log writer poisoned");
            if state.closed {
                return Ok(());
            }
            state.closed = true;
        }
        (self.inner.on_closed)(&self.inner)
    }

    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }
}

impl RunLogWriterInner {
    fn base(&self) -> PathBuf {
        self.directory.join(format!("{}.log", self.run_id))
    }

    fn is_closed(&self) -> bool {
        self.state.lock().expect("log writer poisoned").closed
    }

    /// A committed .1 with no base and only a retiring leftover means the
    /// previous rotation committed but failed to delete the oldest generation.
    fn finish_committed_rotation(&self) -> io::Result<bool> {
        let base = self.base();
        let retiring = suffix_path(&base, "retiring");
        if file_size(&base)?.is_some()
            || file_size(&suffix_path(&base, "rotating"))?.is_some()
            || file_size(&retiring)?.is_none()
            || file_size(&rotation_path(&base, 1))?.is_none()
        {
            return Ok(false);
        }
        let maximum = self.max_rotation()?;
        if self.has_rotation_gap(maximum)? {
            return Ok(false);
        }
        fs::remove_file(retiring)?;
        Ok(true)
    }

    fn recover_pending_rotation(&self) -> io::Result<()> {
        let base = self.base();
        let rotating = suffix_path(&base, "rotating");
        let retiring = suffix_path(&base, "retiring");
        let has_rotating = file_size(&rotating)?.is_some();
        let has_retiring = file_size(&retiring)?.is_some();
        if !has_rotating && !has_retiring {
            return Ok(());
        }
        if has_rotating && file_size(&base)?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "日志轮转恢复冲突：当前文件与暂存文件同时存在（{}）",
                    base.display()
                ),
            ));
        }
        let max_before = self.max_rotation()?;
        if !has_rotating && !self.has_rotation_gap(max_before)? {
            return Ok(());
        }
        for index in 1..max_before {
            let target = rotation_path(&base, index);
            let source = rotation_path(&base, index + 1);
            if file_size(&target)?.is_none() && file_size(&source)?.is_some() {
                rename_no_clobber(&source, &target)?;
            }
        }
        if has_retiring {
            let restored = rotation_path(&base, self.max_rotation()? + 1);
            rename_no_clobber(&retiring, &restored)?;
        }
        if has_rotating {
            rename_no_clobber(&rotating, &base)?;
        }
        Ok(())
    }

    fn rotate(&self, max_rotations: u32) -> io::Result<()> {
        self.recover_pending_rotation()?;
        let base = self.base();
        let rotating = suffix_path(&base, "rotating");
        let retiring = suffix_path(&base, "retiring");
        rename_no_clobber(&base, &rotating)?;
        let mut moved = Vec::new();
        let mut retired = false;
        let operation = (|| {
            if file_size(&retiring)?.is_some() {
                if file_size(&rotation_path(&base, max_rotations as u64))?.is_some() {
                    fs::remove_file(&retiring)?;
                } else {
                    retired = true;
                }
            }
            if !retired && file_size(&rotation_path(&base, max_rotations as u64))?.is_some() {
                rename_no_clobber(&rotation_path(&base, max_rotations as u64), &retiring)?;
                retired = true;
            }
            for index in (1..max_rotations as u64).rev() {
                let source = rotation_path(&base, index);
                if file_size(&source)?.is_some() {
                    rename_no_clobber(&source, &rotation_path(&base, index + 1))?;
                    moved.push(index);
                }
            }
            rename_no_clobber(&rotating, &rotation_path(&base, 1))?;
            Ok::<(), io::Error>(())
        })();
        if let Err(error) = operation {
            let mut rollback_errors = Vec::new();
            for index in moved.into_iter().rev() {
                if let Err(rollback) = rename_no_clobber(
                    &rotation_path(&base, index + 1),
                    &rotation_path(&base, index),
                ) {
                    rollback_errors.push(rollback.to_string());
                    break;
                }
            }
            if retired {
                let oldest = rotation_path(&base, max_rotations as u64);
                if file_size(&oldest)?.is_none() {
                    if let Err(rollback) = rename_no_clobber(&retiring, &oldest) {
                        rollback_errors.push(rollback.to_string());
                    }
                } else {
                    rollback_errors.push("最旧代归位位置被占用，已保留 .retiring".into());
                }
            }
            if file_size(&rotating)?.is_some() && file_size(&base)?.is_none() {
                if let Err(rollback) = rename_no_clobber(&rotating, &base) {
                    rollback_errors.push(rollback.to_string());
                }
            }
            if rollback_errors.is_empty() {
                return Err(error);
            }
            return Err(io::Error::other(format!(
                "日志轮转失败：{error}；回滚未完全恢复：{}",
                rollback_errors.join("；")
            )));
        }
        if retired {
            match fs::remove_file(&retiring) {
                Ok(()) => {}
                Err(error) if is_missing(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn max_rotation(&self) -> io::Result<u64> {
        let mut maximum = 0;
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some((run_id, rotation)) = parse_log_file_name(&name) else {
                continue;
            };
            if run_id == self.run_id {
                if let Some(number) = rotation.number() {
                    maximum = maximum.max(number);
                }
            }
        }
        Ok(maximum)
    }

    fn has_rotation_gap(&self, maximum: u64) -> io::Result<bool> {
        for index in 1..=maximum {
            if file_size(&rotation_path(&self.base(), index))?.is_none() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rotation {
    Base,
    Rotating,
    Number(u64),
    Retiring,
}

impl Rotation {
    fn sort_key(self) -> u64 {
        match self {
            Self::Base => 0,
            Self::Rotating => 1,
            Self::Number(number) => number.saturating_mul(2),
            Self::Retiring => u64::MAX,
        }
    }

    fn number(self) -> Option<u64> {
        match self {
            Self::Number(number) => Some(number),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
struct ScannedFile {
    path: PathBuf,
    size_bytes: u64,
    mtime_ms: i64,
    rotation: Rotation,
}

#[derive(Debug)]
struct ScannedRun {
    project_id: String,
    run_id: String,
    files: Vec<ScannedFile>,
    last_modified_ms: i64,
    size_bytes: u64,
    active: bool,
}

impl ScannedRun {
    fn summary(self) -> RunSummary {
        RunSummary {
            run_id: self.run_id,
            files: self.files.into_iter().map(|file| file.path).collect(),
            last_modified_ms: self.last_modified_ms,
            size_bytes: self.size_bytes,
            active: self.active,
        }
    }
}

#[derive(Default)]
struct ScanProject {
    runs: Vec<ScannedRun>,
    errors: Vec<String>,
}

#[derive(Default)]
struct ScanResult {
    runs: Vec<ScannedRun>,
    project_dirs: Vec<PathBuf>,
    errors: Vec<String>,
}

fn storage_totals(store: &LogStoreInner, runs: &[ScannedRun]) -> (u64, u64) {
    let total = runs.iter().map(|run| run.size_bytes).sum();
    let active = runs
        .iter()
        .filter(|run| run.active || store.is_active(&run.project_id, &run.run_id))
        .map(|run| run.size_bytes)
        .sum();
    (total, active)
}

fn sort_runs_newest(left: &ScannedRun, right: &ScannedRun) -> std::cmp::Ordering {
    right
        .last_modified_ms
        .cmp(&left.last_modified_ms)
        .then_with(|| right.run_id.cmp(&left.run_id))
}

fn delete_files(files: &[ScannedFile], result: &mut LogCleanupResult) {
    for file in files {
        match fs::metadata(&file.path) {
            Ok(metadata) if metadata.is_file() => match fs::remove_file(&file.path) {
                Ok(()) => {
                    result.freed_bytes += metadata.len();
                    result.deleted_files += 1;
                }
                Err(error) if is_missing(&error) => {}
                Err(error) => result
                    .errors
                    .push(format!("删除 {} 失败：{error}", file.path.display())),
            },
            Ok(_) => {}
            Err(error) if is_missing(&error) => {}
            Err(error) => result
                .errors
                .push(format!("删除 {} 失败：{error}", file.path.display())),
        }
    }
}

fn remove_empty_project_dirs(directories: &[PathBuf], result: &mut LogCleanupResult) {
    for directory in directories {
        match fs::remove_dir(directory) {
            Ok(()) => {}
            Err(error)
                if is_missing(&error)
                    || matches!(
                        error.kind(),
                        io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
                    ) => {}
            Err(error) => result.errors.push(format!(
                "移除空日志目录 {} 失败：{error}",
                directory.display()
            )),
        }
    }
}

fn rename_no_clobber(from: &Path, to: &Path) -> io::Result<()> {
    if file_size(to)?.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("日志轮转目标已存在，拒绝覆盖：{}", to.display()),
        ));
    }
    for attempt in 0..5 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error)
                if attempt < 4
                    && (error.kind() == io::ErrorKind::PermissionDenied
                        || matches!(error.raw_os_error(), Some(5 | 32))) =>
            {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

fn suffix_path(base: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}.{}", base.to_string_lossy(), suffix))
}

fn rotation_path(base: &Path, rotation: u64) -> PathBuf {
    suffix_path(base, &rotation.to_string())
}

fn file_size(path: &Path) -> io::Result<Option<u64>> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata.len())),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn writer_key(project_id: &str, run_id: &str) -> String {
    format!("{project_id}/{run_id}")
}

fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn modified_ms(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_millis() as i64)
}

fn valid_project_directory(name: &str) -> bool {
    if name.starts_with('p')
        && name.len() <= 121
        && name[1..]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return true;
    }
    let segments: Vec<&str> = name.split('-').collect();
    segments.len() == 5
        && segments
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(segment, length)| segment.len() == length)
        && segments
            .iter()
            .all(|segment| segment.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn parse_log_file_name(name: &str) -> Option<(String, Rotation)> {
    let lower = name.to_ascii_lowercase();
    let (run_id, rotation) = if lower.ends_with(".log.rotating") {
        (
            &name[..name.len() - ".log.rotating".len()],
            Rotation::Rotating,
        )
    } else if lower.ends_with(".log.retiring") {
        (
            &name[..name.len() - ".log.retiring".len()],
            Rotation::Retiring,
        )
    } else if lower.ends_with(".log") {
        (&name[..name.len() - ".log".len()], Rotation::Base)
    } else {
        let marker = lower.rfind(".log.")?;
        let number = lower[marker + 5..].parse::<u64>().ok()?;
        (&name[..marker], Rotation::Number(number))
    };
    valid_run_id(run_id).then(|| (run_id.to_owned(), rotation))
}

fn valid_run_id(run_id: &str) -> bool {
    if let Some(number) = run_id.strip_prefix("switch-") {
        return !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
    }
    if let Some(body) = run_id.strip_prefix("run-") {
        return !body.is_empty()
            && body.len() <= 118
            && body.as_bytes()[0].is_ascii_alphanumeric()
            && body
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    }
    let bytes = run_id.as_bytes();
    bytes.len() == 24
        && bytes[8] == b'-'
        && bytes[15] == b'-'
        && bytes.iter().enumerate().all(|(index, byte)| {
            matches!(index, 8 | 15)
                || if index < 15 {
                    byte.is_ascii_digit()
                } else {
                    byte.is_ascii_hexdigit()
                }
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc as StdArc;

    use super::*;

    #[test]
    fn committed_rotation_with_stale_size_retries_retiring_cleanup_before_append() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "javamgr-committed-rotation-retry-{}-{nonce}",
            std::process::id()
        ));
        let directory = root.join("p-retry");
        fs::create_dir_all(&directory).unwrap();
        let base = directory.join("run-retry.log");
        fs::write(rotation_path(&base, 1), "committed-base\n").unwrap();
        fs::write(suffix_path(&base, "retiring"), "retired-oldest\n").unwrap();
        let writer = RunLogWriter {
            inner: StdArc::new(RunLogWriterInner {
                directory: directory.clone(),
                run_id: "run-retry".into(),
                get_limits: StdArc::new(|| LogStoreLimits {
                    max_file_bytes: 10,
                    ..LogStoreLimits::default()
                }),
                on_closed: StdArc::new(|_| Ok(())),
                state: Mutex::new(WriterState {
                    size: Some(10),
                    closed: false,
                    recovered: true,
                }),
            }),
        };

        writer.append(&["next".into()]).unwrap();
        assert_eq!(fs::read_to_string(&base).unwrap(), "next\n");
        assert_eq!(
            fs::read_to_string(rotation_path(&base, 1)).unwrap(),
            "committed-base\n"
        );
        assert!(!suffix_path(&base, "retiring").exists());
        let _ = fs::remove_dir_all(root);
    }
}
