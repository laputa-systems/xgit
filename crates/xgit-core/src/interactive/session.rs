//! Reading and writing the index and producing diffs for the interactive commands.

use std::ffi::{OsStr, OsString};
use std::io::{BufRead, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::attributes::{Attributes, Sources};
use crate::diff::{self, DiffEnv, Options as DiffOptions};
use crate::diff_lib::{self, DiffFilesOptions, DiffIndexOptions};
use crate::environment::Environment;
use crate::index::{FullIndex, Index, RefreshOptions, Worktree, WritePolicy};
use crate::lockfile::Lock;
use crate::object::{self, ObjectKind};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pathspec::{Item, Magic, Pathspec};
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::{Error, Result};

pub(crate) struct Session<'a> {
    pub environment: &'a Environment,
    pub repository: &'a Repository,
    pub odb: &'a Odb,
    pub directory: PathBuf,
    pub prefix: Vec<u8>,
}

impl<'a> Session<'a> {
    pub fn new(
        environment: &'a Environment,
        repository: &'a Repository,
        odb: &'a Odb,
        directory: &Path,
        prefix: &[u8],
    ) -> Self {
        Self {
            environment,
            repository,
            odb,
            directory: directory.to_owned(),
            prefix: prefix.to_vec(),
        }
    }

    pub fn index_path(&self) -> PathBuf {
        Index::path(self.repository, self.environment, &self.directory)
    }

    pub fn read_index(&self) -> Result<Index> {
        let path = self.index_path();
        Index::read_with_sparsity(
            self.repository,
            self.environment,
            self.odb,
            &path,
            FullIndex::NotRequired,
        )
    }

