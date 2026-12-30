//! Comparing entries with the files of a worktree and turning files into objects.

use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use super::stat::Changes;
use super::{Entry, Index, Settings, Stage, Stat, entry_mode};
use crate::attributes::Sources;
use crate::convert::Converter;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::loose;
use crate::object::{self, ObjectKind};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{Refs, Resolution};
use crate::repository::{Discovery, Repository};
use crate::tree::Mode;
use crate::{Error, Result};

/// Whether a directory on the way to `path` under `root` is a symlink. Upstream
/// `has_symlink_leading_path`.
pub(crate) fn is_beyond_symlink(root: Option<&Path>, path: &[u8]) -> bool {
    let Some(root) = root else { return false };
    for (at, _) in path.iter().enumerate().filter(|&(at, &byte)| at > 0 && byte == b'/') {
        match fs::symlink_metadata(root.join(OsStr::from_bytes(&path[..at]))) {
            Ok(meta) if meta.is_dir() => {}
            Ok(meta) => return meta.is_symlink(),
            Err(_) => return false,
        }
    }
    false
}

/// The files that index entries stand for, and what it takes to read them as Git does.
pub struct Worktree<'a> {
    /// `None` in a bare repository, where every file is missing.
    root: Option<&'a Path>,
    repository: &'a Repository,
    settings: Settings,
    converter: Converter,
    odb: &'a Odb,
    writer: loose::Writer<'a>,
    empty_blob: Oid,
    fsmonitor: bool,
}

/// Which marks do not count when an entry is compared. Upstream `CE_MATCH_IGNORE_VALID`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    /// An entry marked as assumed valid matches.
    Marks,
    /// Only one marked with skip-worktree does.
    Files,
}

impl<'a> Worktree<'a> {
    pub fn open(repository: &'a Repository, environment: &Environment, odb: &'a Odb) -> Result<Self> {
        let config = &repository.config;
        let root = repository.work_tree.as_deref();
        Ok(Self {
            root,
            repository,
            settings: Settings::from_config(config)?,
            converter: Converter::load(environment, config, Some(repository), odb.notices())?,
            odb,
            writer: loose::Writer::open(odb, config, environment)?,
            empty_blob: object::hash_object(odb.hash(), ObjectKind::Blob, b"")?,
            fsmonitor: super::fsmonitor_enabled(repository, environment),
        })
    }

    fn sources<'s>(&'s self, index: &'s Index) -> Sources<'s> {
        Sources { repository: Some(self.repository), odb: Some(self.odb), index: Some(index) }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub(crate) fn odb(&self) -> &'a Odb {
        self.odb
    }

    /// Starts an object transaction for the objects staged through this worktree.
    pub fn begin_transaction(&self) -> Result<()> {
        self.writer.begin_transaction()
    }

    /// Publishes the objects staged under the pending transaction all at once.
    pub fn commit_transaction(&self) -> Result<()> {
        self.writer.commit_transaction()
    }

    /// Discards the pending transaction and unpublished objects.
    pub fn abort_transaction(&self) {
        self.writer.abort_transaction()
    }

    fn file(&self, path: &[u8]) -> io::Result<PathBuf> {
        let root = self.root.ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        Ok(root.join(OsStr::from_bytes(path)))
    }

    pub fn lstat(&self, path: &[u8]) -> io::Result<Metadata> {
        fs::symlink_metadata(self.file(path)?)
    }

    /// Whether a directory on the way to `path` is a symlink. Upstream
    /// `has_symlink_leading_path`.
    pub fn is_beyond_symlink(&self, path: &[u8]) -> bool {
        is_beyond_symlink(self.root, path)
    }

    /// The mode for an entry made from a file, given the entry it replaces. Upstream
    /// `ce_mode_from_stat`.
    pub fn mode(&self, old: Option<&Entry>, meta: &Metadata) -> Mode {
        let old = old.map(|entry| entry.mode);
        if meta.is_dir() {
            return Mode::GITLINK;
        }
        if meta.is_file() && !self.settings.symlinks && old == Some(Mode::SYMLINK) {
            return Mode::SYMLINK;
        }
        if meta.is_file() && !self.settings.trust_executable {
            return old.filter(|mode| matches!(*mode, Mode::FILE | Mode::EXECUTABLE)).unwrap_or(Mode::FILE);
        }
        entry_mode(meta.permissions().mode())
    }

    /// A merged entry for a file whose object is known. Upstream `fill_stat_cache_info`.
    pub fn entry(&self, path: &[u8], mode: Mode, oid: Oid, meta: &Metadata) -> Entry {
        Entry {
            stat: Stat::from_metadata(meta),
            assume_valid: self.settings.assume_unchanged,
            uptodate: meta.is_file(),
            fsmonitor_valid: self.fsmonitor && meta.is_file() && mode != Mode::GITLINK,
            ..Entry::new(path.to_vec(), Stage::Merged, mode, oid)
        }
    }

