use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use super::{Extension, FSMONITOR, Index, UNTRACKED_CACHE};
use crate::config::{self, Config};
use crate::durability::Durability;
use crate::environment::Environment;
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::lockfile::LockOptions;
use crate::number;
use crate::odb::Notices;
use crate::permissions::Sharing;
use crate::repository::Repository;
use crate::{Error, Result};

const DEFAULT_VERSION: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SplitSetting {
    Keep,
    Enable,
    Disable,
}

/// `core.splitIndex` as a boolean; unset or invalid keeps the index as it is.
pub(super) fn configured_split(config: &Config) -> SplitSetting {
    match maybe_flag(config, "core.splitindex") {
        Some(true) => SplitSetting::Enable,
        Some(false) => SplitSetting::Disable,
        None => SplitSetting::Keep,
    }
}

/// Everything outside the index that decides what its file looks like: configuration,
/// environment and hooks.
#[derive(Clone, Debug)]
pub struct WritePolicy<'a> {
    repository: &'a Repository,
    environment: Environment,
    /// Where the user started, from the root of the worktree.
    prefix: OsString,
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
    split_setting: SplitSetting,
    fsmonitor: bool,
    sparse_write: super::sparse::SparseWrite,
    /// Upstream `istate->updated_workdir`: the command that writes the index changed files in
    /// the worktree too, which the post-index-change hook is told.
    updated_workdir: Cell<bool>,
}

impl<'a> WritePolicy<'a> {
    /// # Errors
    ///
    /// [`Error::Unsupported`] when a setting asks for a part of the index that xgit does not have
    /// yet.
    pub fn load(
        repository: &'a Repository,
        environment: &Environment,
        prefix: &OsStr,
        notices: &Notices,
    ) -> Result<Self> {
        let config = &repository.config;
        let many_files = config.flag("feature.manyfiles")?.unwrap_or(false);
        let split_setting = configured_split(config);
        let untracked_cache = match config.string("core.untrackedcache")? {
            Some(value) => config::parse_bool(value).or(many_files.then_some(true)),
            None => many_files.then_some(true),
        };
        let fsmonitor = wants_fsmonitor(config, environment)?;
        let threads = threads(config, environment)?;
        let has_threads = threads.is_some_and(|threads| threads != 1);
        Ok(Self {
            repository,
            environment: environment.clone(),
            prefix: prefix.to_owned(),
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
            split_setting,
            fsmonitor,
            sparse_write: super::sparse::SparseWrite::Config,
            updated_workdir: Cell::new(false),
        })
    }

    pub(crate) fn repository(&self) -> &'a Repository {
        self.repository
    }

    pub(crate) fn environment(&self) -> &Environment {
        &self.environment
    }

    pub(crate) fn sparse_write(&self) -> super::sparse::SparseWrite {
        self.sparse_write
    }

    /// Stops the automatic collapse on write; the caller shapes the index itself.
    pub(crate) fn forbid_sparse_write(&mut self) {
        self.sparse_write = super::sparse::SparseWrite::Forbidden;
    }

    pub fn lock_options(&self) -> LockOptions {
        self.lock
    }

    /// Records that the worktree is updated by this write, upstream `unpack_trees` setting
    /// `updated_workdir` on the destination index.
    pub fn mark_worktree_updated(&self) {
        self.updated_workdir.set(true);
    }

    /// Applies the settings to an index that was just read and is about to change.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] for an index that could not be written back.
    pub fn prepare(&self, index: &mut Index) -> Result<()> {
        if !self.fsmonitor {
            index.remove_extension(FSMONITOR);
        }
        if self.drops_untracked_cache {
            index.remove_extension(UNTRACKED_CACHE);
        }
        match self.split_setting {
            SplitSetting::Keep => {}
            SplitSetting::Enable => index.add_split_index(),
            SplitSetting::Disable => index.remove_split_index(),
        }
        Ok(())
    }

    /// Runs the hook that follows a written index. Its exit status does not matter.
    pub(super) fn run_hook(&self, updated_skip_worktree: bool, notices: &Notices) -> Result<()> {
        let config = &self.repository.config;
        let place = Place {
            repository: Some(self.repository),
            directory: &self.repository.setup.directory,
            prefix: self.prefix.clone(),
        };
        let updated_workdir = self.updated_workdir.replace(false);
        let arguments = [
            if updated_workdir { "1" } else { "0" },
            if updated_skip_worktree { "1" } else { "0" },
        ]
        .map(OsString::from);
        let options = RunOptions { arguments: &arguments, ..RunOptions::default() };
        Hooks::load(place, config, &self.environment, hooks::advises(config)?, notices)?
            .run(OsStr::new("post-index-change"), &options)?;
        Ok(())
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

    /// Replaces an extension's content, which is a reason to write the index.
    pub fn set_extension(&mut self, signature: [u8; 4], data: Vec<u8>) {
        self.remove_extension(signature);
        self.extensions.push(Extension { signature, data });
        self.changed = true;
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
        None => Ok(entry.path(environment)?.is_some_and(|path| !path.as_os_str().is_empty())),
    }
}

