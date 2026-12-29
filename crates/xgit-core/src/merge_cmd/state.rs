//! State files, autostash and restoring the pre-merge tree.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::index::{FullIndex, Index, Worktree, WritePolicy};
use crate::lockfile::{Lock, LockOptions};
use crate::oid::Oid;
use crate::pathspec::Pathspec;
use crate::refs::{LogPolicy, NewValue, RefUpdate, Resolution, SymbolicPolicy, UpdateContext};
use crate::stash;
use crate::unpack_trees::{Merge, Reset, UnpackOptions, unpack_trees};
use crate::{Error, Result};

use super::message::Remote;
use super::Session;

pub(crate) fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        // A missing parent is reported by the lock below.
        let _ = fs::create_dir_all(parent);
    }
    let mut lock = Lock::acquire(path, LockOptions::default())?;
    std::io::Write::write_all(&mut lock, data)
        .map_err(|error| Error::io("could not write", path, &error))?;
    lock.commit().map_err(|error| Error::io("could not write", path, &error))
}

pub(crate) fn unlink(path: &Path) {
    // Upstream removes merge state with unlink() and ignores failures; a leftover file only
    // keeps stale merge state behind.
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
        // Cleanup of an advisory or backup ref, as upstream ignores refs_delete_ref here: a
        // failure leaves an extra ref but no merge result or user data depends on it.
        Err(_) => Ok(()),
    }
}

/// Ref that keeps the stash created by `save_state` reachable while strategies can reset the
/// worktree. It lives under `refs/` so a concurrent `gc --prune=now` treats it as a root.
const SAVED_STASH_REF: &[u8] = b"refs/merge-stash";

