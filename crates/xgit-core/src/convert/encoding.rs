//! `working-tree-encoding`: files in an encoding other than the UTF-8 of their blobs.
//!
//! Ported from upstream `convert.c` and `utf8.c`.

use crate::error::message;
use crate::index::Storage;
use crate::odb::Notices;
use crate::system::Iconv;
use crate::{Error, Result};

const UTF16_BE_BOM: &[u8] = &[0xfe, 0xff];
const UTF16_LE_BOM: &[u8] = &[0xff, 0xfe];
const UTF32_BE_BOM: &[u8] = &[0, 0, 0xfe, 0xff];
const UTF32_LE_BOM: &[u8] = &[0xff, 0xfe, 0, 0];

/// Whether the C library leaves out the byte order mark that UTF-16 and UTF-32 need. Upstream
/// `ICONV_OMITS_BOM`.
const OMITS_BOM: bool = cfg!(target_env = "musl");

/// Whether the encoding is UTF-8. Upstream `is_encoding_utf8`.
pub fn is_utf8(name: &[u8]) -> bool {
    is_utf(name, "8")
}

/// Whether the name is `UTF` and `kind`, with or without a dash. Upstream `same_utf_encoding`.
fn is_utf(name: &[u8], kind: &str) -> bool {
    utf_kind(name).is_some_and(|found| found.eq_ignore_ascii_case(kind.as_bytes()))
}

fn utf_kind(name: &[u8]) -> Option<&[u8]> {
    let (prefix, kind) = name.split_at_checked(3)?;
    prefix.eq_ignore_ascii_case(b"utf").then(|| kind.strip_prefix(b"-").unwrap_or(kind))
}

/// Upstream `encode_to_git`.
pub fn to_git(
    path: &[u8],
    data: Vec<u8>,
    encoding: &[u8],
    storage: Storage,
    checked: &[u8],
    notices: &Notices,
) -> Result<Vec<u8>> {
    if data.is_empty() {
        return Ok(data);
    }
    let encoded = validate(path, encoding, &data, notices).and_then(|()| {
        reencode(&data, encoding, b"UTF-8").ok_or_else(|| {
            message([&"failed to encode '" as _, &path as _, &"' from " as _, &encoding as _, &" to UTF-8" as _])
        })
    });
    match encoded {
        Ok(encoded) => {
            if storage == Storage::Write && is_listed(encoding, checked) {
                let back = reencode(&encoded, b"UTF-8", encoding);
                if crate::trace::TRACE.want() {
                    let line = message([
                        &"Checking roundtrip encoding for " as _,
                        &encoding as _,
                        &"..." as _,
                    ]);
                    crate::trace::TRACE.printf(&line);
                }
                if back.as_ref() != Some(&data) {
                    return Err(Error::Fatal(message([
                        &"encoding '" as _,
                        &path as _,
                        &"' from " as _,
                        &encoding as _,
                        &" to UTF-8 and back is not the same" as _,
                    ])));
                }
            }
            Ok(encoded)
        }
        Err(problem) if storage == Storage::Write => Err(Error::Fatal(problem)),
        Err(problem) => {
            notices.error(problem);
            Ok(data)
        }
    }
}

/// Upstream `encode_to_worktree`.
pub fn to_worktree(path: &[u8], data: Vec<u8>, encoding: &[u8], notices: &Notices) -> Vec<u8> {
    if data.is_empty() {
        return data;
    }
    reencode(&data, b"UTF-8", encoding).unwrap_or_else(|| {
        notices.error(message([
            &"failed to encode '" as _,
            &path as _,
            &"' from UTF-8 to " as _,
            &encoding as _,
        ]));
        data
    })
}

