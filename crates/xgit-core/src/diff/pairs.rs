//! Queueing file pairs read in the NUL-terminated raw diff format, ported from
//! `builtin/diff-pairs.c` and the queue helpers in `diff.c`.

use crate::oid::{HashKind, Oid};
use crate::tree::Mode;
use crate::{Error, Result};

use super::{
    FilePair, FileSpec, Ignores, Options, MAX_SCORE, STATUS_COPIED,
};

const S_IFMT: u16 = 0o170_000;
const S_IFDIR: u16 = 0o040_000;
const S_IFGITLINK: u16 = 0o160_000;

/// One raw metadata line, without its leading `:` or terminator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
    pub mode_a: u16,
    pub mode_b: u16,
    pub oid_a: Oid,
    pub oid_b: Oid,
    /// The status letter, or zero when the line ends after the second id.
    pub status: u8,
    /// The bytes after the status letter, where a rename or copy score is read.
    pub rest: Vec<u8>,
}

fn parse_mode(line: &[u8], at: &mut usize) -> Result<u16> {
    let start = *at;
    let Some(&first) = line.get(start) else {
        return Err(mode_error(line, start));
    };
    if first == b' ' {
        return Err(mode_error(line, start));
    }
    let mut mode: u32 = 0;
    let mut index = start;
    loop {
        let Some(&byte) = line.get(index) else { return Err(mode_error(line, start)) };
        index += 1;
        if byte == b' ' {
            break;
        }
        if !(b'0'..=b'7').contains(&byte) {
            return Err(mode_error(line, start));
        }
        mode = (mode << 3) | u32::from(byte - b'0');
    }
    *at = index;
    Ok(mode as u16)
}

fn mode_error(line: &[u8], start: usize) -> Error {
    let mut text = b"unable to parse mode: ".to_vec();
    text.extend_from_slice(&line[start..]);
    Error::Fatal(text)
}

fn parse_oid(line: &[u8], at: &mut usize, hash: HashKind) -> Result<Oid> {
    let start = *at;
    let end = start + hash.hex_len();
    let oid = line
        .get(start..end)
        .and_then(|hex| Oid::from_hex(hash, hex))
        .ok_or_else(|| oid_error(line, start))?;
    if line.get(end) != Some(&b' ') {
        return Err(oid_error(line, start));
    }
    *at = end + 1;
    Ok(oid)
}

fn oid_error(line: &[u8], start: usize) -> Error {
    let mut text = b"unable to parse object id: ".to_vec();
    text.extend_from_slice(&line[start..]);
    Error::Fatal(text)
}

/// Upstream `parse_mode` and `parse_oid_hex_algop` on one raw diff metadata line.
pub fn parse_meta(line: &[u8], hash: HashKind) -> Result<Meta> {
    if line.first() != Some(&b':') {
        return Err(Error::fatal("invalid raw diff input"));
    }
    let mut at = 1usize;
    let mode_a = parse_mode(line, &mut at)?;
    let mode_b = parse_mode(line, &mut at)?;
    if mode_a & S_IFMT == S_IFDIR || mode_b & S_IFMT == S_IFDIR {
        return Err(Error::fatal("tree objects not supported"));
    }
    let oid_a = parse_oid(line, &mut at, hash)?;
    let oid_b = parse_oid(line, &mut at, hash)?;
    let status = line.get(at).copied().unwrap_or(0);
    let rest = line.get(at + 1..).unwrap_or_default().to_vec();
    Ok(Meta { mode_a, mode_b, oid_a, oid_b, status, rest })
}

/// Upstream `strtoul_ui` and the score conversion in `builtin/diff-pairs.c`.
pub fn parse_rename_score(text: &[u8]) -> Result<i32> {
    let fail = || {
        let mut message = b"unable to parse rename/copy score: ".to_vec();
        message.extend_from_slice(text);
        Error::Fatal(message)
    };
    if text.contains(&b'-') {
        return Err(fail());
    }
    let mut at = 0usize;
    while at < text.len()
        && matches!(text[at], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
    {
        at += 1;
    }
    if at < text.len() && text[at] == b'+' {
        at += 1;
    }
    let digits_start = at;
    let mut value: u64 = 0;
    let mut overflow = false;
    while at < text.len() && text[at].is_ascii_digit() {
        let digit = u64::from(text[at] - b'0');
        match value.checked_mul(10).and_then(|held| held.checked_add(digit)) {
            Some(next) => value = next,
            None => overflow = true,
        }
        at += 1;
    }
    if at == digits_start || overflow || value > u64::from(u32::MAX) || at != text.len() {
        return Err(fail());
    }
    let score = (value as u32).wrapping_mul(MAX_SCORE as u32) / 100;
    Ok(score as i32)
}

fn filled(path: Vec<u8>, mode: u16, oid: &Oid) -> FileSpec {
    if mode == 0 {
        FileSpec::absent(path, oid.kind())
    } else {
        FileSpec::present(path, Mode::from_bits(mode), *oid)
    }
}

fn is_gitlink(mode: u16) -> bool {
    mode & S_IFMT == S_IFGITLINK
}

fn under_prefix(options: &Options, path: &[u8]) -> bool {
    options.prefix.as_ref().is_none_or(|prefix| path.starts_with(prefix.as_slice()))
}

/// Upstream `diff_queue_addremove`: stages one addition or deletion.
pub fn queue_addremove<'a>(
    pairs: &'a mut Vec<FilePair>,
    options: &Options,
    addremove: u8,
    mode: u16,
    oid: &Oid,
    path: Vec<u8>,
) -> Option<&'a mut FilePair> {
    if is_gitlink(mode) && options.ignore_submodules != Ignores::None {
        return None;
    }
    let addremove = if options.reverse {
        match addremove {
            b'+' => b'-',
            b'-' => b'+',
            other => other,
        }
    } else {
        addremove
    };
    if !under_prefix(options, &path) {
        return None;
    }
    let hash = oid.kind();
    let one = if addremove != b'+' {
        filled(path.clone(), mode, oid)
    } else {
        FileSpec::absent(path.clone(), hash)
    };
    let two = if addremove != b'-' {
        filled(path, mode, oid)
    } else {
        FileSpec::absent(path, hash)
    };
    let index = pairs.len();
    pairs.push(FilePair::new(one, two));
    pairs.get_mut(index)
}

