//! Writing one index entry to the worktree, or to a temporary file.
//!
//! Ported from upstream `entry.c`.

use std::ffi::OsStr;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, symlink};
use std::path::Path;

use crate::attributes::Sources;
use crate::convert::{CheckoutMetadata, Converter};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::index::{Entry, Index, Trust, Worktree};
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError};
use crate::repository::Repository;
use crate::tempfile;
use crate::tree::Mode;
use crate::{Error, Result};

/// How a checkout treats the worktree and its files. Upstream `struct checkout`.
pub struct Checkout<'a> {
    /// Prepended to every path in the worktree.
    pub base_dir: Vec<u8>,
    pub force: bool,
    pub quiet: bool,
    /// Do not create files that are not already there.
    pub not_new: bool,
    pub clone: bool,
    /// Update the stat information of written entries in the index.
    pub refresh_cache: bool,
    collided: Vec<Vec<u8>>,
    worktree: Worktree<'a>,
    converter: Converter,
    repository: &'a Repository,
    odb: &'a Odb,
    notices: Notices,
    recurse_submodules: bool,
}

impl<'a> Checkout<'a> {
    /// Opens the worktree state of a repository. `core.symlinks`, attributes, filters and the
    /// object database of the repository are used.
    pub fn new(repository: &'a Repository, environment: &Environment, odb: &'a Odb) -> Result<Self> {
        let worktree = Worktree::open(repository, environment, odb)?;
        let converter = Converter::load(environment, &repository.config, Some(repository), odb.notices())?;
        let recurse_submodules = repository.config.flag("submodule.recurse")?.unwrap_or(false);
        Ok(Self {
            base_dir: Vec::new(),
            force: false,
            quiet: false,
            not_new: false,
            clone: false,
            refresh_cache: false,
            collided: Vec::new(),
            worktree,
            converter,
            repository,
            odb,
            notices: odb.notices().clone(),
            recurse_submodules,
        })
    }

