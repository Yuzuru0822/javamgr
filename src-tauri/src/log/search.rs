use std::{
    collections::{BTreeMap, VecDeque},
    fs::File,
    io::{self, BufRead, BufReader},
    path::PathBuf,
    thread,
};

use crate::contracts::{LogLevel, LogMatch, SearchLevel, SearchResult};

use super::format::{parse_iso_timestamp, parse_log_level, parse_timestamp, timestamp_to_iso};

pub const DEFAULT_MAX_RESULTS: usize = 200;
pub const DEFAULT_MAX_SCAN_LINES: usize = 200_000;
const YIELD_EVERY_LINES: usize = 2_000;

#[derive(Debug, Clone, Default)]
pub struct SearchFileParams {
    pub keyword: Option<String>,
    pub level: Option<SearchLevel>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub max_results: Option<usize>,
    pub context_lines: usize,
    pub max_scan_lines: Option<usize>,
}

pub fn search_log_files(files: &[PathBuf], params: &SearchFileParams) -> io::Result<SearchResult> {
    let keyword = params
        .keyword
        .as_ref()
        .map(|value| value.trim().to_lowercase());
    let level = params.level.map(search_level);
    if keyword.is_none()
        && level.is_none()
        && params.start_time.is_none()
        && params.end_time.is_none()
    {
        return Ok(SearchResult {
            matches: Vec::new(),
            truncated: false,
        });
    }
    let start_time = parse_bound(params.start_time.as_deref(), "startTime")?;
    let end_time = parse_bound(params.end_time.as_deref(), "endTime")?;
    let max_results = params.max_results.unwrap_or(DEFAULT_MAX_RESULTS);
    let max_scan_lines = params.max_scan_lines.unwrap_or(DEFAULT_MAX_SCAN_LINES);

    let mut matches = BTreeMap::new();
    let mut hit_count = 0;
    let mut truncated = false;
    let mut line_no = 0_u64;
    let mut scanned = 0;
    let mut carried_timestamp = None;
    let mut before_ring: VecDeque<LogMatch> = VecDeque::new();
    let mut after_remaining = 0;

    'files: for file in files {
        let Ok(file) = File::open(file) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        loop {
            let mut bytes = Vec::new();
            match reader.read_until(b'\n', &mut bytes) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => break,
            }
            if scanned >= max_scan_lines {
                truncated = true;
                break 'files;
            }
            scanned += 1;
            line_no += 1;
            if bytes.last() == Some(&b'\n') {
                bytes.pop();
            }
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let own_timestamp = parse_timestamp(&text);
            if own_timestamp.is_some() {
                carried_timestamp = own_timestamp;
            }
            let effective_timestamp = own_timestamp.or(carried_timestamp);
            let is_match = test_line(
                &text,
                keyword.as_deref(),
                level,
                start_time,
                end_time,
                effective_timestamp,
            );
            if is_match {
                if hit_count >= max_results {
                    truncated = true;
                    break 'files;
                }
                hit_count += 1;
                record(&mut matches, entry(line_no, &text, own_timestamp));
                if params.context_lines > 0 {
                    for context in &before_ring {
                        record(&mut matches, context.clone());
                    }
                    after_remaining = params.context_lines;
                }
            } else if after_remaining > 0 {
                record(&mut matches, entry(line_no, &text, own_timestamp));
                after_remaining -= 1;
            }

            if params.context_lines > 0 {
                before_ring.push_back(entry(line_no, &text, own_timestamp));
                if before_ring.len() > params.context_lines {
                    before_ring.pop_front();
                }
            }
            if scanned % YIELD_EVERY_LINES == 0 {
                thread::yield_now();
            }
        }
    }

    Ok(SearchResult {
        matches: matches.into_values().collect(),
        truncated,
    })
}

fn parse_bound(value: Option<&str>, name: &str) -> io::Result<Option<i64>> {
    value
        .map(|value| {
            parse_iso_timestamp(value).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{name} 不是合法 ISO 时间：{value}"),
                )
            })
        })
        .transpose()
}

fn search_level(level: SearchLevel) -> LogLevel {
    match level {
        SearchLevel::Trace => LogLevel::Trace,
        SearchLevel::Debug => LogLevel::Debug,
        SearchLevel::Info => LogLevel::Info,
        SearchLevel::Warn => LogLevel::Warn,
        SearchLevel::Error => LogLevel::Error,
        SearchLevel::Fatal => LogLevel::Fatal,
    }
}

fn test_line(
    text: &str,
    keyword: Option<&str>,
    level: Option<LogLevel>,
    start_time: Option<i64>,
    end_time: Option<i64>,
    effective_timestamp: Option<i64>,
) -> bool {
    if keyword.is_some_and(|keyword| !text.to_lowercase().contains(keyword)) {
        return false;
    }
    if level.is_some_and(|level| parse_log_level(text) != level) {
        return false;
    }
    if start_time.is_some() || end_time.is_some() {
        let Some(timestamp) = effective_timestamp else {
            return false;
        };
        if start_time.is_some_and(|start| timestamp < start)
            || end_time.is_some_and(|end| timestamp > end)
        {
            return false;
        }
    }
    true
}

fn entry(line_no: u64, text: &str, timestamp: Option<i64>) -> LogMatch {
    LogMatch {
        line_no,
        text: text.to_owned(),
        timestamp: timestamp.map(timestamp_to_iso),
    }
}

fn record(matches: &mut BTreeMap<u64, LogMatch>, entry: LogMatch) {
    matches.entry(entry.line_no).or_insert(entry);
}
