//! The merge and fast-forward steps of a replay, built on `merge_ort` and `unpack_trees`.


use crate::index::{Settings as IndexSettings, Worktree, WritePolicy};
use crate::lockfile::Lock;
use crate::merge_ort;
use crate::object::{self, ObjectKind};
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, RefUpdate, SymbolicPolicy};
use crate::unpack_trees::{Merge, UnpackOptions, unpack_trees};
use crate::{Error, Result};

use super::message;
use super::{Failure, SResult, Session};

pub(crate) fn empty_tree_oid(hash: crate::oid::HashKind) -> Result<Oid> {
    object::hash_object(hash, ObjectKind::Tree, b"")
}

pub(crate) fn ensure_empty_tree(session: &Session<'_, '_>) -> SResult<Oid> {
    let oid = empty_tree_oid(session.hash).map_err(Failure::Fatal)?;
    if session.odb.read(&oid).map_err(Error::from)?.is_none() {
        session
            .writer
            .write(ObjectKind::Tree, b"", || Error::failed("failed to write empty tree"))
            .map_err(Failure::Fatal)?;
    }
    Ok(oid)
}

pub(crate) fn tree_of_oid(session: &Session<'_, '_>, oid: &Oid) -> SResult<Oid> {
    let empty = empty_tree_oid(session.hash).map_err(Failure::Fatal)?;
    if *oid == empty {
        return ensure_empty_tree(session);
    }
    if let Some((tree, _)) = session.odb.read_peeled(oid, ObjectKind::Tree).map_err(Error::from)? {
        if tree == empty {
            let _ = ensure_empty_tree(session)?;
        }
        return Ok(tree);
    }
    if let Ok(Some(commit)) = session.odb.commit(oid)
        && commit.tree == empty
    {
        return ensure_empty_tree(session);
    }
    let text = format!("unable to read tree ({oid})").into_bytes();
    Err(Failure::Fatal(Error::Fatal(text)))
}

fn write_merge_labels(session: &Session<'_, '_>, labels: &[Vec<u8>; 3]) {
    let mut data = Vec::new();
    for label in labels {
        data.extend_from_slice(label);
        data.push(b'\n');
    }
    let _ = super::write_atomic(&session.repository.git_dir.join("MERGE_LABELS"), &data);
}

fn record_conflicts(session: &mut Session<'_, '_>, conflicted: &[merge_ort::ConflictFile]) -> SResult<()> {
    crate::merge_ort::record_conflicted_index_entries(
        session.repository,
        session.environment,
        session.odb,
        &mut session.index,
        conflicted,
    )
    .map_err(Failure::Fatal)
}

fn update_auto_merge(session: &mut Session<'_, '_>, tree: &Oid) -> SResult<()> {
    let update = RefUpdate {
        name: b"AUTO_MERGE".to_vec(),
        new: Some(NewValue::Oid(*tree)),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Never,
        message: Vec::new(),
    };
    let context = crate::refs::UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    match session.refs.update(vec![update], &context) {
        Ok(()) => Ok(()),
        Err(error @ Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(error) => {
            session.flush_notices()?;
            Err(Failure::Fatal(error))
        }
    }
}

/// Whether a conflicted merge appends the `# Conflicts:` hint to the message.
/// `git am` keeps the original commit message for its apply fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConflictHint {
    Append,
    Omit,
}

/// Upstream `do_recursive_merge`: returns 0 when clean and 1 with conflict stages in the index
/// and the conflict hint appended to the message.
#[allow(clippy::too_many_arguments)]
pub(crate) fn do_recursive_merge(
    session: &mut Session<'_, '_>,
    base: Option<&Oid>,
    next: Option<&Oid>,
    head: &Oid,
    base_label: Option<&[u8]>,
    next_label: Option<&[u8]>,
) -> SResult<i32> {
    let base_tree = match base {
        Some(oid) => tree_of_oid(session, oid)?,
        None => ensure_empty_tree(session)?,
    };
    let next_tree = match next {
        Some(oid) => tree_of_oid(session, oid)?,
        None => ensure_empty_tree(session)?,
    };
    let head_tree = tree_of_oid(session, head)?;
    let ancestor: Vec<u8> = match base {
        Some(_) => base_label.unwrap_or(b"").to_vec(),
        None => b"(empty tree)".to_vec(),
    };
    let branch2: Vec<u8> = match next {
        Some(_) => next_label.unwrap_or(b"").to_vec(),
        None => b"(empty tree)".to_vec(),
    };
    do_recursive_merge_trees(
        session,
        base_tree,
        next_tree,
        head_tree,
        &ancestor,
        &branch2,
        ConflictHint::Append,
    )
}

