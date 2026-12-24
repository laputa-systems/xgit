use std::path::Path;

use crate::error::message;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

use super::name;
use super::{Peeled, Stored, Target};

/// The refs in a `packed-refs` file, sorted by name.
#[derive(Debug, Default)]
pub(super) struct PackedRefs(Vec<Stored>);

impl PackedRefs {
    /// Parses a whole file. Any malformed line is fatal, as upstream treats it.
    pub fn parse(path: &Path, text: &[u8], hash: HashKind) -> Result<Self> {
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
        let mut refs: Vec<Stored> = Vec::new();
        while !rest.is_empty() {
            let (line, tail) = split_line(path, rest)?;
            let (hex, name) = line.split_at_checked(hash.hex_len()).ok_or_else(|| unexpected(path, rest))?;
            let oid = Oid::from_hex(hash, hex);
            let (oid, name) = match (oid, name.split_first()) {
                (Some(oid), Some((space, name))) if space.is_ascii_whitespace() && !name.is_empty() => (oid, name),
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
            refs.push(Stored { name: name.to_vec(), target, peeled });
        }
        if !refs.is_sorted_by(|a, b| a.name < b.name) {
            refs.sort_by(|a, b| a.name.cmp(&b.name));
            refs.dedup_by(|a, b| a.name == b.name);
        }
        Ok(Self(refs))
    }

    pub fn find(&self, name: &[u8]) -> Option<&Stored> {
        self.0.binary_search_by(|stored| stored.name.as_slice().cmp(name)).ok().map(|at| &self.0[at])
    }

    pub fn with_prefix<'a>(&'a self, prefix: &'a [u8]) -> impl Iterator<Item = &'a Stored> {
        let start = self.0.partition_point(|stored| stored.name.as_slice() < prefix);
        self.0[start..].iter().take_while(move |stored| stored.name.starts_with(prefix))
    }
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
        PackedRefs::parse(Path::new("packed-refs"), text.as_bytes(), hash)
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
                let find = |name: &[u8]| packed.find(name).unwrap();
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
            ("zz refs/heads/a\n".into(), "unexpected line in packed-refs: zz refs/heads/a".into()),
            (format!("{long}\n"), format!("unexpected line in packed-refs: {}...", &long[..75])),
            (format!("{id} refs/heads/a\n^12\n"), "unexpected line in packed-refs: ^12".into()),
            (format!("{id} refs/../../x\n"), "packed refname is dangerous: refs/../../x".into()),
        ] {
            assert_eq!(parse(&text, HashKind::Sha1).unwrap_err(), Error::fatal(expected));
        }
        let bad = parse(&format!("{id} refs/heads/a..b\n"), HashKind::Sha1).unwrap();
        assert_eq!(bad.find(b"refs/heads/a..b").unwrap().target, Target::Broken);
    }
}
