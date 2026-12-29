use chrono::{Local, TimeZone, Timelike};
use java_mgr::{
    contracts::LogLevel,
    log::format::{parse_line, parse_log_level, parse_timestamp, timestamp_to_iso},
};

fn local_ms(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    millis: u32,
) -> i64 {
    Local
        .with_ymd_and_hms(year, month, day, hour, minute, second)
        .single()
        .unwrap()
        .with_nanosecond(millis * 1_000_000)
        .unwrap()
        .timestamp_millis()
}

#[test]
fn level_prefers_uppercase_start_word_and_falls_back_to_anywhere() {
    assert_eq!(
        parse_log_level("2026-11-09 10:00:00.000 [ERROR] boom"),
        LogLevel::Error
    );
    assert_eq!(parse_log_level("  WARN  前导空白容忍"), LogLevel::Warn);
    assert_eq!(parse_log_level("INFO 直接开头"), LogLevel::Info);
    assert_eq!(
        parse_log_level("2026-11-09 10:00:00.000 some context ERROR then more"),
        LogLevel::Error
    );
}

#[test]
fn level_requires_word_boundaries_and_unknown_for_stack_lines() {
    assert_eq!(parse_log_level("error lowercase 不命中"), LogLevel::Unknown);
    assert_eq!(
        parse_log_level("2026-11-09 10:00:00.000 [INFO] ERRORS增多"),
        LogLevel::Info
    );
    assert_eq!(parse_log_level("WARNING"), LogLevel::Unknown);
    assert_eq!(
        parse_log_level("java.lang.RuntimeException: 余额不足"),
        LogLevel::Unknown
    );
    assert_eq!(
        parse_log_level("Caused by: java.io.IOException: timeout"),
        LogLevel::Unknown
    );
}

#[test]
fn timestamp_accepts_space_t_dot_comma_and_missing_millis() {
    assert_eq!(
        parse_timestamp("2026-11-09 10:00:00.123 [INFO] x"),
        Some(local_ms(2026, 11, 9, 10, 0, 0, 123))
    );
    assert_eq!(
        parse_timestamp("2026-11-09T10:00:00,456 [INFO] x"),
        Some(local_ms(2026, 11, 9, 10, 0, 0, 456))
    );
    assert_eq!(
        parse_timestamp("2026-11-09 10:00:00 [INFO] x"),
        Some(local_ms(2026, 11, 9, 10, 0, 0, 0))
    );
}

#[test]
fn timestamp_must_be_at_line_start_and_iso_output_has_millis() {
    assert_eq!(
        parse_timestamp("java.lang.RuntimeException: 2026-11-09 10:00:00.000"),
        None
    );
    assert_eq!(parse_timestamp("    at com.demo.Foo.bar(Foo.java:1)"), None);
    let millis = local_ms(2026, 11, 9, 10, 0, 5, 500);
    let iso = timestamp_to_iso(millis);
    assert!(iso.ends_with('Z'));
    assert!(iso.contains("2026-11-09T"));
    assert!(iso.contains(":05.500Z"));
}

#[test]
fn parse_line_combines_level_timestamp_and_line_number() {
    let line = parse_line(
        "2026-11-09 10:00:00.001 [INFO] 服务运行正常, 已处理 100 个请求",
        7,
    );
    assert_eq!(line.level, LogLevel::Info);
    assert_eq!(line.line_no, 7);
    assert_eq!(line.timestamp, Some(local_ms(2026, 11, 9, 10, 0, 0, 1)));

    let head = parse_line("2026-11-09 10:00:01.000 [ERROR] boom", 50);
    let continuation = parse_line("java.lang.RuntimeException: 余额不足", 51);
    assert_eq!(head.level, LogLevel::Error);
    assert!(head.timestamp.is_some());
    assert_eq!(continuation.level, LogLevel::Unknown);
    assert_eq!(continuation.timestamp, None);
}
