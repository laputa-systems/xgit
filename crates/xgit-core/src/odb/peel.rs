use std::collections::HashSet;

use crate::object::ObjectKind;
use crate::oid::{HashKind, Oid};

use crate::error::message;
use crate::{Error, Result};

use super::{Object, Odb, ReadError, ReadResult};

/// The commit headers that object lookup needs. Parents are as stored: grafts and shallow
/// boundaries are not applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    /// The committer date, or 0 when the header has none that can be read.
    pub date: i64,
}

/// An annotated tag's headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub target: Oid,
    pub kind: ObjectKind,
    pub name: Vec<u8>,
    /// The tagger date, or 0 when there is none.
    pub date: i64,
}

impl Commit {
    /// Parses the content of the commit `oid`. Upstream `parse_commit_buffer`.
    pub fn parse(oid: &Oid, data: &[u8]) -> Result<Self> {
        let corrupt = |what: &str| Error::fatal(format!("{what} {oid}"));
        let (tree, mut rest) = id_line(data, b"tree ", oid.kind()).ok_or_else(|| corrupt("bogus commit object"))?;
        let tree = tree.ok_or_else(|| corrupt("bad tree pointer in commit"))?;
        let mut parents = Vec::new();
        while rest.starts_with(b"parent ") {
            let line = id_line(rest, b"parent ", oid.kind());
            let Some((Some(parent), tail)) = line else { return Err(corrupt("bad parents in commit")) };
            parents.push(parent);
            rest = tail;
        }
        Ok(Self { tree, parents, date: commit_date(rest).unwrap_or(0) })
    }
}

impl Tag {
    /// Parses the content of the tag `oid`. Upstream `parse_tag_buffer`.
    pub fn parse(oid: &Oid, data: &[u8]) -> Result<Self> {
        let corrupt = || Error::fatal(format!("bogus tag object {oid}"));
        let Some((Some(target), rest)) = id_line(data, b"object ", oid.kind()) else { return Err(corrupt()) };
        let (kind, rest) = line(rest, b"type ").ok_or_else(corrupt)?;
        let unknown = || Error::Fatal(message([&"unknown tag type '" as _, &kind as _, &format!("' in {oid}") as _]));
        let kind = ObjectKind::from_name(kind).ok_or_else(unknown)?;
        let (name, rest) = line(rest, b"tag ").ok_or_else(corrupt)?;
        let date = line(rest, b"tagger ").and_then(|(tagger, _)| {
            let end = tagger.iter().position(|&byte| byte == b'>')?;
            Some(timestamp(&tagger[end + 1..]))
        });
        Ok(Self { target, kind, name: name.to_vec(), date: date.unwrap_or(0) })
    }
}

impl Odb {
    /// Follows tags from `oid` to the first object that is not one. `None` when an object on
    /// the way is missing.
    pub fn peel_tags(&self, oid: &Oid) -> ReadResult<Option<(Oid, Object)>> {
        let mut current = *oid;
        let mut expected = None;
        let mut seen = HashSet::new();
        loop {
            self.visit(&mut seen, &current)?;
            let Some(object) = self.read_verified(&current)? else { return Ok(None) };
            if expected.is_some_and(|kind| kind != object.kind) {
                let text = format!("object {current} is a {}, not what its tag says", object.kind.name());
                return Err(self.damaged(Error::fatal(text)));
            }
            if object.kind != ObjectKind::Tag {
                return Ok(Some((current, object)));
            }
            let tag = Tag::parse(&current, &object.data).map_err(|e| self.damaged(e))?;
            (current, expected) = (tag.target, Some(tag.kind));
        }
    }

