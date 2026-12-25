use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::ctype;
use crate::durability::{Component, Durability};
use crate::error::{errno_text, message};
use crate::interrupt::{create_temporary, finish_temporary};
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;
use crate::{Error, Result};

use super::name;
use super::transaction::Namespace;
use super::{Peeled, Stored, Target};

/// The space at the end is part of the format.
const HEADER: &[u8] = b"# pack-refs with: peeled fully-peeled sorted \n";

/// The refs in a `packed-refs` file, sorted by name.
#[derive(Debug, Default)]
pub(super) struct PackedRefs {
    text: Vec<u8>,
    records: Vec<Record>,
}

#[derive(Debug)]
struct Record {
    stored: Stored,
    /// The id, also when the name is malformed.
    oid: Oid,
    /// The lines of the record in the text.
    place: Range<usize>,
}

/// What becomes of a ref in a new `packed-refs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rewrite {
    Remove,
    Set { oid: Oid, peeled: Option<Oid> },
}

impl PackedRefs {
    /// Parses a whole file. Any malformed line is fatal, as upstream treats it.
    pub fn parse(path: &Path, text: Vec<u8>, hash: HashKind) -> Result<Self> {
        let records = parse_records(path, &text, hash)?;
        Ok(Self { text, records })
    }

    pub fn find(&self, name: &[u8]) -> Option<Oid> {
        let found = self.records.binary_search_by(|record| record.stored.name.as_slice().cmp(name));
        found.ok().map(|at| self.records[at].oid)
    }

    pub fn with_prefix<'a>(&'a self, prefix: &'a [u8]) -> impl Iterator<Item = &'a Stored> {
        let start = self.records.partition_point(|record| record.stored.name.as_slice() < prefix);
        let stored = self.records[start..].iter().map(|record| &record.stored);
        stored.take_while(move |stored| stored.name.starts_with(prefix))
    }

    /// The text of the file with `changes` made. Other records stay as they are. Upstream
    /// `write_with_updates`.
    pub fn rewritten(&self, changes: &BTreeMap<Vec<u8>, Rewrite>) -> Vec<u8> {
        let mut text = HEADER.to_vec();
        let mut changes = changes.iter().peekable();
        let mut records = self.records.iter().peekable();
        loop {
            let is_older = match (records.peek(), changes.peek()) {
                (None, None) => return text,
                (Some(record), Some((name, _))) => record.stored.name < **name,
                (record, _) => record.is_some(),
            };
            if is_older {
                text.extend(records.next().into_iter().flat_map(|record| &self.text[record.place.clone()]));
                continue;
            }
            let Some((name, change)) = changes.next() else { continue };
            records.next_if(|record| record.stored.name == *name);
            if let Rewrite::Set { oid, peeled } = change {
                text.extend_from_slice(format!("{oid} ").as_bytes());
                text.extend_from_slice(name);
                text.push(b'\n');
                if let Some(peeled) = peeled {
                    text.extend_from_slice(format!("^{peeled}\n").as_bytes());
                }
            }
        }
    }
}

impl Namespace for PackedRefs {
    fn holds(&self, name: &[u8]) -> Result<bool> {
        Ok(self.find(name).is_some())
    }

    fn below(&self, directory: &[u8]) -> Result<Vec<Vec<u8>>> {
        Ok(self.with_prefix(directory).map(|stored| stored.name.clone()).collect())
    }
}

/// New content for `packed-refs`, next to it. The lock file has to stay in place until the rename,
/// so it cannot hold the content itself.
#[derive(Debug)]
pub(super) struct Replacement {
    target: PathBuf,
    staged: Option<PathBuf>,
}

impl Replacement {
    pub fn create(target: &Path, text: &[u8], sharing: Sharing, durability: Durability) -> Result<Self> {
        let mut path = OsString::from(target);
        path.push(".new");
        let path = PathBuf::from(path);
        let fail = |start: &str, error: &io::Error| {
            let error = errno_text(error);
            Error::Fatal(message([&start as _, &" " as _, &path.as_path() as _, &": " as _, &error as _]))
        };
        let created = create_temporary(&path, || OpenOptions::new().write(true).create_new(true).open(&path));
        let mut file = created.map_err(|error| fail("unable to create file", &error))?;
        let replacement = Self { target: target.to_owned(), staged: Some(path.clone()) };
        sharing.apply(&path).map_err(|error| fail("unable to create file", &error))?;
        file.write_all(text).map_err(|error| fail("error writing to", &error))?;
        durability.sync(Component::Reference, &file).map_err(|error| fail("error closing file", &error))?;
        Ok(replacement)
    }

