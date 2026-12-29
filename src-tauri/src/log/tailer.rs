use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime},
};

use crate::contracts::EncodingOverride;

use super::decoder::DecodedLineFeeder;

pub const TAIL_BLOCK_BYTES: usize = 64 * 1024;

pub type LinesCallback = Arc<dyn Fn(Vec<String>) + Send + Sync + 'static>;
pub type ErrorCallback = Arc<dyn Fn(String) + Send + Sync + 'static>;

#[derive(Clone)]
pub struct FileTailerOptions {
    pub file_path: PathBuf,
    pub initial_lines: usize,
    pub poll_interval: Duration,
    pub encoding_override: EncodingOverride,
    pub on_lines: LinesCallback,
    pub on_initial_lines: Option<LinesCallback>,
    pub on_error: Option<ErrorCallback>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileIdentity {
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    file_index: Option<u64>,
}

impl FileIdentity {
    fn from_metadata(metadata: &Metadata, file_path: &Path) -> Self {
        Self {
            created: metadata.created().ok(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            ino: {
                use std::os::unix::fs::MetadataExt;
                metadata.ino()
            },
            #[cfg(windows)]
            file_index: windows_file_index(file_path),
        }
    }

    fn same_file(&self, other: &Self) -> bool {
        #[cfg(unix)]
        if self.ino != 0 && other.ino != 0 {
            return self.ino == other.ino;
        }
        #[cfg(windows)]
        if let (Some(left), Some(right)) = (self.file_index, other.file_index) {
            return left == right;
        }
        if let (Some(left), Some(right)) = (self.created, other.created) {
            return left == right;
        }
        self.modified == other.modified
    }
}

#[cfg(windows)]
fn windows_file_index(file_path: &Path) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let file = File::open(file_path).ok()?;
    let mut information = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the file handle remains open for the call and the output pointer
    // refers to writable, correctly sized BY_HANDLE_FILE_INFORMATION storage.
    let succeeded =
        unsafe { GetFileInformationByHandle(file.as_raw_handle(), information.as_mut_ptr()) };
    if succeeded == 0 {
        return None;
    }
    // SAFETY: a nonzero return means Windows initialized the output structure.
    let information = unsafe { information.assume_init() };
    Some(((information.nFileIndexHigh as u64) << 32) | information.nFileIndexLow as u64)
}

/// Deterministic file cursor used by the polling tailer and filesystem tests.
pub struct TailCursor {
    file_path: PathBuf,
    initial_lines: usize,
    feeder: DecodedLineFeeder,
    offset: u64,
    last_identity: Option<FileIdentity>,
}

impl TailCursor {
    pub fn new(
        file_path: impl Into<PathBuf>,
        initial_lines: usize,
        override_: EncodingOverride,
    ) -> Self {
        Self {
            file_path: file_path.into(),
            initial_lines,
            feeder: DecodedLineFeeder::new(override_),
            offset: 0,
            last_identity: None,
        }
    }

