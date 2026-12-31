//! Maintenance tasks and their auto conditions, as upstream `builtin/gc.c`.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::commit_object::Headers;
use crate::date;
use crate::environment::Environment;
use crate::hooks::{self, Hooks, Place, RunOptions as HookOptions};
use crate::lockfile::{Lock, LockOptions};
use crate::odb::{Notices, Odb};
use crate::oid::Oid;
use crate::refs::{Effort, OptimizeOptions, Refs, UpdateContext};
use crate::repository::Repository;
use crate::trace2::{Region, RepositoryId};
use crate::{Error, Result};

use super::config::GcConfig;
use super::{os_string, spawn_git_child, spawn_git_streams, write_error, write_warning, RunOptions, TaskLabel};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Foreground,
    Background,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HookState {
    Undecided,
    Run,
    Skip,
}

struct Engine<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    directory: &'a Path,
    gc: &'a GcConfig,
    auto: bool,
    quiet: bool,
    stderr: &'a mut dyn Write,
}

struct DaemonLock {
    lock: PathBuf,
    pid: PathBuf,
}

impl DaemonLock {
    fn new(base: PathBuf) -> Self {
        let mut lock = base.as_os_str().to_os_string();
        lock.push(".lock");
        let mut pid = base.as_os_str().to_os_string();
        pid.push("~pid.lock");
        Self { lock: lock.into(), pid: pid.into() }
    }
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock);
        let _ = fs::remove_file(&self.pid);
    }
}

fn has_role(label: TaskLabel, phase: Phase) -> bool {
    match phase {
        Phase::Foreground => matches!(label, TaskLabel::Gc | TaskLabel::PackRefs | TaskLabel::ReflogExpire),
        Phase::Background => !matches!(label, TaskLabel::PackRefs | TaskLabel::ReflogExpire),
    }
}

fn has_condition(label: TaskLabel) -> bool {
    !matches!(label, TaskLabel::Prefetch)
}

fn spawn_daemon(
    environment: &Environment,
    directory: &Path,
    tasks: &[TaskLabel],
    options: &RunOptions,
    lock_base: &Path,
    hook_state: HookState,
) -> Result<bool> {
    let mut arguments: Vec<Vec<u8>> = vec![b"maintenance".to_vec(), b"run".to_vec()];
    if options.auto {
        arguments.push(b"--auto".to_vec());
    }
    arguments.push(if options.quiet { b"--quiet".to_vec() } else { b"--no-quiet".to_vec() });
    for task in tasks {
        let mut argument = b"--task=".to_vec();
        argument.extend_from_slice(task.name().as_bytes());
        arguments.push(argument);
    }
    let mut child_env = environment.clone();
    child_env.remove("GIT_TRACE");
    child_env.set(super::DAEMONIZED, "1");
    child_env.set(super::DAEMON_LOCK, os_string(lock_base.as_os_str().as_bytes()));
    match hook_state {
        HookState::Run => child_env.set(super::DAEMON_HOOK, "run"),
        HookState::Skip => child_env.set(super::DAEMON_HOOK, "skip"),
        HookState::Undecided => {}
    }
    let Ok(exe) = crate::run_command::git_executable() else { return Ok(false) };
    let words: Vec<std::ffi::OsString> = arguments.iter().map(|argument| os_string(argument)).collect();
    let mut command = child_env.command(&exe);
    command.args(&words);
    command.current_dir(directory);
    command.stdin(Stdio::null());
    command.stdout(Stdio::null());
    command.stderr(Stdio::null());
    Ok(command.spawn().is_ok())
}

