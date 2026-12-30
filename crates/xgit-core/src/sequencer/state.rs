//! Sequencer state files, the index refresh before each step, and abort and skip rollback.

use std::fs;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use crate::index::{FullIndex, Index, RefreshOptions, Worktree, WritePolicy};
use crate::odb::Odb;
use crate::lockfile::Lock;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext};
use crate::repository::Repository;
use crate::reset::{self, BranchStateOptions, Mode};
use crate::{Error, Result};

use super::options::Action;
use super::todo::last_command;
use super::{Failure, SResult, Session};

pub(crate) fn seq_dir(repository: &Repository) -> PathBuf {
    repository.git_dir.join("sequencer")
}

pub(crate) fn todo_path(repository: &Repository) -> PathBuf {
    seq_dir(repository).join("todo")
}

pub(crate) fn head_path(repository: &Repository) -> PathBuf {
    seq_dir(repository).join("head")
}

pub(crate) fn abort_safety_path(repository: &Repository) -> PathBuf {
    seq_dir(repository).join("abort-safety")
}

pub(crate) fn ref_exists(refs: &Refs, name: &[u8]) -> bool {
    matches!(refs.resolve(name), Ok(Resolution::Found { .. }))
}

pub(crate) fn set_ref(
    repository: &Repository,
    environment: &crate::environment::Environment,
    odb: &Odb,
    refs: &Refs,
    name: &[u8],
    oid: Option<&Oid>,
) -> Result<()> {
    let update = RefUpdate {
        name: name.to_vec(),
        new: Some(match oid {
            Some(oid) => NewValue::Oid(*oid),
            None => NewValue::Deleted,
        }),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Never,
        message: Vec::new(),
    };
    let context = UpdateContext { repository, environment, odb };
    refs.update(vec![update], &context)
}

pub(crate) fn delete_ref(
    repository: &Repository,
    environment: &crate::environment::Environment,
    odb: &Odb,
    refs: &Refs,
    name: &[u8],
) -> SResult<()> {
    if !ref_exists(refs, name) {
        return Ok(());
    }
    match set_ref(repository, environment, odb, refs, name, None) {
        Ok(()) => Ok(()),
        Err(error @ Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(error) => Err(Failure::Fatal(error)),
    }
}

pub(crate) fn resolve_head(session: &Session<'_, '_>) -> Result<Option<Oid>> {
    match session.refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => Ok(Some(oid)),
        Resolution::Dangling => Ok(None),
        _ => Ok(None),
    }
}

/// Reads HEAD for rollback: a dangling symbolic HEAD is the unborn branch, whose id is null.
pub(crate) fn head_for_rollback(session: &Session<'_, '_>) -> Result<Option<Oid>> {
    match session.refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => Ok(Some(oid)),
        Resolution::Dangling => Ok(None),
        Resolution::Missing => Err(Error::failed("cannot resolve HEAD")),
        _ => Err(Error::failed("cannot resolve HEAD")),
    }
}

pub(crate) fn read_and_refresh_cache(session: &mut Session<'_, '_>) -> SResult<()> {
    let index_path = session.index_path.clone();
    let policy = match WritePolicy::load(
        session.repository,
        session.environment,
        OsStr::new(""),
        session.odb.notices(),
    ) {
        Ok(policy) => policy,
        Err(error @ Error::Unsupported(_)) => return Err(Failure::Fatal(error)),
        Err(error) => return Err(Failure::Fatal(error)),
    };
    let mut index = match Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &index_path,
        FullIndex::NotRequired,
    ) {
        Ok(index) => index,
        Err(error @ Error::Unsupported(_)) => return Err(Failure::Fatal(error)),
        Err(_) => {
            let mut text = b"git ".to_vec();
            text.extend_from_slice(session.action_name());
            text.extend_from_slice(b": failed to read the index");
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
    };
    let worktree = Worktree::open(session.repository, session.environment, session.odb)
        .map_err(|error| Failure::Fatal(error))?;
    if let Err(error) = index.refresh(&worktree, RefreshOptions { unmerged: true, ..RefreshOptions::default() }) {
        match error {
            Error::Unsupported(what) => return Err(Failure::Fatal(Error::Unsupported(what))),
            _ => {
                let mut text = b"git ".to_vec();
                text.extend_from_slice(session.action_name());
                text.extend_from_slice(b": failed to refresh the index");
                session.error_line(&text)?;
                return Err(Failure::Printed);
            }
        }
    }
    if index.is_changed() {
        let lock = match Lock::acquire(&index_path, policy.lock_options()) {
            Ok(lock) => lock,
            Err(error) => return Err(Failure::Fatal(Error::from(error))),
        };
        let action = session.action_name().to_vec();
        let failure = || {
            let mut text = b"git ".to_vec();
            text.extend_from_slice(&action);
            text.extend_from_slice(b": failed to refresh the index");
            Error::Failed { message: text, status: 1 }
        };
        index.write(lock, &policy, &worktree, session.odb.notices(), failure)?;
    }
    session.index = index;
    Ok(())
}

