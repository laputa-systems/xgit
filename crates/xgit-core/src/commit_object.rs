//! Commit objects: parsing stored bytes, serializing new commits and writing them.
//!
//! Ported from upstream Git `commit.c` and the Grit donor `objects/core.rs` and
//! `objects/extra_headers.rs`.

use std::path::Path;

use crate::object::{self, ObjectKind};
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;
use crate::{loose, Error, Result};

/// The headers that commit walks need: root tree, parents and committer date.
///
/// `oid` only selects the object format and names the object in parse errors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Headers {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    /// The committer date in seconds, or 0 when the header has none that can be read.
    pub date: i64,
}

/// A parsed commit object: its fixed headers, extra headers and message bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    /// Root tree id.
    pub tree: Oid,
    /// Parent commit ids, in header order.
    pub parents: Vec<Oid>,
    /// Raw `author` header payload after `author `, continuation lines joined.
    pub author: Vec<u8>,
    /// Raw `committer` header payload after `committer `, continuation lines joined.
    pub committer: Vec<u8>,
    /// Value of an `encoding` header, when the object has one.
    pub encoding: Option<Vec<u8>>,
    /// Every other header line, in order, each with its trailing newline and any
    /// continuation lines.
    pub extra_headers: Vec<u8>,
    /// Everything after the blank line that ends the headers.
    pub message: Vec<u8>,
}

/// Parse the tree, parents and committer date of a commit object. Upstream
/// `parse_commit_buffer`.
pub fn parse_headers(oid: &Oid, data: &[u8]) -> Result<Headers> {
    let corrupt = |what: &str| Error::fatal(format!("{what} {oid}"));
    let (tree, mut rest) =
        id_line(data, b"tree ", oid.kind()).ok_or_else(|| corrupt("bogus commit object"))?;
    let tree = tree.ok_or_else(|| corrupt("bad tree pointer in commit"))?;
    let mut parents = Vec::new();
    while rest.starts_with(b"parent ") {
        let Some((Some(parent), tail)) = id_line(rest, b"parent ", oid.kind()) else {
            return Err(corrupt("bad parents in commit"));
        };
        parents.push(parent);
        rest = tail;
    }
    Ok(Headers { tree, parents, date: commit_date(rest).unwrap_or(0) })
}

