use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use super::{Entry, FSMONITOR, Index, SPLIT_INDEX, UNTRACKED_CACHE};
use crate::config::{self, Config};
use crate::durability::Durability;
use crate::environment::Environment;
use crate::error::message;
use crate::lockfile::LockOptions;
use crate::number;
use crate::odb::Notices;
use crate::permissions::Sharing;
use crate::repository::Repository;
use crate::{Error, Result};

const DEFAULT_VERSION: u32 = 3;
const HOOK: &str = "post-index-change";

/// Everything outside the index that decides what its file looks like: configuration,
/// environment and hooks.
#[derive(Clone, Debug)]
pub struct WritePolicy {
    pub(super) durability: Durability,
    /// The version for an index that had no file, or the warning about a bad setting.
    default_version: std::result::Result<u32, String>,
    /// `index.skipHash`: write zeros in place of the checksum.
    pub(super) skip_hash: bool,
    /// `index.threads`, where 0 means one for each processor.
    pub(super) threads: Option<i64>,
    pub(super) records_end_of_entries: bool,
    pub(super) records_entry_offsets: bool,
    pub(super) allows_null_ids: bool,
    lock: LockOptions,
    drops_untracked_cache: bool,
    drops_split_index: bool,
}

impl WritePolicy {
    /// # Errors
    ///
    /// [`Error::Unsupported`] when a setting asks for a part of the index, or a hook asks for a
    /// call, that xgit does not have yet.
    pub fn load(repository: &Repository, environment: &Environment, notices: &Notices) -> Result<Self> {
        let config = &repository.config;
        let many_files = config.flag("feature.manyfiles")?.unwrap_or(false);
        let split_index = maybe_flag(config, "core.splitindex");
        let untracked_cache = match config.string("core.untrackedcache")? {
            Some(value) => config::parse_bool(value).or(many_files.then_some(true)),
            None => many_files.then_some(true),
        };
        if split_index == Some(true) || environment.flag("GIT_TEST_SPLIT_INDEX", false)? {
            return Err(Error::unsupported("writing a split index (core.splitIndex)"));
        }
        if untracked_cache == Some(true) {
            return Err(Error::unsupported("the untracked cache (core.untrackedCache or feature.manyFiles)"));
        }
        if wants_fsmonitor(config, environment)? {
            return Err(Error::unsupported("the file system monitor (core.fsmonitor)"));
        }
        if wants_sparse_index(config, environment)? {
            return Err(Error::unsupported("writing a sparse index (index.sparse)"));
        }
        refuse_hook(repository, environment)?;

        let threads = threads(config, environment)?;
        let has_threads = threads.is_some_and(|threads| threads != 1);
        Ok(Self {
            durability: Durability::from_config(config, environment, notices)?,
            default_version: default_version(config, environment, many_files)?,
            skip_hash: config.flag("index.skiphash")?.unwrap_or(many_files),
            threads,
            records_end_of_entries: config.flag("index.recordendofindexentries")?.unwrap_or(has_threads),
            records_entry_offsets: config.flag("index.recordoffsettable")?.unwrap_or(has_threads),
            allows_null_ids: environment.flag("GIT_ALLOW_NULL_SHA1", false)?,
            lock: LockOptions {
                sharing: Sharing::from_config(config)?,
                record_pid: config.flag("core.lockfilepid")?.unwrap_or(false),
                ..LockOptions::default()
            },
            drops_untracked_cache: untracked_cache == Some(false),
            drops_split_index: split_index == Some(false),
        })
    }

    pub fn lock_options(&self) -> LockOptions {
        self.lock
    }

    /// Applies the settings to an index that was just read and is about to change.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] for an index that could not be written back.
    pub fn prepare(&self, index: &mut Index) -> Result<()> {
        let is_directory = |entry: &Entry| entry.mode.is_directory();
        if index.is_sparse() || index.entries().iter().any(is_directory) {
            return Err(Error::unsupported("changing a sparse index"));
        }
        index.remove_extension(FSMONITOR);
        if self.drops_untracked_cache {
            index.remove_extension(UNTRACKED_CACHE);
        }
        if self.drops_split_index {
            index.remove_extension(SPLIT_INDEX);
        }
        match index.extension(SPLIT_INDEX) {
            Some(_) => Err(Error::unsupported("writing a split index")),
            None => Ok(()),
        }
    }

