//! State files, autostash and restoring the pre-merge tree.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::index::{FullIndex, Index, Worktree, WritePolicy};
use crate::lockfile::{Lock, LockOptions};
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, RefUpdate, SymbolicPolicy, UpdateContext};
use crate::unpack_trees::{Merge, Reset, UnpackOptions, unpack_trees};
use crate::{Error, Result};

use super::message::Remote;
use super::Session;

pub(crate) fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut lock = Lock::acquire(path, LockOptions::default())?;
    std::io::Write::write_all(&mut lock, data)
        .map_err(|error| Error::io("could not write", path, &error))?;
    lock.commit().map_err(|error| Error::io("could not write", path, &error))
}

pub(crate) fn unlink(path: &Path) {
    let _ = fs::remove_file(path);
}

fn delete_ref(session: &Session<'_, '_>, name: &[u8]) -> Result<()> {
    let update = RefUpdate {
        name: name.to_vec(),
        new: Some(NewValue::Deleted),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Never,
        message: Vec::new(),
    };
    let context = UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    match session.refs.update(vec![update], &context) {
        Ok(()) => Ok(()),
        Err(Error::Unsupported(what)) => Err(Error::Unsupported(what)),
        Err(_) => Ok(()),
    }
}

/// Upstream `do_remove_merge_branch_state`.
pub(crate) fn remove_merge_branch_state(session: &mut Session<'_, '_>, save_autostash: bool) -> Result<()> {
    let git_dir = session.repository.git_dir.clone();
    unlink(&git_dir.join("MERGE_HEAD"));
    unlink(&git_dir.join("MERGE_LABELS"));
    unlink(&git_dir.join("MERGE_RR"));
    unlink(&git_dir.join("MERGE_MSG"));
    unlink(&git_dir.join("MERGE_MODE"));
    delete_ref(session, b"AUTO_MERGE")?;
    if save_autostash {
        save_autostash_ref(session)?;
    }
    Ok(())
}

pub(crate) fn write_merge_heads(session: &Session<'_, '_>, remotes: &[Remote]) -> Result<()> {
    let mut buf = Vec::new();
    for remote in remotes {
        buf.extend_from_slice(remote.given.to_string().as_bytes());
        buf.push(b'\n');
    }
    write_file(&session.repository.git_dir.join("MERGE_HEAD"), &buf)?;
    let mode: &[u8] = if session.options.fast_forward == super::FastForward::No {
        b"no-ff"
    } else {
        b""
    };
    write_file(&session.repository.git_dir.join("MERGE_MODE"), mode)
}

/// Upstream `write_merge_state`.
pub(crate) fn write_merge_state(session: &mut Session<'_, '_>, remotes: &[Remote]) -> Result<()> {
    write_merge_heads(session, remotes)?;
    let mut msg = std::mem::take(&mut session.merge_msg);
    msg.push(b'\n');
    let result = write_file(&session.repository.git_dir.join("MERGE_MSG"), &msg);
    session.merge_msg = msg;
    result
}

pub(crate) fn read_merge_msg(session: &Session<'_, '_>) -> Result<Vec<u8>> {
    let path = session.repository.git_dir.join("MERGE_MSG");
    fs::read(&path).map_err(|error| Error::io("Could not read from", &path, &error))
}

pub(crate) fn create_autostash_ref(session: &mut Session<'_, '_>) -> Result<()> {
    let index_path = session.index_path.clone();
    let directory = session.directory.to_path_buf();
    let repository = session.repository;
    let environment = session.environment;
    let refs = session.refs;
    let odb = session.odb;
    let mut out_buffer = Vec::new();
    let mut err_buffer = Vec::new();
    {
        let workspace = crate::reffilter::Workspace::open(repository, environment, &directory)?;
        let mut checkout = crate::checkout::Session {
            workspace: &workspace,
            repository,
            environment,
            refs,
            odb,
            index_path: &index_path,
            original_directory: &directory,
            prefix: Vec::new(),
            out: &mut out_buffer,
            err: &mut err_buffer,
        };
        crate::checkout::autostash::create_ref(&mut checkout, "MERGE_AUTOSTASH", b"autostash", false)?;
    }
    if !out_buffer.is_empty() {
        session.write_out(&out_buffer)?;
    }
    if !err_buffer.is_empty() {
        session.write_err(&err_buffer)?;
    }
    Ok(())
}

/// Upstream `apply_autostash_ref(MERGE_AUTOSTASH, ...)`.
pub(crate) fn apply_autostash_ref(session: &mut Session<'_, '_>) -> Result<()> {
    let index_path = session.index_path.clone();
    let directory = session.directory.to_path_buf();
    let repository = session.repository;
    let environment = session.environment;
    let refs = session.refs;
    let odb = session.odb;
    let options = crate::checkout::Options::checkout();
    let labels = crate::checkout::autostash::Labels { base: None, ours: None, theirs: None };
    let mut out_buffer = Vec::new();
    let mut err_buffer = Vec::new();
    let result;
    {
        let workspace = crate::reffilter::Workspace::open(repository, environment, &directory)?;
        let mut checkout = crate::checkout::Session {
            workspace: &workspace,
            repository,
            environment,
            refs,
            odb,
            index_path: &index_path,
            original_directory: &directory,
            prefix: Vec::new(),
            out: &mut out_buffer,
            err: &mut err_buffer,
        };
        result = crate::checkout::autostash::apply_ref(
            &mut checkout,
            &options,
            "MERGE_AUTOSTASH",
            &labels,
            b"autostash",
        );
    }
    if !out_buffer.is_empty() {
        session.write_out(&out_buffer)?;
    }
    if !err_buffer.is_empty() {
        session.write_err(&err_buffer)?;
    }
    match result {
        Ok(_) => Ok(()),
        Err(Error::Unsupported(what)) => Err(Error::Unsupported(what)),
        Err(error) => Err(error),
    }
}

