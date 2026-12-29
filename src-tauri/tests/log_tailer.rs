use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use java_mgr::{
    contracts::EncodingOverride,
    log::tailer::{tail_file_lines, FileTailer, FileTailerOptions, TailCursor},
};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "javamgr-log-tail-{name}-{}-{nonce}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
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

fn append(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

fn wait_for(lines: &Arc<Mutex<Vec<String>>>, expected: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if lines.lock().unwrap().iter().any(|line| line == expected) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "timed out waiting for {expected}: {:?}",
        lines.lock().unwrap()
    );
}

#[test]
fn standalone_tail_uses_reverse_blocks_and_returns_last_lines_with_partial_tail() {
    let temp = TempDir::new("reverse");
    let file = temp.join("large.log");
    let lines: Vec<String> = (1..=2_000)
        .map(|index| format!("line-{index:04}-{}", "x".repeat(60)))
        .collect();
    fs::write(&file, lines.join("\r\n")).unwrap();
    assert!(fs::metadata(&file).unwrap().len() > 64 * 1024);
    assert_eq!(
        tail_file_lines(&file, 3, EncodingOverride::Auto),
        lines[lines.len() - 3..]
    );
    assert!(tail_file_lines(temp.join("missing.log"), 3, EncodingOverride::Auto).is_empty());
}

#[test]
fn initial_tail_and_increment_complete_an_unterminated_last_line() {
    let temp = TempDir::new("initial");
    let file = temp.join("app.log");
    let all: Vec<String> = (1..=300).map(|index| format!("line-{index}")).collect();
    fs::write(&file, all.join("\n")).unwrap();
    let mut cursor = TailCursor::new(&file, 200, EncodingOverride::Auto);
    let initial = cursor.read_initial().unwrap();
    assert_eq!(initial.len(), 200);
    assert_eq!(initial.first().unwrap(), "line-100");
    assert_eq!(initial.last().unwrap(), "line-299");

    append(&file, b"\nafter-partial\n");
    assert_eq!(cursor.check(false).unwrap(), ["line-300", "after-partial"]);
    assert!(cursor.check(false).unwrap().is_empty());
}

#[test]
fn initial_gbk_file_is_decoded() {
    let temp = TempDir::new("gbk");
    let file = temp.join("gbk.log");
    let bytes: &[u8] = &[
        0x32, 0x30, 0x32, 0x36, 0x2d, 0x31, 0x31, 0x2d, 0x30, 0x39, 0x20, 0x31, 0x30, 0x3a, 0x30,
        0x30, 0x3a, 0x30, 0x30, 0x2e, 0x30, 0x30, 0x30, 0x20, 0x5b, 0x49, 0x4e, 0x46, 0x4f, 0x5d,
        0x20, 0xb7, 0xfe, 0xce, 0xf1, 0xd4, 0xcb, 0xd0, 0xd0, 0xd5, 0xfd, 0xb3, 0xa3, 0x0a,
    ];
    fs::write(&file, bytes).unwrap();
    let mut cursor = TailCursor::new(&file, 10, EncodingOverride::Auto);
    assert_eq!(
        cursor.read_initial().unwrap(),
        ["2026-11-09 10:00:00.000 [INFO] 服务运行正常"]
    );
}

#[test]
fn rename_recreate_starts_new_file_at_zero_without_duplicates() {
    let temp = TempDir::new("rename");
    let file = temp.join("app.log");
    fs::write(&file, "r1\nr2\nr3\n").unwrap();
    let mut cursor = TailCursor::new(&file, 200, EncodingOverride::Auto);
    assert_eq!(cursor.read_initial().unwrap(), ["r1", "r2", "r3"]);
    append(&file, b"r4\n");
    assert_eq!(cursor.check(false).unwrap(), ["r4"]);

    fs::rename(&file, temp.join("app.log.1")).unwrap();
    fs::write(&file, "fresh-1\nfresh-2\n").unwrap();
    assert_eq!(cursor.check(false).unwrap(), ["fresh-1", "fresh-2"]);
    assert!(cursor.check(false).unwrap().is_empty());
}

