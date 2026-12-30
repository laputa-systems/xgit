//! Shallow boundaries while `receive-pack` accepts a push: which client roots this repository
//! already has, which arrive in the pack, and the shallow file a `receive.shallowUpdate` push
//! writes. Ported from `shallow.c`, `prepare_shallow_info`, `update_shallow_info`,
//! `prepare_shallow_update`, `update_shallow_ref` and `update` in `builtin/receive-pack.c`.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::environment::Environment;
use crate::lockfile::{Lock, LockOptions};
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::shallow::{
    Grafts, ShallowInfo, TemporaryShallow, assign_shallow_commits_to_refs, commit_reachable_from_roots,
    commit_roots, repository_shallows, used_shallow_commits_to_refs,
};
use crate::{Error, Result};

use super::config::Settings;
use super::wire::Diagnostics;
use super::Command;

pub(super) struct ShallowState {
    info: ShallowInfo,
    temporary: Option<TemporaryShallow>,
    temporary_value: Option<OsString>,
    original_environment: Environment,
    existing_ends: BTreeSet<Oid>,
    hash: HashKind,
    directory: PathBuf,
    enabled: bool,
    prepared: bool,
    used: Vec<Option<Vec<u32>>>,
    need_reachability_test: Vec<bool>,
    reachable: Vec<bool>,
    shallow_ref: Vec<u32>,
}

fn write_failure(path: &Path, error: &std::io::Error) -> Error {
    Error::fatal(format!(
        "write error on '{}': {}",
        path.display(),
        crate::error::errno_text(error)
    ))
}

impl ShallowState {
    pub(super) fn prepare(
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        hash: HashKind,
        odb: &Odb,
        shallow: &[Oid],
        settings: &Settings,
    ) -> Result<Self> {
        let (_, existing_ends) = repository_shallows(repository, environment, directory, hash)?;
        let info = ShallowInfo::prepare(shallow.to_vec(), &existing_ends, odb)?;
        let enabled = settings.shallow_update && !info.is_empty();
        Ok(Self {
            info,
            temporary: None,
            temporary_value: None,
            original_environment: environment.clone(),
            existing_ends,
            hash,
            directory: directory.to_path_buf(),
            enabled,
            prepared: false,
            used: Vec::new(),
            need_reachability_test: Vec::new(),
            reachable: Vec::new(),
            shallow_ref: Vec::new(),
        })
    }

    pub(super) fn has_client_shallows(&self) -> bool {
        !self.info.is_empty()
    }

    pub(super) fn temporary_path(&self) -> Option<&Path> {
        self.temporary.as_ref().map(TemporaryShallow::path)
    }

    /// Upstream `setup_temporary_shallow`: the repository's roots plus the client's, for the
    /// unpacker so objects cut at either boundary parse.
    pub(super) fn setup_temporary(&mut self, repository: &Repository) -> Result<()> {
        if self.info.is_empty() {
            return Ok(());
        }
        let temporary = TemporaryShallow::write(repository, &self.existing_ends, &self.info.shallow)?;
        self.temporary_value = Some(match &temporary {
            Some(temp) => OsString::from(temp.path()),
            None => OsString::new(),
        });
        self.temporary = temporary;
        Ok(())
    }