/// Upstream `sequencer_remove_state`.
pub(crate) fn remove_state(session: &mut Session<'_, '_>) -> SResult<()> {
    let dir = seq_dir(session.repository);
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => {
            let mut text = b"could not remove '".to_vec();
            text.extend_from_slice(dir.as_os_str().as_bytes());
            text.push(b'\'');
            session.error_line(&text)?;
            Err(Failure::Printed)
        }
    }
}

pub(crate) fn remove_branch_state(session: &mut Session<'_, '_>) -> SResult<()> {
    match reset::remove_branch_state(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        BranchStateOptions::default(),
    ) {
        Ok(()) => Ok(()),
        Err(error @ Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(error) => Err(Failure::Fatal(error)),
    }
}

pub(crate) fn save_head(session: &mut Session<'_, '_>, oid: &Oid) -> SResult<()> {
    let path = head_path(session.repository);
    let mut data = oid.to_string().into_bytes();
    data.push(b'\n');
    super::write_atomic(&path, &data)
}

pub(crate) fn update_abort_safety_file(session: &mut Session<'_, '_>) -> SResult<()> {
    if !super::is_directory(&seq_dir(session.repository)) {
        return Ok(());
    }
    let head = match resolve_head(session) {
        Ok(Some(oid)) => oid,
        Ok(None) => Oid::null(session.hash),
        Err(error @ Error::Unsupported(_)) => return Err(Failure::Fatal(error)),
        Err(error) => return Err(Failure::Fatal(error)),
    };
    let path = abort_safety_path(session.repository);
    let mut data = head.to_string().into_bytes();
    data.push(b'\n');
    super::write_atomic(&path, &data)
}

pub(crate) fn rollback_is_safe(session: &mut Session<'_, '_>) -> SResult<bool> {
    let path = abort_safety_path(session.repository);
    let expected = match super::read_optional(&path)? {
        Some(data) => {
            let trimmed = crate::ctype::trim(&data);
            match Oid::from_hex(session.hash, trimmed) {
                Some(oid) => oid,
                None => {
                    let mut text = b"could not parse ".to_vec();
                    text.extend_from_slice(path.as_os_str().as_bytes());
                    return Err(Failure::Fatal(Error::Fatal(text)));
                }
            }
        }
        None => Oid::null(session.hash),
    };
    let actual = match session.refs.resolve(b"HEAD") {
        Ok(Resolution::Found { oid, .. }) => oid,
        _ => Oid::null(session.hash),
    };
    Ok(actual == expected)
}

/// Upstream `reset_merge`: `git reset --merge [<oid>]` as part of aborting or skipping.
pub(crate) fn reset_merge(session: &mut Session<'_, '_>, oid: Option<&Oid>) -> SResult<()> {
    let index_path = session.index_path.clone();
    let mut index = match Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &index_path,
        FullIndex::NotRequired,
    ) {
        Ok(index) => index,
        Err(error) => return Err(Failure::Fatal(error)),
    };
    let prefix = session.repository.prefix(session.directory).unwrap_or_default();
    let policy = match WritePolicy::load(
        session.repository,
        session.environment,
        prefix.as_os_str(),
        session.odb.notices(),
    ) {
        Ok(policy) => policy,
        Err(error) => return Err(Failure::Fatal(error)),
    };
    let lock = match Lock::acquire(&index_path, policy.lock_options()) {
        Ok(lock) => lock,
        Err(error) => return Err(Failure::Fatal(Error::from(error))),
    };
    if let Err(error) = policy.prepare(&mut index) {
        return Err(Failure::Fatal(error));
    }
    let Some(target) = oid.copied() else {
        drop(lock);
        session.error_line(b"cannot resolve HEAD")?;
        return Err(Failure::Printed);
    };
    if let Err(error) = reset::reset_index(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        &mut index,
        None,
        &target,
        Mode::Merge,
        true,
        false,
    ) {
        let _ = session.flush_notices();
        match error {
            Error::Unsupported(what) => return Err(Failure::Fatal(Error::Unsupported(what))),
            _ => return Err(Failure::Printed),
        }
    }
    let worktree = match Worktree::open(session.repository, session.environment, session.odb) {
        Ok(worktree) => worktree,
        Err(error) => return Err(Failure::Fatal(error)),
    };
    if let Err(error) = index.write(
        lock,
        &policy,
        &worktree,
        session.odb.notices(),
        reset::index_write_failed,
    ) {
        return Err(Failure::Fatal(error));
    }
    let rev = target.to_string().into_bytes();
    if let Err(error) = reset::reset_refs(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        &rev,
        &target,
    ) {
        return Err(Failure::Fatal(error));
    }
    if let Err(error) = reset::remove_branch_state(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        BranchStateOptions::default(),
    ) {
        return Err(Failure::Fatal(error));
    }
    session.index = index;
    Ok(())
}