    pub fn commit(mut self) -> Result<()> {
        let Some(path) = &self.staged else { return Ok(()) };
        finish_temporary(path, || fs::rename(path, &self.target)).map_err(|error| {
            let (path, error) = (self.target.as_path(), errno_text(&error));
            Error::Fatal(message([&"error replacing " as _, &path as _, &": " as _, &error as _]))
        })?;
        self.staged = None;
        Ok(())
    }
}

impl Drop for Replacement {
    fn drop(&mut self) {
        if let Some(path) = &self.staged {
            let _ = finish_temporary(path, || fs::remove_file(path));
        }
    }
}

fn parse_records(path: &Path, text: &[u8], hash: HashKind) -> Result<Vec<Record>> {
    let mut rest = text;
    let mut peeled_start: Option<&[u8]> = None;
    if text.starts_with(b"#") {
        let (line, tail) = split_line(path, text)?;
        let traits = line.strip_prefix(b"# pack-refs with: ").ok_or_else(|| unexpected(path, text))?;
        let has = |wanted: &[u8]| traits.split(|&byte| byte == b' ').any(|word| word == wanted);
        if has(b"fully-peeled") {
            peeled_start = Some(b"");
        } else if has(b"peeled") {
            peeled_start = Some(b"refs/tags/");
        }
        rest = tail;
    }
    let mut records: Vec<Record> = Vec::new();
    while !rest.is_empty() {
        let start = text.len() - rest.len();
        let (line, tail) = split_line(path, rest)?;
        let (hex, name) = line.split_at_checked(hash.hex_len()).ok_or_else(|| unexpected(path, rest))?;
        let oid = Oid::from_hex(hash, hex);
        let (oid, name) = match (oid, name.split_first()) {
            (Some(oid), Some((space, name))) if ctype::is_space(*space) && !name.is_empty() => (oid, name),
            _ => return Err(unexpected(path, rest)),
        };
        if name.contains(&0) {
            return Err(Error::Fatal(message([&"packed refname contains embedded NULL: " as _, &name as _])));
        }
        let mut target = Target::Oid(oid);
        if !name::is_valid(name) {
            if !name::is_safe(name) {
                return Err(Error::Fatal(message([&"packed refname is dangerous: " as _, &name as _])));
            }
            target = Target::Broken;
        }
        let is_known = peeled_start.is_some_and(|start| name.starts_with(start));
        let mut peeled = if is_known { Peeled::NotATag } else { Peeled::Unknown };
        rest = tail;
        if let Some(line) = rest.strip_prefix(b"^") {
            let (hex, tail) = split_line(path, line)?;
            peeled = Peeled::To(Oid::from_hex(hash, hex).ok_or_else(|| unexpected(path, rest))?);
            rest = tail;
        }
        let place = start..text.len() - rest.len();
        records.push(Record { stored: Stored { name: name.to_vec(), target, peeled }, oid, place });
    }
    if !records.is_sorted_by(|a, b| a.stored.name < b.stored.name) {
        records.sort_by(|a, b| a.stored.name.cmp(&b.stored.name));
        records.dedup_by(|a, b| a.stored.name == b.stored.name);
    }
    Ok(records)
}

fn split_line<'a>(path: &Path, text: &'a [u8]) -> Result<(&'a [u8], &'a [u8])> {
    match text.iter().position(|&byte| byte == b'\n') {
        Some(end) => Ok((&text[..end], &text[end + 1..])),
        None => Err(bad_line("unterminated", path, text)),
    }
}

fn unexpected(path: &Path, text: &[u8]) -> Error {
    let end = text.iter().position(|&byte| byte == b'\n').unwrap_or(text.len());
    bad_line("unexpected", path, &text[..end])
}