    /// The id of the object that a file becomes: a blob, or the commit a submodule has checked
    /// out. Upstream `index_path`.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] with upstream's reason when the file cannot become an object.
    pub fn hash_file(&self, index: &Index, path: &[u8], meta: &Metadata, storage: Storage) -> Result<Oid> {
        let failed = |action: &str, error: &io::Error| {
            let reason = errno_text(error);
            Error::failed(message([&action as _, &"(\"" as _, &path as _, &"\"): " as _, &reason as _]))
        };
        let about = |text: &str| Error::failed(message([&path as _, &text as _]));
        if meta.is_dir() {
            let oid = self.checked_out_commit(path)?.ok_or_else(|| {
                Error::failed(message([&"'" as _, &path as _, &"' does not have a commit checked out" as _]))
            })?;
            if oid.kind() != self.odb.hash() {
                return Err(Error::failed("cannot add a submodule of a different hash algorithm"));
            }
            return Ok(oid);
        }
        let data = if meta.is_file() {
            let threshold = self.repository.config.big_file_threshold()?;
            if meta.len() > threshold
                && !self.converter.would_convert_to_git(self.sources(index), path)?
            {
                return match storage {
                    Storage::HashOnly => self.hash_large_file(path, meta.len(), &failed),
                    Storage::Write | Storage::Temporary => {
                        let file_path = self.file(path).map_err(|error| failed("open", &error))?;
                        let mut file = File::open(file_path).map_err(|error| failed("open", &error))?;
                        self.writer.write_blob_file(&mut file, meta.len(), || {
                            about(": failed to insert into database")
                        })
                    }
                };
            }
            let data = self.file(path).and_then(fs::read).map_err(|error| failed("open", &error))?;
            self.converter.convert_to_git(self.sources(index), path, data, storage)?
        } else if meta.is_symlink() {
            let target = self.file(path).and_then(fs::read_link).map_err(|error| failed("readlink", &error))?;
            target.as_os_str().as_bytes().to_vec()
        } else {
            return Err(about(": unsupported file type"));
        };
        match storage {
            Storage::HashOnly => object::hash_object(self.odb.hash(), ObjectKind::Blob, &data),
            Storage::Write | Storage::Temporary => {
                self.writer.write(ObjectKind::Blob, &data, || about(": failed to insert into database"))
            }
        }
    }