fn rollback_single_pick(session: &mut Session<'_, '_>) -> SResult<()> {
    if !ref_exists(session.refs, b"CHERRY_PICK_HEAD") && !ref_exists(session.refs, b"REVERT_HEAD") {
        session.error_line(b"no cherry-pick or revert in progress")?;
        return Err(Failure::Printed);
    }
    let head = match head_for_rollback(session) {
        Ok(head) => head,
        Err(_) => {
            session.error_line(b"cannot resolve HEAD")?;
            return Err(Failure::Printed);
        }
    };
    let Some(head) = head else {
        session.error_line(b"cannot abort from a branch yet to be born")?;
        return Err(Failure::Printed);
    };
    reset_merge(session, Some(&head))
}

/// Upstream `sequencer_rollback`.
pub(crate) fn rollback(session: &mut Session<'_, '_>) -> SResult<()> {
    let path = head_path(session.repository);
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return rollback_single_pick(session);
        }
        Err(error) => {
            let mut text = b"cannot open '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.extend_from_slice(b"': ");
            text.extend_from_slice(crate::error::errno_text(&error).as_bytes());
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
    };
    let line_end = data.iter().position(|&byte| byte == b'\n').unwrap_or(data.len());
    let line = &data[..line_end];
    if line.is_empty() {
        let mut text = b"cannot read '".to_vec();
        text.extend_from_slice(path.as_os_str().as_bytes());
        text.extend_from_slice(b"': unexpected end of file");
        session.error_line(&text)?;
        return Err(Failure::Printed);
    }
    let Some(oid) = Oid::from_hex(session.hash, line) else {
        let mut text = b"stored pre-cherry-pick HEAD file '".to_vec();
        text.extend_from_slice(path.as_os_str().as_bytes());
        text.extend_from_slice(b"' is corrupt");
        session.error_line(&text)?;
        return Err(Failure::Printed);
    };
    if oid.is_null() {
        session.error_line(b"cannot abort from a branch yet to be born")?;
        return Err(Failure::Printed);
    }
    if !rollback_is_safe(session)? {
        session.warning_line(b"You seem to have moved HEAD. Not rewinding, check your HEAD!")?;
    } else if let Err(failure) = reset_merge(session, Some(&oid)) {
        return Err(failure);
    }
    remove_state(session)
}

