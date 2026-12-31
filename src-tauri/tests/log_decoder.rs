use java_mgr::{
    contracts::EncodingOverride,
    log::decoder::{DecodedLineFeeder, LockedEncoding, ProcessDecoder, RunDecoder, StreamKind},
};

const BANNER: &[u8] =
    b"2026-11-09 10:00:00.001 [INFO] Loggy v1.0 starting: mode=gbk, pid=1234, charset=GBK\n";
const BANNER_TEXT: &str =
    "2026-11-09 10:00:00.001 [INFO] Loggy v1.0 starting: mode=gbk, pid=1234, charset=GBK\n";
const CN_TEXT: &str = "2026-11-09 10:00:00.002 [INFO] 服务运行正常, 已处理 100 个请求\n";
const CN_GBK: &[u8] = &[
    0x32, 0x30, 0x32, 0x36, 0x2d, 0x31, 0x31, 0x2d, 0x30, 0x39, 0x20, 0x31, 0x30, 0x3a, 0x30, 0x30,
    0x3a, 0x30, 0x30, 0x2e, 0x30, 0x30, 0x32, 0x20, 0x5b, 0x49, 0x4e, 0x46, 0x4f, 0x5d, 0x20, 0xb7,
    0xfe, 0xce, 0xf1, 0xd4, 0xcb, 0xd0, 0xd0, 0xd5, 0xfd, 0xb3, 0xa3, 0x2c, 0x20, 0xd2, 0xd1, 0xb4,
    0xa6, 0xc0, 0xed, 0x20, 0x31, 0x30, 0x30, 0x20, 0xb8, 0xf6, 0xc7, 0xeb, 0xc7, 0xf3, 0x0a,
];
const CN_FIRST_GBK: &[u8] = &[0xd6, 0xd0, 0xce, 0xc4, 0xca, 0xd7, 0xd0, 0xd0, 0x0a];
const CN_SPLIT_GBK: &[u8] = &[
    0xd6, 0xd0, 0xce, 0xc4, 0xcb, 0xab, 0xd7, 0xd6, 0xbd, 0xda, 0xcb, 0xba, 0xc1, 0xd1, 0xd0, 0xf8,
    0xd0, 0xd0, 0x0a,
];
const SERVICE_GBK: &[u8] = &[
    0xb7, 0xfe, 0xce, 0xf1, 0xd4, 0xcb, 0xd0, 0xd0, 0xd5, 0xfd, 0xb3, 0xa3, 0x0a,
];

