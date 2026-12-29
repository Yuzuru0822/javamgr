use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use filetime::{set_file_mtime, FileTime};
use java_mgr::{
    contracts::LogCleanupScope,
    log::store::{LogStore, LogStoreLimits},
};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
const NOW: i64 = 1_795_492_800_000; // 2026-11-24T00:00:00Z
const DAY: u64 = 24 * 60 * 60 * 1000;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "javamgr-log-store-{name}-{}-{nonce}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn limits() -> LogStoreLimits {
    LogStoreLimits {
        max_file_bytes: 10 * 1024 * 1024,
        max_rotations: 3,
        runs_to_keep: 10,
        retention_ms: 7 * DAY,
        max_total_bytes: 512 * 1024 * 1024,
    }
}

fn store(root: &Path) -> LogStore {
    LogStore::new(root, limits)
}

fn put(
    root: &Path,
    project: &str,
    run: &str,
    content: &str,
    mtime_ms: i64,
    suffix: &str,
) -> PathBuf {
    let dir = root.join(project);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{run}.log{suffix}"));
    fs::write(&file, content).unwrap();
    set_mtime(&file, mtime_ms);
    file
}

fn set_mtime(file: &Path, mtime_ms: i64) {
    let seconds = mtime_ms.div_euclid(1_000);
    let nanos = mtime_ms.rem_euclid(1_000) as u32 * 1_000_000;
    set_file_mtime(file, FileTime::from_unix_time(seconds, nanos)).unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn line(index: usize) -> String {
    format!("2026-11-09 10:00:00.000 [INFO] line-{index:02}")
}

#[test]
fn append_writes_utf8_lines_and_close_rejects_new_batches() {
    let temp = TempDir::new("append");
    let store = store(temp.path());
    let writer = store.open_run("p1", "run-a").unwrap();
    writer
        .append(&["line1".into(), "服务运行正常".into()])
        .unwrap();
    writer.append(&["line3".into()]).unwrap();
    writer.drain().unwrap();
    assert_eq!(
        fs::read_to_string(temp.join("p1/run-a.log")).unwrap(),
        "line1\n服务运行正常\nline3\n"
    );
    writer.close().unwrap();
    assert!(writer.append(&["rejected".into()]).is_err());
}

#[test]
fn soft_limit_rotates_generations_in_order_and_prunes_oldest() {
    let temp = TempDir::new("rotate");
    let store = LogStore::new(temp.path(), || LogStoreLimits {
        max_file_bytes: 60,
        max_rotations: 2,
        ..limits()
    });
    let writer = store.open_run("p2", "run-b").unwrap();
    for index in (1..=20).step_by(2) {
        writer.append(&[line(index), line(index + 1)]).unwrap();
    }
    assert_eq!(
        names(&temp.join("p2")),
        ["run-b.log", "run-b.log.1", "run-b.log.2"]
    );
    let current = fs::read_to_string(temp.join("p2/run-b.log")).unwrap();
    assert_eq!(current.trim().lines().last(), Some(line(20).as_str()));
    let one = fs::read_to_string(temp.join("p2/run-b.log.1")).unwrap();
    let two = fs::read_to_string(temp.join("p2/run-b.log.2")).unwrap();
    let sequence = |text: &str| {
        text.trim()
            .lines()
            .last()
            .unwrap()
            .rsplit_once("line-")
            .unwrap()
            .1
            .parse::<usize>()
            .unwrap()
    };
    assert!(sequence(&one) > sequence(&two));
}

#[test]
fn a_single_oversized_batch_is_allowed_then_rotates_on_next_append() {
    let temp = TempDir::new("soft");
    let store = LogStore::new(temp.path(), || LogStoreLimits {
        max_file_bytes: 5,
        max_rotations: 2,
        ..limits()
    });
    let writer = store.open_run("p-soft", "run-soft").unwrap();
    writer
        .append(&["a batch much larger than five bytes".into()])
        .unwrap();
    assert!(temp.join("p-soft/run-soft.log.1").metadata().is_err());
    writer.append(&["next".into()]).unwrap();
    assert_eq!(
        fs::read_to_string(temp.join("p-soft/run-soft.log.1")).unwrap(),
        "a batch much larger than five bytes\n"
    );
}

#[test]
fn list_runs_groups_files_and_read_tail_crosses_rotations() {
    let temp = TempDir::new("tail");
    let store = LogStore::new(temp.path(), || LogStoreLimits {
        max_file_bytes: 50,
        max_rotations: 3,
        ..limits()
    });
    let writer = store.open_run("p5", "run-tail").unwrap();
    for index in 1..=12 {
        writer.append(&[format!("line-{index:02}")]).unwrap();
    }
    let runs = store.list_runs("p5").unwrap();
    assert_eq!(runs.len(), 1);
    let file_names: Vec<&str> = runs[0]
        .files
        .iter()
        .map(|file| file.file_name().unwrap().to_str().unwrap())
        .collect();
    assert_eq!(file_names, ["run-tail.log.1", "run-tail.log"]);
    let tail = store.read_tail("p5", 10).unwrap();
    assert_eq!(tail.run_id.as_deref(), Some("run-tail"));
    assert_eq!(
        tail.lines,
        (3..=12)
            .map(|index| format!("line-{index:02}"))
            .collect::<Vec<_>>()
    );
    assert!(store.read_tail("missing", 10).unwrap().lines.is_empty());
}

#[test]
fn latest_run_files_use_mtime_and_skip_missing_generations() {
    let temp = TempDir::new("latest");
    put(temp.path(), "p7", "run-old", "old\n", NOW - 2_000, "");
    put(temp.path(), "p7", "run-m", "new\n", NOW - 1_000, "");
    put(
        temp.path(),
        "p7",
        "run-m",
        "old-generation\n",
        NOW - 1_000,
        ".2",
    );
    let store = store(temp.path());
    let files = store.latest_run_files("p7").unwrap();
    let file_names: Vec<&str> = files
        .iter()
        .map(|file| file.file_name().unwrap().to_str().unwrap())
        .collect();
    assert_eq!(file_names, ["run-m.log.2", "run-m.log"]);
    assert_eq!(
        store.read_tail("p7", 10).unwrap().lines,
        ["old-generation", "new"]
    );
}

#[test]
fn crash_residue_is_recovered_before_append_without_losing_generations() {
    let temp = TempDir::new("recovery");
    put(
        temp.path(),
        "p-crash",
        "run-crash",
        "newest-base\n",
        NOW,
        ".rotating",
    );
    put(
        temp.path(),
        "p-crash",
        "run-crash",
        "rotation-one\n",
        NOW,
        ".2",
    );
    put(
        temp.path(),
        "p-crash",
        "run-crash",
        "rotation-two\n",
        NOW,
        ".3",
    );
    put(
        temp.path(),
        "p-crash",
        "run-crash",
        "rotation-three\n",
        NOW,
        ".retiring",
    );
    let store = store(temp.path());
    let writer = store.open_run("p-crash", "run-crash").unwrap();
    writer.append(&["after-recovery".into()]).unwrap();
    assert_eq!(
        fs::read_to_string(temp.join("p-crash/run-crash.log")).unwrap(),
        "newest-base\nafter-recovery\n"
    );
    assert_eq!(
        fs::read_to_string(temp.join("p-crash/run-crash.log.1")).unwrap(),
        "rotation-one\n"
    );
    assert_eq!(
        fs::read_to_string(temp.join("p-crash/run-crash.log.2")).unwrap(),
        "rotation-two\n"
    );
    assert_eq!(
        fs::read_to_string(temp.join("p-crash/run-crash.log.3")).unwrap(),
        "rotation-three\n"
    );
    assert!(!temp.join("p-crash/run-crash.log.rotating").exists());
    assert!(!temp.join("p-crash/run-crash.log.retiring").exists());
}

#[test]
fn rotating_and_retiring_residue_have_safe_read_and_cleanup_semantics() {
    let temp = TempDir::new("residue");
    put(temp.path(), "p-r", "run-residue", "one-oldest\n", NOW, ".1");
    put(
        temp.path(),
        "p-r",
        "run-residue",
        "two-recovered\n",
        NOW,
        ".rotating",
    );
    put(
        temp.path(),
        "p-r",
        "run-residue",
        "three-current\n",
        NOW,
        "",
    );
    put(
        temp.path(),
        "p-r",
        "run-residue",
        "zero-retiring\n",
        NOW,
        ".retiring",
    );
    let store = LogStore::with_clock(temp.path(), limits, || NOW);
    assert_eq!(
        store.read_tail("p-r", 10).unwrap().lines,
        [
            "zero-retiring",
            "one-oldest",
            "two-recovered",
            "three-current"
        ]
    );
    assert_eq!(store.read_tail("p-r", 1).unwrap().lines, ["three-current"]);
    let result = store.cleanup(LogCleanupScope::Current).unwrap();
    assert_eq!(result.deleted_files, 0);
    assert!(temp.join("p-r/run-residue.log.rotating").exists());
    assert!(temp.join("p-r/run-residue.log.retiring").exists());
}

#[test]
fn base_and_rotating_conflict_is_an_error_without_clobbering() {
    let temp = TempDir::new("conflict");
    put(temp.path(), "p-c", "run-conflict", "base\n", NOW, "");
    put(
        temp.path(),
        "p-c",
        "run-conflict",
        "pending\n",
        NOW,
        ".rotating",
    );
    let store = store(temp.path());
    let writer = store.open_run("p-c", "run-conflict").unwrap();
    assert!(writer.append(&["next".into()]).is_err());
    assert_eq!(
        fs::read_to_string(temp.join("p-c/run-conflict.log")).unwrap(),
        "base\n"
    );
    assert_eq!(
        fs::read_to_string(temp.join("p-c/run-conflict.log.rotating")).unwrap(),
        "pending\n"
    );
}

#[test]
fn age_cleanup_protects_active_run_until_close() {
    let temp = TempDir::new("age");
    let cutoff = NOW - 7 * DAY as i64;
    let expired = put(temp.path(), "p-age", "run-expired", "expired\n", cutoff, "");
    let fresh = put(
        temp.path(),
        "p-age",
        "run-fresh",
        "fresh\n",
        NOW - 1_000,
        "",
    );
    let store = LogStore::with_clock(temp.path(), limits, || NOW);
    let active = store.open_run("p-active", "run-active").unwrap();
    active.append(&["active".into()]).unwrap();
    let active_file = temp.join("p-active/run-active.log");
    set_mtime(&active_file, cutoff);

    let result = store.cleanup(LogCleanupScope::Current).unwrap();
    assert!(!expired.exists());
    assert!(fresh.exists());
    assert!(active_file.exists());
    assert!(result.active_bytes > 0);
    assert_eq!(result.freed_bytes, 8);
    active.close().unwrap();
    assert!(!active_file.exists());
    assert!(fresh.exists());
}

#[test]
fn active_runs_do_not_consume_history_run_quota() {
    let temp = TempDir::new("run-quota");
    let old = put(
        temp.path(),
        "p-count",
        "run-old-history",
        "old\n",
        NOW - 3_000,
        "",
    );
    let new = put(
        temp.path(),
        "p-count",
        "run-new-history",
        "new\n",
        NOW - 2_000,
        "",
    );
    let store = LogStore::with_clock(
        temp.path(),
        || LogStoreLimits {
            runs_to_keep: 1,
            retention_ms: 60_000,
            ..limits()
        },
        || NOW,
    );
    let active = store.open_run("p-count", "run-active").unwrap();
    active.append(&["active".into()]).unwrap();
    set_mtime(&temp.join("p-count/run-active.log"), NOW - 5_000);
    store.cleanup(LogCleanupScope::Current).unwrap();
    assert!(!old.exists());
    assert!(new.exists());
    assert!(temp.join("p-count/run-active.log").exists());
}

#[test]
fn global_capacity_reclaims_oldest_whole_runs_but_never_active_bytes() {
    let temp = TempDir::new("capacity");
    let old = put(
        temp.path(),
        "p-old",
        "run-old",
        &"x".repeat(50),
        NOW - 3_000,
        "",
    );
    let fresh = put(
        temp.path(),
        "p-fresh",
        "run-fresh",
        &"y".repeat(50),
        NOW - 2_000,
        "",
    );
    let store = LogStore::with_clock(
        temp.path(),
        || LogStoreLimits {
            max_total_bytes: 1,
            retention_ms: 60_000,
            ..limits()
        },
        || NOW,
    );
    let active = store.open_run("p-active", "run-active").unwrap();
    active.append(&["z".repeat(50)]).unwrap();
    set_mtime(&temp.join("p-active/run-active.log"), NOW - 1_000);
    let result = store.cleanup(LogCleanupScope::Current).unwrap();
    assert!(!old.exists());
    assert!(!fresh.exists());
    assert!(temp.join("p-active/run-active.log").exists());
    assert_eq!(result.remaining_bytes, result.active_bytes);
    assert_eq!(result.remaining_bytes, 51);
}

#[test]
fn rotation_downgrade_and_unknown_files_respect_owned_layout() {
    let temp = TempDir::new("layout");
    for suffix in ["", ".1", ".2"] {
        put(temp.path(), "p-rotate", "run-high", suffix, NOW, suffix);
    }
    let three = put(temp.path(), "p-rotate", "run-high", "three", NOW, ".3");
    let eight = put(temp.path(), "p-rotate", "run-high", "eight", NOW, ".8");
    let unknown_log = put(temp.path(), "p-rotate", "custom", "user", NOW, "");
    let unknown_dir = put(temp.path(), "other", "run-other", "user", NOW, "");
    let store = LogStore::with_clock(
        temp.path(),
        || LogStoreLimits {
            max_rotations: 2,
            ..limits()
        },
        || NOW,
    );
    let result = store.cleanup(LogCleanupScope::Current).unwrap();
    assert_eq!(result.deleted_files, 2);
    assert_eq!(result.freed_bytes, 10);
    assert!(!three.exists());
    assert!(!eight.exists());
    assert!(unknown_log.exists());
    assert!(unknown_dir.exists());
    let stats = store.get_storage_stats().unwrap();
    assert_eq!(stats.total_bytes, 4);
}

#[test]
fn date_shaped_run_ids_require_decimal_date_and_time_fields() {
    let temp = TempDir::new("run-id-boundary");
    let lookalike = put(
        temp.path(),
        "p-boundary",
        "aaaaaaaa-aaaaaa-aaaaaaaa",
        "user-owned",
        NOW,
        "",
    );
    let store = LogStore::with_clock_and_purge(temp.path(), limits, || NOW, true);
    let result = store.cleanup(LogCleanupScope::LegacyDefault).unwrap();
    assert_eq!(result.deleted_files, 0);
    assert!(lookalike.exists());
}

#[test]
fn legacy_purge_requires_opt_in_and_still_protects_active_runs() {
    let temp = TempDir::new("legacy");
    let inactive = put(temp.path(), "p-legacy", "run-inactive", "inactive", NOW, "");
    let store = LogStore::with_clock_and_purge(temp.path(), limits, || NOW, true);
    let active = store.open_run("p-legacy", "run-active").unwrap();
    active.append(&["active".into()]).unwrap();
    let result = store.cleanup(LogCleanupScope::LegacyDefault).unwrap();
    assert_eq!(result.deleted_files, 1);
    assert!(!inactive.exists());
    assert!(temp.join("p-legacy/run-active.log").exists());

    let guarded = LogStore::new(temp.path(), limits);
    assert!(guarded.cleanup(LogCleanupScope::LegacyDefault).is_err());
}
