use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use chrono::{Local, TimeZone};
use java_mgr::{
    contracts::{SearchLevel, SearchResult},
    log::search::{search_log_files, SearchFileParams},
};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "javamgr-log-search-{}-{nonce}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, lines: &[String]) -> PathBuf {
        let file = self.0.join(name);
        fs::write(&file, format!("{}\n", lines.join("\n"))).unwrap();
        file
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn strings(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| (*line).to_owned()).collect()
}

fn keyword(keyword: &str) -> SearchFileParams {
    SearchFileParams {
        keyword: Some(keyword.into()),
        ..SearchFileParams::default()
    }
}

fn texts(result: &SearchResult) -> Vec<&str> {
    result
        .matches
        .iter()
        .map(|entry| entry.text.as_str())
        .collect()
}

#[test]
fn keyword_is_case_insensitive_and_level_excludes_unknown_lines() {
    let temp = TempDir::new();
    let file = temp.write(
        "keyword.log",
        &strings(&[
            "2026-11-09 10:00:00.000 [INFO] Service OK seq=1",
            "2026-11-09 10:00:01.000 [ERROR] Downstream TIMEOUT no reply",
            "java.lang.RuntimeException: continuation",
            "2026-11-09 10:00:02.000 [WARN] warn line",
        ]),
    );
    let result = search_log_files(std::slice::from_ref(&file), &keyword("timeout")).unwrap();
    assert_eq!(
        texts(&result),
        ["2026-11-09 10:00:01.000 [ERROR] Downstream TIMEOUT no reply"]
    );
    assert!(!result.truncated);

    let error = search_log_files(
        std::slice::from_ref(&file),
        &SearchFileParams {
            level: Some(SearchLevel::Error),
            ..SearchFileParams::default()
        },
    )
    .unwrap();
    assert_eq!(error.matches.len(), 1);
    let warn = search_log_files(
        &[file],
        &SearchFileParams {
            level: Some(SearchLevel::Warn),
            ..SearchFileParams::default()
        },
    )
    .unwrap();
    assert!(texts(&warn)[0].contains("[WARN] warn line"));
}

#[test]
fn empty_query_does_not_dump_the_log() {
    let temp = TempDir::new();
    let file = temp.write("empty.log", &strings(&["a", "b"]));
    let result = search_log_files(&[file], &SearchFileParams::default()).unwrap();
    assert!(result.matches.is_empty());
    assert!(!result.truncated);
}

#[test]
fn continuation_inherits_timestamp_without_getting_a_fake_own_timestamp() {
    let temp = TempDir::new();
    let file = temp.write(
        "time.log",
        &strings(&[
            "orphan line no timestamp",
            "2026-11-09 10:00:00.000 [INFO] start",
            "2026-11-09 10:00:01.000 [ERROR] business failure",
            "java.lang.RuntimeException: 余额不足",
            "    at com.demo.order.SettlementService.settle(SettlementService.java:88)",
            "2026-11-09 10:30:00.000 [INFO] much later",
        ]),
    );
    let params = SearchFileParams {
        keyword: Some("RuntimeException".into()),
        start_time: Some("2026-11-09T10:00:00".into()),
        end_time: Some("2026-11-09T10:00:02".into()),
        ..SearchFileParams::default()
    };
    let result = search_log_files(std::slice::from_ref(&file), &params).unwrap();
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].timestamp, None);

    let outside = SearchFileParams {
        end_time: Some("2026-11-09T10:00:00.500".into()),
        ..params
    };
    assert!(search_log_files(std::slice::from_ref(&file), &outside)
        .unwrap()
        .matches
        .is_empty());

    let orphan = SearchFileParams {
        keyword: Some("orphan".into()),
        start_time: Some("2026-11-09T00:00:00".into()),
        end_time: Some("2026-11-09T23:00:00".into()),
        ..SearchFileParams::default()
    };
    assert!(search_log_files(&[file], &orphan)
        .unwrap()
        .matches
        .is_empty());
}

#[test]
fn context_is_sorted_deduplicated_and_not_filtered() {
    let temp = TempDir::new();
    let mut lines: Vec<String> = (1..=10)
        .map(|index| format!("2026-11-09 10:00:{index:02}.000 [INFO] seq-{index} normal"))
        .collect();
    lines.insert(5, "2026-11-09 10:00:05.500 [ERROR] boom TARGET".into());
    let file = temp.write("context.log", &lines);
    let result = search_log_files(
        &[file],
        &SearchFileParams {
            keyword: Some("TARGET".into()),
            context_lines: 2,
            ..SearchFileParams::default()
        },
    )
    .unwrap();
    let line_numbers: Vec<u64> = result.matches.iter().map(|entry| entry.line_no).collect();
    assert_eq!(line_numbers, [4, 5, 6, 7, 8]);
    let hit = result
        .matches
        .iter()
        .find(|entry| entry.line_no == 6)
        .unwrap();
    let expected = Local
        .with_ymd_and_hms(2026, 11, 9, 10, 0, 5)
        .single()
        .unwrap()
        .timestamp_millis()
        + 500;
    assert_eq!(
        hit.timestamp,
        Some(java_mgr::log::format::timestamp_to_iso(expected))
    );
}