fn skip_single_pick(session: &mut Session<'_, '_>) -> SResult<()> {
    let head = match head_for_rollback(session) {
        Ok(head) => head,
        Err(_) => {
            session.error_line(b"cannot resolve HEAD")?;
            return Err(Failure::Printed);
        }
    };
    let Some(head) = head else {
        reset_merge_unborn(session)?;
        return Ok(());
    };
    reset_merge(session, Some(&head))
}

fn reset_merge_unborn(session: &mut Session<'_, '_>) -> SResult<()> {
    let index_path = session.index_path.clone();
    let mut index = match Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &index_path,
        FullIndex::NotRequired,
    ) {
        Ok(index) => index,
        Err(error) => return Err(Failure::Fatal(error)),
    };
    let prefix = session.repository.prefix(session.directory).unwrap_or_default();
    let policy = WritePolicy::load(
        session.repository,
        session.environment,
        prefix.as_os_str(),
        session.odb.notices(),
    )
    .map_err(Failure::Fatal)?;
    let lock = Lock::acquire(&index_path, policy.lock_options()).map_err(|e| Failure::Fatal(Error::from(e)))?;
    policy.prepare(&mut index).map_err(Failure::Fatal)?;
    let empty = crate::object::hash_object(session.hash, crate::object::ObjectKind::Tree, b"")
        .map_err(|e| Failure::Fatal(e))?;
    if let Err(error) = reset::reset_index(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        &mut index,
        None,
        &empty,
        Mode::Merge,
        true,
        false,
    ) {
        let _ = session.flush_notices();
        match error {
            Error::Unsupported(what) => return Err(Failure::Fatal(Error::Unsupported(what))),
            _ => return Err(Failure::Printed),
        }
    }
    let worktree = Worktree::open(session.repository, session.environment, session.odb)
        .map_err(Failure::Fatal)?;
    index
        .write(lock, &policy, &worktree, session.odb.notices(), reset::index_write_failed)
        .map_err(Failure::Fatal)?;
    reset::remove_branch_state(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        BranchStateOptions::default(),
    )
    .map_err(Failure::Fatal)?;
    session.index = index;
    Ok(())
}

/// Upstream `sequencer_skip`.
pub(crate) fn skip(session: &mut Session<'_, '_>) -> SResult<u8> {
    let action = last_command(session)?;
    match session.options.action {
        Action::Pick => {
            if !ref_exists(session.refs, b"CHERRY_PICK_HEAD") {
                if action != Some(Action::Pick) {
                    session.error_line(b"no cherry-pick in progress")?;
                    return Err(Failure::Printed);
                }
                if !rollback_is_safe(session)? {
                    return give_advice(session);
                }
            }
        }
        Action::Revert => {
            if !ref_exists(session.refs, b"REVERT_HEAD") {
                if action != Some(Action::Revert) {
                    session.error_line(b"no revert in progress")?;
                    return Err(Failure::Printed);
                }
                if !rollback_is_safe(session)? {
                    return give_advice(session);
                }
            }
        }
        Action::Rebase => {
            session.error_line(b"no rebase in progress")?;
            return Err(Failure::Printed);
        }
    }
    if let Err(failure) = skip_single_pick(session) {
        match failure {
            Failure::Fatal(_) => {
                session.error_line(b"failed to skip the commit")?;
                return Err(Failure::Printed);
            }
            Failure::Printed => return Err(Failure::Printed),
        }
    }
    if !super::is_directory(&seq_dir(session.repository)) {
        return Ok(0);
    }
    super::control::continue_replay(session)
}

fn give_advice(session: &mut Session<'_, '_>) -> SResult<u8> {
    session.error_line(b"there is nothing to skip")?;
    if session.advice.is_enabled(crate::advice::Topic::ResolveConflict) {
        let mut text = b"have you committed already?\ntry \"git ".to_vec();
        match session.options.action {
            Action::Pick => text.extend_from_slice(b"cherry-pick"),
            Action::Revert => text.extend_from_slice(b"revert"),
            Action::Rebase => text.extend_from_slice(b"rebase"),
        }
        text.extend_from_slice(b" --continue\"");
        session.advise_plain(crate::advice::Topic::ResolveConflict, &text)?;
    }
    Err(Failure::Printed)
}