/// Upstream `diff_queue_change`: stages one modification or type change.
pub fn queue_change<'a>(
    pairs: &'a mut Vec<FilePair>,
    options: &Options,
    mode_a: u16,
    mode_b: u16,
    oid_a: &Oid,
    oid_b: &Oid,
    path: Vec<u8>,
) -> Option<&'a mut FilePair> {
    if is_gitlink(mode_a) && is_gitlink(mode_b) && options.ignore_submodules != Ignores::None {
        return None;
    }
    let (mode_a, mode_b, oid_a, oid_b) = if options.reverse {
        (mode_b, mode_a, oid_b, oid_a)
    } else {
        (mode_a, mode_b, oid_a, oid_b)
    };
    if !under_prefix(options, &path) {
        return None;
    }
    let one = filled(path.clone(), mode_a, oid_a);
    let two = filled(path, mode_b, oid_b);
    let index = pairs.len();
    pairs.push(FilePair::new(one, two));
    pairs.get_mut(index)
}

/// Upstream `diff_queue` for a rename or copy already described by the input.
#[allow(clippy::too_many_arguments)]
pub fn queue_rename_copy<'a>(
    pairs: &'a mut Vec<FilePair>,
    mode_a: u16,
    mode_b: u16,
    oid_a: &Oid,
    oid_b: &Oid,
    path_a: Vec<u8>,
    path_b: Vec<u8>,
    status: u8,
    score: i32,
) -> &'a mut FilePair {
    let one = filled(path_a, mode_a, oid_a);
    let two = filled(path_b, mode_b, oid_b);
    let mut pair = FilePair::new(one, two);
    pair.score = score;
    pair.status = status;
    pair.renamed_pair = true;
    if status == STATUS_COPIED {
        // `diffcore::standard` always resolves statuses; marking the source as used keeps
        // a copy's resolution at `C`, as `skip_resolving_statuses` does upstream.
        pair.one.rename_used.set(2);
    }
    let index = pairs.len();
    pairs.push(pair);
    &mut pairs[index]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oid::HashKind;

    fn oid(hex: char) -> Oid {
        Oid::from_hex(HashKind::Sha1, format!("{hex}").repeat(40).as_bytes()).unwrap()
    }

    #[test]
    fn reads_each_status_line() {
        let a = oid('a');
        let b = oid('b');
        let line = format!(":100644 120000 {a} {b} T");
        let meta = parse_meta(line.as_bytes(), HashKind::Sha1).unwrap();
        assert_eq!(meta.mode_a, 0o100644);
        assert_eq!(meta.mode_b, 0o120000);
        assert_eq!((meta.oid_a, meta.oid_b), (a, b));
        assert_eq!(meta.status, b'T');
        assert!(meta.rest.is_empty());

        let copy = format!(":100644 100644 {a} {b} C087");
        let meta = parse_meta(copy.as_bytes(), HashKind::Sha1).unwrap();
        assert_eq!(meta.status, b'C');
        assert_eq!(meta.rest.as_slice(), b"087");
    }

    #[test]
    fn rejects_tree_modes_and_bad_fields() {
        let a = oid('a');
        let line = format!(":040000 040000 {a} {a} M");
        let error = parse_meta(line.as_bytes(), HashKind::Sha1).unwrap_err();
        assert_eq!(error, Error::fatal("tree objects not supported"));

        let bad = format!(":100648 100644 {a} {a} M");
        assert!(parse_meta(bad.as_bytes(), HashKind::Sha1).is_err());
        assert!(parse_meta(b"x100644 100644", HashKind::Sha1).is_err());
        let bad_oid = format!(":100644 100644 {} {a} M", "z".repeat(40));
        assert!(parse_meta(bad_oid.as_bytes(), HashKind::Sha1).is_err());
    }

    #[test]
    fn scores_scale_to_max_score() {
        assert_eq!(parse_rename_score(b"100").unwrap(), MAX_SCORE);
        assert_eq!(parse_rename_score(b"50").unwrap(), MAX_SCORE / 2);
        assert_eq!(parse_rename_score(b"0").unwrap(), 0);
        assert!(parse_rename_score(b"").is_err());
        assert!(parse_rename_score(b"-1").is_err());
        assert!(parse_rename_score(b"10x").is_err());
    }
}