    /// Upstream `get_index_format_default`.
    pub(super) fn default_version(&self, notices: &Notices) -> u32 {
        match &self.default_version {
            Ok(version) => *version,
            Err(warning) => {
                notices.warning(warning.as_str());
                DEFAULT_VERSION
            }
        }
    }
}

impl Index {
    /// Removes the untracked cache, as `core.untrackedCache=false` does.
    pub fn remove_untracked_cache(&mut self) {
        self.remove_extension(UNTRACKED_CACHE);
    }
}

/// `None` also for a value that is not a boolean. Upstream `repo_config_get_maybe_bool`.
fn maybe_flag(config: &Config, key: &str) -> Option<bool> {
    config.get(key).and_then(|entry| entry.value.as_deref().map_or(Some(true), config::parse_bool))
}

fn default_version(
    config: &Config,
    environment: &Environment,
    many_files: bool,
) -> Result<std::result::Result<u32, String>> {
    let checked = |version: Option<u32>, source: &str| {
        version.filter(|version| (2..=4).contains(version)).ok_or_else(|| {
            format!("{source} set, but the value is invalid.\nUsing version {DEFAULT_VERSION}")
        })
    };
    if let Some(text) = environment.get("GIT_INDEX_VERSION") {
        let number = number::leading_decimal(text.as_bytes()).filter(|&(_, end)| end == text.len());
        let version = number.and_then(|(version, _)| u32::try_from(version).ok());
        return Ok(checked(version, "GIT_INDEX_VERSION"));
    }
    Ok(match config.integer("index.version")? {
        Some(version) if version >= 0 => checked(u32::try_from(version).ok(), "index.version"),
        Some(_) => Ok(DEFAULT_VERSION),
        None if many_files => Ok(4),
        None => Ok(DEFAULT_VERSION),
    })
}

/// Upstream `repo_config_get_index_threads`.
fn threads(config: &Config, environment: &Environment) -> Result<Option<i64>> {
    if let Some(text) = environment.get("GIT_TEST_INDEX_THREADS") {
        let threads = config::parse_integer(text.as_bytes())
            .ok_or_else(|| Error::fatal("failed to parse GIT_TEST_INDEX_THREADS"))?;
        if threads != 0 {
            return Ok(Some(threads));
        }
    }
    let Some(entry) = config.get("index.threads") else { return Ok(None) };
    let is_number = entry.value.as_deref().is_some_and(|value| config::parse_integer(value).is_some());
    Ok(Some(if is_number { entry.integer()? } else { i64::from(!entry.flag()?) }))
}

/// Upstream `lookup_fsmonitor_settings`: a boolean, or the path of a hook.
fn wants_fsmonitor(config: &Config, environment: &Environment) -> Result<bool> {
    let Some(entry) = config.get("core.fsmonitor") else {
        return Ok(environment.get("GIT_TEST_FSMONITOR").is_some_and(|hook| !hook.is_empty()));
    };
    match maybe_flag(config, "core.fsmonitor") {
        Some(enabled) => Ok(enabled),
        None => Ok(!entry.path(environment)?.as_os_str().is_empty()),
    }
}

/// Whether upstream would try to convert the index. Upstream `is_sparse_index_allowed`, without
/// reading the patterns.
fn wants_sparse_index(config: &Config, environment: &Environment) -> Result<bool> {
    let is_cone = config.flag("core.sparsecheckout")?.unwrap_or(false)
        && config.flag("core.sparsecheckoutcone")?.unwrap_or(true);
    let configured = config.flag("index.sparse")?.unwrap_or(false);
    Ok(environment.flag("GIT_TEST_SPARSE_INDEX", configured)? && is_cone)
}

/// Fails if a hook must run after the index is written.
fn refuse_hook(repository: &Repository, environment: &Environment) -> Result<()> {
    let config = &repository.config;
    let is_configured = config.entries().iter().any(|entry| {
        entry.key.starts_with(b"hook.")
            && entry.key.ends_with(b".event")
            && entry.value.as_deref() == Some(HOOK.as_bytes())
    });
    let directory = match config.get("core.hookspath") {
        Some(entry) => {
            let base = repository.work_tree.as_deref().unwrap_or(&repository.git_dir);
            base.join(entry.path(environment)?)
        }
        None => repository.common_dir.join("hooks"),
    };
    if is_configured || is_executable(&directory.join(OsStr::from_bytes(HOOK.as_bytes()))) {
        return Err(Error::Unsupported(message([&"running the hook " as _, &HOOK as _])));
    }
    Ok(())
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}