#[test]
fn truncation_delete_and_recreate_reset_cursor_and_decoder() {
    let temp = TempDir::new("reset");
    let file = temp.join("app.log");
    fs::write(&file, "a1\na2\na3\na4\na5\n").unwrap();
    let mut cursor = TailCursor::new(&file, 200, EncodingOverride::Auto);
    assert_eq!(cursor.read_initial().unwrap().len(), 5);
    fs::write(&file, "b1\nb2\n").unwrap();
    assert_eq!(cursor.check(false).unwrap(), ["b1", "b2"]);

    fs::remove_file(&file).unwrap();
    assert!(cursor.check(false).unwrap().is_empty());
    fs::write(&file, "v2-rebuilt-1\nv2-rebuilt-2\n").unwrap();
    assert_eq!(
        cursor.check(false).unwrap(),
        ["v2-rebuilt-1", "v2-rebuilt-2"]
    );
}

#[test]
fn missing_file_can_be_created_later_and_stop_flushes_partial_line() {
    let temp = TempDir::new("later");
    let file = temp.join("later.log");
    let mut cursor = TailCursor::new(&file, 200, EncodingOverride::Auto);
    assert!(cursor.read_initial().unwrap().is_empty());
    fs::write(&file, "created-1\ncreated-2\npartial").unwrap();
    assert_eq!(cursor.check(false).unwrap(), ["created-1", "created-2"]);
    assert_eq!(cursor.flush(), ["partial"]);
    assert!(cursor.flush().is_empty());
}

#[test]
fn real_tailer_routes_initial_lines_separately_and_polls_new_lines() {
    let temp = TempDir::new("thread");
    let file = temp.join("app.log");
    fs::write(&file, "hist-1\nhist-2\n").unwrap();
    let initial = Arc::new(Mutex::new(Vec::new()));
    let follow = Arc::new(Mutex::new(Vec::new()));
    let initial_sink = Arc::clone(&initial);
    let follow_sink = Arc::clone(&follow);
    let mut tailer = FileTailer::new(FileTailerOptions {
        file_path: file.clone(),
        initial_lines: 200,
        poll_interval: Duration::from_millis(20),
        encoding_override: EncodingOverride::Auto,
        on_lines: Arc::new(move |lines| follow_sink.lock().unwrap().extend(lines)),
        on_initial_lines: Some(Arc::new(move |lines| {
            initial_sink.lock().unwrap().extend(lines)
        })),
        on_error: None,
    });
    tailer.start().unwrap();
    assert_eq!(*initial.lock().unwrap(), ["hist-1", "hist-2"]);
    assert!(follow.lock().unwrap().is_empty());

    append(&file, b"fresh-run-line\nlast-partial");
    wait_for(&follow, "fresh-run-line");
    tailer.stop().unwrap();
    assert_eq!(*follow.lock().unwrap(), ["fresh-run-line", "last-partial"]);
    assert_eq!(*initial.lock().unwrap(), ["hist-1", "hist-2"]);
}

#[test]
fn stop_reads_final_increment_before_flushing_partial_line() {
    let temp = TempDir::new("stop-final-read");
    let file = temp.join("app.log");
    fs::write(&file, "seed\n").unwrap();
    let initial = Arc::new(Mutex::new(Vec::new()));
    let follow = Arc::new(Mutex::new(Vec::new()));
    let initial_sink = Arc::clone(&initial);
    let follow_sink = Arc::clone(&follow);
    let mut tailer = FileTailer::new(FileTailerOptions {
        file_path: file.clone(),
        initial_lines: 200,
        poll_interval: Duration::from_secs(60),
        encoding_override: EncodingOverride::Auto,
        on_lines: Arc::new(move |lines| follow_sink.lock().unwrap().extend(lines)),
        on_initial_lines: Some(Arc::new(move |lines| {
            initial_sink.lock().unwrap().extend(lines)
        })),
        on_error: None,
    });
    tailer.start().unwrap();
    assert_eq!(*initial.lock().unwrap(), ["seed"]);
    append(&file, b"complete-before-stop\npartial-before-stop");
    tailer.stop().unwrap();
    assert_eq!(
        *follow.lock().unwrap(),
        ["complete-before-stop", "partial-before-stop"]
    );
}