#[test]
fn result_limit_truncates_only_on_the_next_hit_and_context_is_free() {
    let temp = TempDir::new();
    let lines: Vec<String> = (1..=20)
        .map(|index| format!("2026-11-09 10:00:{index:02}.000 [ERROR] err-{index} FINDME"))
        .collect();
    let file = temp.write("cap.log", &lines);
    let limited = search_log_files(
        std::slice::from_ref(&file),
        &SearchFileParams {
            keyword: Some("FINDME".into()),
            max_results: Some(3),
            ..SearchFileParams::default()
        },
    )
    .unwrap();
    assert_eq!(limited.matches.len(), 3);
    assert!(limited.truncated);
    let exact = search_log_files(
        &[file],
        &SearchFileParams {
            keyword: Some("FINDME".into()),
            max_results: Some(20),
            ..SearchFileParams::default()
        },
    )
    .unwrap();
    assert_eq!(exact.matches.len(), 20);
    assert!(!exact.truncated);
}

#[test]
fn scan_limit_stops_before_later_matches() {
    let temp = TempDir::new();
    let lines: Vec<String> = (1..=600).map(|index| format!("line-{index}")).collect();
    let file = temp.write("scan.log", &lines);
    let result = search_log_files(
        &[file],
        &SearchFileParams {
            keyword: Some("line-599".into()),
            max_scan_lines: Some(100),
            ..SearchFileParams::default()
        },
    )
    .unwrap();
    assert!(result.matches.is_empty());
    assert!(result.truncated);
}

#[test]
fn multiple_files_have_global_line_numbers_and_carried_time() {
    let temp = TempDir::new();
    let older = temp.write(
        "multi.log.1",
        &strings(&["2026-11-09 09:00:00.000 [INFO] old-1"]),
    );
    let current = temp.write(
        "multi.log",
        &strings(&[
            "java.lang.Exception: OLD-STACK 续行",
            "2026-11-09 10:00:00.000 [INFO] new-1",
            "2026-11-09 10:00:01.000 [ERROR] new-error FINDME",
        ]),
    );
    let files = [older, current];
    let result = search_log_files(
        &files,
        &SearchFileParams {
            keyword: Some("FINDME".into()),
            context_lines: 1,
            ..SearchFileParams::default()
        },
    )
    .unwrap();
    let line_numbers: Vec<u64> = result.matches.iter().map(|entry| entry.line_no).collect();
    assert_eq!(line_numbers, [3, 4]);

    let old_window = SearchFileParams {
        keyword: Some("OLD-STACK".into()),
        start_time: Some("2026-11-09T09:00:00".into()),
        end_time: Some("2026-11-09T09:59:00".into()),
        ..SearchFileParams::default()
    };
    let old = search_log_files(&files, &old_window).unwrap();
    assert_eq!(old.matches.len(), 1);
    assert_eq!(old.matches[0].line_no, 2);
}

#[test]
fn invalid_time_window_is_an_explicit_error() {
    let temp = TempDir::new();
    let file = temp.write("invalid.log", &strings(&["INFO line"]));
    let result = search_log_files(
        &[file],
        &SearchFileParams {
            keyword: Some("line".into()),
            start_time: Some("not-a-time".into()),
            ..SearchFileParams::default()
        },
    );
    assert!(result.is_err());
}

#[test]
fn after_context_lines_keep_their_own_timestamps() {
    let temp = TempDir::new();
    let file = temp.write(
        "after-context-time.log",
        &strings(&[
            "2026-11-09 10:00:01.000 [INFO] before",
            "2026-11-09 10:00:02.000 [ERROR] TARGET",
            "2026-11-09 10:00:03.250 [WARN] after",
        ]),
    );
    let result = search_log_files(
        &[file],
        &SearchFileParams {
            keyword: Some("TARGET".into()),
            context_lines: 1,
            ..SearchFileParams::default()
        },
    )
    .unwrap();
    let after = result
        .matches
        .iter()
        .find(|entry| entry.line_no == 3)
        .unwrap();
    let own_timestamp = java_mgr::log::format::parse_timestamp(&after.text).unwrap();
    assert_eq!(
        after.timestamp,
        Some(java_mgr::log::format::timestamp_to_iso(own_timestamp))
    );
}

#[test]
fn whitespace_keyword_is_a_defined_match_all_condition_but_empty_params_return_empty() {
    let temp = TempDir::new();
    let file = temp.write("blank-keyword.log", &strings(&["INFO alpha", "ERROR beta"]));
    let result = search_log_files(std::slice::from_ref(&file), &keyword("   ")).unwrap();
    assert_eq!(texts(&result), ["INFO alpha", "ERROR beta"]);
    assert!(!result.truncated);
    let empty = search_log_files(&[file], &SearchFileParams::default()).unwrap();
    assert!(empty.matches.is_empty());
}