impl Commit {
    /// Parse a commit object's content. `hash` is the repository's object format.
    ///
    /// A header block that ends at end of input without a blank line is accepted with an
    /// empty message, as upstream's parser does.
    pub fn parse(data: &[u8], hash: HashKind) -> Result<Self> {
        let corrupt = |detail: &str| Error::fatal(detail);
        let mut tree = None;
        let mut parents = Vec::new();
        let mut author: Option<Vec<u8>> = None;
        let mut committer: Option<Vec<u8>> = None;
        let mut encoding = None;
        let mut extra_headers = Vec::new();
        let mut message = Vec::new();
        let mut continuation = Continuation::None;
        let mut position = 0usize;
        while position < data.len() {
            let line_start = position;
            let line_end = data[position..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(data.len(), |offset| position + offset);
            let line = &data[line_start..line_end];
            let after_newline = (line_end + 1).min(data.len());
            if line.is_empty() {
                message = data.get(after_newline..).unwrap_or_default().to_vec();
                break;
            }
            if line.first() == Some(&b' ') {
                let rest = &line[1..];
                match continuation {
                    Continuation::Author => author
                        .as_mut()
                        .ok_or_else(|| corrupt("orphan header continuation"))?
                        .extend_from_slice(rest),
                    Continuation::Committer => committer
                        .as_mut()
                        .ok_or_else(|| corrupt("orphan header continuation"))?
                        .extend_from_slice(rest),
                    Continuation::Extra => {
                        extra_headers.extend_from_slice(&data[line_start..after_newline]);
                    }
                    Continuation::None => return Err(corrupt("orphan header continuation")),
                }
                position = after_newline;
                continue;
            }
            continuation = Continuation::None;
            if let Some(value) = line.strip_prefix(b"tree ") {
                tree = Some(
                    Oid::from_hex(hash, value).ok_or_else(|| corrupt("bad tree pointer in commit"))?,
                );
            } else if let Some(value) = line.strip_prefix(b"parent ") {
                parents.push(
                    Oid::from_hex(hash, value).ok_or_else(|| corrupt("bad parents in commit"))?,
                );
            } else if let Some(value) = line.strip_prefix(b"author ") {
                author = Some(value.to_vec());
                continuation = Continuation::Author;
            } else if let Some(value) = line.strip_prefix(b"committer ") {
                committer = Some(value.to_vec());
                continuation = Continuation::Committer;
            } else if let Some(value) = line.strip_prefix(b"encoding ") {
                if std::str::from_utf8(value).is_err() {
                    return Err(corrupt("encoding is not UTF-8"));
                }
                encoding = Some(value.to_vec());
            } else {
                extra_headers.extend_from_slice(&data[line_start..after_newline]);
                continuation = Continuation::Extra;
            }
            position = after_newline;
        }
        let tree = tree.ok_or_else(|| corrupt("commit missing tree header"))?;
        let author = author.ok_or_else(|| corrupt("commit missing author header"))?;
        let committer = committer.ok_or_else(|| corrupt("commit missing committer header"))?;
        Ok(Self { tree, parents, author, committer, encoding, extra_headers, message })
    }

    /// The exact bytes `write_commit_tree` stores: fixed headers, extra headers, a blank
    /// line and then the message unchanged.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"tree ");
        out.extend_from_slice(self.tree.to_string().as_bytes());
        out.push(b'\n');
        for parent in &self.parents {
            out.extend_from_slice(b"parent ");
            out.extend_from_slice(parent.to_string().as_bytes());
            out.push(b'\n');
        }
        out.extend_from_slice(b"author ");
        out.extend_from_slice(&self.author);
        out.push(b'\n');
        out.extend_from_slice(b"committer ");
        out.extend_from_slice(&self.committer);
        out.push(b'\n');
        if let Some(encoding) = &self.encoding {
            out.extend_from_slice(b"encoding ");
            out.extend_from_slice(encoding);
            out.push(b'\n');
        }
        out.extend_from_slice(&self.extra_headers);
        out.push(b'\n');
        out.extend_from_slice(&self.message);
        out
    }

    /// The committer timestamp, or 0 when the committer line has none.
    pub fn committer_date(&self) -> i64 {
        let start = self.committer.iter().rposition(|&byte| byte == b'>').map_or(0, |at| at + 1);
        timestamp(&self.committer[start..])
    }
}

enum Continuation {
    None,
    Author,
    Committer,
    Extra,
}

/// Whether `name` names UTF-8, as upstream `is_encoding_utf8`: unset, or `utf-8` with the
/// optional dash and any ASCII case.
pub fn is_utf8_encoding(name: Option<&[u8]>) -> bool {
    let Some(name) = name else { return true };
    fn after_utf(value: &[u8]) -> Option<&[u8]> {
        let (prefix, rest) = value.split_at_checked(3)?;
        prefix.eq_ignore_ascii_case(b"utf").then_some(rest)
    }
    let (Some(mut expected), Some(mut given)) = (after_utf(b"utf-8"), after_utf(name)) else {
        return false;
    };
    if expected.first() == Some(&b'-') {
        expected = &expected[1..];
    }
    if given.first() == Some(&b'-') {
        given = &given[1..];
    }
    expected.eq_ignore_ascii_case(given)
}

/// The position of the first invalid UTF-8 sequence in `data`, as upstream
/// `has_invalid_utf8`.
fn invalid_utf8(data: &[u8]) -> Option<usize> {
    const MAX_CODEPOINT: [u32; 4] = [0x7f, 0x7ff, 0xffff, 0x10ffff];
    let mut position = 0usize;
    while position < data.len() {
        let start = position;
        let mut current = data[position];
        position += 1;
        if current < 0x80 {
            continue;
        }
        let mut extra = 0usize;
        while current & 0x40 != 0 {
            current = current.wrapping_shl(1);
            extra += 1;
        }
        if !(1..=3).contains(&extra) || position + extra > data.len() {
            return Some(start);
        }
        let mut codepoint = u32::from(current & 0x7f) >> extra;
        let min_value = MAX_CODEPOINT[extra - 1] + 1;
        let max_value = MAX_CODEPOINT[extra];
        for _ in 0..extra {
            let next = data[position];
            position += 1;
            codepoint = (codepoint << 6) | u32::from(next & 0x3f);
            if next & 0xc0 != 0x80 {
                return Some(start);
            }
        }
        if codepoint < min_value
            || codepoint > max_value
            || (codepoint & 0x1ff800) == 0xd800
            || (codepoint & 0xfffe) == 0xfffe
            || (0xfdd0..=0xfdef).contains(&codepoint)
        {
            return Some(start);
        }
    }
    None
}