    /// Reads the first object of type `wanted` that `oid` leads to through tags and from a
    /// commit to its tree. Upstream `odb_read_object_peeled`; hashes are not checked.
    pub fn read_peeled(&self, oid: &Oid, wanted: ObjectKind) -> ReadResult<Option<(Oid, Object)>> {
        let mut current = *oid;
        let mut seen = HashSet::new();
        loop {
            self.visit(&mut seen, &current)?;
            let Some(object) = self.read(&current)? else { return Ok(None) };
            if object.kind == wanted {
                return Ok(Some((current, object)));
            }
            let key: &[u8] = match object.kind {
                ObjectKind::Commit => b"tree ",
                ObjectKind::Tag => b"object ",
                ObjectKind::Tree | ObjectKind::Blob => return Ok(None),
            };
            let next = id_line(&object.data, key, self.hash()).and_then(|(oid, _)| oid);
            current = next.ok_or_else(|| {
                self.damaged(Error::fatal(format!("bogus {} object {current}", object.kind.name())))
            })?;
        }
    }

    /// Reads and parses a commit. `None` when it is missing or has another type.
    pub fn commit(&self, oid: &Oid) -> ReadResult<Option<Commit>> {
        match self.read(oid)? {
            Some(object) if object.kind == ObjectKind::Commit => {
                Commit::parse(oid, &object.data).map(Some).map_err(|e| self.damaged(e))
            }
            _ => Ok(None),
        }
    }

    /// Reads and parses a tag. `None` when it is missing or has another type.
    pub fn tag(&self, oid: &Oid) -> ReadResult<Option<Tag>> {
        match self.read(oid)? {
            Some(object) if object.kind == ObjectKind::Tag => {
                Tag::parse(oid, &object.data).map(Some).map_err(|e| self.damaged(e))
            }
            _ => Ok(None),
        }
    }

    /// Replacements can make a chain of tags lead back to its start.
    fn visit(&self, seen: &mut HashSet<Oid>, oid: &Oid) -> ReadResult<()> {
        if seen.insert(*oid) {
            return Ok(());
        }
        Err(self.damaged(Error::fatal(format!("object {oid} leads back to itself"))))
    }

    /// Reports an object that was read but makes no sense.
    pub(super) fn damaged(&self, problem: Error) -> ReadError {
        let Error::Fatal(text) = problem else { return ReadError::Failed(problem) };
        self.notices.error(text.clone());
        ReadError::Corrupt(text)
    }
}

/// The rest of a line that starts with `key`, and what follows the line.
fn line<'a>(data: &'a [u8], key: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let rest = data.strip_prefix(key)?;
    let end = rest.iter().position(|&byte| byte == b'\n')?;
    Some((&rest[..end], &rest[end + 1..]))
}

/// Like [`line`] for a line that holds one id. The inner `None` is a line of the right length
/// that is no id.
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

    #[test]
    fn commit_and_tag_headers_parse_or_are_corrupt() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let oid = Oid::null(hash);
            let hex = "ab".repeat(hash.raw_len());
            let commit = format!(
                "tree {hex}\nparent {hex}\nparent {hex}\nauthor A <a> 5 +0000\ncommitter C <c> 77 +0100\n\nparent x\n"
            );
            let parsed = Commit::parse(&oid, commit.as_bytes()).unwrap();
            assert_eq!((parsed.parents.len(), parsed.date), (2, 77));
            for bad in [String::new(), format!("tree {hex}"), commit.replacen("tree a", "tree g", 1), commit.replacen("parent a", "parent g", 1)] {
                assert!(matches!(Commit::parse(&oid, bad.as_bytes()), Err(Error::Fatal(_))));
            }
            let tag = format!("object {hex}\ntype commit\ntag v1\ntagger T <t> 9 +0000\n\nhi\n");
            let parsed = Tag::parse(&oid, tag.as_bytes()).unwrap();
            assert_eq!((parsed.kind, &parsed.name[..], parsed.date), (ObjectKind::Commit, &b"v1"[..], 9));
            for bad in [tag.replace("type commit", "type commits"), tag.replace("tag v1\n", ""), "object".into()] {
                assert!(matches!(Tag::parse(&oid, bad.as_bytes()), Err(Error::Fatal(_))));
            }
        }
    }
}
