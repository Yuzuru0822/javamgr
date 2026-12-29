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
                self.lock_now(LockedEncoding::Utf16Le);
                return self.decode_locked(&rest, false);
            }
            if self.bom_buf.starts_with(&[0xef, 0xbb, 0xbf]) {
                let rest = self.bom_buf.split_off(3);
                self.bom_buf.clear();
                self.lock_now(LockedEncoding::Utf8);
                return self.decode_locked(&rest, false);
            }
            let data = std::mem::take(&mut self.bom_buf);
            return self.detect(&data);
        }
        self.detect(chunk)
    }

    pub fn flush(&mut self) -> String {
        if self.flushed {
            return String::new();
        }
        self.flushed = true;
        let mut output = String::new();
        if self.locked.is_none() && !self.bom_decided {
            self.bom_decided = true;
            let data = std::mem::take(&mut self.bom_buf);
            output.push_str(&self.detect(&data));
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

/// Byte chunks to complete text lines, with CRLF and unterminated-tail handling.
pub struct DecodedLineFeeder {
    decoder: RunDecoder,
    pending_text: String,
    ended: bool,
}

impl Default for DecodedLineFeeder {
    fn default() -> Self {
        Self::new(EncodingOverride::Auto)
    }
}

impl DecodedLineFeeder {
    pub fn new(override_: EncodingOverride) -> Self {
        Self {
            decoder: RunDecoder::new(override_),
            pending_text: String::new(),
            ended: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        if self.ended || chunk.is_empty() {
            return Vec::new();
        }
        self.pending_text.push_str(&self.decoder.push(chunk));
        self.emit_complete()
    }

    pub fn flush(&mut self) -> Vec<String> {
        if self.ended {
            return Vec::new();
        }
        self.ended = true;
        self.pending_text.push_str(&self.decoder.flush());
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

    pub fn reset(&mut self) {
        self.pending_text.clear();
        self.decoder.reset();
        self.ended = false;
    }

    fn emit_complete(&mut self) -> Vec<String> {
        let Some(last_newline) = self.pending_text.rfind('\n') else {
            return Vec::new();
        };
        let after = self.pending_text.split_off(last_newline + 1);
        let complete = std::mem::replace(&mut self.pending_text, after);
        complete[..complete.len() - 1]
            .split('\n')
            .map(|line| strip_cr(line).to_owned())
            .collect()
    }
}

fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}