/// Turn invalid UTF-8 bytes into their Latin-1 expansion, as upstream `ensure_utf8`.
/// Returns whether the buffer was already valid UTF-8.
pub fn ensure_utf8(buffer: &mut Vec<u8>) -> bool {
    let mut position = 0usize;
    let mut valid = true;
    loop {
        let Some(offset) = invalid_utf8(&buffer[position..]) else { return valid };
        position += offset;
        valid = false;
        let byte = buffer[position];
        buffer.remove(position);
        buffer.insert(position, 0xc0 + (byte >> 6));
        buffer.insert(position + 1, 0x80 + (byte & 0x3f));
        position += 2;
    }
}

/// Refuse a NUL byte in the commit log message, as `commit_tree_extended` returns error().
pub fn check_message(message: &[u8]) -> Result<()> {
    if message.contains(&0) {
        return Err(Error::Failed {
            message: b"a NUL byte in commit log message not allowed.".to_vec(),
            status: 1,
        });
    }
    Ok(())
}

/// Hash commit content and write it as a loose object. Returns its id.
pub fn write(
    data: &[u8],
    objects_dir: &Path,
    sharing: Sharing,
    level: i32,
    hash: HashKind,
) -> Result<Oid> {
    let oid = object::hash_object(hash, ObjectKind::Commit, data)?;
    loose::write(objects_dir, sharing, level, ObjectKind::Commit, data, oid)?;
    Ok(oid)
}

/// The rest of a line that starts with `key`, and what follows the line.
fn line<'a>(data: &'a [u8], key: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let rest = data.strip_prefix(key)?;
    let end = rest.iter().position(|&byte| byte == b'\n')?;
    Some((&rest[..end], &rest[end + 1..]))
}

/// Like [`line`] for a line that holds one id. The inner `None` is a line of the right
/// length that is no id.
fn id_line<'a>(data: &'a [u8], key: &[u8], hash: HashKind) -> Option<(Option<Oid>, &'a [u8])> {
    let (hex, rest) = line(data, key)?;
    (hex.len() == hash.hex_len()).then(|| (Oid::from_hex(hash, hex), rest))
}

fn commit_date(headers: &[u8]) -> Option<i64> {
    let (_, rest) = line(headers, b"author")?;
    let (committer, _) = line(rest, b"committer")?;
    let start = committer.iter().rposition(|&byte| byte == b'>')? + 1;
    Some(timestamp(&committer[start..]))
}

