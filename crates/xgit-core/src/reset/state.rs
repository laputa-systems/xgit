//! Removing merge and sequencer state after a reset, upstream `remove_branch_state`.

use std::fs;
use std::path::Path;

use crate::environment::Environment;
use crate::odb::{Notices, Odb};
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext};
use crate::repository::Repository;
use crate::{Error, Result};

/// Whether the current worktree has a merge in progress, upstream `is_merge`.
pub fn is_merge(repository: &Repository) -> bool {
    fs::symlink_metadata(repository.git_dir.join("MERGE_HEAD")).is_ok()
}

fn unlink(path: &Path) {
    let _ = fs::remove_file(path);
}

fn delete_ref(
    refs: &Refs,
    context: &UpdateContext<'_>,
    name: &[u8],
    verbose: bool,
    notices: &Notices,
    cancelled: &str,
) -> bool {
    let exists = match refs.resolve(name) {
        Ok(Resolution::Found { .. }) => true,
        _ => refs.read(name).ok().flatten().is_some(),
    };
    if !exists {
        return false;
    }
    let update = RefUpdate {
        name: name.to_vec(),
        new: Some(NewValue::Deleted),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Configured,
        message: Vec::new(),
    };
    match refs.update(vec![update], context) {
        Ok(()) => {
            if verbose {
                notices.warning(format!("cancelling a {cancelled} in progress"));
            }
            true
        }
        Err(_) => false,
    }
}

fn have_finished_the_last_pick(repository: &Repository) -> bool {
    let path = repository.git_dir.join("sequencer/todo");
    let Ok(data) = fs::read(&path) else { return false };
    match data.iter().position(|&byte| byte == b'\n') {
        Some(at) => data.get(at + 1).is_none(),
        None => true,
    }
}

fn remove_sequencer_state(repository: &Repository) {
    let directory = repository.git_dir.join("sequencer");
    if directory.exists() {
        let _ = fs::remove_dir_all(directory);
    }
}

/// Options of upstream `remove_branch_state`'s flags.
#[derive(Clone, Copy, Debug, Default)]
pub struct BranchStateOptions {
    pub verbose: bool,
    pub preserve_conflict_labels: bool,
}

/// Removes merge and cherry-pick/revert state from the current worktree.
pub fn remove_branch_state(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    options: BranchStateOptions,
) -> Result<()> {
    let context = UpdateContext { repository, environment, odb };
    let notices = odb.notices();
    let mut need_cleanup = false;
    if delete_ref(
        refs,
        &context,
        b"CHERRY_PICK_HEAD",
        options.verbose,
        notices,
        "cherry picking",
    ) {
        need_cleanup = true;
    }
    if delete_ref(
        refs,
        &context,
        b"REVERT_HEAD",
        options.verbose,
        notices,
        "revert",
    ) {
        need_cleanup = true;
    }
    if let Ok(Resolution::Found { .. }) = refs.resolve(b"AUTO_MERGE") {
        let update = RefUpdate {
            name: b"AUTO_MERGE".to_vec(),
            new: Some(NewValue::Deleted),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: Vec::new(),
        };
        let _ = refs.update(vec![update], &context);
    }
    if need_cleanup && have_finished_the_last_pick(repository) {
        remove_sequencer_state(repository);
    }
    unlink(&repository.git_dir.join("SQUASH_MSG"));
    unlink(&repository.git_dir.join("MERGE_HEAD"));
    if !options.preserve_conflict_labels {
        unlink(&repository.git_dir.join("MERGE_LABELS"));
    }
    unlink(&repository.git_dir.join("MERGE_RR"));
    unlink(&repository.git_dir.join("MERGE_MSG"));
    unlink(&repository.git_dir.join("MERGE_MODE"));
    if let Ok(Resolution::Found { oid, .. }) = refs.resolve(b"AUTO_MERGE") {
        let update = RefUpdate {
            name: b"AUTO_MERGE".to_vec(),
            new: Some(NewValue::Deleted),
            old: Some(OldValue::Oid(oid)),
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: Vec::new(),
        };
        let _ = refs.update(vec![update], &context);
    }
    if let Ok(Resolution::Found { .. }) = refs.resolve(b"MERGE_AUTOSTASH") {
        return Err(Error::unsupported(
            "discarding MERGE_AUTOSTASH after reset (needs stash)",
        ));
    }
    Ok(())
}