fn bad_line(what: &str, path: &Path, line: &[u8]) -> Error {
    let (line, dots) = if line.len() < 80 { (line, "") } else { (&line[..75], "...") };
    Error::Fatal(message([&what as _, &" line in " as _, &path as _, &": " as _, &line as _, &dots as _]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str, hash: HashKind) -> Result<PackedRefs> {
        PackedRefs::parse(Path::new("packed-refs"), text.into(), hash)
    }

    #[test]
    fn records_keep_what_the_header_says_about_peeling() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let (a, b) = ("aa".repeat(hash.raw_len()), "bb".repeat(hash.raw_len()));
            let body = format!("{a} refs/heads/z\n{a} refs/tags/t\n^{b}\n{b} refs/heads/a\n{b} refs/tags/u\n");
            let id = |hex: &str| Oid::from_hex(hash, hex.as_bytes()).unwrap();
            for (header, branch, tag) in [
                ("", Peeled::Unknown, Peeled::Unknown),
                ("# pack-refs with: peeled \n", Peeled::Unknown, Peeled::NotATag),
                ("# pack-refs with: peeled fully-peeled \n", Peeled::NotATag, Peeled::NotATag),
            ] {
                let packed = parse(&format!("{header}{body}"), hash).unwrap();
                let find = |name: &'static [u8]| packed.with_prefix(name).next().unwrap();
                assert_eq!((&find(b"refs/heads/a").target, find(b"refs/heads/a").peeled), (&Target::Oid(id(&b)), branch));
                assert_eq!(find(b"refs/tags/t").peeled, Peeled::To(id(&b)));
                assert_eq!(find(b"refs/tags/u").peeled, tag);
                let heads: Vec<_> = packed.with_prefix(b"refs/heads/").map(|stored| &stored.name[..]).collect();
                assert_eq!(heads, [&b"refs/heads/a"[..], b"refs/heads/z"]);
            }
        }
    }

    #[test]
    fn malformed_files_are_fatal() {
        let id = "ab".repeat(20);
        let long = "x".repeat(100);
        for (text, expected) in [
            (format!("{id} refs/heads/a"), format!("unterminated line in packed-refs: {id} refs/heads/a")),
            ("# other\n".into(), "unexpected line in packed-refs: # other".into()),
            (format!("{id}\n"), format!("unexpected line in packed-refs: {id}")),
            (format!("{id}\x0crefs/heads/a\n"), format!("unexpected line in packed-refs: {id}\x0crefs/heads/a")),
            ("zz refs/heads/a\n".into(), "unexpected line in packed-refs: zz refs/heads/a".into()),
            (format!("{long}\n"), format!("unexpected line in packed-refs: {}...", &long[..75])),
            (format!("{id} refs/heads/a\n^12\n"), "unexpected line in packed-refs: ^12".into()),
            (format!("{id} refs/../../x\n"), "packed refname is dangerous: refs/../../x".into()),
        ] {
            assert_eq!(parse(&text, HashKind::Sha1).unwrap_err(), Error::fatal(expected));
        }
        let bad = parse(&format!("{id} refs/heads/a..b\n"), HashKind::Sha1).unwrap();
        assert_eq!(bad.with_prefix(b"refs/heads/a..b").next().unwrap().target, Target::Broken);
        assert_eq!(bad.find(b"refs/heads/a..b").unwrap().to_string(), id);
    }

    #[test]
    fn rewriting_keeps_other_records_as_they_are() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let [a, b] = ["aa", "bb"].map(|byte| byte.repeat(hash.raw_len()));
            let id = |hex: &str| Oid::from_hex(hash, hex.as_bytes()).unwrap();
            // Not sorted, and the last one lacks what its tag leads to.
            let packed = parse(&format!("{a} refs/tags/t\n^{b}\n{a} refs/heads/a\n{a} refs/heads/c\n"), hash).unwrap();
            let changes = BTreeMap::from([
                (b"refs/heads/a".to_vec(), Rewrite::Remove),
                (b"refs/heads/b".to_vec(), Rewrite::Set { oid: id(&a), peeled: Some(id(&b)) }),
                (b"refs/heads/c".to_vec(), Rewrite::Set { oid: id(&b), peeled: None }),
                (b"refs/x".to_vec(), Rewrite::Remove),
            ]);
            let text = String::from_utf8(packed.rewritten(&changes)).unwrap();
            let header = "# pack-refs with: peeled fully-peeled sorted ";
            assert_eq!(
                text,
                format!("{header}\n{a} refs/heads/b\n^{b}\n{b} refs/heads/c\n{a} refs/tags/t\n^{b}\n")
            );
            let sorted = format!("{header}\n{a} refs/heads/a\n{a} refs/heads/c\n{a} refs/tags/t\n^{b}\n");
            assert_eq!(packed.rewritten(&BTreeMap::new()), sorted.into_bytes());
        }
    }
}