    pub fn read_initial(&mut self) -> io::Result<Vec<String>> {
        let metadata = match fs::metadata(&self.file_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.reopen();
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        if metadata.len() == 0 {
            self.offset = 0;
            self.last_identity = Some(FileIdentity::from_metadata(&metadata, &self.file_path));
            return Ok(Vec::new());
        }
        let read = read_tail_blocks(&self.file_path, metadata.len(), self.initial_lines)?;
        let body = discard_partial_first_line(&read.data, read.reached_start);
        let clipped = clip_to_last_lines(body, self.initial_lines);
        let lines = self.feeder.push(clipped);
        self.offset = metadata.len();
        self.last_identity = Some(FileIdentity::from_metadata(&metadata, &self.file_path));
        Ok(lines)
    }

    pub fn check(&mut self, _force_reopen: bool) -> io::Result<Vec<String>> {
        let metadata = match fs::metadata(&self.file_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if self.offset != 0 || self.last_identity.is_some() {
                    self.reopen();
                }
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        let identity = FileIdentity::from_metadata(&metadata, &self.file_path);
        let identity_changed = self
            .last_identity
            .as_ref()
            .is_none_or(|previous| !previous.same_file(&identity));
        if metadata.len() < self.offset || identity_changed {
            self.reopen();
        }
        if metadata.len() <= self.offset {
            self.last_identity = Some(identity);
            return Ok(Vec::new());
        }

        let mut file = File::open(&self.file_path)?;
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = Vec::with_capacity((metadata.len() - self.offset) as usize);
        file.take(metadata.len() - self.offset)
            .read_to_end(&mut bytes)?;
        self.offset += bytes.len() as u64;
        self.last_identity = Some(identity);
        Ok(self.feeder.push(&bytes))
    }

    pub fn flush(&mut self) -> Vec<String> {
        self.feeder.flush()
    }

    fn reopen(&mut self) {
        self.offset = 0;
        self.last_identity = None;
        self.feeder.reset();
    }
}

pub struct FileTailer {
    options: FileTailerOptions,
    cursor: Arc<Mutex<TailCursor>>,
    stop_requested: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    started: bool,
    stopped: bool,
}

impl FileTailer {
    pub fn new(options: FileTailerOptions) -> Self {
        let cursor = TailCursor::new(
            options.file_path.clone(),
            options.initial_lines,
            options.encoding_override,
        );
        Self {
            options,
            cursor: Arc::new(Mutex::new(cursor)),
            stop_requested: Arc::new(AtomicBool::new(false)),
            worker: None,
            started: false,
            stopped: false,
        }
    }

    pub fn start(&mut self) -> io::Result<()> {
        if self.started || self.stopped {
            return Ok(());
        }
        let initial = self
            .cursor
            .lock()
            .expect("tail cursor poisoned")
            .read_initial()?;
        self.dispatch(initial, true);
        self.started = true;

        let cursor = Arc::clone(&self.cursor);
        let stop_requested = Arc::clone(&self.stop_requested);
        let options = self.options.clone();
        let poll_interval = options.poll_interval;
        self.worker = Some(thread::spawn(move || {
            while !stop_requested.load(Ordering::Acquire) {
                thread::park_timeout(poll_interval);
                if stop_requested.load(Ordering::Acquire) {
                    break;
                }
                let result = cursor.lock().expect("tail cursor poisoned").check(false);
                match result {
                    Ok(lines) => dispatch_callback(&options.on_lines, lines),
                    Err(error) => dispatch_error(&options.on_error, error),
                }
            }
        }));
        Ok(())
    }

    pub fn stop(&mut self) -> io::Result<()> {
        if self.stopped {
            return Ok(());
        }
        self.stopped = true;
        self.stop_requested.store(true, Ordering::Release);
        let mut failure = None;
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            if worker.join().is_err() {
                failure = Some(io::Error::other("file tailer worker panicked"));
            }
        }
        let tail = {
            let mut cursor = self.cursor.lock().expect("tail cursor poisoned");
            let mut lines = Vec::new();
            if self.started {
                match cursor.check(false) {
                    Ok(increment) => lines.extend(increment),
                    Err(error) => failure = Some(error),
                }
            }
            lines.extend(cursor.flush());
            lines
        };
        self.dispatch(tail, false);
        failure.map_or(Ok(()), Err)
    }

    fn dispatch(&self, lines: Vec<String>, initial: bool) {
        if initial {
            if let Some(callback) = &self.options.on_initial_lines {
                dispatch_callback(callback, lines);
                return;
            }
        }
        dispatch_callback(&self.options.on_lines, lines);
    }
}

impl Drop for FileTailer {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn dispatch_callback(callback: &LinesCallback, lines: Vec<String>) {
    if !lines.is_empty() {
        callback(lines);
    }
}

fn dispatch_error(callback: &Option<ErrorCallback>, error: io::Error) {
    if let Some(callback) = callback {
        callback(error.to_string());
    }
}

struct TailRead {
    data: Vec<u8>,
    reached_start: bool,
}

fn read_tail_blocks(file_path: &Path, size: u64, max_lines: usize) -> io::Result<TailRead> {
    let mut file = File::open(file_path)?;
    let mut position = size;
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut newlines = 0;
    while position > 0 && newlines <= max_lines {
        let read_size = (TAIL_BLOCK_BYTES as u64).min(position) as usize;
        position -= read_size as u64;
        file.seek(SeekFrom::Start(position))?;
        let mut chunk = vec![0; read_size];
        file.read_exact(&mut chunk)?;
        newlines += chunk.iter().filter(|byte| **byte == b'\n').count();
        chunks.push(chunk);
    }
    chunks.reverse();
    Ok(TailRead {
        data: chunks.concat(),
        reached_start: position == 0,
    })
}

fn discard_partial_first_line(data: &[u8], reached_start: bool) -> &[u8] {
    if reached_start {
        return data;
    }
    data.iter()
        .position(|byte| *byte == b'\n')
        .map_or(data, |newline| &data[newline + 1..])
}

fn clip_to_last_lines(data: &[u8], max_lines: usize) -> &[u8] {
    let mut newline_count = 0;
    for (index, byte) in data.iter().enumerate().rev() {
        if *byte != b'\n' {
            continue;
        }
        newline_count += 1;
        if newline_count == max_lines + 1 {
            return &data[index + 1..];
        }
    }
    data
}

pub fn tail_file_lines(
    file_path: impl Into<PathBuf>,
    max_lines: usize,
    override_: EncodingOverride,
) -> Vec<String> {
    let mut cursor = TailCursor::new(file_path, max_lines, override_);
    let mut lines = cursor.read_initial().unwrap_or_default();
    lines.extend(cursor.flush());
    if lines.len() > max_lines {
        lines.drain(..lines.len() - max_lines);
    }
    lines
}
