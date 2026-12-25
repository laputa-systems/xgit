//! Charset names and re-encoding of mail metadata, as upstream `utf8.c` does it.

use crate::system::Iconv;

const UTF16_BE_BOM: &[u8] = &[0xfe, 0xff];
const UTF16_LE_BOM: &[u8] = &[0xff, 0xfe];
const UTF32_BE_BOM: &[u8] = &[0, 0, 0xfe, 0xff];

/// Whether the C library leaves out the byte order mark that UTF-16 and UTF-32 need. Upstream
/// `ICONV_OMITS_BOM`.
const OMITS_BOM: bool = cfg!(target_env = "musl");

/// Upstream `same_utf_encoding`: both names start with `utf`, optionally followed by a dash,
/// and the rest matches without regard to ASCII case.
fn same_utf_encoding(src: &[u8], dst: &[u8]) -> bool {
    fn tail(name: &[u8]) -> Option<&[u8]> {
        let (prefix, rest) = name.split_at_checked(3)?;
        prefix.eq_ignore_ascii_case(b"utf").then(|| rest.strip_prefix(b"-").unwrap_or(rest))
    }
    match (tail(src), tail(dst)) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

/// Upstream `is_encoding_utf8`: unset, or spelled any way that means UTF-8.
pub(super) fn is_encoding_utf8(name: &[u8]) -> bool {
    same_utf_encoding(b"utf-8", name)
}

/// Upstream `same_encoding`.
pub(super) fn same_encoding(src: &[u8], dst: &[u8]) -> bool {
    same_utf_encoding(src, dst) || src.eq_ignore_ascii_case(dst)
}

/// Upstream `fallback_encoding`, for systems that know fewer spellings.
fn official_name(name: &[u8]) -> &[u8] {
    if is_encoding_utf8(name) {
        b"UTF-8"
    } else if name.eq_ignore_ascii_case(b"latin-1") {
        b"ISO-8859-1"
    } else {
        name
    }
}

/// Upstream `reencode_string_len`: the text in `to`, or `None` when an encoding is unknown or
/// the text is not valid in `from`. Adds the byte order mark some output encodings need.
pub(super) fn reencode(text: &[u8], to: &[u8], from: &[u8]) -> Option<Vec<u8>> {
    let from = if same_utf_encoding(from, b"UTF-16LE-BOM") { b"UTF-16".as_slice() } else { from };
    let (mark, to): (&[u8], &[u8]) = if same_utf_encoding(to, b"UTF-16LE-BOM") {
        (UTF16_LE_BOM, b"UTF-16LE")
    } else if same_utf_encoding(to, b"UTF-16BE-BOM") || OMITS_BOM && same_utf_encoding(to, b"UTF-16") {
        (UTF16_BE_BOM, b"UTF-16BE")
    } else if OMITS_BOM && same_utf_encoding(to, b"UTF-32") {
        (UTF32_BE_BOM, b"UTF-32BE")
    } else {
        (b"", to)
    };
    let mut converter =
        Iconv::open(from, to).or_else(|| Iconv::open(official_name(from), official_name(to)))?;
    let converted = converter.convert(text)?;
    Some(if mark.is_empty() { converted } else { [mark, &converted].concat() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_spellings_are_the_same_encoding() {
        assert!(same_encoding(b"UTF-8", b"utf8"));
        assert!(same_encoding(b"utf-8", b"UTF-8"));
        assert!(same_encoding(b"latin-1", b"LATIN-1"));
        assert!(!same_encoding(b"UTF-8", b"ISO-8859-1"));
        assert!(!same_utf_encoding(b"ut", b"utf-8"));
    }

    #[test]
    fn reencoding_converts_between_charsets() {
        assert_eq!(reencode(b"caf\xe9", b"UTF-8", b"ISO-8859-1").unwrap(), "café".as_bytes());
        assert_eq!(reencode(b"plain", b"UTF-8", b"us-ascii").unwrap(), b"plain");
        assert!(reencode(b"\xff\xfe", b"UTF-8", b"UTF-8").is_none());
        assert!(reencode(b"text", b"no-such-charset", b"UTF-8").is_none());
    }

    #[test]
    fn latin1_alias_falls_back_to_iso_8859_1() {
        assert_eq!(official_name(b"latin-1"), b"ISO-8859-1");
        assert_eq!(official_name(b"utf8"), b"UTF-8");
        assert_eq!(official_name(b"EBCDIC-X"), b"EBCDIC-X");
    }
}
