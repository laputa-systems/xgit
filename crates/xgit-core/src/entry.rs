//! Writing one index entry to the worktree, or to a temporary file.
//!
//! Ported from upstream `entry.c`.

use std::ffi::OsStr;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{OpenOptionsExt as _, symlink};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::convert::{CheckoutMetadata, Converter};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::index::{AddOptions, Entry, Index, Stage, Stat, Trust, Worktree};
use crate::interrupt::create_temporary;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError};
use crate::repository::Repository;
use crate::tree::Mode;
use crate::{Error, Result};

const X_COUNT: usize = 6;
const TEMP_FILE: &[u8] = b".merge_file_XXXXXX";
const TEMP_LINK: &[u8] = b".merge_link_XXXXXX";
const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const MAX_ATTEMPTS: usize = 16384;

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
    worktree: Worktree<'a>,
    converter: Converter,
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
            worktree,
            converter,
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

    /// Upstream `ie_match_stat` with `CE_MATCH_IGNORE_VALID` and
    /// `CE_MATCH_IGNORE_SKIP_WORKTREE`.
    fn entry_changed(&self, index: &Index, entry: &Entry, meta: &Metadata) -> Result<bool> {
        let mut probe = entry.clone();
        probe.skip_worktree = false;
        Ok(!self.worktree.matches(index, &probe, meta, Trust::Files)?)
    }

    /// Upstream reads a missing `.gitattributes` from the index; attributes cannot yet.
    fn check_attributes_are_on_disk(&self, index: &Index, path: &[u8]) -> Result<()> {
        let slashes = path.iter().enumerate().filter(|&(_, &byte)| byte == b'/').map(|(at, _)| at + 1);
        for start in std::iter::once(0).chain(slashes) {
            let name = [&path[..start], b".gitattributes"].concat();
            if name == path {
                continue;
            }
            if index.find(&name, Stage::Merged)?.is_some() && self.worktree.lstat(&name).is_err() {
                return Err(Error::Unsupported(message([
                    &"reading attributes from the index: " as _,
                    &name as _,
                ])));
            }
        }
        Ok(())
    }

    fn read_blob(&mut self, entry: &Entry) -> Option<Vec<u8>> {
        match self.odb.read(&entry.oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Blob => Some(object.data),
            Ok(Some(_)) => None,
            Ok(None) | Err(ReadError::Corrupt(_)) => {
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
                self.check_attributes_are_on_disk(index, &entry.path)?;
                let Some(data) = self.read_blob(entry) else { return Ok(false) };
                let data = self.converter.convert_to_worktree(&entry.path, data, &metadata)?;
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
                if let Err(error) = fs::create_dir(Path::new(os_str(path))) {
                    let _ = error;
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
            let mut updated = entry.clone();
            updated.stat = Stat::from_metadata(&meta);
            updated.assume_valid = entry.assume_valid || self.worktree.settings().assume_unchanged;
            updated.uptodate = meta.is_file();
            index.add(updated, AddOptions::default(), self.worktree.settings())?;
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
            let template = if symlink { TEMP_LINK } else { TEMP_FILE };
            return self.create_temp(template, data, path, false);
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
        if let Err(error) = file.write_all(data) {
            let _ = error;
            self.notices.error(message([&"unable to write file " as _, &&path[..] as _]));
            return Ok(false);
        }
        if self.refresh_cache && self.base_dir.is_empty() {
            *fstat = file.metadata().ok();
        }
        Ok(true)
    }

    fn create_temp(&mut self, template: &[u8], data: &[u8], path: &mut Vec<u8>, _link: bool) -> Result<bool> {
        let mut last_error: Option<io::Error> = None;
        for _ in 0..MAX_ATTEMPTS {
            let candidate = temp_name(template, random_value());
            let file_path = std::path::PathBuf::from(os_str(&candidate));
            let opened = create_temporary(&file_path, || {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&file_path)
            });
            match opened {
                Ok(mut file) => {
                    if file.write_all(data).is_err() {
                        self.notices.error(message([&"unable to write file " as _, &candidate as _]));
                        return Ok(false);
                    }
                    *path = candidate;
                    return Ok(true);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last_error = Some(error),
                Err(error) => {
                    last_error = Some(error);
                    break;
                }
            }
        }
        let reason = last_error.as_ref().map(errno_text).unwrap_or_else(|| "File exists".to_owned());
        self.notices.error(message([
            &"unable to create file " as _,
            &template as _,
            &": " as _,
            &reason.as_str() as _,
        ]));
        Ok(false)
    }
}

fn random_value() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let count = NEXT.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let mut value = pid.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ count.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^ (value >> 27)
}

fn temp_name(template: &[u8], mut value: u64) -> Vec<u8> {
    let mut candidate = template.to_vec();
    let count = LETTERS.len() as u64;
    for slot in &mut candidate[template.len() - X_COUNT..] {
        *slot = LETTERS[(value % count) as usize];
        value /= count;
    }
    candidate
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
    fn temporary_names_replace_only_the_six_trailing_letters() {
        let name = temp_name(TEMP_FILE, 0);
        assert_eq!(name.len(), TEMP_FILE.len());
        assert_eq!(&name[..TEMP_FILE.len() - X_COUNT], &TEMP_FILE[..TEMP_FILE.len() - X_COUNT]);
        assert!(name[TEMP_FILE.len() - X_COUNT..].iter().all(|byte| LETTERS.contains(byte)));
        let link = temp_name(TEMP_LINK, u64::MAX);
        assert_eq!(link.len(), TEMP_LINK.len());
    }

    #[test]
    fn directories_check_every_component() {
        assert!(has_dirs_only_path(b"", 0, 0));
        let absent = b"/nonexistent-for-xgit-check";
        assert!(!has_dirs_only_path(absent, absent.len(), 0));
    }
}