    pub fn worktree(&self) -> &Worktree<'_> {
        &self.worktree
    }

    /// Writes one entry to the worktree, or to a temporary file when `topath` is given and
    /// stores the temporary file name there. Returns `false` when an error was reported to the
    /// notices; fatal problems are returned as an error. Upstream `checkout_entry_ca`.
    pub fn checkout_entry(&mut self, index: &mut Index, entry: &Entry, topath: Option<&mut Vec<u8>>) -> Result<bool> {
        if let Some(topath) = topath {
            let mut name = Vec::new();
            let done = self.write_entry(index, entry, &mut name, true)?;
            if done {
                *topath = name;
            }
            return Ok(done);
        }
        if entry.mode == Mode::GITLINK && self.recurse_submodules {
            return Err(Error::unsupported("updating submodules while checking them out (submodule.recurse)"));
        }

        let mut path = [self.base_dir.as_slice(), entry.path.as_slice()].concat();
        if let Ok(meta) = check_path(&path, self.base_dir.len()) {
            if self.entry_changed(index, entry, &meta)? {
                if !self.force {
                    if !self.quiet {
                        self.notices.push(crate::odb::Notice::Plain(message([
                            &path as _,
                            &" already exists, no checkout" as _,
                        ])));
                    }
                    return Ok(false);
                }
                if self.clone {
                    self.mark_colliding_entries(index, entry);
                }
                if meta.is_dir() {
                    if entry.mode == Mode::GITLINK {
                        return Ok(true);
                    }
                    if self.clone && entry.mode == Mode::SYMLINK {
                        return Ok(true);
                    }
                    remove_subtree(Path::new(os_str(&path)))?;
                } else if let Err(error) = fs::remove_file(Path::new(os_str(&path)))
                    && error.kind() != io::ErrorKind::NotFound
                {
                    let reason = errno_text(&error);
                    self.notices.error(message([
                        &"unable to unlink old '" as _,
                        &path as _,
                        &"': " as _,
                        &reason.as_str() as _,
                    ]));
                    return Ok(false);
                }
            } else {
                return Ok(true);
            }
        } else if self.not_new {
            return Ok(true);
        }

        create_directories(&path, self.base_dir.len(), self.force, &self.notices)?;
        self.write_entry(index, entry, &mut path, false)
    }

    /// Marks `entry` and every entry of `index` whose path collides with it. Upstream
    /// `mark_colliding_entries`.
    fn mark_colliding_entries(&mut self, index: &Index, entry: &Entry) {
        let ignore_case = self.repository.config.flag("core.ignorecase").ok().flatten().unwrap_or(false);
        self.collided.push(entry.path.clone());
        for dup in index.entries() {
            if self.collided.iter().any(|path| path == &dup.path) {
                continue;
            }
            if dup.assume_valid || dup.skip_worktree {
                continue;
            }
            if paths_collide(&entry.path, &dup.path, ignore_case) {
                self.collided.push(dup.path.clone());
            }
        }
    }

    /// Warns about the paths that collided during a clone checkout. Upstream
    /// `report_collided_checkout`.
    pub(crate) fn report_collided_checkout(&mut self) {
        if self.collided.is_empty() {
            return;
        }
        self.collided.sort();
        self.collided.dedup();
        let mut text = b"the following paths have collided (e.g. case-sensitive paths\non a case-insensitive filesystem) and only one from the same\ncolliding group is in the working tree:\n".to_vec();
        for path in &self.collided {
            text.extend_from_slice(b"\n  '");
            text.extend_from_slice(path);
            text.extend_from_slice(b"'");
        }
        self.notices.warning(text);
    }

    /// Upstream `ie_match_stat` with `CE_MATCH_IGNORE_VALID` and
    /// `CE_MATCH_IGNORE_SKIP_WORKTREE`.
    fn entry_changed(&self, index: &Index, entry: &Entry, meta: &Metadata) -> Result<bool> {
        let mut probe = entry.clone();
        probe.skip_worktree = false;
        Ok(!self.worktree.matches(index, &probe, meta, Trust::Files)?)
    }

    fn read_blob(&mut self, entry: &Entry) -> Option<Vec<u8>> {
        match self.odb.read(&entry.oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob => Some(object.data),
            Ok(_) | Err(ReadError::Corrupt(_)) => {
                let hex = entry.oid.to_string();
                self.notices.error(message([
                    &"unable to read sha1 file of " as _,
                    &entry.path as _,
                    &" (" as _,
                    &hex.as_str() as _,
                    &")" as _,
                ]));
                None
            }
            Err(ReadError::Failed(error)) => {
                self.notices.report(error);
                None
            }
        }
    }

    /// Upstream `write_entry`. The target file name is put in `path`, which for a temporary file
    /// starts empty and receives the new name.
    fn write_entry(&mut self, index: &mut Index, entry: &Entry, path: &mut Vec<u8>, to_tempfile: bool) -> Result<bool> {
        let metadata = CheckoutMetadata {
            blob: (!entry.oid.is_null()).then_some(entry.oid),
            ..CheckoutMetadata::default()
        };
        let mut fstat: Option<Metadata> = None;
        let written = match entry.mode {
            Mode::SYMLINK => {
                let Some(data) = self.read_blob(entry) else { return Ok(false) };
                if !self.worktree.settings().symlinks || to_tempfile {
                    self.write_file_entry(entry, path, to_tempfile, &data, &mut fstat)?
                } else {
                    match symlink(os_str(&data), os_str(path)) {
                        Ok(()) => true,
                        Err(error) => {
                            let reason = errno_text(&error);
                            self.notices.error(message([
                                &"unable to create symlink " as _,
                                &&path[..] as _,
                                &": " as _,
                                &reason.as_str() as _,
                            ]));
                            false
                        }
                    }
                }
            }
            Mode::FILE | Mode::EXECUTABLE => {
                let Some(data) = self.read_blob(entry) else { return Ok(false) };
                let sources =
                    Sources { repository: Some(self.repository), odb: Some(self.odb), index: Some(index) };
                let data = self.converter.convert_to_worktree(sources, &entry.path, data, &metadata)?;
                self.write_file_entry(entry, path, to_tempfile, &data, &mut fstat)?
            }
            Mode::GITLINK => {
                if to_tempfile {
                    self.notices.error(message([
                        &"cannot create temporary submodule " as _,
                        &entry.path as _,
                    ]));
                    return Ok(false);
                }
                if fs::create_dir(Path::new(os_str(path))).is_err() {
                    self.notices.error(message([
                        &"cannot create submodule directory " as _,
                        &&path[..] as _,
                    ]));
                    return Ok(false);
                }
                true
            }
            _ => {
                self.notices.error(message([
                    &"unknown file mode for " as _,
                    &entry.path as _,
                    &" in index" as _,
                ]));
                return Ok(false);
            }
        };
        if !written {
            return Ok(false);
        }
        if self.refresh_cache {
            let meta = match fstat {
                Some(meta) => meta,
                None => match fs::symlink_metadata(Path::new(os_str(&entry.path))) {
                    Ok(meta) => meta,
                    Err(error) => {
                        let reason = errno_text(&error);
                        self.notices.error(message([
                            &"unable to stat just-written file " as _,
                            &entry.path as _,
                            &": " as _,
                            &reason.as_str() as _,
                        ]));
                        return Ok(false);
                    }
                },
            };
            index.record_written(entry, &meta, self.worktree.settings());
        }
        Ok(true)
    }

    fn write_file_entry(
        &mut self,
        entry: &Entry,
        path: &mut Vec<u8>,
        to_tempfile: bool,
        data: &[u8],
        fstat: &mut Option<Metadata>,
    ) -> Result<bool> {
        let symlink = entry.mode != Mode::FILE && entry.mode != Mode::EXECUTABLE;
        if to_tempfile {
            let prefix: &[u8] = if symlink { b".merge_link_" } else { b".merge_file_" };
            return self.write_temporary(prefix, data, path);
        }
        let mode = if !symlink { entry.mode.bits() as u32 } else { 0o666 };
        let mode = if mode & 0o100 != 0 { 0o777 } else { 0o666 };
        let opened = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(Path::new(os_str(path)));
        let mut file = match opened {
            Ok(file) => file,
            Err(error) => {
                let reason = errno_text(&error);
                self.notices.error(message([
                    &"unable to create file " as _,
                    &&path[..] as _,
                    &": " as _,
                    &reason.as_str() as _,
                ]));
                return Ok(false);
            }
        };
        if file.write_all(data).is_err() {
            self.notices.error(message([&"unable to write file " as _, &&path[..] as _]));
            return Ok(false);
        }
        if self.refresh_cache && self.base_dir.is_empty() {
            *fstat = file.metadata().ok();
        }
        Ok(true)
    }

    fn write_temporary(&mut self, prefix: &[u8], data: &[u8], path: &mut Vec<u8>) -> Result<bool> {
        let (name, mut file) = match tempfile::create(prefix) {
            Ok(created) => created,
            Err(error) => {
                let name = [prefix, b"XXXXXX"].concat();
                self.notices.error(message([
                    &"unable to create file " as _,
                    &name as _,
                    &": " as _,
                    &errno_text(&error) as _,
                ]));
                return Ok(false);
            }
        };
        if file.write_all(data).is_err() {
            self.notices.error(message([&"unable to write file " as _, &name as _]));
            return Ok(false);
        }
        *path = name;
        Ok(true)
    }
}

