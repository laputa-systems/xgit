use super::super::Failure;
use super::super::codec::{Input, be24, common_prefix, crc32, parse_names, put_varint, to_be24};

#[test]
fn parse_names_splits_lines() {
    assert_eq!(parse_names(b"line\n"), Ok(vec![b"line".to_vec()]));
    assert_eq!(parse_names(b"a\nb\nc\n"), Ok(vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]));
    assert_eq!(parse_names(b""), Ok(vec![]));
}

#[test]
fn parse_names_missing_newline() {
    assert_eq!(parse_names(b"line\nline2"), Err(Failure::Format));
}

#[test]
fn parse_names_drop_empty_string() {
    assert_eq!(parse_names(b"a\n\nb\n"), Ok(vec![b"a".to_vec(), b"b".to_vec()]));
}

#[test]
fn common_prefix_size() {
    for (a, b, want) in [("abcdef", "abc", 3), ("abc", "ab", 2), ("", "abc", 0), ("abc", "abd", 2), ("abc", "pqr", 0)] {
        assert_eq!(common_prefix(a.as_bytes(), b.as_bytes()), want, "{a} {b}");
    }
}

#[test]
fn put_get_be24() {
    assert_eq!(to_be24(0x11_2233), [0x11, 0x22, 0x33]);
    assert_eq!(be24([0x11, 0x22, 0x33]), 0x11_2233);
}

/// Upstream `u-reftable-record.c`.
#[test]
fn varint_roundtrip() {
    for value in [0, 1, 27, 127, 128, 257, 4096, 1 << 63, u64::MAX] {
        let mut bytes = Vec::new();
        put_varint(&mut bytes, value);
        assert!(bytes.len() <= 10);
        let mut input = Input(&bytes);
        assert_eq!(input.varint(), Ok(value));
        assert!(input.0.is_empty());
        for length in 0..bytes.len() {
            assert_eq!(Input(&bytes[..length]).varint(), Err(Failure::Format));
        }
    }
}

/// Upstream `u-reftable-record.c`.
#[test]
fn varint_overflow() {
    let bytes = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];
    assert_eq!(Input(&bytes).varint(), Err(Failure::Format));
}

#[test]
fn the_checksum_is_the_one_of_zlib() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
}