    fn hash_large_file(
        &self,
        path: &[u8],
        size: u64,
        failed: &impl Fn(&str, &io::Error) -> Error,
    ) -> Result<Oid> {
        let file_path = self.file(path).map_err(|error| failed("open", &error))?;
        let mut file = File::open(file_path).map_err(|error| failed("open", &error))?;
        let mut hasher = self.odb.hash().hasher();
        hasher.update(format!("blob {size}\0").as_bytes());
        let mut buffer = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let read = file.read(&mut buffer).map_err(|error| failed("read", &error))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            total += read as u64;
        }
        if total != size {
            return Err(Error::failed(format!(
                "read {total} bytes of object data, but expected {size}"
            )));
        }
        hasher
            .finish()
            .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))
    }

    /// The commit that a submodule has checked out. See [`checked_out_commit`].
    pub fn checked_out_commit(&self, path: &[u8]) -> Result<Option<Oid>> {
        self.file(path).map_or(Ok(None), |directory| checked_out_commit(&directory))
    }

    /// Whether the file differs from the entry, as far as its status can tell; the content is
    /// read only when the status cannot be trusted. Upstream `ie_match_stat`.
    pub(super) fn compare(&self, index: &Index, entry: &Entry, meta: &Metadata, trust: Trust) -> Result<Changes> {
        if entry.skip_worktree || entry.assume_valid && trust == Trust::Marks || entry.fsmonitor_valid {
            return Ok(Changes::NONE);
        }
        if entry.intent_to_add {
            return Ok(Changes::DATA | Changes::TYPE | Changes::MODE);
        }
        let changes = self.compare_status(entry, meta)?;
        if !changes.any() && index.is_racy(entry, &self.settings) {
            return self.compare_content(index, entry, meta);
        }
        Ok(changes)
    }

    /// Whether the file is known to match the entry without being updated.
    pub fn matches(&self, index: &Index, entry: &Entry, meta: &Metadata, trust: Trust) -> Result<bool> {
        Ok(!self.compare(index, entry, meta, trust)?.any())
    }

    /// Whether the entry's recorded stat data equals the file's. Upstream `match_stat_data`.
    pub(crate) fn stat_matches(&self, entry: &Entry, meta: &Metadata) -> bool {
        !entry.stat.compare(&Stat::from_metadata(meta), &self.settings).any()
    }

    /// Whether the file differs from what the entry records, reading the content when the
    /// status alone cannot tell. Upstream `ie_modified` with no options.
    pub fn ie_modified(&self, index: &Index, entry: &Entry, meta: &Metadata) -> Result<bool> {
        let changes = self.compare(index, entry, meta, Trust::Marks)?;
        self.is_modified(index, entry, meta, changes)
    }

    /// Whether a file with these changes needs a new object or mode, and not only new status
    /// data. Upstream `ie_modified`.
    pub(super) fn is_modified(&self, index: &Index, entry: &Entry, meta: &Metadata, changes: Changes) -> Result<bool> {
        if !changes.any() {
            return Ok(false);
        }
        if changes.has(Changes::MODE | Changes::TYPE) {
            return Ok(true);
        }
        let is_size_known = entry.mode == Mode::GITLINK || entry.stat.size != 0;
        if changes.has(Changes::DATA)
            && is_size_known
            && !(meta.is_file() && self.converter.would_convert_to_git(self.sources(index), &entry.path)?)
        {
            return Ok(true);
        }
        Ok(self.compare_content(index, entry, meta)?.any())
    }

    /// Upstream `ce_match_stat_basic`.
    fn compare_status(&self, entry: &Entry, meta: &Metadata) -> Result<Changes> {
        let mut changes = Changes::NONE;
        match entry.mode {
            Mode::FILE | Mode::EXECUTABLE => {
                let is_executable = meta.permissions().mode() & 0o100 != 0;
                if !meta.is_file() {
                    changes |= Changes::TYPE;
                }
                if self.settings.trust_executable && is_executable != (entry.mode == Mode::EXECUTABLE) {
                    changes |= Changes::MODE;
                }
            }
            Mode::SYMLINK => {
                if !meta.is_symlink() && (self.settings.symlinks || !meta.is_file()) {
                    changes |= Changes::TYPE;
                }
            }
            Mode::GITLINK if !meta.is_dir() => return Ok(Changes::TYPE),
            Mode::GITLINK => return self.compare_commit(entry),
            _ => return Err(Error::unsupported("comparing a sparse directory with the worktree")),
        }
        changes |= entry.stat.compare(&Stat::from_metadata(meta), &self.settings);
        if entry.stat.size == 0 && entry.oid != self.empty_blob {
            changes |= Changes::DATA;
        }
        Ok(changes)
    }

    /// Upstream `ce_modified_check_fs`.
    fn compare_content(&self, index: &Index, entry: &Entry, meta: &Metadata) -> Result<Changes> {
        let path = entry.path.as_slice();
        let is_same = if meta.is_file() {
            match self.hash_file(index, path, meta, Storage::HashOnly) {
                Ok(oid) => oid == entry.oid,
                Err(Error::Failed { .. }) => false,
                Err(error) => return Err(error),
            }
        } else if meta.is_symlink() {
            match self.file(path).and_then(fs::read_link) {
                Ok(target) => {
                    let object = self.odb.read(&entry.oid)?;
                    object.is_some_and(|object| object.data == target.as_os_str().as_bytes())
                }
                Err(_) => false,
            }
        } else if meta.is_dir() && entry.mode == Mode::GITLINK {
            return self.compare_commit(entry);
        } else {
            return Ok(Changes::TYPE);
        };
        Ok(if is_same { Changes::NONE } else { Changes::DATA })
    }

    /// A submodule that is not there counts as unchanged. Upstream `ce_compare_gitlink`.
    fn compare_commit(&self, entry: &Entry) -> Result<Changes> {
        let commit = self.checked_out_commit(&entry.path)?;
        Ok(if commit.is_some_and(|oid| oid != entry.oid) { Changes::DATA } else { Changes::NONE })
    }

    /// Whether an entry whose status matches its file has other content, so that the status must
    /// not be written. Upstream `ce_smudge_racily_clean_entry`.
    pub(super) fn is_falsely_clean(&self, index: &Index, entry: &Entry) -> Result<bool> {
        let Ok(meta) = self.lstat(&entry.path) else { return Ok(false) };
        Ok(!self.compare_status(entry, &meta)?.any() && self.compare_content(index, entry, &meta)?.any())
    }
}

/// The commit that `HEAD` of the repository in `directory` leads to; `None` without a commit and
/// for a repository that is missing or invalid, which upstream does not tell apart. Upstream
/// `repo_resolve_gitlink_ref`.
pub fn checked_out_commit(directory: &Path) -> Result<Option<Oid>> {
    let git_dir = directory.join(".git");
    match fs::metadata(&git_dir) {
        Ok(_) => {}
        Err(error) if is_missing(&error) => return Ok(None),
        Err(error) => return Err(Error::io("could not open", &git_dir, &error)),
    }
    let mut environment = Environment::default();
    environment.set("GIT_DIR", git_dir);
    environment.set("GIT_IMPLICIT_WORK_TREE", "0");
    environment.set("GIT_CONFIG_NOSYSTEM", "1");
    environment.set("GIT_CONFIG_GLOBAL", "/dev/null");
    let repository = match Repository::discover(&environment, directory) {
        Ok(Discovery::Found(repository)) => repository,
        Ok(Discovery::NotFound(_)) | Err(Error::Fatal(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    match Refs::open(&repository)?.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } if !oid.is_null() => Ok(Some(oid)),
        _ => Ok(None),
    }
}

/// What becomes of the object that a file is turned into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Storage {
    /// Written as when staging an index entry, so conversion problems are fatal.
    Write,
    /// Only hashed; conversion problems are reported and the content is kept.
    HashOnly,
    /// Written only for a later step of the same command, with comparison conversion:
    /// conversion problems are reported and line-ending loss warns instead of failing.
    Temporary,
}

/// Whether the error means that there is no such file. Upstream `is_missing_file_error`.
pub fn is_missing(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}