fn utf16le(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

#[test]
fn utf8_bom_is_stripped_and_locks_utf8() {
    let mut decoder = RunDecoder::default();
    let mut bytes = vec![0xef, 0xbb, 0xbf];
    bytes.extend_from_slice("hello 中文\n".as_bytes());
    assert_eq!(decoder.push(&bytes), "hello 中文\n");
    assert_eq!(decoder.get_encoding(), Some(LockedEncoding::Utf8));
}

#[test]
fn utf16le_bom_and_split_bom_are_decoded() {
    let mut whole = RunDecoder::default();
    let mut bytes = vec![0xff, 0xfe];
    bytes.extend(utf16le("服务 ok\n"));
    assert_eq!(whole.push(&bytes), "服务 ok\n");
    assert_eq!(whole.get_encoding(), Some(LockedEncoding::Utf16Le));

    let mut split = RunDecoder::default();
    assert_eq!(split.push(&[0xff]), "");
    let mut rest = vec![0xfe];
    rest.extend(utf16le("ab\n"));
    assert_eq!(split.push(&rest), "ab\n");
    assert_eq!(split.get_encoding(), Some(LockedEncoding::Utf16Le));
}

#[test]
fn ascii_passthrough_does_not_lock_before_gbk_or_utf8() {
    let mut gbk = RunDecoder::default();
    assert_eq!(gbk.push(BANNER), BANNER_TEXT);
    assert!(!gbk.is_locked());
    assert_eq!(gbk.push(CN_GBK), CN_TEXT);
    assert_eq!(gbk.get_encoding(), Some(LockedEncoding::Gbk));
    assert_eq!(gbk.push(b"ASCII after lock\n"), "ASCII after lock\n");
    assert_eq!(gbk.get_encoding(), Some(LockedEncoding::Gbk));

    let mut utf8 = RunDecoder::default();
    assert_eq!(utf8.push(BANNER), BANNER_TEXT);
    assert!(!utf8.is_locked());
    assert_eq!(utf8.push(CN_TEXT.as_bytes()), CN_TEXT);
    assert_eq!(utf8.get_encoding(), Some(LockedEncoding::Utf8));
}

#[test]
fn detection_waits_for_complete_non_ascii_line() {
    let full = [
        b"2026-11-09 10:00:00.002 [INFO] ".as_slice(),
        &SERVICE_GBK[..SERVICE_GBK.len() - 1],
        &[0x0a],
    ]
    .concat();
    let cut = full.len() - 5;
    let mut decoder = RunDecoder::default();
    assert_eq!(
        decoder.push(&full[..cut]),
        "2026-11-09 10:00:00.002 [INFO] "
    );
    assert!(!decoder.is_locked());
    assert_eq!(decoder.push(&full[cut..]), "服务运行正常\n");
    assert_eq!(decoder.get_encoding(), Some(LockedEncoding::Gbk));
}

#[test]
fn detection_preserves_bytes_after_the_first_complete_non_ascii_line() {
    let mut decoder = RunDecoder::default();
    let bytes = [CN_GBK, b"next-line\n"].concat();
    assert_eq!(decoder.push(&bytes), format!("{CN_TEXT}next-line\n"));
}

#[test]
fn locked_utf8_and_gbk_decode_split_multibyte_characters() {
    let mut utf8 = RunDecoder::default();
    assert_eq!(utf8.push("x 中文\n".as_bytes()), "x 中文\n");
    let bytes = "缓冲区使用率 88%\n".as_bytes();
    let cut = bytes.iter().position(|byte| *byte == 0xe7).unwrap() + 1;
    let first = utf8.push(&bytes[..cut]);
    let second = utf8.push(&bytes[cut..]);
    assert_eq!(format!("{first}{second}"), "缓冲区使用率 88%\n");

    let mut gbk = RunDecoder::default();
    assert_eq!(gbk.push(CN_FIRST_GBK), "中文首行\n");
    let first = gbk.push(&CN_SPLIT_GBK[..3]);
    let second = gbk.push(&CN_SPLIT_GBK[3..]);
    assert_eq!(format!("{first}{second}"), "中文双字节撕裂续行\n");
}

#[test]
fn flush_forces_unterminated_detection_and_is_idempotent() {
    let mut decoder = RunDecoder::default();
    assert_eq!(decoder.push(BANNER), BANNER_TEXT);
    assert_eq!(
        decoder.push(&CN_GBK[..CN_GBK.len() - 1]),
        "2026-11-09 10:00:00.002 [INFO] "
    );
    let tail = decoder.flush();
    assert!(tail.contains("服务运行正常"));
    assert_eq!(decoder.get_encoding(), Some(LockedEncoding::Gbk));
    assert_eq!(decoder.flush(), "");
}

#[test]
fn overrides_skip_detection_and_reset_preserves_override() {
    let mut gbk = RunDecoder::new(EncodingOverride::Gbk);
    assert_eq!(gbk.get_encoding(), Some(LockedEncoding::Gbk));
    assert_eq!(gbk.push(SERVICE_GBK), "服务运行正常\n");

    let mut utf8 = RunDecoder::new(EncodingOverride::Utf8);
    let decoded = utf8.push(SERVICE_GBK);
    assert!(!decoded.is_empty());
    assert!(!decoded.contains("服务运行正常"));

    gbk.reset();
    assert_eq!(gbk.get_encoding(), Some(LockedEncoding::Gbk));
    assert_eq!(gbk.push(BANNER), BANNER_TEXT);
    assert!(gbk.is_locked());
}

#[test]
fn feeder_splits_crlf_buffers_partial_lines_and_flushes_once() {
    let mut feeder = DecodedLineFeeder::default();
    assert_eq!(feeder.push(b"line1\r\nline2\n"), ["line1", "line2"]);
    assert!(feeder.push(b"partial-without").is_empty());
    assert_eq!(
        feeder.push(b"-newline\nline4\n"),
        ["partial-without-newline", "line4"]
    );
    assert!(feeder.push(b"tail").is_empty());
    assert_eq!(feeder.flush(), ["tail"]);
    assert!(feeder.flush().is_empty());
}

#[test]
fn feeder_decodes_gbk_and_reset_drops_old_partial_line() {
    let mut feeder = DecodedLineFeeder::default();
    assert_eq!(feeder.push(BANNER), [BANNER_TEXT.trim_end()]);
    assert_eq!(
        feeder.push(CN_GBK),
        ["2026-11-09 10:00:00.002 [INFO] 服务运行正常, 已处理 100 个请求"]
    );
    assert!(feeder
        .push(&CN_SPLIT_GBK[..CN_SPLIT_GBK.len() - 1])
        .is_empty());
    assert_eq!(feeder.flush(), ["中文双字节撕裂续行"]);

    let mut reset = DecodedLineFeeder::default();
    assert!(reset.push(b"old-partial").is_empty());
    reset.reset();
    assert_eq!(reset.push(b"new\n"), ["new"]);
    assert!(reset.flush().is_empty());
}

#[test]
fn flush_drains_short_bom_probe_buffers_without_dropping_bytes() {
    let mut ascii = RunDecoder::default();
    assert_eq!(ascii.push(b"A"), "");
    assert_eq!(ascii.flush(), "A");
    assert!(!ascii.is_locked());
    assert_eq!(ascii.flush(), "");

    for bytes in [&[0xef][..], &[0xef, 0xbb][..]] {
        let mut decoder = RunDecoder::default();
        assert_eq!(decoder.push(bytes), "");
        assert_eq!(decoder.flush(), "�");
        assert_eq!(decoder.flush(), "");
    }
}

#[test]
fn forced_decision_keeps_short_gbk_instead_of_trimming_every_high_byte() {
    let mut decoder = RunDecoder::default();
    assert_eq!(decoder.push(&[0xb7, 0xfe]), "");
    assert_eq!(decoder.flush(), "服");
    assert_eq!(decoder.get_encoding(), Some(LockedEncoding::Gbk));
}

#[test]
fn forced_decision_clips_long_utf8_window_at_a_character_boundary() {
    let text = "中".repeat(1_500);
    let mut decoder = RunDecoder::default();
    assert_eq!(decoder.push(text.as_bytes()), text);
    assert_eq!(decoder.get_encoding(), Some(LockedEncoding::Utf8));
    assert_eq!(decoder.flush(), "");
}

#[test]
fn feeder_flush_splits_decoder_tail_into_complete_lines_before_residual() {
    let mut newline = DecodedLineFeeder::default();
    assert!(newline.push(b"\n").is_empty());
    assert_eq!(newline.flush(), [""]);
    assert!(newline.flush().is_empty());
    assert!(newline.push(b"ignored after flush\n").is_empty());

    let mut short_bom_probe = DecodedLineFeeder::default();
    assert!(short_bom_probe.push(b"A").is_empty());
    assert_eq!(short_bom_probe.flush(), ["A"]);
    assert!(short_bom_probe.flush().is_empty());
}

#[test]
fn process_decoder_keeps_unlocked_non_ascii_tails_on_the_original_stream() {
    let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
    assert!(decoder
        .push(StreamKind::Stdout, "中文".as_bytes())
        .is_empty());
    assert_eq!(
        decoder.push(StreamKind::Stderr, "错误\n".as_bytes()),
        ["错误"]
    );
    assert_eq!(
        decoder.push(StreamKind::Stdout, "完成\n".as_bytes()),
        ["中文完成"]
    );
    assert!(decoder.flush().is_empty());
}

#[test]
fn process_decoder_keeps_locked_multibyte_fragments_on_the_original_stream() {
    for override_ in [EncodingOverride::Utf8, EncodingOverride::Gbk] {
        let encode = |text: &str| match override_ {
            EncodingOverride::Gbk => encoding_rs::GBK.encode(text).0.into_owned(),
            _ => text.as_bytes().to_vec(),
        };
        let mut decoder = ProcessDecoder::new(override_);
        let stdout = encode("服务\n");
        assert!(decoder.push(StreamKind::Stdout, &stdout[..1]).is_empty());
        assert_eq!(
            decoder.push(StreamKind::Stderr, &encode("错误\n")),
            ["错误"]
        );
        assert_eq!(decoder.push(StreamKind::Stdout, &stdout[1..]), ["服务"]);
        assert!(decoder.flush().is_empty());
    }

    let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
    let lock = [vec![0xff, 0xfe], utf16le("lock\n")].concat();
    assert_eq!(decoder.push(StreamKind::Stdout, &lock), ["lock"]);
    let stdout = utf16le("服务\n");
    assert!(decoder.push(StreamKind::Stdout, &stdout[..1]).is_empty());
    assert_eq!(
        decoder.push(StreamKind::Stderr, &utf16le("错误\n")),
        ["错误"]
    );
    assert_eq!(decoder.push(StreamKind::Stdout, &stdout[1..]), ["服务"]);
    assert!(decoder.flush().is_empty());
}

#[test]
fn process_decoder_keeps_split_bom_bytes_on_the_original_stream() {
    let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
    assert!(decoder.push(StreamKind::Stdout, &[0xef]).is_empty());
    assert_eq!(decoder.push(StreamKind::Stderr, b"error\n"), ["error"]);
    let rest = [&[0xbb, 0xbf][..], "中文\n".as_bytes()].concat();
    assert_eq!(decoder.push(StreamKind::Stdout, &rest), ["中文"]);
    assert!(decoder.flush().is_empty());
}

#[test]
fn process_decoder_flushes_unlocked_stream_tails_once_and_reset_drops_them() {
    let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
    assert!(decoder
        .push(StreamKind::Stdout, "中文".as_bytes())
        .is_empty());
    assert!(decoder
        .push(StreamKind::Stderr, "错误".as_bytes())
        .is_empty());
    assert_eq!(decoder.flush(), ["中文", "错误"]);
    assert!(decoder.flush().is_empty());
    assert!(decoder.push(StreamKind::Stdout, b"ignored\n").is_empty());
    assert!(decoder.push(StreamKind::Stderr, b"ignored\n").is_empty());
    decoder.reset();
    assert_eq!(decoder.push(StreamKind::Stderr, b"fresh\n"), ["fresh"]);
    assert!(decoder.flush().is_empty());
}

#[test]
fn process_decoder_uses_first_decisive_lock_in_both_stream_orders() {
    let gbk_lock = encoding_rs::GBK.encode("中文\n").0.into_owned();
    let gbk_probe = encoding_rs::GBK.encode("服务\r\n").0.into_owned();
    let utf8_probe = "服务\r\n".as_bytes().to_vec();
    let cases = [
        (
            gbk_lock,
            utf8_probe.clone(),
            encoding_rs::GBK.decode(&utf8_probe).0.trim_end().to_owned(),
        ),
        (
            "中文\n".as_bytes().to_vec(),
            gbk_probe.clone(),
            String::from_utf8_lossy(&gbk_probe).trim_end().to_owned(),
        ),
        (
            [vec![0xff, 0xfe], utf16le("中文\n")].concat(),
            utf16le("服务\r\n"),
            "服务".to_owned(),
        ),
    ];
    for (first, second) in [
        (StreamKind::Stdout, StreamKind::Stderr),
        (StreamKind::Stderr, StreamKind::Stdout),
    ] {
        for (lock, probe, expected) in &cases {
            let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
            assert_eq!(decoder.push(second, b"ASCII first\n"), ["ASCII first"]);
            assert_eq!(decoder.push(first, lock), ["中文"]);
            assert_eq!(decoder.push(second, probe), [expected.as_str()]);
            assert!(decoder.flush().is_empty());
        }
    }
}

#[test]
fn process_decoder_adopts_shared_lock_without_losing_other_stream_pending_bytes() {
    for (first, second) in [
        (StreamKind::Stdout, StreamKind::Stderr),
        (StreamKind::Stderr, StreamKind::Stdout),
    ] {
        for gbk in [false, true] {
            let encode = |text: &str| {
                if gbk {
                    encoding_rs::GBK.encode(text).0.into_owned()
                } else {
                    text.as_bytes().to_vec()
                }
            };
            let pending = encode("服务");
            for cut in 1..=pending.len() {
                let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
                assert!(decoder.push(first, &pending[..cut]).is_empty());
                assert_eq!(decoder.push(second, &encode("中文\n")), ["中文"]);
                let rest = [&pending[cut..], b"\r\n"].concat();
                assert_eq!(decoder.push(first, &rest), ["服务"]);
                assert!(decoder.flush().is_empty());
            }
        }

        let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
        assert!(decoder.push(first, &[0xff]).is_empty());
        let lock = [vec![0xff, 0xfe], utf16le("中文\n")].concat();
        assert_eq!(decoder.push(second, &lock), ["中文"]);
        let rest = [vec![0xfe], utf16le("服务\r\n")].concat();
        assert_eq!(decoder.push(first, &rest), ["服务"]);
        assert!(decoder.flush().is_empty());
    }
}

#[test]
fn process_decoder_keeps_every_locked_multibyte_split_independent() {
    for encoding in [
        LockedEncoding::Utf8,
        LockedEncoding::Gbk,
        LockedEncoding::Utf16Le,
    ] {
        let encode = |text: &str| match encoding {
            LockedEncoding::Utf8 => text.as_bytes().to_vec(),
            LockedEncoding::Gbk => encoding_rs::GBK.encode(text).0.into_owned(),
            LockedEncoding::Utf16Le => utf16le(text),
        };
        let mut lock = encode("中文\n");
        if encoding == LockedEncoding::Utf16Le {
            lock.splice(..0, [0xff, 0xfe]);
        }
        let pending = encode("服务\r\n");
        for (first, second) in [
            (StreamKind::Stdout, StreamKind::Stderr),
            (StreamKind::Stderr, StreamKind::Stdout),
        ] {
            for cut in 1..pending.len() {
                let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
                assert_eq!(decoder.push(first, &lock), ["中文"]);
                assert!(decoder.push(first, &pending[..cut]).is_empty());
                assert_eq!(decoder.push(second, &encode("错误\r\n")), ["错误"]);
                assert_eq!(decoder.push(first, &pending[cut..]), ["服务"]);
                assert!(decoder.flush().is_empty());
            }
        }

        let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
        assert_eq!(decoder.push(StreamKind::Stdout, &lock), ["中文"]);
        assert!(decoder.push(StreamKind::Stdout, &pending[..1]).is_empty());
        assert!(decoder.push(StreamKind::Stderr, &pending[..1]).is_empty());
        assert_eq!(decoder.flush(), ["�", "�"]);
        assert!(decoder.flush().is_empty());
    }
}

#[test]
fn process_decoder_flush_adopts_shared_lock_for_unterminated_other_stream() {
    for (first, second) in [
        (StreamKind::Stdout, StreamKind::Stderr),
        (StreamKind::Stderr, StreamKind::Stdout),
    ] {
        for gbk in [false, true] {
            let pending = if gbk {
                encoding_rs::GBK.encode("服务").0.into_owned()
            } else {
                "服务".as_bytes().to_vec()
            };
            let lock = if gbk {
                "中文\n".as_bytes().to_vec()
            } else {
                encoding_rs::GBK.encode("中文\n").0.into_owned()
            };
            let expected = if gbk {
                String::from_utf8_lossy(&pending).into_owned()
            } else {
                encoding_rs::GBK.decode(&pending).0.into_owned()
            };
            let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
            assert!(decoder.push(first, &pending).is_empty());
            assert_eq!(decoder.push(second, &lock), ["中文"]);
            assert_eq!(decoder.flush(), [expected]);
            assert!(decoder.flush().is_empty());
        }
    }
}

#[test]
fn process_decoder_reset_clears_both_bom_probes_and_incremental_decoders() {
    let mut decoder = ProcessDecoder::new(EncodingOverride::Auto);
    assert!(decoder.push(StreamKind::Stdout, &[0xef]).is_empty());
    assert!(decoder.push(StreamKind::Stderr, &[0xff]).is_empty());
    decoder.reset();
    assert_eq!(
        decoder.push(StreamKind::Stdout, b"fresh out\n"),
        ["fresh out"]
    );
    assert_eq!(
        decoder.push(StreamKind::Stderr, b"fresh err\n"),
        ["fresh err"]
    );

    for override_ in [
        EncodingOverride::Auto,
        EncodingOverride::Utf8,
        EncodingOverride::Gbk,
    ] {
        let mut decoder = ProcessDecoder::new(override_);
        let fragment = match override_ {
            EncodingOverride::Auto => {
                let lock = [vec![0xff, 0xfe], utf16le("中文\n")].concat();
                assert_eq!(decoder.push(StreamKind::Stderr, &lock), ["中文"]);
                utf16le("服务")
            }
            EncodingOverride::Utf8 => "服务".as_bytes().to_vec(),
            EncodingOverride::Gbk => encoding_rs::GBK.encode("服务").0.into_owned(),
        };
        assert!(decoder.push(StreamKind::Stdout, &fragment[..1]).is_empty());
        assert!(decoder.push(StreamKind::Stderr, &fragment[..1]).is_empty());
        decoder.reset();
        assert_eq!(
            decoder.push(StreamKind::Stdout, b"fresh out\n"),
            ["fresh out"]
        );
        assert_eq!(
            decoder.push(StreamKind::Stderr, b"fresh err\n"),
            ["fresh err"]
        );
        assert!(decoder.flush().is_empty());
    }
}
