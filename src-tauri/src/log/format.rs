use chrono::{DateTime, Local, LocalResult, NaiveDateTime, SecondsFormat, TimeZone, Timelike};

use crate::contracts::{LogLevel, LogLine};

const LEVELS: [(&str, LogLevel); 6] = [
    ("TRACE", LogLevel::Trace),
    ("DEBUG", LogLevel::Debug),
    ("INFO", LogLevel::Info),
    ("WARN", LogLevel::Warn),
    ("ERROR", LogLevel::Error),
    ("FATAL", LogLevel::Fatal),
];

pub fn parse_log_level(text: &str) -> LogLevel {
    let start = text.trim_start();
    for (word, level) in LEVELS {
        if start.starts_with(word) && boundary_after(start, word.len()) {
            return level;
        }
    }

    let mut found: Option<(usize, LogLevel)> = None;
    for (word, level) in LEVELS {
        for (index, _) in text.match_indices(word) {
            if boundary_before(text, index)
                && boundary_after(text, index + word.len())
                && found.is_none_or(|(previous, _)| index < previous)
            {
                found = Some((index, level));
            }
        }
    }
    found.map_or(LogLevel::Unknown, |(_, level)| level)
}

fn boundary_before(text: &str, index: usize) -> bool {
    index == 0 || !is_word(text.as_bytes()[index - 1])
}

fn boundary_after(text: &str, index: usize) -> bool {
    index == text.len() || !is_word(text.as_bytes()[index])
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

pub fn parse_timestamp(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b' ' | b'T')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = number(bytes, 0, 4)? as i32;
    let month = number(bytes, 2 + 3, 2)?;
    let day = number(bytes, 8, 2)?;
    let hour = number(bytes, 11, 2)?;
    let minute = number(bytes, 14, 2)?;
    let second = number(bytes, 17, 2)?;
    let mut end = 19;
    let mut millis = 0;
    if bytes
        .get(19)
        .is_some_and(|byte| matches!(byte, b'.' | b','))
    {
        let digits = bytes[20..]
            .iter()
            .take(3)
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return None;
        }
        let fraction = std::str::from_utf8(&bytes[20..20 + digits]).ok()?;
        millis = format!("{fraction:0<3}").parse::<u32>().ok()?;
        end = 20 + digits;
    }
    if end < bytes.len() && is_word(bytes[end]) {
        return None;
    }
    let local = match Local.with_ymd_and_hms(year, month, day, hour, minute, second) {
        LocalResult::Single(value) => value,
        LocalResult::Ambiguous(first, _) => first,
        LocalResult::None => return None,
    };
    local
        .with_nanosecond(millis * 1_000_000)
        .map(|value| value.timestamp_millis())
}

fn number(bytes: &[u8], start: usize, length: usize) -> Option<u32> {
    let slice = bytes.get(start..start + length)?;
    if !slice.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(slice).ok()?.parse().ok()
}

pub fn parse_iso_timestamp(text: &str) -> Option<i64> {
    if let Ok(value) = DateTime::parse_from_rfc3339(text) {
        return Some(value.timestamp_millis());
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|value| value.timestamp_millis())
}

pub fn timestamp_to_iso(timestamp: i64) -> String {
    DateTime::from_timestamp_millis(timestamp)
        .expect("supported log timestamp")
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn parse_line(text: &str, line_no: u64) -> LogLine {
    LogLine {
        line_no,
        text: text.to_owned(),
        level: parse_log_level(text),
        timestamp: parse_timestamp(text),
    }
}