    pub fn locked_index<T>(
        &self,
        write: bool,
        act: impl FnOnce(&mut Index, &Worktree<'_>) -> Result<T>,
    ) -> Result<T> {
        let prefix = OsStr::from_bytes(&self.prefix);
        let policy =
            WritePolicy::load(self.repository, self.environment, prefix, self.odb.notices())?;
        let path = self.index_path();
        let lock = Lock::acquire(&path, policy.lock_options())?;
        let mut index = Index::read_with_sparsity(
            self.repository,
            self.environment,
            self.odb,
            &path,
            FullIndex::NotRequired,
        )?;
        policy.prepare(&mut index)?;
        let worktree = Worktree::open(self.repository, self.environment, self.odb)?;
        worktree.begin_transaction()?;
        match act(&mut index, &worktree) {
            Ok(value) => {
                worktree.commit_transaction()?;
                if write || index.is_changed() {
                    index.write(
                        lock,
                        &policy,
                        &worktree,
                        self.odb.notices(),
                        || Error::fatal("unable to write new index file"),
                    )?;
                }
                Ok(value)
            }
            Err(error) => {
                worktree.abort_transaction();
                Err(error)
            }
        }
    }

    pub fn refresh_and_write(&self, index: &mut Index, worktree: &Worktree<'_>) -> Result<()> {
        let _ = index.refresh(worktree, RefreshOptions::default())?;
        let prefix = OsStr::from_bytes(&self.prefix);
        let policy =
            WritePolicy::load(self.repository, self.environment, prefix, self.odb.notices())?;
        let path = self.index_path();
        let lock = Lock::acquire(&path, policy.lock_options())?;
        policy.prepare(index)?;
        index.write(
            lock,
            &policy,
            worktree,
            self.odb.notices(),
            || Error::fatal("unable to write new index file"),
        )
    }

    pub fn diff_options(&self) -> DiffOptions {
        let mut options = DiffOptions::new();
        options.output_format = diff::DIFF_FORMAT_PATCH;
        options.detect_rename = 0;
        options.pathspec = Pathspec::default();
        options
    }

    fn diff_env<'b>(&'b self, index: &'b Index, attributes: &'b Attributes) -> DiffEnv<'b> {
        let quote_path = self.repository.config.flag("core.quotepath").unwrap_or(None).unwrap_or(true);
        let ellipsis = self
            .environment
            .get("GIT_PRINT_SHA1_ELLIPSIS")
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"yes"));
        DiffEnv {
            odb: self.odb,
            config: &self.repository.config,
            attributes: Some(attributes),
            sources: Sources {
                repository: Some(self.repository),
                odb: Some(self.odb),
                index: Some(index),
            },
            quote_path,
            ellipsis,
        }
    }

    pub fn attributes(&self) -> Result<Attributes> {
        Attributes::load(
            self.environment,
            &self.repository.config,
            self.repository.work_tree.as_deref(),
            Some(self.repository.common_dir.as_path()),
        )
    }

    pub fn diff_files(&self, index: &Index, options: &mut DiffOptions, ita_invisible: bool) -> Result<Vec<u8>> {
        let flags = DiffFilesOptions {
            unmerged_stage: 2,
            ita_invisible_in_index: ita_invisible,
            combine_merges: false,
            dense_combined: false,
            combined_all_paths: false,
        };
        self.diff_files_flags(index, options, &flags)
    }

    pub fn diff_files_flags(
        &self,
        index: &Index,
        options: &mut DiffOptions,
        flags: &DiffFilesOptions,
    ) -> Result<Vec<u8>> {
        let attributes = self.attributes()?;
        let env = self.diff_env(index, &attributes);
        let mut out = Vec::new();
        diff_lib::run_diff_files(
            self.repository,
            self.environment,
            self.odb,
            index,
            flags,
            options,
            &env,
            &mut out,
        )?;
        Ok(out)
    }

    pub fn head_tree(&self) -> Result<Option<Oid>> {
        let refs = Refs::open(self.repository)?;
        let Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? else { return Ok(None) };
        Ok(self
            .odb
            .read_peeled(&oid, ObjectKind::Tree)?
            .map(|(tree, _)| tree))
    }

    pub fn empty_tree(&self) -> Result<Oid> {
        object::hash_object(self.odb.hash(), ObjectKind::Tree, b"")
    }

    pub fn diff_index_cached(
        &self,
        index: &Index,
        tree: &Oid,
        options: &mut DiffOptions,
        ita_invisible: bool,
    ) -> Result<Vec<u8>> {
        self.diff_index_cached_labeled(index, tree, b"HEAD", options, ita_invisible)
    }

    pub fn diff_index_cached_labeled(
        &self,
        index: &Index,
        tree: &Oid,
        label: &[u8],
        options: &mut DiffOptions,
        ita_invisible: bool,
    ) -> Result<Vec<u8>> {
        let attributes = self.attributes()?;
        let env = self.diff_env(index, &attributes);
        let flags = DiffIndexOptions {
            cached: true,
            match_missing: false,
            ita_invisible_in_index: ita_invisible,
            combine_merges: false,
        };
        let mut out = Vec::new();
        diff_lib::run_diff_index(
            self.repository,
            self.environment,
            self.odb,
            index,
            tree,
            label,
            &flags,
            options,
            &env,
            &mut out,
        )?;
        Ok(out)
    }

    pub fn literal_pathspec(paths: &[Vec<u8>]) -> Pathspec {
        let items = paths
            .iter()
            .map(|path| Item {
                magic: Magic::LITERAL,
                pattern: path.clone(),
                original: path.clone(),
                nowildcard_len: path.len(),
                prefix_len: 0,
                onestar: false,
            })
            .collect();
        Pathspec { items, magic: Magic::LITERAL, has_wildcard: false, recursive: false }
    }
}

pub(crate) fn read_line(input: &mut dyn BufRead) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let count = input
        .read_until(b'\n', &mut line)
        .map_err(|error| Error::fatal(format!("read error from stdin: {}", crate::error::errno_text(&error))))?;
    if count == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    Ok(Some(line))
}

pub(crate) fn write_bytes(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error)))
        }
    })
}

pub(crate) fn write_line(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    write_bytes(out, bytes)?;
    write_bytes(out, b"\n")
}

pub(crate) fn _unused(_: OsString) {}