/// Merges explicit trees, as upstream `merge_ort_generic` does for a three-way fallback.
#[allow(clippy::too_many_arguments)]
pub(crate) fn do_recursive_merge_trees(
    session: &mut Session<'_, '_>,
    base_tree: Oid,
    next_tree: Oid,
    head_tree: Oid,
    ancestor: &[u8],
    branch2: &[u8],
    hint: ConflictHint,
) -> SResult<i32> {
    let mut options = merge_ort::Options::default();
    for xopt in &session.options.xopts {
        let accepted = options.parse_strategy_option(xopt).map_err(Failure::Fatal)?;
        if !accepted {
            let mut text = b"Unknown option for merge-recursive: -X".to_vec();
            text.extend_from_slice(xopt);
            return Err(Failure::Fatal(Error::Fatal(text)));
        }
    }
    let output = match merge_ort::merge_nonrecursive(
        session.repository,
        session.environment,
        session.odb,
        &mut options,
        base_tree,
        head_tree,
        next_tree,
        ancestor,
        b"HEAD",
        branch2,
    ) {
        Ok(output) => output,
        Err(error) => {
            session.flush_notices()?;
            return Err(Failure::Fatal(error));
        }
    };
    let Some(result_tree) = output.tree else {
        return Err(Failure::Fatal(Error::fatal("failure to merge")));
    };

    let index_path = session.index_path.clone();
    let prefix = session.repository.prefix(session.directory).unwrap_or_default();
    let policy = match WritePolicy::load(
        session.repository,
        session.environment,
        prefix.as_os_str(),
        session.odb.notices(),
    ) {
        Ok(policy) => policy,
        Err(error) => {
            session.flush_notices()?;
            return Err(Failure::Fatal(error));
        }
    };
    let lock = match Lock::acquire(&index_path, policy.lock_options()) {
        Ok(lock) => lock,
        Err(error) => {
            session.flush_notices()?;
            return Err(Failure::Fatal(Error::from(error)));
        }
    };
    if let Err(error) = policy.prepare(&mut session.index) {
        return Err(Failure::Fatal(error));
    }
    let index_settings = match IndexSettings::from_config(&session.repository.config) {
        Ok(settings) => settings,
        Err(error) => return Err(Failure::Fatal(error)),
    };
    let unpack_options = UnpackOptions {
        merge: true,
        update: true,
        head_idx: 1,
        kind: Merge::TwoWay,
        ..UnpackOptions::default()
    };
    if let Err(error) = unpack_trees(
        session.repository,
        session.environment,
        session.odb,
        &mut session.index,
        &[head_tree, result_tree],
        &unpack_options,
        &index_settings,
    ) {
        session.flush_notices()?;
        match error {
            Error::Unsupported(what) => return Err(Failure::Fatal(Error::Unsupported(what))),
            _ => return Ok(-1),
        }
    }
    record_conflicts(session, &output.conflicted_files)?;
    update_auto_merge(session, &result_tree)?;
    if !output.clean {
        let labels = [ancestor.to_vec(), b"HEAD".to_vec(), branch2.to_vec()];
        write_merge_labels(session, &labels);
    }

    if !output.clean || !session.options.action.is_rebase() {
        let mut display = Vec::new();
        merge_ort::display_messages(&output, false, &mut display);
        if !display.is_empty() {
            session.write_out(&display)?;
        }
        if let Some(text) = merge_ort::submodule_conflict_advice(&output) {
            session.advise(crate::advice::Topic::SubmoduleMergeConflict, &text)?;
        }
    }

    let action = session.action_name();
    if session.index.is_changed() {
        let worktree = Worktree::open(session.repository, session.environment, session.odb)
            .map_err(Failure::Fatal)?;
        let failure = || {
            let mut text = action.to_vec();
            text.extend_from_slice(b": Unable to write new index file");
            Error::Fatal(text)
        };
        if let Err(error) = session.index.write(lock, &policy, &worktree, session.odb.notices(), failure) {
            session.flush_notices()?;
            return Err(Failure::Fatal(error));
        }
    } else {
        drop(lock);
    }

    if !output.clean {
        if hint == ConflictHint::Append {
            let cleanup = session.options.default_msg_cleanup;
            message::append_conflicts_hint(session, cleanup)?;
        }
        return Ok(1);
    }
    Ok(0)
}

/// Upstream `checkout_fast_forward`.
pub(crate) fn checkout_fast_forward(session: &mut Session<'_, '_>, from: &Oid, to: &Oid) -> SResult<()> {
    let from_tree = tree_of_oid(session, from)?;
    let to_tree = tree_of_oid(session, to)?;
    let index_path = session.index_path.clone();
    let prefix = session.repository.prefix(session.directory).unwrap_or_default();
    let policy = WritePolicy::load(
        session.repository,
        session.environment,
        prefix.as_os_str(),
        session.odb.notices(),
    )
    .map_err(Failure::Fatal)?;
    let lock = Lock::acquire(&index_path, policy.lock_options()).map_err(|e| Failure::Fatal(Error::from(e)))?;
    policy.prepare(&mut session.index).map_err(Failure::Fatal)?;
    let settings = IndexSettings::from_config(&session.repository.config).map_err(Failure::Fatal)?;
    let options = UnpackOptions {
        merge: true,
        update: true,
        preserve_ignored: false,
        head_idx: 1,
        kind: Merge::TwoWay,
        ..UnpackOptions::default()
    };
    if let Err(error) = unpack_trees(
        session.repository,
        session.environment,
        session.odb,
        &mut session.index,
        &[from_tree, to_tree],
        &options,
        &settings,
    ) {
        session.flush_notices()?;
        match error {
            Error::Unsupported(what) => return Err(Failure::Fatal(Error::Unsupported(what))),
            _ => return Err(Failure::Printed),
        }
    }
    let worktree = Worktree::open(session.repository, session.environment, session.odb).map_err(Failure::Fatal)?;
    if let Err(error) = session.index.write(
        lock,
        &policy,
        &worktree,
        session.odb.notices(),
        || Error::failed("unable to write new index file"),
    ) {
        session.flush_notices()?;
        return Err(Failure::Fatal(error));
    }
    Ok(())
}
