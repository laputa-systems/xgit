use std::collections::HashSet;

use crate::commit_object::{id_line, line, timestamp, Headers as Commit};
use crate::object::ObjectKind;
use crate::oid::Oid;

use crate::error::message;
use crate::{Error, Result};

use super::{Object, Odb, ReadError, ReadResult};

/// An annotated tag's headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub target: Oid,
    pub kind: ObjectKind,
    pub name: Vec<u8>,
    /// The tagger date, or 0 when there is none.
    pub date: i64,
}

impl Tag {
    /// Parses the content of the tag `oid`. `None` when it is malformed, which upstream does not
    /// explain, and an error when its target has an unknown type. Upstream `parse_tag_buffer`.
    pub fn parse(oid: &Oid, data: &[u8]) -> Result<Option<Self>> {
        const MIN_LEN_AFTER_ID: usize = 24;
        const TYPE_LIMIT: usize = 20;
        if data.len() < oid.kind().hex_len() + MIN_LEN_AFTER_ID {
            return Ok(None);
        }
        let Some((Some(target), rest)) = id_line(data, b"object ", oid.kind()) else { return Ok(None) };
        let kind = line(rest, b"type ").filter(|(kind, _)| kind.len() < TYPE_LIMIT);
        let Some((kind, rest)) = kind else { return Ok(None) };
        let unknown = || Error::Fatal(message([&"unknown tag type '" as _, &kind as _, &format!("' in {oid}") as _]));
        let kind = ObjectKind::from_name(kind).ok_or_else(unknown)?;
        let Some((name, rest)) = line(rest, b"tag ") else { return Ok(None) };
        let date = line(rest, b"tagger ").and_then(|(tagger, _)| {
            let end = tagger.iter().position(|&byte| byte == b'>')?;
            Some(timestamp(&tagger[end + 1..]))
        });
        Ok(Some(Self { target, kind, name: name.to_vec(), date: date.unwrap_or(0) }))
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
            let malformed = || self.damaged(Error::fatal(format!("bogus tag object {current}")));
            let tag = tag.ok_or_else(malformed)?;
            (current, expected) = (tag.target, Some(tag.kind));
        }
    }

    /// Reads the first object of type `wanted` that `oid` leads to through tags and from a
    /// commit to its tree. `None` also when one on the way is malformed. Upstream
    /// `odb_read_object_peeled`; hashes are not checked.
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
            let id = object.data.strip_prefix(key).and_then(|rest| rest.get(..current.kind().hex_len()));
            let Some(next) = id.and_then(|id| Oid::from_hex(current.kind(), id)) else { return Ok(None) };
            current = next;
        }
    }

    /// Reads and parses a commit. `None`, with a notice, when it is missing, malformed or of
    /// another type. Upstream `repo_parse_commit`.
    pub fn commit(&self, oid: &Oid) -> ReadResult<Option<Commit>> {
        let problem = match self.read(oid)? {
            None => format!("Could not read {oid}").into_bytes(),
            Some(object) if object.kind != ObjectKind::Commit => format!("Object {oid} not a commit").into_bytes(),
            Some(object) => match Commit::parse(oid, &object.data) {
                Ok(commit) => return Ok(Some(commit)),
                Err(Error::Fatal(text)) => text,
                Err(error) => return Err(error.into()),
            },
        };
        self.notices.error(problem);
        Ok(None)
    }

    /// Reads and parses a commit without asking a promisor remote for it. Upstream
    /// `deref_without_lazy_fetch`.
    pub fn commit_without_lazy_fetch(&self, oid: &Oid) -> ReadResult<Option<Commit>> {
        match self.read_without_lazy_fetch(oid)? {
            Some(object) if object.kind == ObjectKind::Commit => match Commit::parse(oid, &object.data) {
                Ok(commit) => Ok(Some(commit)),
                Err(Error::Fatal(text)) => {
                    self.notices.error(text);
                    Ok(None)
                }
                Err(error) => Err(error.into()),
            },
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oid::HashKind;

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
            let parsed = Tag::parse(&oid, tag.as_bytes()).unwrap().unwrap();
            assert_eq!((parsed.kind, &parsed.name[..], parsed.date), (ObjectKind::Commit, &b"v1"[..], 9));
            for bad in [tag.replace("tag v1\n", ""), "object".into()] {
                assert_eq!(Tag::parse(&oid, bad.as_bytes()), Ok(None));
            }
            let unknown = tag.replace("type commit", "type commits");
            assert!(matches!(Tag::parse(&oid, unknown.as_bytes()), Err(Error::Fatal(_))));
        }
    }
}
