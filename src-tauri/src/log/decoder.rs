use encoding_rs::{Decoder, Encoding, GBK, UTF_16LE, UTF_8};

use crate::contracts::EncodingOverride;

const VALIDATE_WINDOW_BYTES: usize = 4 * 1024;
const FORCE_DECIDE_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockedEncoding {
    Utf8,
    Gbk,
    Utf16Le,
}

impl LockedEncoding {
    fn encoding(self) -> &'static Encoding {
        match self {
            Self::Utf8 => UTF_8,
            Self::Gbk => GBK,
            Self::Utf16Le => UTF_16LE,
        }
    }
}

/// Incremental per-run decoder. ASCII is emitted before an encoding is locked.
pub struct RunDecoder {
    encoding_override: EncodingOverride,
    locked: Option<LockedEncoding>,
    stream: Option<Decoder>,
    bom_buf: Vec<u8>,
    bom_decided: bool,
    ascii_tail: Vec<u8>,
    held: Vec<u8>,
    holding: bool,
    flushed: bool,
}

impl Default for RunDecoder {
    fn default() -> Self {
        Self::new(EncodingOverride::Auto)
    }
}

impl RunDecoder {
    pub fn new(override_: EncodingOverride) -> Self {
        let mut decoder = Self {
            encoding_override: override_,
            locked: None,
            stream: None,
            bom_buf: Vec::new(),
            bom_decided: false,
            ascii_tail: Vec::new(),
            held: Vec::new(),
            holding: false,
            flushed: false,
        };
        match override_ {
            EncodingOverride::Utf8 => decoder.lock_now(LockedEncoding::Utf8),
            EncodingOverride::Gbk => decoder.lock_now(LockedEncoding::Gbk),
            EncodingOverride::Auto => {}
        }
        decoder
    }

    pub fn get_encoding(&self) -> Option<LockedEncoding> {
        self.locked
    }

    pub fn is_locked(&self) -> bool {
        self.locked.is_some()
    }

    pub fn push(&mut self, chunk: &[u8]) -> String {
        self.push_with_encoding(chunk, None)
    }

    fn push_with_encoding(&mut self, chunk: &[u8], encoding: Option<LockedEncoding>) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        self.flushed = false;
        if self.locked.is_some() {
            return self.decode_locked(chunk, false);
        }