    /// Upstream `update_shallow_info`, run once the pack has been unpacked.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn update_after_unpack(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        refs: &Refs,
        odb: &Odb,
        commands: &mut [Command],
    ) -> Result<()> {
        self.info.remove_nonexistent_theirs(odb)?;
        if self.info.is_empty() {
            self.enabled = false;
            self.prepared = false;
            return Ok(());
        }
        let mut ref_oids = Vec::new();
        for command in commands.iter_mut() {
            if command.new_oid.is_null() {
                continue;
            }
            command.index = ref_oids.len();
            ref_oids.push(command.new_oid);
        }
        if !self.enabled {
            let mut statuses = Vec::new();
            assign_shallow_commits_to_refs(
                &mut self.info,
                &ref_oids,
                odb,
                repository,
                refs,
                environment,
                &self.directory,
                Some(&mut statuses),
            )?;
            for command in commands.iter_mut() {
                if command.new_oid.is_null() {
                    continue;
                }
                if statuses.get(command.index).copied().unwrap_or(0) > 0 {
                    command.error_string = Some(b"shallow update not allowed".to_vec());
                    command.skip_update = true;
                }
            }
            return Ok(());
        }
        let used = used_shallow_commits_to_refs(
            &self.info,
            &ref_oids,
            odb,
            repository,
            refs,
            environment,
            &self.directory,
        )?;
        let shallow_len = self.info.shallow.len();
        let mut need: Vec<u32> = vec![0; shallow_len];
        for &index in &self.info.ours {
            need[index] = 1;
        }
        let mut shallow_ref = vec![0u32; ref_oids.len()];
        for index in 0..shallow_len {
            let Some(bitmap) = used[index].as_ref() else { continue };
            for (word_index, word) in bitmap.iter().enumerate() {
                if *word == 0 {
                    continue;
                }
                need[index] += 1;
                for bit in 0..32u32 {
                    if word & (1u32 << bit) != 0 {
                        let ref_index = word_index * 32 + bit as usize;
                        if ref_index < shallow_ref.len() {
                            shallow_ref[ref_index] += 1;
                        }
                    }
                }
            }
        }
        self.need_reachability_test = need.into_iter().map(|count| count > 1).collect();
        self.reachable = vec![false; shallow_len];
        self.shallow_ref = shallow_ref;
        self.used = used;
        self.prepared = true;
        Ok(())
    }

    /// Upstream `setenv(GIT_SHALLOW_FILE_ENVIRONMENT, shallow_file, 1)` in
    /// `prepare_shallow_update`: child processes and hooks see the temporary boundary.
    pub(super) fn effective_environment(&self, environment: &Environment) -> Environment {
        let mut effective = environment.clone();
        if self.enabled && self.prepared
            && let Some(value) = &self.temporary_value
        {
            effective.set("GIT_SHALLOW_FILE", value.clone());
        }
        effective
    }

    pub(super) fn pending(&self, command: &Command) -> bool {
        self.enabled
            && self.prepared
            && !command.new_oid.is_null()
            && self.shallow_ref.get(command.index).copied().unwrap_or(0) > 0
    }

    fn delayed_reachability_test(
        &mut self,
        index: usize,
        repository: &Repository,
        refs: &Refs,
        odb: &Odb,
    ) -> Result<bool> {
        if self.need_reachability_test[index] {
            let oid = self.info.shallow[index];
            let grafts = Grafts::new(repository, &self.original_environment, &self.directory);
            let roots = commit_roots(odb, refs)?;
            self.reachable[index] = commit_reachable_from_roots(odb, &grafts, oid, &roots)?;
            self.need_reachability_test[index] = false;
        }
        Ok(self.reachable[index])
    }

    /// Upstream `update_shallow_ref`: write the shallow roots this ref needs, checking its
    /// connectivity against exactly that boundary before committing `.git/shallow`.
    pub(super) fn update_shallow_ref(
        &mut self,
        command: &Command,
        repository: &Repository,
        config: &Config,
        refs: &Refs,
        odb: &Odb,
        diag: &mut Diagnostics<'_>,
    ) -> Result<bool> {
        if !(self.enabled && self.prepared) {
            return Ok(true);
        }
        let index = command.index;
        if self.shallow_ref.get(index).copied().unwrap_or(0) == 0 {
            return Ok(true);
        }
        let mut extra = Vec::new();
        for shallow_index in 0..self.info.shallow.len() {
            let used = self.used.get(shallow_index).and_then(Option::as_ref).is_some_and(|bitmap| {
                bitmap
                    .get(index / 32)
                    .is_some_and(|word| word & (1u32 << (index % 32)) != 0)
            });
            if used && !self.delayed_reachability_test(shallow_index, repository, refs, odb)? {
                extra.push(self.info.shallow[shallow_index]);
            }
        }
        let path = repository.common_dir.join("shallow");
        let (_, current_ends) = repository_shallows(
            repository,
            &self.original_environment,
            &self.directory,
            self.hash,
        )?;
        let mut lock = Lock::acquire(&path, LockOptions::default())?;
        let mut count = 0usize;
        for oid in &current_ends {
            lock.write_all(format!("{oid}\n").as_bytes()).map_err(|error| write_failure(&path, &error))?;
            count += 1;
        }
        for oid in &extra {
            lock.write_all(format!("{oid}\n").as_bytes()).map_err(|error| write_failure(&path, &error))?;
            count += 1;
        }
        let lock_path = lock.path().to_path_buf();
        let mut check_environment = self.original_environment.clone();
        if count == 0 {
            check_environment.set("GIT_SHALLOW_FILE", OsString::new());
        } else {
            check_environment.set("GIT_SHALLOW_FILE", lock_path.as_os_str().to_os_string());
        }
        let connected = super::execute::connectivity(
            repository,
            &check_environment,
            &self.directory,
            config,
            refs,
            odb,
            std::slice::from_ref(&command.new_oid),
            false,
            &mut *diag.err,
        )?;
        if !connected {
            drop(lock);
            return Ok(false);
        }
        lock.commit().map_err(|error| Error::io("unable to write", &path, &error))?;
        self.shallow_ref[index] = 0;
        Ok(true)
    }
}