pub(super) fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    gc: &GcConfig,
    tasks: &[TaskLabel],
    options: &RunOptions,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let config = &repository.config;
    let daemonized = environment.get(super::DAEMONIZED).is_some();
    let mut lock_guard: Option<Lock> = None;
    let mut daemon_lock: Option<DaemonLock> = None;
    if daemonized {
        if let Some(value) = environment.get(super::DAEMON_LOCK) {
            daemon_lock = Some(DaemonLock::new(PathBuf::from(value)));
        }
    } else {
        let lock_base = super::object_dir(repository, environment, directory)?.join("maintenance");
        let record_pid = config.flag("core.lockfilepid")?.unwrap_or(false);
        match Lock::try_acquire(
            &lock_base,
            LockOptions { follow_symlinks: false, record_pid, ..LockOptions::default() },
        ) {
            Ok(lock) => lock_guard = Some(lock),
            Err(_) => {
                if !options.auto && !options.quiet {
                    let mut message = b"lock file '".to_vec();
                    message.extend_from_slice(lock_base.as_os_str().as_bytes());
                    message.extend_from_slice(b"' exists, skipping maintenance");
                    write_warning(stderr, &message);
                }
                return Ok(0);
            }
        }
    }
    let mut hook_state = if daemonized {
        match environment.get(super::DAEMON_HOOK).map(OsStr::as_bytes) {
            Some(b"run") => HookState::Run,
            Some(b"skip") => HookState::Skip,
            _ => HookState::Undecided,
        }
    } else {
        HookState::Undecided
    };
    let mut engine = Engine {
        repository,
        environment,
        directory,
        gc,
        auto: options.auto,
        quiet: options.quiet,
        stderr: &mut *stderr,
    };
    let mut failed = false;
    if !daemonized {
        for task in tasks {
            if maybe_run_task(&mut engine, *task, Phase::Foreground, &mut hook_state)? {
                failed = true;
            }
        }
    }
    if !daemonized && options.detach == Some(true) {
        let lock_base = super::object_dir(repository, environment, directory)?.join("maintenance");
        let region = Region::new("maintenance", "detach", Some(RepositoryId::of(repository)));
        crate::trace2::region_enter(&region);
        let spawned = spawn_daemon(environment, directory, tasks, options, &lock_base, hook_state)?;
        crate::trace2::region_leave(&region);
        if spawned {
            if let Some(lock) = lock_guard.take() {
                std::mem::forget(lock);
            }
            return Ok(0);
        }
    }
    for task in tasks {
        if maybe_run_task(&mut engine, *task, Phase::Background, &mut hook_state)? {
            failed = true;
        }
    }
    drop(lock_guard);
    drop(daemon_lock);
    Ok(if failed { 1 } else { 0 })
}