        if !self.bom_decided {
            self.bom_buf.extend_from_slice(chunk);
            if self.bom_buf.len() < 2
                || (self.bom_buf.len() == 2 && self.bom_buf.starts_with(&[0xef, 0xbb]))
            {
                return String::new();
            }
            self.bom_decided = true;
            if self.bom_buf.starts_with(&[0xff, 0xfe]) {
                let rest = self.bom_buf.split_off(2);
                self.bom_buf.clear();
                self.lock_now(encoding.unwrap_or(LockedEncoding::Utf16Le));
                return self.decode_locked(&rest, false);
            }
            if self.bom_buf.starts_with(&[0xef, 0xbb, 0xbf]) {
                let rest = self.bom_buf.split_off(3);
                self.bom_buf.clear();
                self.lock_now(encoding.unwrap_or(LockedEncoding::Utf8));
                return self.decode_locked(&rest, false);
            }
            let data = std::mem::take(&mut self.bom_buf);
            return self.decode_or_detect(&data, encoding);
        }
        self.decode_or_detect(chunk, encoding)
    }

    pub fn flush(&mut self) -> String {
        self.flush_with_encoding(None)
    }

    fn flush_with_encoding(&mut self, encoding: Option<LockedEncoding>) -> String {
        if self.flushed {
            return String::new();
        }
        self.flushed = true;
        let mut output = String::new();
        if self.locked.is_none() && !self.bom_decided {
            self.bom_decided = true;
            let data = std::mem::take(&mut self.bom_buf);
            output.push_str(&self.decode_or_detect(&data, encoding));
        } else if self.locked.is_none() {
            output.push_str(&self.decode_or_detect(&[], encoding));
        }
        if self.locked.is_none() && self.holding && !self.held.is_empty() {
            output.push_str(&self.force_decide());
        }
        if self.locked.is_some() {
            output.push_str(&self.decode_locked(&[], true));
        }
        output
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.encoding_override);
    }

    fn decode_or_detect(&mut self, chunk: &[u8], encoding: Option<LockedEncoding>) -> String {
        let Some(encoding) = encoding else {
            return self.detect(chunk);
        };
        let mut held = std::mem::take(&mut self.held);
        held.extend_from_slice(chunk);
        self.lock_now(encoding);
        self.decode_locked(&held, false)
    }

    fn detect(&mut self, chunk: &[u8]) -> String {
        if self.holding {
            self.held.extend_from_slice(chunk);
            return self.drain_held();
        }
        let Some(first_non_ascii) = chunk.iter().position(|byte| *byte >= 0x80) else {
            keep_tail(&mut self.ascii_tail, chunk, VALIDATE_WINDOW_BYTES);
            return String::from_utf8(chunk.to_vec()).expect("ASCII is valid UTF-8");
        };
        let ascii_part = &chunk[..first_non_ascii];
        keep_tail(&mut self.ascii_tail, ascii_part, VALIDATE_WINDOW_BYTES);
        self.holding = true;
        self.held.extend_from_slice(&chunk[first_non_ascii..]);
        let mut output = String::from_utf8(ascii_part.to_vec()).expect("ASCII is valid UTF-8");
        output.push_str(&self.drain_held());
        output
    }

    fn drain_held(&mut self) -> String {
        let Some(newline) = self.held.iter().position(|byte| *byte == 0x0a) else {
            return if self.held.len() >= FORCE_DECIDE_BYTES {
                self.force_decide()
            } else {
                String::new()
            };
        };
        let after = self.held.split_off(newline + 1);
        let line = std::mem::take(&mut self.held);
        let mut window = self.ascii_tail.clone();
        window.extend_from_slice(&line);
        clip_window(&mut window);
        let encoding = if std::str::from_utf8(&window).is_ok() {
            LockedEncoding::Utf8
        } else {
            LockedEncoding::Gbk
        };
        self.lock_now(encoding);
        let mut output = self.decode_locked(&line, false);
        output.push_str(&self.decode_locked(&after, false));
        output
    }

    fn force_decide(&mut self) -> String {
        let mut window = self.ascii_tail.clone();
        window.extend_from_slice(&self.held);
        trim_incomplete_utf8_tail(&mut window);
        clip_window(&mut window);
        let encoding = if std::str::from_utf8(&window).is_ok() {
            LockedEncoding::Utf8
        } else {
            LockedEncoding::Gbk
        };
        let held = std::mem::take(&mut self.held);
        self.holding = false;
        self.lock_now(encoding);
        self.decode_locked(&held, false)
    }

    fn lock_now(&mut self, encoding: LockedEncoding) {
        self.locked = Some(encoding);
        self.stream = Some(encoding.encoding().new_decoder_without_bom_handling());
        self.ascii_tail.clear();
        self.holding = false;
    }

    fn decode_locked(&mut self, bytes: &[u8], last: bool) -> String {
        if bytes.is_empty() && !last {
            return String::new();
        }
        let mut output = String::with_capacity(bytes.len().saturating_mul(4).saturating_add(4));
        drop(
            self.stream
                .as_mut()
                .expect("locked decoder has a stream")
                .decode_to_string(bytes, &mut output, last),
        );
        output
    }
}

fn keep_tail(tail: &mut Vec<u8>, chunk: &[u8], max: usize) {
    tail.extend_from_slice(chunk);
    if tail.len() > max {
        tail.drain(..tail.len() - max);
    }
}

fn clip_window(window: &mut Vec<u8>) {
    if window.len() <= VALIDATE_WINDOW_BYTES {
        return;
    }
    let mut start = window.len() - VALIDATE_WINDOW_BYTES;
    let mut skipped = 0;
    while start < window.len() && is_utf8_continuation(window[start]) && skipped < 3 {
        start += 1;
        skipped += 1;
    }
    window.drain(..start);
}

fn trim_incomplete_utf8_tail(window: &mut Vec<u8>) {
    let search_start = window.len().saturating_sub(4);
    for index in search_start..window.len() {
        let expected = utf8_sequence_len(window[index]);
        let remaining = window.len() - index;
        if expected < 2 || remaining >= expected {
            continue;
        }
        let continuation = &window[index + 1..];
        if continuation.iter().all(|byte| is_utf8_continuation(*byte))
            && valid_utf8_prefix(window[index], continuation.first().copied())
        {
            window.truncate(index);
            return;
        }
    }
}

fn utf8_sequence_len(first: u8) -> usize {
    match first {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 0,
    }
}

fn is_utf8_continuation(byte: u8) -> bool {
    matches!(byte, 0x80..=0xbf)
}

fn valid_utf8_prefix(first: u8, second: Option<u8>) -> bool {
    match (first, second) {
        (0xe0, Some(second)) => matches!(second, 0xa0..=0xbf),
        (0xed, Some(second)) => matches!(second, 0x80..=0x9f),
        (0xf0, Some(second)) => matches!(second, 0x90..=0xbf),
        (0xf4, Some(second)) => matches!(second, 0x80..=0x8f),
        _ => true,
    }
}

const MAX_DECODED_LINE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Stdout,
    Stderr,
}

/// One encoding decision per process run, with independent byte and line state per stream.
pub struct ProcessDecoder {
    encoding: Option<LockedEncoding>,
    stdout_decoder: RunDecoder,
    stderr_decoder: RunDecoder,
    stdout: DecodedLineBuffer,
    stderr: DecodedLineBuffer,
}