/// Checks the byte order mark and returns what is wrong with it, after a hint. Upstream
/// `validate_encoding`.
fn validate(path: &[u8], encoding: &[u8], data: &[u8], notices: &Notices) -> Result<(), Vec<u8>> {
    let is = |kind| is_utf(encoding, kind);
    let has = |marks: [&[u8]; 2]| marks.iter().any(|mark| data.starts_with(mark));
    let has_utf16 = has([UTF16_BE_BOM, UTF16_LE_BOM]);
    let has_utf32 = has([UTF32_BE_BOM, UTF32_LE_BOM]);
    let is_prohibited = (is("16BE") || is("16LE")) && has_utf16 || (is("32BE") || is("32LE")) && has_utf32;
    let is_missing = is("16") && !has_utf16 || is("32") && !has_utf32;
    let kind = utf_kind(encoding).unwrap_or_default();
    let rule = if is_prohibited {
        notices.hint(message([
            &"The file '" as _,
            &path as _,
            &"' contains a byte order mark (BOM). Please use UTF-" as _,
            &&kind[..2] as _,
            &" as working-tree-encoding." as _,
        ]));
        "prohibited"
    } else if is_missing {
        notices.hint(message([
            &"The file '" as _,
            &path as _,
            &"' is missing a byte order mark (BOM). Please use UTF-" as _,
            &kind as _,
            &"BE or UTF-" as _,
            &kind as _,
            &"LE (depending on the byte order) as working-tree-encoding." as _,
        ]));
        "required"
    } else {
        return Ok(());
    };
    Err(message([
        &format!("BOM is {rule} in '") as _,
        &path as _,
        &"' if encoded as " as _,
        &encoding as _,
    ]))
}

/// Whether the list, separated by commas and spaces, names the encoding. Only the first place
/// where the name occurs counts, even inside a longer name. Upstream `check_roundtrip`.
fn is_listed(encoding: &[u8], list: &[u8]) -> bool {
    let is_separator = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b',');
    let found = list.windows(encoding.len()).position(|window| window.eq_ignore_ascii_case(encoding));
    found.is_some_and(|start| {
        list[..start].last().is_none_or(is_separator) && list[start + encoding.len()..].first().is_none_or(is_separator)
    })
}

/// `None` if an encoding is unknown or the text is not valid in it. Upstream `reencode_string_len`.
fn reencode(text: &[u8], from: &[u8], to: &[u8]) -> Option<Vec<u8>> {
    let from = if is_utf(from, "16LE-BOM") { b"UTF-16" } else { from };
    let (mark, to): (&[u8], &[u8]) = if is_utf(to, "16LE-BOM") {
        (UTF16_LE_BOM, b"UTF-16LE")
    } else if is_utf(to, "16BE-BOM") || OMITS_BOM && is_utf(to, "16") {
        (UTF16_BE_BOM, b"UTF-16BE")
    } else if OMITS_BOM && is_utf(to, "32") {
        (UTF32_BE_BOM, b"UTF-32BE")
    } else {
        (b"", to)
    };
    let mut converter = Iconv::open(from, to).or_else(|| Iconv::open(official_name(from), official_name(to)))?;
    let text = converter.convert(text)?;
    Some(if mark.is_empty() { text } else { [mark, &text].concat() })
}

/// Upstream `fallback_encoding`, for systems that know fewer spellings.
fn official_name(name: &[u8]) -> &[u8] {
    if is_utf8(name) {
        b"UTF-8"
    } else if name.eq_ignore_ascii_case(b"latin-1") {
        b"ISO-8859-1"
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_occurrence_in_the_round_trip_list_counts() {
        assert!(is_listed(b"utf-16", b"UTF-16, ASCII"));
        assert!(is_listed(b"ASCII", b"UTF-16,ASCII"));
        assert!(!is_listed(b"UTF-16", b"UTF-16LE UTF-16"));
        assert!(!is_listed(b"SHIFT-JIS", b""));
    }

    #[test]
    fn utf_names_may_leave_out_the_dash() {
        assert!(is_utf8(b"utf8") && is_utf8(b"UTF-8"));
        assert!(!is_utf8(b"UTF--8") && !is_utf8(b"ut") && !is_utf8("ä8".as_bytes()));
    }
}
