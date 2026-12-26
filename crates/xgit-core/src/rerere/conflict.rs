//! Conflict marker parsing and normalization, ported from upstream `rerere.c`.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;

use crate::number::leading_decimal;
use crate::oid::{HashKind, Hasher, Oid};
use crate::rerere::report;
use crate::{Error, Result};

const DEFAULT_CONFLICT_MARKER_SIZE: usize = 7;

fn is_c_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// Upstream `is_conflict_marker_line`: the marker character, or zero.
pub(crate) fn is_conflict_marker_line(line: &[u8], marker_size: usize) -> u8 {
    if line.len() < marker_size + 1 {
        return 0;
    }
    let first = line[0];
    if !matches!(first, b'=' | b'>' | b'<' | b'|') {
        return 0;
    }
    if line[1..marker_size].iter().any(|&byte| byte != first) {
        return 0;
    }
    if (first == b'<' || first == b'>') && line[marker_size] != b' ' {
        return 0;
    }
    if !is_c_space(line[marker_size]) {
        return 0;
    }
    first
}

/// The `conflict-marker-size` attribute, or the default when absent or invalid.
pub(crate) fn parse_marker_size(value: Option<&[u8]>, err: &mut dyn std::io::Write) -> usize {
    let Some(value) = value else { return DEFAULT_CONFLICT_MARKER_SIZE };
    let parsed = leading_decimal(value).filter(|&(number, used)| {
        used == value.len() && i32::try_from(number).is_ok()
    });
    let Some((number, _)) = parsed else {
        report::warning(err, &[b"invalid marker-size '", value, b"', expecting an integer"]);
        return DEFAULT_CONFLICT_MARKER_SIZE;
    };
    if number <= 0 || usize::try_from(number).is_err() {
        return DEFAULT_CONFLICT_MARKER_SIZE;
    }
    number as usize
}

/// Lines as `strbuf_getwholeline(..., '\n')` returns them: the delimiter stays, the last line
/// may lack one, and an empty file has no lines.
pub(crate) fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < data.len() {
        let end = data[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| start + offset + 1);
        lines.push(&data[start..end]);
        start = end;
    }
    lines
}

fn put_marker(out: &mut Vec<u8>, marker: u8, marker_size: usize) {
    out.extend(std::iter::repeat_n(marker, marker_size));
    out.push(b'\n');
}

fn handle_conflict(
    lines: &[&[u8]],
    at: &mut usize,
    marker_size: usize,
    out: &mut Vec<u8>,
    mut hash: Option<&mut Hasher>,
) -> i32 {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Hunk {
        Side1,
        Side2,
        Original,
    }
    let mut hunk = Hunk::Side1;
    let mut one = Vec::new();
    let mut two = Vec::new();
    let mut has_conflicts = -1i32;
    while *at < lines.len() {
        let line = lines[*at];
        *at += 1;
        let marker = is_conflict_marker_line(line, marker_size);
        if marker == b'<' {
            let mut conflict = Vec::new();
            if handle_conflict(lines, at, marker_size, &mut conflict, None) < 0 {
                break;
            }
            if hunk == Hunk::Side1 {
                one.extend_from_slice(&conflict);
            } else {
                two.extend_from_slice(&conflict);
            }
        } else if marker == b'|' {
            if hunk != Hunk::Side1 {
                break;
            }
            hunk = Hunk::Original;
        } else if marker == b'=' {
            if hunk != Hunk::Side1 && hunk != Hunk::Original {
                break;
            }
            hunk = Hunk::Side2;
        } else if marker == b'>' {
            if hunk != Hunk::Side2 {
                break;
            }
            if one > two {
                std::mem::swap(&mut one, &mut two);
            }
            has_conflicts = 1;
            put_marker(out, b'<', marker_size);
            out.extend_from_slice(&one);
            put_marker(out, b'=', marker_size);
            out.extend_from_slice(&two);
            put_marker(out, b'>', marker_size);
            if let Some(hasher) = hash.as_deref_mut() {
                hasher.update(&one);
                hasher.update(&[0]);
                hasher.update(&two);
                hasher.update(&[0]);
            }
            break;
        } else if hunk == Hunk::Side1 {
            one.extend_from_slice(line);
        } else if hunk == Hunk::Side2 {
            two.extend_from_slice(line);
        }
    }
    has_conflicts
}

