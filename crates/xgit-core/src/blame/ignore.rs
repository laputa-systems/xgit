//! The ignore list of `git blame`: revisions whose changes are looked through.
//!
//! Ported from upstream `oidset.c` and the ignore-list parts of `builtin/blame.c`.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use crate::ctype;
use crate::error::message;
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::odb::{Odb, Tag};
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

/// Upstream `IGNORE_REVS_MAX_FILE_SIZE`.
const MAX_IGNORE_REVS_SIZE: u64 = 100 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct IgnoreList {
    commits: HashSet<Oid>,
}

impl IgnoreList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn contains(&self, oid: &Oid) -> bool {
        self.commits.contains(oid)
    }

    pub fn insert(&mut self, oid: Oid) {
        self.commits.insert(oid);
    }

    pub fn is_empty(&self) -> bool {
        self.commits.is_empty()
    }

    /// Upstream `peel_to_commit_oid` in `builtin/blame.c`: a commit stays, a tag chain is
    /// followed to a commit, and anything else or a missing object is skipped.
    fn peel_to_commit(&mut self, oid: Oid, odb: &Odb) -> Result<()> {
        let mut current = oid;
        let mut expected: Option<ObjectKind> = None;
        loop {
            let info = match odb.info_without_lazy_fetch(&current) {
                Ok(Some(info)) => info,
                Ok(None) => return Ok(()),
                Err(_) => return Ok(()),
            };
            if let Some(expected) = expected
                && info.kind != expected
            {
                return Ok(());
            }
            if info.kind == ObjectKind::Commit {
                self.commits.insert(current);
                return Ok(());
            }
            if info.kind != ObjectKind::Tag {
                return Ok(());
            }
            let object = match odb.read_without_lazy_fetch(&current) {
                Ok(Some(object)) if object.kind == ObjectKind::Tag => object,
                _ => return Ok(()),
            };
            let tag = match Tag::parse(&current, &object.data) {
                Ok(Some(tag)) => tag,
                Ok(None) => return Ok(()),
                Err(Error::Fatal(_)) => return Ok(()),
                Err(error) => return Err(error),
            };
            expected = Some(tag.kind);
            current = tag.target;
        }
    }

    fn parse_line(&mut self, line: &[u8], hash: HashKind, odb: &Odb) -> Result<()> {
        let invalid = || {
            let text = ctype::without_controls(line);
            Error::fatal(message([&"invalid object name: " as _, &text as _]))
        };
        if line.contains(&0) {
            return Err(invalid());
        }
        let line = match line.iter().position(|&byte| byte == b'#') {
            Some(at) => &line[..at],
            None => line,
        };
        let trimmed = ctype::trim(line);
        if trimmed.is_empty() {
            return Ok(());
        }
        let Some(oid) = Oid::from_hex(hash, trimmed) else {
            let text = ctype::without_controls(trimmed);
            return Err(Error::fatal(message([&"invalid object name: " as _, &text as _])));
        };
        self.peel_to_commit(oid, odb)
    }

    /// Upstream `oidset_parse_file_carefully`: a file of full object names with comments.
    pub fn parse_file(&mut self, path: &Path, shown: &[u8], hash: HashKind, odb: &Odb) -> Result<()> {
        let file = File::open(path).map_err(|_| {
            Error::fatal(message([&"could not open object name list: " as _, &shown as _]))
        })?;
        let mut reader = BufReader::new(file);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            let read = reader
                .read_until(b'\n', &mut buffer)
                .map_err(|error| Error::io("Could not read", path, &error))?;
            if read == 0 {
                break;
            }
            if buffer.last() == Some(&b'\n') {
                buffer.pop();
            }
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
            self.parse_line(&buffer, hash, odb)?;
        }
        Ok(())
    }

    /// Upstream `oidset_parse_buffer_carefully`.
    pub fn parse_buffer(&mut self, data: &[u8], hash: HashKind, odb: &Odb) -> Result<()> {
        let mut rest = data;
        while !rest.is_empty() {
            let (line, tail) = match rest.iter().position(|&byte| byte == b'\n') {
                Some(at) => (&rest[..at], &rest[at + 1..]),
                None => (rest, &[][..]),
            };
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            self.parse_line(line, hash, odb)?;
            rest = tail;
        }
        Ok(())
    }

    /// Upstream `parse_default_ignore_revs_file`: the `.git-blame-ignore-revs` in the worktree.
    pub fn parse_worktree_file(
        &mut self,
        root: &Path,
        name: &[u8],
        hash: HashKind,
        odb: &Odb,
        warnings: &mut Vec<Vec<u8>>,
    ) -> Result<()> {
        let path = root.join(std::ffi::OsStr::from_bytes(name));
        let Ok(meta) = std::fs::symlink_metadata(&path) else { return Ok(()) };
        if !meta.file_type().is_file() {
            return Ok(());
        }
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .open(&path)
        {
            Ok(file) => file,
            Err(_) => return Ok(()),
        };
        let Ok(meta) = file.metadata() else { return Ok(()) };
        if !meta.file_type().is_file() {
            return Ok(());
        }
        if meta.size() >= MAX_IGNORE_REVS_SIZE {
            warnings.push(message([
                &"ignoring overly large ignore-revs file '" as _,
                &name as _,
                &"'" as _,
            ]));
            return Ok(());
        }
        let mut data = Vec::new();
        if file.take(MAX_IGNORE_REVS_SIZE).read_to_end(&mut data).is_err() {
            return Ok(());
        }
        self.parse_buffer(&data, hash, odb)
    }

    /// Upstream `parse_default_ignore_revs_blob`: `HEAD:.git-blame-ignore-revs` in a bare repo.
    pub fn parse_head_blob(
        &mut self,
        name: &[u8],
        hash: HashKind,
        odb: &Odb,
        names: &ObjectNames<'_>,
        warnings: &mut Vec<Vec<u8>>,
    ) -> Result<()> {
        let mut rev = b"HEAD:".to_vec();
        rev.extend_from_slice(name);
        let options = NameOptions { hint: Hint::Any, quiet: true, ..NameOptions::default() };
        let Answer::Found(found) = names.resolve(&rev, &options)? else { return Ok(()) };
        if found.mode.is_some_and(|mode| mode.bits() & 0o170_000 != 0o100_000) {
            return Ok(());
        }
        let Some(info) = odb.info(&found.oid)? else { return Ok(()) };
        if info.kind != ObjectKind::Blob {
            return Ok(());
        }
        if info.size >= MAX_IGNORE_REVS_SIZE {
            warnings.push(message([
                &"ignoring overly large ignore-revs blob '" as _,
                &rev as _,
                &"'" as _,
            ]));
            return Ok(());
        }
        let Some(object) = odb.read(&found.oid)? else { return Ok(()) };
        if object.kind != ObjectKind::Blob {
            return Ok(());
        }
        self.parse_buffer(&object.data, hash, odb)
    }
}