fn write_saved_stash_ref(session: &Session<'_, '_>, oid: &Oid) -> Result<()> {
    if matches!(
        session.refs.resolve(SAVED_STASH_REF)?,
        Resolution::Found { oid: current, .. } if current == *oid
    ) {
        return Ok(());
    }
    let update = RefUpdate {
        name: SAVED_STASH_REF.to_vec(),
        new: Some(NewValue::Oid(*oid)),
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
    session.refs.update(vec![update], &context)
}

/// Drops the rescue ref after a normally completed merge. Leaving it behind on failure is
/// harmless (it keeps a backup of the pre-merge changes), so cleanup errors are not fatal.
pub(crate) fn clear_saved_state(session: &Session<'_, '_>) {
    let _ = delete_ref(session, SAVED_STASH_REF);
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
    let directory = session.directory.to_path_buf();
    let repository = session.repository;
    let environment = session.environment;
    let refs = session.refs;
    let odb = session.odb;
    crate::autostash::create_merge_autostash(
        repository,
        environment,
        refs,
        odb,
        &directory,
        &mut *session.out,
        &mut *session.err,
    )
}

/// Upstream `apply_autostash_ref(MERGE_AUTOSTASH, ...)`.
pub(crate) fn apply_autostash_ref(session: &mut Session<'_, '_>) -> Result<()> {
    let directory = session.directory.to_path_buf();
    let repository = session.repository;
    let environment = session.environment;
    let refs = session.refs;
    let odb = session.odb;
    crate::autostash::apply_merge_autostash(
        repository,
        environment,
        refs,
        odb,
        &directory,
        &mut *session.out,
        &mut *session.err,
    )
}

/// Upstream `save_autostash_ref(MERGE_AUTOSTASH)`.
pub(crate) fn save_autostash_ref(session: &mut Session<'_, '_>) -> Result<()> {
    let directory = session.directory.to_path_buf();
    let repository = session.repository;
    let environment = session.environment;
    let refs = session.refs;
    let odb = session.odb;
    crate::autostash::save_merge_autostash(
        repository,
        environment,
        refs,
        odb,
        &directory,
        &mut *session.out,
        &mut *session.err,
    )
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

fn error_reason(prefix: &[u8], error: &Error) -> Vec<u8> {
    let text = stash::error_text(error);
    let mut reason = prefix.to_vec();
    if !text.is_empty() {
        reason.extend_from_slice(b": ");
        reason.extend_from_slice(&text);
    }
    reason
}

fn restore_failure(session: &Session<'_, '_>, stash: &Oid, reason: &[u8]) -> Error {
    let oid = stash.to_string();
    let mut text = b"could not restore local changes: ".to_vec();
    text.extend_from_slice(reason);
    if matches!(session.odb.exists(stash), Ok(true)) {
        text.extend_from_slice(
            b"\nThe stash entry is kept in case you need it again in refs/merge-stash (",
        );
        text.extend_from_slice(oid.as_bytes());
        text.extend_from_slice(b").\nYou can reapply it with \"git stash apply --index ");
        text.extend_from_slice(oid.as_bytes());
        text.push(b'"');
    } else {
        // Unrecoverable: the object itself is gone. Say so instead of claiming a copy is kept.
        text.extend_from_slice(b"\nThe saved stash commit ");
        text.extend_from_slice(oid.as_bytes());
        text.extend_from_slice(b" is missing, so the local changes cannot be restored.");
    }
    Error::Fatal(text)
}

// Test-only fault injection for merge restore safety; inert unless these variables are set.
fn test_fault(session: &Session<'_, '_>, point: &str) -> bool {
    session
        .environment
        .get("XGIT_MERGE_RESTORE_FAIL")
        .is_some_and(|value| value.as_bytes() == point.as_bytes())
}

fn test_hold(session: &Session<'_, '_>) -> Result<()> {
    let Some(prefix) = session.environment.get("XGIT_MERGE_RESTORE_HOLD") else { return Ok(()) };
    let mut waiting = prefix.as_bytes().to_vec();
    waiting.extend_from_slice(b".waiting");
    let mut release = prefix.as_bytes().to_vec();
    release.extend_from_slice(b".release");
    let waiting = Path::new(OsStr::from_bytes(&waiting));
    let release = Path::new(OsStr::from_bytes(&release));
    fs::write(waiting, b"").map_err(|error| Error::io("could not write", waiting, &error))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !release.exists() {
        if std::time::Instant::now() >= deadline {
            return Err(Error::fatal("timed out waiting for the merge restore test hold"));
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    Ok(())
}

fn delete_loose_object(session: &Session<'_, '_>, oid: &Oid) {
    let hex = oid.to_string();
    let path = session.repository.common_dir.join("objects").join(&hex[..2]).join(&hex[2..]);
    let _ = fs::remove_file(path);
}

fn create_index_lock(session: &Session<'_, '_>) -> Result<()> {
    let mut lock = session.index_path.as_os_str().to_os_string();
    lock.push(".lock");
    let path = Path::new(&lock);
    fs::write(path, b"").map_err(|error| Error::io("could not write", path, &error))
}

/// Upstream `save_state`: stash local changes before trying strategies.
pub(crate) fn save_state(session: &mut Session<'_, '_>) -> Result<Option<Oid>> {
    let pathspec = Pathspec::default();
    let request = stash::create::Request {
        pathspec: &pathspec,
        message: Vec::new(),
        include_untracked: stash::create::Include::None,
        selection: stash::create::Selection::Normal,
        quiet: false,
        patch: None,
    };
    // The session directory is inside the worktree after setup, so the prefix always resolves.
    let prefix = session.repository.prefix(session.directory).unwrap_or_default();
    let index_path = session.index_path.clone();
    let created = match stash::create::create_stash(
        session.repository,
        session.environment,
        session.refs,
        session.odb,
        session.directory,
        &index_path,
        &prefix,
        request,
    )? {
        stash::create::Outcome::Success(created) => created,
        stash::create::Outcome::Empty | stash::create::Outcome::NoChanges => return Ok(None),
    };
    if let Err(error) = write_saved_stash_ref(session, &created.w_commit) {
        return match error {
            Error::Unsupported(what) => Err(Error::Unsupported(what)),
            other => Err(Error::Fatal(error_reason(
                b"could not record the saved local changes",
                &other,
            ))),
        };
    }
    Ok(Some(created.w_commit))
}

/// Upstream `restore_state`: reset to `head` and reapply the stashed local changes.
/// Unlike upstream, a failure to read or apply the saved changes is reported and returned:
/// the worktree has already been reset at that point, so continuing would hide the loss.
pub(crate) fn restore_state(
    session: &mut Session<'_, '_>,
    head: &Oid,
    stash: Option<&Oid>,
) -> Result<()> {
    let Some(stash) = stash else {
        return reset_hard(session, head);
    };
    if let Err(error) = write_saved_stash_ref(session, stash) {
        return match error {
            Error::Unsupported(what) => Err(Error::Unsupported(what)),
            other => {
                let mut reason = error_reason(
                    b"could not protect the saved local changes before restoring them",
                    &other,
                );
                reason.extend_from_slice(b" (stash ");
                reason.extend_from_slice(stash.to_string().as_bytes());
                reason.push(b')');
                Err(Error::Fatal(reason))
            }
        };
    }
    if let Err(error) = reset_hard(session, head) {
        return match error {
            Error::Unsupported(what) => Err(Error::Unsupported(what)),
            other => {
                let reason = error_reason(b"could not reset the tree to HEAD", &other);
                Err(restore_failure(session, stash, &reason))
            }
        };
    }
    if test_fault(session, "after-reset") {
        return Err(restore_failure(
            session,
            stash,
            b"restore was interrupted after resetting the tree",
        ));
    }
    test_hold(session)?;
    if test_fault(session, "lookup") {
        return Err(restore_failure(session, stash, b"injected stash lookup failure"));
    }
    if test_fault(session, "remove-stash-object") {
        delete_loose_object(session, stash);
    }
    let revision = stash.to_string().into_bytes();
    let info = match stash::get_stash_info(
        session.repository,
        session.environment,
        session.refs,
        session.odb,
        session.directory,
        Some(&revision),
    ) {
        Ok(Some(info)) => info,
        Ok(None) => return Err(restore_failure(session, stash, b"the stash entry is missing")),
        Err(error @ Error::Unsupported(_)) => return Err(error),
        Err(error) => {
            let reason = error_reason(b"could not read the stash entry", &error);
            return Err(restore_failure(session, stash, &reason));
        }
    };
    if test_fault(session, "lock-index") {
        create_index_lock(session)?;
    }
    // The session directory is inside the worktree after setup, so the prefix always resolves.
    let prefix = session.repository.prefix(session.directory).unwrap_or_default();
    let index_path = session.index_path.clone();
    let options = stash::apply::Options { index: true, quiet: true, ..Default::default() };
    match stash::apply::apply_stash(
        session.repository,
        session.environment,
        session.refs,
        session.odb,
        &index_path,
        &prefix,
        &info,
        &options,
    ) {
        Ok(outcome) if outcome.status == 0 => Ok(()),
        Ok(_) => Err(restore_failure(
            session,
            stash,
            b"applying the stash resulted in conflicts",
        )),
        Err(error @ Error::Unsupported(_)) => Err(error),
        Err(error) => {
            let reason = error_reason(b"could not apply the stash", &error);
            Err(restore_failure(session, stash, &reason))
        }
    }
}