/// Normalizes the conflicts of `data`, computes their id and returns the output bytes.
pub(crate) fn normalize(
    data: &[u8],
    marker_size: usize,
    hash_kind: Option<HashKind>,
) -> Result<(i32, Option<Oid>, Vec<u8>)> {
    let lines = split_lines(data);
    let mut hash = hash_kind.map(HashKind::hasher);
    let mut out = Vec::new();
    let mut at = 0usize;
    let mut has_conflicts = 0i32;
    while at < lines.len() {
        let line = lines[at];
        at += 1;
        if is_conflict_marker_line(line, marker_size) == b'<' {
            let mut conflict = Vec::new();
            has_conflicts = handle_conflict(&lines, &mut at, marker_size, &mut conflict, hash.as_mut());
            if has_conflicts < 0 {
                break;
            }
            out.extend_from_slice(&conflict);
        } else {
            out.extend_from_slice(line);
        }
    }
    let oid = match hash {
        Some(hasher) => Some(
            hasher
                .finish()
                .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?,
        ),
        None => None,
    };
    Ok((has_conflicts, oid, out))
}

/// Upstream `read_mmfile`: a whole file, with its own error lines.
pub(crate) fn read_mmfile(path: &Path, display: &[u8], err: &mut dyn std::io::Write) -> Option<Vec<u8>> {
    if let Err(error) = std::fs::metadata(path) {
        report::error_errno(err, &[b"Could not stat ", display], &error);
        return None;
    }
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) => {
            report::error_errno(err, &[b"Could not open ", display], &error);
            return None;
        }
    };
    let mut data = Vec::new();
    if let Err(error) = file.read_to_end(&mut data) {
        report::error_errno(err, &[b"Could not read ", display], &error);
        return None;
    }
    Some(data)
}

pub(crate) fn is_space(byte: u8) -> bool {
    is_c_space(byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_markers_match_upstream() {
        assert_eq!(is_conflict_marker_line(b"<<<<<<< HEAD\n", 7), b'<');
        assert_eq!(is_conflict_marker_line(b"<<<<<<<\n", 7), 0);
        assert_eq!(is_conflict_marker_line(b"=======\n", 7), b'=');
        assert_eq!(is_conflict_marker_line(b"||||||| base\n", 7), b'|');
        assert_eq!(is_conflict_marker_line(b">>>>>>> theirs\n", 7), b'>');
        assert_eq!(is_conflict_marker_line(b"<<<<<<<", 7), 0);
    }

    #[test]
    fn sides_are_sorted_for_the_id_and_the_preimage() {
        let first = b"a\n<<<<<<< HEAD\nz\n=======\na\n>>>>>>> other\nb\n";
        let (status, one, out) = normalize(first, 7, Some(HashKind::Sha1)).unwrap();
        assert_eq!(status, 1);
        assert_eq!(out, b"a\n<<<<<<<\na\n=======\nz\n>>>>>>>\nb\n".to_vec());
        let second = b"x\n<<<<<<< left\nz\n=======\na\n>>>>>>> right\n";
        let (_, two, _) = normalize(second, 7, Some(HashKind::Sha1)).unwrap();
        assert_eq!(one, two);
    }

    #[test]
    fn diff3_ancestor_is_dropped_and_bad_markers_fail() {
        let diff3 = b"<<<<<<< ours\nz\n||||||| base\nold\n=======\na\n>>>>>>> theirs\n";
        let (status, _, out) = normalize(diff3, 7, None).unwrap();
        assert_eq!(status, 1);
        assert_eq!(out, b"<<<<<<<\na\n=======\nz\n>>>>>>>\n".to_vec());
        let broken = b"<<<<<<< ours\nz\n";
        assert_eq!(normalize(broken, 7, None).unwrap().0, -1);
    }

    #[test]
    fn marker_size_warns_on_invalid_values() {
        let mut err = Vec::new();
        assert_eq!(parse_marker_size(Some(b"3"), &mut err), 3);
        assert_eq!(parse_marker_size(None, &mut err), 7);
        assert_eq!(parse_marker_size(Some(b"x"), &mut err), 7);
        assert_eq!(String::from_utf8(err).unwrap(), "warning: invalid marker-size 'x', expecting an integer\n");
    }
}