/// Upstream `save_autostash_ref(MERGE_AUTOSTASH)`.
pub(crate) fn save_autostash_ref(session: &mut Session<'_, '_>) -> Result<()> {
    let index_path = session.index_path.clone();
    let directory = session.directory.to_path_buf();
    let repository = session.repository;
    let environment = session.environment;
    let refs = session.refs;
    let odb = session.odb;
    let mut out_buffer = Vec::new();
    let mut err_buffer = Vec::new();
    let result;
    {
        let workspace = crate::reffilter::Workspace::open(repository, environment, &directory)?;
        let mut checkout = crate::checkout::Session {
            workspace: &workspace,
            repository,
            environment,
            refs,
            odb,
            index_path: &index_path,
            original_directory: &directory,
            prefix: Vec::new(),
            out: &mut out_buffer,
            err: &mut err_buffer,
        };
        result = crate::checkout::autostash::save_ref(&mut checkout, "MERGE_AUTOSTASH");
    }
    if !out_buffer.is_empty() {
        session.write_out(&out_buffer)?;
    }
    if !err_buffer.is_empty() {
        session.write_err(&err_buffer)?;
    }
    match result {
        Ok(()) => Ok(()),
        Err(Error::Unsupported(what)) => Err(Error::Unsupported(what)),
        Err(error) => Err(error),
    }
}

/// Upstream `read_empty`: resets index and worktree from an empty tree to `oid`.
pub(crate) fn read_empty(session: &mut Session<'_, '_>, oid: &Oid) -> Result<()> {
    let tree = session.tree_of_commit(oid)?;
    let empty = session.empty_tree()?;
    let settings = crate::index::Settings::from_config(&session.repository.config)?;
    let mut index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )?;
    let policy = WritePolicy::load(
        session.repository,
        session.environment,
        OsStr::from_bytes(b""),
        session.odb.notices(),
    )?;
    let lock = Lock::acquire(&session.index_path, policy.lock_options())?;
    policy.prepare(&mut index)?;
    let options = UnpackOptions {
        merge: true,
        update: true,
        head_idx: 1,
        kind: Merge::TwoWay,
        ..UnpackOptions::default()
    };
    let directory = session.repository.work_tree.as_deref().unwrap_or(session.directory);
    let shadow = crate::checkout::without_submodule_recurse(session.repository, session.environment, directory)?;
    let repository = shadow.as_ref().unwrap_or(session.repository);
    let unpacked = unpack_trees(repository, session.environment, session.odb, &mut index, &[empty, tree], &options, &settings);
    if let Err(error) = unpacked {
        session.flush_messages()?;
        return match error {
            Error::Unsupported(what) => Err(Error::Unsupported(what)),
            _ => Err(Error::fatal("read-tree failed")),
        };
    }
    policy.mark_worktree_updated();
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    index.write(lock, &policy, &worktree, session.odb.notices(), || Error::fatal("read-tree failed"))?;
    Ok(())
}

/// Upstream `reset_hard`: resets index and worktree to the tree of `oid`.
pub(crate) fn reset_hard(session: &mut Session<'_, '_>, oid: &Oid) -> Result<()> {
    let tree = session.tree_of_commit(oid)?;
    let settings = crate::index::Settings::from_config(&session.repository.config)?;
    let mut index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )?;
    let policy = WritePolicy::load(
        session.repository,
        session.environment,
        OsStr::from_bytes(b""),
        session.odb.notices(),
    )?;
    let lock = Lock::acquire(&session.index_path, policy.lock_options())?;
    policy.prepare(&mut index)?;
    let options = UnpackOptions {
        merge: true,
        update: true,
        preserve_ignored: false,
        reset: Reset::ProtectUntracked,
        kind: Merge::OneWay,
        head_idx: 1,
        quiet: true,
        ..UnpackOptions::default()
    };
    let directory = session.repository.work_tree.as_deref().unwrap_or(session.directory);
    let shadow = crate::checkout::without_submodule_recurse(session.repository, session.environment, directory)?;
    let repository = shadow.as_ref().unwrap_or(session.repository);
    let unpacked = unpack_trees(repository, session.environment, session.odb, &mut index, &[tree], &options, &settings);
    if let Err(error) = unpacked {
        session.flush_messages()?;
        return match error {
            Error::Unsupported(what) => Err(Error::Unsupported(what)),
            _ => Err(Error::fatal("read-tree failed")),
        };
    }
    policy.mark_worktree_updated();
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    index.write(lock, &policy, &worktree, session.odb.notices(), || Error::fatal("read-tree failed"))?;
    Ok(())
}

/// Upstream `restore_state`.
pub(crate) fn restore_state(session: &mut Session<'_, '_>, head: &Oid) -> Result<()> {
    reset_hard(session, head)
}