/// The decimal number at the start of `text`, or 0, as `strtoumax` reads it.
fn timestamp(text: &[u8]) -> i64 {
    let text = text.trim_ascii_start();
    let digits = text.iter().take_while(|byte| byte.is_ascii_digit());
    digits.fold(0_i64, |value, digit| value.saturating_mul(10).saturating_add(i64::from(digit - b'0')))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(hash: HashKind, byte: u8) -> Oid {
        Oid::from_raw(hash, &vec![byte; hash.raw_len()]).unwrap()
    }

    fn sample(hash: HashKind) -> Commit {
        let hex = "ab".repeat(hash.raw_len());
        Commit {
            tree: Oid::from_hex(hash, hex.as_bytes()).unwrap(),
            parents: vec![
                Oid::from_hex(hash, "cd".repeat(hash.raw_len()).as_bytes()).unwrap(),
                Oid::from_hex(hash, "ef".repeat(hash.raw_len()).as_bytes()).unwrap(),
            ],
            author: b"A <a@example.com> 1 +0000".to_vec(),
            committer: b"C <c@example.com> 2 +0100".to_vec(),
            encoding: Some(b"ISO-8859-1".to_vec()),
            extra_headers: b"gpgsig -----BEGIN-----\n line\n".to_vec(),
            message: b"subject\n\nbody\n".to_vec(),
        }
    }

    #[test]
    fn serialize_and_parse_round_trip_headers_and_message() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let commit = sample(hash);
            let bytes = commit.to_bytes();
            assert!(bytes.starts_with(format!("tree {}\nparent {}\n", commit.tree, commit.parents[0]).as_bytes()));
            assert!(bytes.ends_with(b"author A <a@example.com> 1 +0000\ncommitter C <c@example.com> 2 +0100\nencoding ISO-8859-1\ngpgsig -----BEGIN-----\n line\n\nsubject\n\nbody\n"));
            let parsed = Commit::parse(&bytes, hash).unwrap();
            assert_eq!(parsed, commit);
            assert_eq!(parsed.committer_date(), 2);
        }
    }

    #[test]
    fn parse_allows_missing_blank_line_and_rejects_missing_headers() {
        let commit = sample(HashKind::Sha1);
        let mut headers_only = commit.to_bytes();
        let end = headers_only.windows(2).position(|pair| pair == b"\n\n").unwrap();
        headers_only.truncate(end + 1);
        let parsed = Commit::parse(&headers_only, HashKind::Sha1).unwrap();
        assert_eq!(parsed.message, b"");
        assert_eq!(parsed.tree, commit.tree);
        for bad in [
            b"".as_slice(),
            b"tree 0000\n",
            b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\ncommitter C <c> 1 +0000\n\nm\n",
            b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor A <a> 1 +0000\n\nm\n",
            b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nparent nope\n",
            b" orphan\ntree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n",
        ] {
            assert!(Commit::parse(bad, HashKind::Sha1).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn headers_reach_the_same_tree_parents_and_date() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let commit = sample(hash);
            let bytes = commit.to_bytes();
            let target = oid(hash, 1);
            let headers = parse_headers(&target, &bytes).unwrap();
            assert_eq!(headers.tree, commit.tree);
            assert_eq!(headers.parents, commit.parents);
            assert_eq!(headers.date, 2);
            assert!(parse_headers(&target, b"not a commit").is_err());
        }
    }

    #[test]
    fn utf8_encoding_names_follow_upstream() {
        for name in [None, Some(&b"UTF-8"[..]), Some(b"utf8"), Some(b"UtF-8"), Some(b"utf-8")] {
            assert!(is_utf8_encoding(name), "{name:?}");
        }
        for name in [Some(&b""[..]), Some(b"utf"), Some(b"utf-16"), Some(b"ISO-8859-1")] {
            assert!(!is_utf8_encoding(name), "{name:?}");
        }
    }

    #[test]
    fn invalid_utf8_becomes_latin1_and_is_reported() {
        let mut valid = b"plain \xc2\xa2 \xe2\x82\xac \xf0\x9f\x98\x80".to_vec();
        assert!(ensure_utf8(&mut valid));
        assert_eq!(valid, b"plain \xc2\xa2 \xe2\x82\xac \xf0\x9f\x98\x80");
        let mut latin1 = b"J\xf6rg \x80".to_vec();
        assert!(!ensure_utf8(&mut latin1));
        assert_eq!(latin1, "J\u{f6}rg \u{80}".as_bytes());
        for bad in [&b"\xc0\x80"[..], b"\x80", b"\xe2\x82", b"\xed\xa0\x80", b"\xef\xbf\xbe"] {
            let mut converted = bad.to_vec();
            assert!(!ensure_utf8(&mut converted), "{bad:?}");
            assert!(std::str::from_utf8(&converted).is_ok(), "{converted:?}");
        }
    }

    #[test]
    fn a_nul_message_is_refused_with_status_one() {
        assert_eq!(check_message(b"clean"), Ok(()));
        let error = check_message(b"bad\0tail").unwrap_err();
        assert_eq!(
            error,
            Error::Failed {
                message: b"a NUL byte in commit log message not allowed.".to_vec(),
                status: 1
            }
        );
    }
}