fn os_str(bytes: &[u8]) -> &OsStr {
    OsStr::from_bytes(bytes)
}

/// Whether all components of `name[..len]` exist as directories. The first `prefix_len` bytes
/// are checked with `stat`, the rest with `lstat`. Upstream `has_dirs_only_path`.
fn has_dirs_only_path(name: &[u8], len: usize, prefix_len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let mut match_len = 0_usize;
    while match_len < len {
        loop {
            match_len += 1;
            if !(match_len < len && name[match_len] != b'/') {
                break;
            }
        }
        let component = &name[..match_len];
        let meta = if match_len <= prefix_len {
            fs::metadata(Path::new(os_str(component)))
        } else {
            fs::symlink_metadata(Path::new(os_str(component)))
        };
        match meta {
            Ok(meta) if meta.is_dir() => {
                if match_len >= len {
                    return true;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Upstream `check_path`: refuses to follow symlinks on the way to `path`.
fn check_path(path: &[u8], skiplen: usize) -> io::Result<Metadata> {
    let slash = path[..path.len()].iter().rposition(|&byte| byte == b'/');
    let prefix_len = slash.unwrap_or(0);
    if !has_dirs_only_path(&path[..prefix_len], prefix_len, skiplen) {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    fs::symlink_metadata(Path::new(os_str(path)))
}

/// Upstream `create_directories`.
fn create_directories(path: &[u8], base_dir_len: usize, force: bool, notices: &Notices) -> Result<()> {
    for (at, &byte) in path.iter().enumerate() {
        if byte != b'/' || at == 0 {
            continue;
        }
        let prefix = &path[..at];
        if has_dirs_only_path(prefix, prefix.len(), base_dir_len) {
            continue;
        }
        let directory = Path::new(os_str(prefix));
        match fs::create_dir(directory) {
            Ok(()) => continue,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && force => {
                if let Err(remove_error) = fs::remove_file(directory)
                    && remove_error.kind() != io::ErrorKind::NotFound
                {
                    let reason = errno_text(&remove_error);
                    notices.warning(message([
                        &"unable to unlink '" as _,
                        &prefix as _,
                        &"': " as _,
                        &reason.as_str() as _,
                    ]));
                    return Err(Error::io("cannot create directory at", directory, &remove_error));
                }
                fs::create_dir(directory).map_err(|error| Error::io("cannot create directory at", directory, &error))?;
            }
            Err(error) => return Err(Error::io("cannot create directory at", directory, &error)),
        }
    }
    Ok(())
}

/// Upstream `remove_subtree`.
fn remove_subtree(path: &Path) -> Result<()> {
    let entries = fs::read_dir(path).map_err(|error| Error::io("cannot opendir", path, &error))?;
    for entry in entries {
        let entry = entry.map_err(|error| Error::io("cannot read directory", path, &error))?;
        let child = entry.path();
        let meta = fs::symlink_metadata(&child).map_err(|error| Error::io("cannot lstat", &child, &error))?;
        if meta.is_dir() {
            remove_subtree(&child)?;
        } else {
            fs::remove_file(&child).map_err(|error| Error::io("cannot unlink", &child, &error))?;
        }
    }
    fs::remove_dir(path).map_err(|error| Error::io("cannot rmdir", path, &error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_check_every_component() {
        assert!(has_dirs_only_path(b"", 0, 0));
        let absent = b"/nonexistent-for-xgit-check";
        assert!(!has_dirs_only_path(absent, absent.len(), 0));
    }
}

/// Upstream `paths_collide`: whether two paths name the same or a leading directory of one another.
fn paths_collide(a: &[u8], b: &[u8], ignore_case: bool) -> bool {
    let eq = |x: &[u8], y: &[u8]| {
        if ignore_case {
            x.eq_ignore_ascii_case(y)
        } else {
            x == y
        }
    };
    let sep = |byte: u8| byte == b'/';
    if a.len() == b.len() {
        return eq(a, b);
    }
    if a.len() < b.len() {
        return sep(b[a.len()]) && eq(a, &b[..a.len()]);
    }
    sep(a[b.len()]) && eq(a, &b[..b.len()])
}