impl ProcessDecoder {
    pub fn new(override_: EncodingOverride) -> Self {
        let stdout_decoder = RunDecoder::new(override_);
        Self {
            encoding: stdout_decoder.get_encoding(),
            stdout_decoder,
            stderr_decoder: RunDecoder::new(override_),
            stdout: DecodedLineBuffer::default(),
            stderr: DecodedLineBuffer::default(),
        }
    }

    pub fn push(&mut self, stream: StreamKind, chunk: &[u8]) -> Vec<String> {
        if chunk.is_empty() || self.buffer_mut(stream).ended {
            return Vec::new();
        }
        let decoder = match stream {
            StreamKind::Stdout => &mut self.stdout_decoder,
            StreamKind::Stderr => &mut self.stderr_decoder,
        };
        let decoded = decoder.push_with_encoding(chunk, self.encoding);
        self.encoding = self.encoding.or(decoder.get_encoding());
        self.buffer_mut(stream).push_decoded(&decoded)
    }

    pub fn flush(&mut self) -> Vec<String> {
        let stdout = self.stdout_decoder.flush_with_encoding(self.encoding);
        self.encoding = self.encoding.or(self.stdout_decoder.get_encoding());
        let mut lines = self.stdout.push_decoded(&stdout);
        lines.extend(self.stdout.flush());

        let stderr = self.stderr_decoder.flush_with_encoding(self.encoding);
        self.encoding = self.encoding.or(self.stderr_decoder.get_encoding());
        lines.extend(self.stderr.push_decoded(&stderr));
        lines.extend(self.stderr.flush());
        lines
    }

    pub fn reset(&mut self) {
        self.stdout_decoder.reset();
        self.stderr_decoder.reset();
        self.encoding = self.stdout_decoder.get_encoding();
        self.stdout.reset();
        self.stderr.reset();
    }

    fn buffer_mut(&mut self, stream: StreamKind) -> &mut DecodedLineBuffer {
        match stream {
            StreamKind::Stdout => &mut self.stdout,
            StreamKind::Stderr => &mut self.stderr,
        }
    }
}

/// Decoded text pending for one stream. Size segments never alter source bytes or CRLF meaning.
#[derive(Default)]
pub struct DecodedLineBuffer {
    pending_text: String,
    ended: bool,
    segmented_line: bool,
}

impl DecodedLineBuffer {
    fn push_decoded(&mut self, decoded: &str) -> Vec<String> {
        if self.ended || decoded.is_empty() {
            return Vec::new();
        }
        self.pending_text.push_str(decoded);
        self.emit_complete()
    }

    fn flush(&mut self) -> Vec<String> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        let mut lines = self.emit_complete();
        if self.pending_text.is_empty() {
            return lines;
        }
        let line = strip_cr(&self.pending_text).to_owned();
        self.pending_text.clear();
        if !line.is_empty() {
            lines.push(line);
        }
        lines
    }

    fn reset(&mut self) {
        self.pending_text.clear();
        self.ended = false;
        self.segmented_line = false;
    }

    fn emit_complete(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        loop {
            if self.segmented_line && self.pending_text.starts_with('\n') {
                self.pending_text.remove(0);
                self.segmented_line = false;
                continue;
            }
            let first_newline = self.pending_text.find('\n');
            if first_newline.is_some_and(|index| index < MAX_DECODED_LINE_BYTES) {
                let end = first_newline.unwrap() + 1;
                let complete: String = self.pending_text.drain(..end).collect();
                lines.push(strip_cr(&complete[..complete.len() - 1]).to_owned());
                self.segmented_line = false;
                continue;
            }
            if self.pending_text.len() < MAX_DECODED_LINE_BYTES {
                break;
            }
            let mut end = MAX_DECODED_LINE_BYTES;
            while !self.pending_text.is_char_boundary(end) {
                end -= 1;
            }
            let segment: String = self.pending_text.drain(..end).collect();
            lines.push(segment);
            self.segmented_line = true;
        }
        lines
    }
}

/// Single-stream compatibility wrapper used by file tailing and build output.
pub struct DecodedLineFeeder {
    process: ProcessDecoder,
}

impl Default for DecodedLineFeeder {
    fn default() -> Self {
        Self::new(EncodingOverride::Auto)
    }
}

impl DecodedLineFeeder {
    pub fn new(override_: EncodingOverride) -> Self {
        Self {
            process: ProcessDecoder::new(override_),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.process.push(StreamKind::Stdout, chunk)
    }

    pub fn flush(&mut self) -> Vec<String> {
        self.process.flush()
    }

    pub fn reset(&mut self) {
        self.process.reset();
    }
}

fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}