pub(super) fn any_needed(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    gc: &GcConfig,
    tasks: &[TaskLabel],
) -> Result<bool> {
    let mut sink = Vec::new();
    let engine = Engine {
        repository,
        environment,
        directory,
        gc,
        auto: true,
        quiet: true,
        stderr: &mut sink,
    };
    for label in tasks {
        if has_condition(*label) && condition(&engine, *label)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn maybe_run_task(
    engine: &mut Engine<'_>,
    label: TaskLabel,
    phase: Phase,
    hook_state: &mut HookState,
) -> Result<bool> {
    if !has_role(label, phase) {
        return Ok(false);
    }
    if engine.auto {
        if *hook_state == HookState::Skip {
            return Ok(false);
        }
        if !has_condition(label) {
            return Ok(false);
        }
        if !condition(engine, label)? {
            return Ok(false);
        }
        if *hook_state == HookState::Undecided {
            let status = run_pre_auto_gc(engine)?;
            *hook_state = if status != 0 { HookState::Skip } else { HookState::Run };
            if *hook_state == HookState::Skip {
                return Ok(false);
            }
        }
    }
    let category = if phase == Phase::Foreground { "maintenance foreground" } else { "maintenance" };
    let region = Region::new(category, label.name(), Some(RepositoryId::of(engine.repository)));
    crate::trace2::region_enter(&region);
    let result = engine.run_task(label, phase);
    let leave = Region::new(category, label.name(), Some(RepositoryId::of(engine.repository)));
    crate::trace2::region_leave(&leave);
    match result? {
        true => Ok(false),
        false => {
            let mut message = b"task '".to_vec();
            message.extend_from_slice(label.name().as_bytes());
            message.extend_from_slice(b"' failed");
            write_error(engine.stderr, &message);
            Ok(true)
        }
    }
}

fn run_pre_auto_gc(engine: &mut Engine<'_>) -> Result<i32> {
    let notices = Notices::default();
    let place = Place {
        repository: Some(engine.repository),
        directory: &engine.repository.setup.directory,
        prefix: engine.repository.prefix(engine.directory).unwrap_or_default(),
    };
    let advises = hooks::advises(&engine.repository.config)?;
    let loaded = Hooks::load(place, &engine.repository.config, engine.environment, advises, &notices)?;
    let status = loaded.run(OsStr::new("pre-auto-gc"), &HookOptions::default())?;
    let _ = notices.write_to(engine.stderr);
    Ok(status)
}

impl Engine<'_> {
    fn run_git(&mut self, arguments: &[Vec<u8>]) -> Result<i32> {
        spawn_git_streams(self.environment, self.directory, arguments, false)
    }

    fn status(&mut self, arguments: &[Vec<u8>]) -> Result<bool> {
        Ok(self.run_git(arguments)? == 0)
    }

    fn run_task(&mut self, label: TaskLabel, phase: Phase) -> Result<bool> {
        match (label, phase) {
            (TaskLabel::Gc, Phase::Foreground) => self.gc_foreground(),
            (TaskLabel::PackRefs, Phase::Foreground) => self.task_pack_refs(),
            (TaskLabel::ReflogExpire, Phase::Foreground) => self.task_reflog_expire(),
            (TaskLabel::Gc, Phase::Background) => self.task_gc(),
            (TaskLabel::Prefetch, Phase::Background) => self.task_prefetch(),
            (TaskLabel::LooseObjects, Phase::Background) => self.task_loose_objects(),
            (TaskLabel::IncrementalRepack, Phase::Background) => self.task_incremental_repack(),
            (TaskLabel::GeometricRepack, Phase::Background) => self.task_geometric_repack(),
            (TaskLabel::CommitGraph, Phase::Background) => self.task_commit_graph(),
            (TaskLabel::WorktreePrune, Phase::Background) => self.task_worktree_prune(),
            (TaskLabel::RerereGc, Phase::Background) => self.task_rerere_gc(),
            _ => Ok(true),
        }
    }

    fn gc_foreground(&mut self) -> Result<bool> {
        if self.gc.pack_refs != 0 && !self.task_pack_refs()? {
            write_error(self.stderr, b"failed to run pack-refs");
            return Ok(false);
        }
        if self.gc.prune_reflogs && !self.task_reflog_expire()? {
            write_error(self.stderr, b"failed to run reflog");
            return Ok(false);
        }
        Ok(true)
    }

    fn task_pack_refs(&mut self) -> Result<bool> {
        let mut arguments = vec![b"pack-refs".to_vec(), b"--all".to_vec(), b"--prune".to_vec()];
        if self.auto {
            arguments.push(b"--auto".to_vec());
        }
        self.status(&arguments)
    }

    fn task_reflog_expire(&mut self) -> Result<bool> {
        self.status(&[b"reflog".to_vec(), b"expire".to_vec(), b"--all".to_vec()])
    }

    fn task_gc(&mut self) -> Result<bool> {
        let mut arguments = vec![b"gc".to_vec()];
        if self.auto {
            arguments.push(b"--auto".to_vec());
        }
        arguments.push(if self.quiet { b"--quiet".to_vec() } else { b"--no-quiet".to_vec() });
        arguments.push(b"--no-detach".to_vec());
        arguments.push(b"--skip-foreground-tasks".to_vec());
        self.status(&arguments)
    }

    fn task_commit_graph(&mut self) -> Result<bool> {
        if !self.repository.config.flag("core.commitgraph")?.unwrap_or(true) {
            return Ok(true);
        }
        let progress: &[u8] = if self.quiet { b"--no-progress" } else { b"--progress" };
        let arguments = vec![
            b"commit-graph".to_vec(),
            b"write".to_vec(),
            b"--split".to_vec(),
            b"--reachable".to_vec(),
            progress.to_vec(),
        ];
        let ok = self.status(&arguments)?;
        if !ok {
            write_error(self.stderr, b"failed to write commit-graph");
        }
        Ok(ok)
    }

    fn task_worktree_prune(&mut self) -> Result<bool> {
        let arguments = vec![
            b"worktree".to_vec(),
            b"prune".to_vec(),
            b"--expire".to_vec(),
            self.gc.prune_worktrees_expire.clone(),
        ];
        self.status(&arguments)
    }

    fn task_rerere_gc(&mut self) -> Result<bool> {
        let mut arguments = vec![b"rerere".to_vec(), b"gc".to_vec()];
        if self.auto {
            arguments.push(b"--skip-locked".to_vec());
        }
        self.status(&arguments)
    }

    fn task_prefetch(&mut self) -> Result<bool> {
        let state = crate::remote::State::load(self.environment, self.repository, self.stderr)?;
        let remotes: Vec<(Vec<u8>, bool)> = state
            .configured_remotes()
            .iter()
            .map(|remote| (remote.name.clone(), remote.skip_default_update))
            .collect();
        for (name, skip) in remotes {
            if skip {
                continue;
            }
            let mut arguments = vec![b"fetch".to_vec(), name];
            for word in [
                b"--prefetch".as_slice(),
                b"--prune",
                b"--no-tags",
                b"--no-write-fetch-head",
                b"--recurse-submodules=no",
            ] {
                arguments.push(word.to_vec());
            }
            if self.quiet {
                arguments.push(b"--quiet".to_vec());
            }
            if !self.status(&arguments)? {
                write_error(self.stderr, b"failed to prefetch remotes");
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn loose_objects(&mut self) -> Result<(Odb, Vec<Oid>)> {
        let refs = Refs::open(self.repository)?;
        let odb = Odb::open(self.repository, self.environment, self.directory, &refs)?;
        let mut oids = Vec::new();
        odb.loose_files(&mut |file| {
            if let Some(oid) = file.oid {
                oids.push(oid);
            }
        });
        Ok((odb, oids))
    }

    fn task_loose_objects(&mut self) -> Result<bool> {
        let mut prune = vec![b"prune-packed".to_vec()];
        if self.quiet {
            prune.push(b"--quiet".to_vec());
        }
        if !self.status(&prune)? {
            return Ok(false);
        }
        let (odb, oids) = self.loose_objects()?;
        if oids.is_empty() {
            return Ok(true);
        }
        let batch = match self.repository.config.get("maintenance.loose-objects.batchsize") {
            Some(entry) => entry.small_integer()?,
            None => 50000,
        };
        let limit = if batch == 0 {
            usize::MAX
        } else if batch < 0 {
            1
        } else {
            usize::try_from(batch).unwrap_or(usize::MAX)
        };
        let mut arguments = vec![b"pack-objects".to_vec()];
        arguments.push(if self.quiet { b"--quiet".to_vec() } else { b"--no-quiet".to_vec() });
        let mut base = odb.directory().0.as_os_str().as_bytes().to_vec();
        base.extend_from_slice(b"/pack/loose");
        arguments.push(base);
        let mut running = spawn_git_child(
            self.environment,
            self.directory,
            &arguments,
            Stdio::piped(),
            Stdio::null(),
            Stdio::inherit(),
        )?;
        let stdin = running.child.stdin.take();
        if let Some(mut stdin) = stdin {
            for oid in oids.iter().take(limit) {
                let text = oid.to_string();
                if stdin.write_all(text.as_bytes()).is_err() || stdin.write_all(b"\n").is_err() {
                    break;
                }
            }
        }
        match running.finish()? {
            0 => Ok(true),
            _ => {
                write_error(self.stderr, b"failed to finish 'git pack-objects' process");
                Ok(false)
            }
        }
    }

    fn task_incremental_repack(&mut self) -> Result<bool> {
        if !self.repository.config.flag("core.multipackindex")?.unwrap_or(true) {
            write_warning(
                self.stderr,
                b"skipping incremental-repack task because core.multiPackIndex is disabled",
            );
            return Ok(true);
        }
        let progress: &[u8] = if self.quiet { b"--no-progress" } else { b"--progress" };
        let write = vec![
            b"multi-pack-index".to_vec(),
            b"write".to_vec(),
            progress.to_vec(),
        ];
        if !self.status(&write)? {
            write_error(self.stderr, b"failed to write multi-pack-index");
            return Ok(false);
        }
        let expire = vec![
            b"multi-pack-index".to_vec(),
            b"expire".to_vec(),
            progress.to_vec(),
        ];
        if !self.status(&expire)? {
            write_error(self.stderr, b"'git multi-pack-index expire' failed");
            return Ok(false);
        }
        let size = self.auto_pack_size()?;
        let repack = vec![
            b"multi-pack-index".to_vec(),
            b"repack".to_vec(),
            progress.to_vec(),
            format!("--batch-size={size}").into_bytes(),
        ];
        if !self.status(&repack)? {
            write_error(self.stderr, b"'git multi-pack-index repack' failed");
            return Ok(false);
        }
        Ok(true)
    }

    fn task_geometric_repack(&mut self) -> Result<bool> {
        let split_factor = match self.repository.config.get("maintenance.geometric-repack.splitfactor") {
            Some(entry) => entry.small_integer()?,
            None => 2,
        };
        let geometry = self.pack_geometry(split_factor)?;
        let mut arguments = vec![b"repack".to_vec(), b"-d".to_vec(), b"-l".to_vec()];
        if self.quiet {
            arguments.push(b"-q".to_vec());
        }
        if geometry.split < geometry.pack_nr {
            arguments.push(format!("--geometric={split_factor}").into_bytes());
        } else {
            self.add_repack_all_option(&mut arguments)?;
        }
        if self.repository.config.flag("core.multipackindex")?.unwrap_or(true) {
            arguments.push(b"--write-midx".to_vec());
        }
        let ok = self.status(&arguments)?;
        if !ok {
            write_error(self.stderr, b"failed to run repack");
        }
        Ok(ok)
    }

    fn pack_geometry(&self, split_factor: i64) -> Result<PackGeometry> {
        let odb = open_odb(self)?;
        let (packs, _) = odb.packs(false).map_err(Error::from)?;
        let mut entries: Vec<(Vec<u8>, u32)> = Vec::new();
        for pack in packs {
            let path = &pack.path;
            if path.with_extension("keep").is_file()
                || path.with_extension("mtimes").is_file()
                || path.with_extension("promisor").is_file()
            {
                continue;
            }
            let name = path.file_name().map_or_else(Vec::new, |name| name.as_bytes().to_vec());
            entries.push((name, pack.objects));
        }
        entries.sort_by_key(|(_, objects)| *objects);
        let names: Vec<Vec<u8>> = entries.iter().map(|(name, _)| name.clone()).collect();
        let weights: Vec<u32> = entries.iter().map(|(_, objects)| *objects).collect();
        let split = compute_split(&names, &weights, split_factor)?;
        Ok(PackGeometry { pack_nr: weights.len(), split })
    }

    fn auto_pack_size(&self) -> Result<u64> {
        let odb = open_odb(self)?;
        let (packs, _) = odb.packs(false).map_err(Error::from)?;
        let mut max_size = 0u64;
        let mut second_largest = 0u64;
        for pack in packs {
            if pack.pack_size > max_size {
                second_largest = max_size;
                max_size = pack.pack_size;
            } else if pack.pack_size > second_largest {
                second_largest = pack.pack_size;
            }
        }
        Ok(second_largest.saturating_add(1).min(u64::from(i32::MAX as u32)))
    }

    fn add_repack_all_option(&self, arguments: &mut Vec<Vec<u8>>) -> Result<()> {
        let prune = self.gc.prune_expire.as_deref();
        if prune == Some(b"now") && !(self.gc.cruft_packs && self.gc.repack_expire_to.is_some()) {
            arguments.push(b"-a".to_vec());
        } else if self.gc.cruft_packs {
            arguments.push(b"--cruft".to_vec());
            if let Some(prune) = prune {
                let mut value = b"--cruft-expiration=".to_vec();
                value.extend_from_slice(prune);
                arguments.push(value);
            }
            if self.gc.max_cruft_size != 0 {
                arguments.push(format!("--max-cruft-size={}", self.gc.max_cruft_size).into_bytes());
            }
            if let Some(expire_to) = &self.gc.repack_expire_to {
                let mut value = b"--expire-to=".to_vec();
                value.extend_from_slice(expire_to);
                arguments.push(value);
            }
        } else {
            arguments.push(b"-A".to_vec());
            if let Some(prune) = prune {
                let mut value = b"--unpack-unreachable=".to_vec();
                value.extend_from_slice(prune);
                arguments.push(value);
            }
        }
        for (key, prefix) in [
            ("gc.repackfilter", &b"--filter="[..]),
            ("gc.repackfilterto", &b"--filter-to="[..]),
        ] {
            if let Some(value) = self.repository.config.string(key)?
                && !value.is_empty()
            {
                let mut argument = prefix.to_vec();
                argument.extend_from_slice(value);
                arguments.push(argument);
            }
        }
        Ok(())
    }
}

struct PackGeometry {
    pack_nr: usize,
    split: usize,
}

fn open_odb(engine: &Engine<'_>) -> Result<Odb> {
    let refs = Refs::open(engine.repository)?;
    Odb::open(engine.repository, engine.environment, engine.directory, &refs)
}

fn condition(engine: &Engine<'_>, label: TaskLabel) -> Result<bool> {
    match label {
        TaskLabel::Prefetch => Ok(true),
        TaskLabel::LooseObjects => loose_object_auto_condition(engine),
        TaskLabel::IncrementalRepack => incremental_repack_auto_condition(engine),
        TaskLabel::GeometricRepack => geometric_repack_auto_condition(engine),
        TaskLabel::Gc => gc_condition(engine),
        TaskLabel::CommitGraph => should_write_commit_graph(engine),
        TaskLabel::PackRefs => pack_refs_condition(engine),
        TaskLabel::ReflogExpire => reflog_expire_condition(engine),
        TaskLabel::WorktreePrune => worktree_prune_condition(engine),
        TaskLabel::RerereGc => rerere_gc_condition(engine),
    }
}

fn loose_object_auto_condition(engine: &Engine<'_>) -> Result<bool> {
    let limit = match engine.repository.config.get("maintenance.loose-objects.auto") {
        Some(entry) => entry.small_integer()?,
        None => 100,
    };
    if limit == 0 {
        return Ok(false);
    }
    if limit < 0 {
        return Ok(true);
    }
    let limit = limit as u64;
    let odb = open_odb(engine)?;
    let mut count = 0u64;
    odb.loose_files(&mut |file| {
        if file.oid.is_some() && count < limit {
            count += 1;
        }
    });
    Ok(count >= limit)
}

fn shard17_count(odb: &Odb, hash: crate::oid::HashKind) -> u64 {
    let wanted = hash.hex_len() - 2;
    let Ok(entries) = fs::read_dir(odb.directory().0.join("17")) else { return 0 };
    let mut count = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if bytes.len() == wanted && bytes.iter().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
            count += 1;
        }
    }
    count * 256
}

fn too_many_loose_objects(engine: &Engine<'_>, odb: &Odb, limit: i64) -> bool {
    if limit <= 0 {
        return false;
    }
    let limit = limit as u64;
    let rounded = limit.div_ceil(256) * 256;
    shard17_count(odb, engine.repository.format.hash) > rounded
}

fn too_many_packs(packs: &[crate::odb::PackFile], limit: i64) -> bool {
    if limit <= 0 {
        return false;
    }
    let count = packs.iter().filter(|pack| !pack.path.with_extension("keep").is_file()).count() as i64;
    limit < count
}

fn incremental_repack_auto_condition(engine: &Engine<'_>) -> Result<bool> {
    if !engine.repository.config.flag("core.multipackindex")?.unwrap_or(true) {
        return Ok(false);
    }
    let limit = match engine.repository.config.get("maintenance.incremental-repack.auto") {
        Some(entry) => entry.small_integer()?,
        None => 10,
    };
    if limit == 0 {
        return Ok(false);
    }
    if limit < 0 {
        return Ok(true);
    }
    let odb = open_odb(engine)?;
    let notices = Notices::default();
    let midx = crate::midx::load_root_or_chain(
        odb.directory().0,
        engine.repository.format.hash,
        &notices,
    )?;
    let (packs, _) = odb.packs(false).map_err(Error::from)?;
    let mut count = 0i64;
    for pack in packs {
        let covered = pack.path.file_name().is_some_and(|name| {
            midx.as_ref().is_some_and(|midx| midx.contains_pack(name.as_bytes()))
        });
        if !covered {
            count += 1;
            if count >= limit {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn geometric_repack_auto_condition(engine: &Engine<'_>) -> Result<bool> {
    let auto_value = match engine.repository.config.get("maintenance.geometric-repack.auto") {
        Some(entry) => entry.small_integer()?,
        None => 6700,
    };
    if auto_value == 0 {
        return Ok(false);
    }
    if auto_value < 0 {
        return Ok(true);
    }
    let split_factor = match engine.repository.config.get("maintenance.geometric-repack.splitfactor") {
        Some(entry) => entry.small_integer()?,
        None => 2,
    };
    let geometry = engine.pack_geometry(split_factor)?;
    if geometry.split != 0 {
        return Ok(true);
    }
    let odb = open_odb(engine)?;
    Ok(too_many_loose_objects(engine, &odb, auto_value))
}

fn gc_condition(engine: &Engine<'_>) -> Result<bool> {
    let auto = match engine.repository.config.get("gc.auto") {
        Some(entry) => entry.small_integer()?,
        None => 6700,
    };
    if auto <= 0 {
        return Ok(false);
    }
    let pack_limit = match engine.repository.config.get("gc.autopacklimit") {
        Some(entry) => entry.small_integer()?,
        None => 50,
    };
    let odb = open_odb(engine)?;
    let (packs, _) = odb.packs(false).map_err(Error::from)?;
    if too_many_packs(&packs, pack_limit) {
        return Ok(true);
    }
    Ok(too_many_loose_objects(engine, &odb, auto))
}

fn pack_refs_condition(engine: &Engine<'_>) -> Result<bool> {
    let refs = Refs::open(engine.repository)?;
    let odb = Odb::open(engine.repository, engine.environment, engine.directory, &refs)?;
    let context = UpdateContext {
        repository: engine.repository,
        environment: engine.environment,
        odb: &odb,
    };
    let includes: [&[u8]; 1] = [b"*"];
    let options = OptimizeOptions {
        effort: Effort::Auto,
        prune: true,
        includes: &includes,
        excludes: &[],
    };
    Ok(refs.needs_optimizing(&options, &context).unwrap_or(false))
}

fn rerere_gc_condition(engine: &Engine<'_>) -> Result<bool> {
    let limit = match engine.repository.config.get("maintenance.rerere-gc.auto") {
        Some(entry) => entry.small_integer()?,
        None => 512,
    };
    if limit == 0 {
        return Ok(false);
    }
    if limit < 0 {
        return Ok(true);
    }
    Ok(crate::rerere::rerere_gc_needed(engine.repository, limit as usize))
}

fn worktree_prune_condition(engine: &Engine<'_>) -> Result<bool> {
    let limit = match engine.repository.config.get("maintenance.worktree-prune.auto") {
        Some(entry) => entry.small_integer()?,
        None => 1,
    };
    if limit <= 0 {
        return Ok(limit < 0);
    }
    let now = date::now(engine.environment);
    let Some(expiry) = date::parse_expiry_date(&engine.gc.prune_worktrees_expire, now) else {
        return Ok(false);
    };
    let directory = engine.repository.common_dir.join("worktrees");
    let Ok(entries) = fs::read_dir(&directory) else { return Ok(false) };
    let mut remaining = limit;
    for entry in entries.flatten() {
        if remaining == 0 {
            break;
        }
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        if let Some((reason, _)) = crate::worktree::should_prune_worktree(engine.repository, bytes, expiry)
            && !reason.is_empty()
        {
            remaining -= 1;
        }
    }
    Ok(remaining == 0)
}

fn reflog_expire_condition(engine: &Engine<'_>) -> Result<bool> {
    let limit = match engine.repository.config.get("maintenance.reflog-expire.auto") {
        Some(entry) => entry.small_integer()?,
        None => 100,
    };
    if limit == 0 {
        return Ok(false);
    }
    if limit < 0 {
        return Ok(true);
    }
    let now = date::now(engine.environment);
    let options = crate::reflog::expire::ExpireOptions::from_config(&engine.repository.config, now)?;
    let expiry = options.for_ref(b"HEAD");
    let refs = Refs::open(engine.repository)?;
    let Some(log) = refs.reflog(b"HEAD")? else { return Ok(false) };
    let odb = open_odb(engine)?;
    let mut reachable: Option<HashSet<Oid>> = None;
    let mut count = 0u64;
    for entry in &log.entries {
        let timestamp = u64::try_from(entry.time).unwrap_or(0);
        let mut expired = timestamp < expiry.expire_total;
        if !expired && timestamp < expiry.expire_unreachable {
            if reachable.is_none() {
                reachable = Some(reachable_head(&refs, &odb)?);
            }
            let set = reachable.as_ref();
            let unreachable = |oid: &Oid| -> bool {
                let Some(set) = set else { return false };
                !oid.is_null() && resolve_commit(&odb, oid).is_some_and(|commit| !set.contains(&commit))
            };
            if unreachable(&entry.old) || unreachable(&entry.new) {
                expired = true;
            }
        }
        if expired {
            count += 1;
            if count >= limit as u64 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn should_write_commit_graph(engine: &Engine<'_>) -> Result<bool> {
    let limit = match engine.repository.config.get("maintenance.commit-graph.auto") {
        Some(entry) => entry.small_integer()?,
        None => 100,
    };
    if limit == 0 {
        return Ok(false);
    }
    if limit < 0 {
        return Ok(true);
    }
    let limit = limit as usize;
    let refs = Refs::open(engine.repository)?;
    let odb = open_odb(engine)?;
    let mut object_dirs = vec![odb.directory().0.to_owned()];
    object_dirs.extend(odb.alternates());
    let notices = Notices::default();
    let graph = crate::commit_graph::prepare_commit_graph(
        engine.repository,
        engine.environment,
        &refs,
        &notices,
        &object_dirs,
    )
    .ok()
    .flatten();
    let mut tips = Vec::new();
    for reference in refs.list(b"refs/")? {
        let peeled = refs.peel(&reference, &odb).ok().flatten();
        let maybe = peeled.unwrap_or(reference.oid);
        if let Ok(Some(info)) = odb.info(&maybe)
            && info.kind == crate::object::ObjectKind::Commit
        {
            tips.push(maybe);
        }
    }
    if let crate::refs::Resolution::Found { oid, .. } = refs.resolve(b"HEAD")?
        && let Ok(Some(info)) = odb.info(&oid)
        && info.kind == crate::object::ObjectKind::Commit
    {
        tips.push(oid);
    }
    let mut seen = HashSet::new();
    let mut count = 0usize;
    for tip in tips {
        if seen.contains(&tip) || in_graph(graph.as_ref(), &tip) {
            continue;
        }
        if parse_headers(&odb, &tip).is_none() {
            continue;
        }
        seen.insert(tip);
        count += 1;
        if count >= limit {
            return Ok(true);
        }
        let mut stack = vec![tip];
        while let Some(commit) = stack.pop() {
            let Some(headers) = parse_headers(&odb, &commit) else { continue };
            for parent in headers.parents {
                if parent.is_null() || seen.contains(&parent) || in_graph(graph.as_ref(), &parent) {
                    continue;
                }
                if parse_headers(&odb, &parent).is_none() {
                    continue;
                }
                seen.insert(parent);
                count += 1;
                if count >= limit {
                    return Ok(true);
                }
                stack.push(parent);
            }
        }
    }
    Ok(false)
}

fn in_graph(graph: Option<&crate::commit_graph::CommitGraph>, oid: &Oid) -> bool {
    graph.is_some_and(|graph| graph.find_position(oid).is_some())
}

fn parse_headers(odb: &Odb, oid: &Oid) -> Option<Headers> {
    let Ok(Some(object)) = odb.read(oid) else { return None };
    if object.kind != crate::object::ObjectKind::Commit {
        return None;
    }
    Headers::parse(oid, &object.data).ok()
}

fn resolve_commit(odb: &Odb, oid: &Oid) -> Option<Oid> {
    let mut current = *oid;
    let mut seen = HashSet::new();
    for _ in 0..64 {
        if !seen.insert(current) {
            return None;
        }
        let Ok(Some(object)) = odb.read(&current) else { return None };
        match object.kind {
            crate::object::ObjectKind::Commit => return Some(current),
            crate::object::ObjectKind::Tag => {
                let Ok(Some(tag)) = crate::odb::Tag::parse(&current, &object.data) else {
                    return None;
                };
                current = tag.target;
            }
            _ => return None,
        }
    }
    None
}

fn reachable_head(refs: &Refs, odb: &Odb) -> Result<HashSet<Oid>> {
    let mut pending = Vec::new();
    for reference in refs.list(b"refs/")? {
        if let Some(commit) = resolve_commit(odb, &reference.oid) {
            pending.push(commit);
        }
    }
    if let crate::refs::Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
        if let Some(commit) = resolve_commit(odb, &oid) {
            pending.push(commit);
        }
    }
    let mut reachable = HashSet::new();
    while let Some(oid) = pending.pop() {
        if !reachable.insert(oid) {
            continue;
        }
        if let Some(headers) = parse_headers(odb, &oid) {
            for parent in headers.parents {
                if !parent.is_null() && !reachable.contains(&parent) {
                    pending.push(parent);
                }
            }
        }
    }
    Ok(reachable)
}

fn compute_split(names: &[Vec<u8>], weights: &[u32], split_factor: i64) -> Result<usize> {
    if weights.is_empty() {
        return Ok(0);
    }
    let name = |at: usize| String::from_utf8_lossy(&names[at]).into_owned();
    let mut i = weights.len() - 1;
    while i > 0 {
        let ours = i64::from(weights[i]);
        let prev = i64::from(weights[i - 1]);
        let product = split_factor
            .checked_mul(prev)
            .ok_or_else(|| Error::fatal(format!("pack {} too large to consider in geometric progression", name(i - 1))))?;
        if ours < product {
            break;
        }
        i -= 1;
    }
    let mut split = i;
    if split != 0 {
        split += 1;
    }
    let mut total: i64 = 0;
    for &weight in &weights[..split] {
        total = total
            .checked_add(i64::from(weight))
            .ok_or_else(|| Error::fatal(format!("pack {} too large to roll up", name(0))))?;
    }
    for (at, &weight) in weights.iter().enumerate().skip(split) {
        let weight = i64::from(weight);
        let product = split_factor
            .checked_mul(total)
            .ok_or_else(|| Error::fatal(format!("pack {} too large to roll up", name(at))))?;
        if weight < product {
            total = total
                .checked_add(weight)
                .ok_or_else(|| Error::fatal(format!("pack {} too large to roll up", name(at))))?;
            split += 1;
        } else {
            break;
        }
    }
    Ok(split)
}
