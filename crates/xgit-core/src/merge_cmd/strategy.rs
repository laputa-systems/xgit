//! Merge strategies: ort/recursive, resolve, ours, octopus and fast-forward.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};


use crate::convert::CheckoutMetadata;
use crate::index::{
    Entry, FullIndex, Index, RefreshOptions, Settings as IndexSettings, Stage, Storage,
    Worktree, WritePolicy,
};
use crate::lockfile::Lock;
use crate::merge_ort::{self, Options as MergeOptions};
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, RefUpdate, SymbolicPolicy};
use crate::revwalk::Walk;
use crate::tree::{self, Mode};
use crate::unpack_trees::{
    Merge, UnpackOptions, unpack_trees, unpack_trees_porcelain, unpack_trees_porcelain_with_metadata,
};
use crate::{Error, Result};

use super::match_trees::{shift_tree, shift_tree_by};
use super::message::Remote;
use super::state;
use super::Session;

pub(crate) enum StrategyResult {
    /// The merge succeeded; the index and worktree hold its tree.
    Clean { conflicts: usize },
    /// Conflicts left in the index and worktree.
    Conflict { measure: usize },
    /// The strategy cannot handle this merge; `ret` is upstream's exit status (usually 2).
    Unhandled { ret: i32 },
}

impl StrategyResult {
    pub fn code(&self) -> i32 {
        match self {
            Self::Clean { .. } => 0,
            Self::Conflict { .. } => 1,
            Self::Unhandled { ret } => *ret,
        }
    }
    pub fn measure(&self) -> Option<usize> {
        match self {
            Self::Clean { conflicts } => Some(*conflicts),
            Self::Conflict { measure } => Some(*measure),
            Self::Unhandled { .. } => None,
        }
    }
}

/// Upstream `repo_refresh_and_write_index(REFRESH_QUIET, SKIP_IF_UNCHANGED)`.
pub(crate) fn refresh_index_and_write(session: &mut Session<'_, '_>) -> Result<()> {
    if !session.index_path.exists() {
        return Ok(());
    }
    let mut index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )?;
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    let _ = index.refresh(&worktree, RefreshOptions::default())?;
    if !index.is_changed() {
        return Ok(());
    }
    let policy = WritePolicy::load(
        session.repository,
        session.environment,
        OsStr::from_bytes(b""),
        session.odb.notices(),
    )?;
    let lock = Lock::acquire(&session.index_path, policy.lock_options())?;
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    index.write(lock, &policy, &worktree, session.odb.notices(), || {
        Error::fatal("Unable to write index.")
    })?;
    Ok(())
}

fn tree_entries(odb: &crate::odb::Odb, tree_oid: Option<Oid>) -> Result<BTreeMap<Vec<u8>, (Mode, Oid)>> {
    let mut entries = BTreeMap::new();
    let Some(tree_oid) = tree_oid else { return Ok(entries) };
    let mut stack = vec![(Vec::new(), tree_oid)];
    while let Some((prefix, oid)) = stack.pop() {
        let Some(object) = odb.read(&oid)? else {
            return Err(Error::fatal(format!("unable to read tree ({oid})")));
        };
        if object.kind != ObjectKind::Tree {
            return Err(Error::fatal(format!("unable to read tree ({oid})")));
        }
        let mut children = Vec::new();
        for entry in tree::entries(&object.data, oid.kind()) {
            let entry = entry?;
            let mut path = prefix.clone();
            path.extend_from_slice(entry.name);
            if entry.mode.is_directory() {
                let mut child = path;
                child.push(b'/');
                children.push((child, entry.oid));
            } else {
                entries.insert(path, (entry.mode, entry.oid));
            }
        }
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    Ok(entries)
}

fn tree_of_commit(session: &Session<'_, '_>, oid: &Oid) -> Result<Oid> {
    session.tree_of_commit(oid)
}

fn abbreviated_oid(session: &Session<'_, '_>, oid: &Oid) -> Vec<u8> {
    session
        .names
        .abbreviate(oid, Some(crate::diff::DEFAULT_ABBREV))
        .unwrap_or_else(|_| oid.to_string().into_bytes())
}

/// Upstream `repo_index_has_changes`: paths that differ between the index and `tree`.
pub(crate) fn index_changes(session: &Session<'_, '_>, tree: &Oid) -> Result<Vec<Vec<u8>>> {
    let mut index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )?;
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    let mut refresh = RefreshOptions::default();
    refresh.ignore_missing = true;
    let _ = index.refresh(&worktree, refresh)?;
    crate::diff_lib::index_changes_from_tree(session.odb, &index, tree, false)
}

fn print_local_changes(session: &mut Session<'_, '_>, paths: &[Vec<u8>]) -> Result<()> {
    let mut text = b"error: Your local changes to the following files would be overwritten by merge:\n".to_vec();
    for path in paths {
        text.extend_from_slice(b"  ");
        text.extend_from_slice(path);
        text.push(b'\n');
    }
    session.write_err(&text)
}

/// Worktree paths that differ from the index and would be overwritten by changing the tree
/// from `head_tree` to `result_tree`.
fn dirty_worktree_paths(
    session: &Session<'_, '_>,
    index: &Index,
    head_tree: &Oid,
    result_tree: &Oid,
) -> Result<Vec<Vec<u8>>> {
    let head_entries = tree_entries(session.odb, Some(*head_tree))?;
    let result_entries = tree_entries(session.odb, Some(*result_tree))?;
    let mut changed: BTreeSet<&Vec<u8>> = BTreeSet::new();
    for path in head_entries.keys().chain(result_entries.keys()) {
        if head_entries.get(path) != result_entries.get(path) {
            changed.insert(path);
        }
    }
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    let index_settings = IndexSettings::from_config(&session.repository.config)?;
    let _ = index_settings;
    let mut dirty = Vec::new();
    let mut index_by_path: BTreeMap<&[u8], &Entry> = BTreeMap::new();
    for entry in index.entries() {
        if entry.stage == Stage::Merged {
            index_by_path.insert(entry.path.as_slice(), entry);
        }
    }
    for path in changed {
        let Some(entry) = index_by_path.get(path.as_slice()) else { continue };
        if entry.mode == Mode::GITLINK || entry.skip_worktree {
            continue;
        }
        match worktree.lstat(path) {
            Ok(meta) if !meta.is_dir() => {
                let mode = worktree.mode(Some(entry), &meta);
                let oid = worktree.hash_file(index, path, &meta, Storage::HashOnly)?;
                if mode != entry.mode || oid != entry.oid {
                    dirty.push(path.clone());
                }
            }
            Ok(_) => dirty.push(path.clone()),
            Err(error) if crate::index::is_missing(&error) => {
                // Deleted in the worktree while the merge wants to change it.
                dirty.push(path.clone());
            }
            Err(error) => {
                return Err(Error::io(
                    "unable to stat",
                    std::path::Path::new(OsStr::from_bytes(path)),
                    &error,
                ));
            }
        }
    }
    Ok(dirty)
}

fn record_conflicts(session: &Session<'_, '_>, index: &mut Index, output: &merge_ort::MergeOutput) -> Result<()> {
    crate::merge_ort::record_conflicted_index_entries(
        session.repository,
        session.environment,
        session.odb,
        index,
        &output.conflicted_files,
    )
}

fn update_auto_merge(session: &Session<'_, '_>, tree: &Oid) -> Result<()> {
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
        Err(error @ Error::Unsupported(_)) => Err(error),
        // AUTO_MERGE is advisory: the conflicts are already in the index and worktree.
        Err(_) => Ok(()),
    }
}

fn write_merge_labels(session: &Session<'_, '_>, labels: &[Vec<u8>; 3]) -> Result<()> {
    let mut data = Vec::new();
    for label in labels {
        data.extend_from_slice(label);
        data.push(b'\n');
    }
    state::write_file(&session.repository.git_dir.join("MERGE_LABELS"), &data)
}

/// Applies a merge result tree to the index and worktree, recording conflict stages.
fn apply_result_tree(
    session: &mut Session<'_, '_>,
    head_tree: &Oid,
    output: &merge_ort::MergeOutput,
    labels: &[Vec<u8>; 3],
) -> Result<()> {
    let Some(result_tree) = output.tree else {
        return Err(Error::fatal("failure to merge"));
    };
    let settings = IndexSettings::from_config(&session.repository.config)?;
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
        preserve_ignored: !session.options.overwrite_ignore,
        head_idx: 1,
        kind: Merge::TwoWay,
        ..UnpackOptions::default()
    };
    let directory = session.repository.work_tree.as_deref().unwrap_or(session.directory);
    let shadow = crate::checkout::without_submodule_recurse(session.repository, session.environment, directory)?;
    let repository = shadow.as_ref().unwrap_or(session.repository);
    if let Err(error) = unpack_trees_porcelain(
        repository,
        session.environment,
        session.odb,
        &mut index,
        &[*head_tree, result_tree],
        &options,
        &settings,
        b"merge",
    ) {
        session.flush_messages()?;
        return match error {
            Error::Unsupported(what) => Err(Error::Unsupported(what)),
            Error::Status(128) => Err(Error::Status(128)),
            _ => Err(Error::fatal("unable to write new index file")),
        };
    }
    if !output.clean {
        record_conflicts(session, &mut index, output)?;
        update_auto_merge(session, &result_tree)?;
        write_merge_labels(session, labels)?;
    }
    policy.mark_worktree_updated();
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    index.write(lock, &policy, &worktree, session.odb.notices(), || {
        Error::fatal("unable to write new index file")
    })?;
    Ok(())
}

/// How a strategy handles `-Xsubtree`: upstream parses it for ort, recursive and subtree only.
#[derive(Clone, Debug)]
enum SubtreeMode {
    Disabled,
    /// Accept `-Xsubtree[=<path>]`, starting from `default` when it is set.
    Allowed(Option<Vec<u8>>),
}

fn strategy_options(
    session: &Session<'_, '_>,
    detect_renames: Option<bool>,
    subtree_mode: SubtreeMode,
) -> Result<(MergeOptions, Option<Vec<u8>>)> {
    let mut options = MergeOptions::default();
    if let Some(detect) = detect_renames {
        options.detect_renames = Some(detect);
    }
    let (parse_subtree, mut subtree) = match subtree_mode {
        SubtreeMode::Disabled => (false, None),
        SubtreeMode::Allowed(default) => (true, default),
    };
    for xopt in &session.options.xopts {
        if parse_subtree {
            if xopt.as_slice() == b"subtree" {
                subtree = Some(Vec::new());
                continue;
            }
            if let Some(path) = xopt.strip_prefix(b"subtree=") {
                subtree = Some(path.to_vec());
                continue;
            }
        }
        if !options.parse_strategy_option(xopt)? {
            let mut text = b"unknown strategy option: -X".to_vec();
            text.extend_from_slice(xopt);
            return Err(Error::Fatal(text));
        }
    }
    Ok((options, subtree))
}

fn display_merge_messages(session: &mut Session<'_, '_>, output: &merge_ort::MergeOutput) -> Result<()> {
    if session.options.verbosity < 0 {
        return Ok(());
    }
    let mut display = Vec::new();
    merge_ort::display_messages(output, false, &mut display);
    if !display.is_empty() {
        session.write_out(&display)?;
    }
    if let Some(text) = merge_ort::submodule_conflict_advice(output) {
        let advice = crate::advice::Advice::load(session.environment, &session.repository.config)?;
        advice.give(
            crate::advice::Topic::SubmoduleMergeConflict,
            &text,
            session.odb.notices(),
        );
    }
    Ok(())
}

enum BaseTree {
    Tree(Oid),
    Failed(Vec<merge_ort::Message>),
}

fn write_failure_messages(
    session: &mut Session<'_, '_>,
    messages: &[merge_ort::Message],
) -> Result<()> {
    let mut display = Vec::new();
    for item in messages {
        if item.kind.is_error() {
            display.extend_from_slice(&item.text);
            display.push(b'\n');
        }
    }
    if display.is_empty() {
        return Ok(());
    }
    session.write_err(&display)
}

fn merge_base_tree(
    session: &Session<'_, '_>,
    options: &mut MergeOptions,
    bases: &[Oid],
    call_depth: usize,
    subtree: Option<&[u8]>,
) -> Result<BaseTree> {
    match bases.len() {
        0 => Ok(BaseTree::Tree(session.empty_tree()?)),
        1 => Ok(BaseTree::Tree(tree_of_commit(session, &bases[0])?)),
        _ => {
            let mut merged_tree = tree_of_commit(session, &bases[0])?;
            let mut processed: Vec<Oid> = vec![bases[0]];
            for &next in &bases[1..] {
                // The virtual merge commit's parents are every processed base; its merge
                // bases with `next` are those of `next` against that union.
                let inner = if processed.len() == 1 {
                    merge_ort::merge_bases(
                        session.repository,
                        session.environment,
                        session.directory,
                        session.odb,
                        processed[0],
                        next,
                    )?
                } else {
                    let mut walk = Walk::new(
                        session.odb,
                        session.repository,
                        session.environment,
                        session.directory,
                    );
                    walk.merge_bases_many(next, &processed)?
                };
                // `repo_get_merge_bases` orders newest first; merge-ort reverses it before
                // choosing the first virtual-merge-base side.
                let inner: Vec<Oid> = inner.into_iter().rev().collect();
                let (mut inner_tree, inner_ancestor) = match inner.len() {
                    0 => (session.empty_tree()?, b"empty tree".to_vec()),
                    1 => (tree_of_commit(session, &inner[0])?, abbreviated_oid(session, &inner[0])),
                    _ => match merge_base_tree(session, options, &inner, call_depth + 1, subtree)? {
                        BaseTree::Tree(tree) => (tree, b"merged common ancestors".to_vec()),
                        BaseTree::Failed(messages) => return Ok(BaseTree::Failed(messages)),
                    },
                };
                let left_tree = merged_tree;
                let mut right_tree = tree_of_commit(session, &next)?;
                if let Some(prefix) = subtree {
                    if prefix.is_empty() {
                        right_tree = shift_tree(session.odb, &session.writer, &left_tree, &right_tree, 0)?;
                        inner_tree = shift_tree(session.odb, &session.writer, &left_tree, &inner_tree, 0)?;
                    } else {
                        right_tree =
                            shift_tree_by(session.odb, &session.writer, &left_tree, &right_tree, prefix)?;
                        inner_tree =
                            shift_tree_by(session.odb, &session.writer, &left_tree, &inner_tree, prefix)?;
                    }
                }
                let output = merge_ort::merge_nonrecursive_depth(
                    session.repository,
                    session.environment,
                    session.odb,
                    options,
                    inner_tree,
                    left_tree,
                    right_tree,
                    &inner_ancestor,
                    b"Temporary merge branch 1",
                    b"Temporary merge branch 2",
                    call_depth,
                )?;
                if output.failed {
                    return Ok(BaseTree::Failed(output.messages));
                }
                merged_tree = output
                    .tree
                    .ok_or_else(|| Error::fatal("failure to merge"))?;
                processed.push(next);
            }
            Ok(BaseTree::Tree(merged_tree))
        }
    }
}

/// The ort or recursive strategy for one remote head.
fn merge_two_head(
    session: &mut Session<'_, '_>,
    common: &[Oid],
    head_tree: Oid,
    remote: &Remote,
    detect_renames: Option<bool>,
    only_first_base: bool,
    subtree_mode: SubtreeMode,
) -> Result<StrategyResult> {
    let changed = index_changes(session, &head_tree)?;
    if !changed.is_empty() {
        print_local_changes(session, &changed)?;
        return Ok(StrategyResult::Unhandled { ret: 2 });
    }
    let (mut options, subtree) = strategy_options(session, detect_renames, subtree_mode)?;
    let mut remote_tree = tree_of_commit(session, &remote.commit)?;
    let (mut base_tree, ancestor) = match common.len() {
        0 => (session.empty_tree()?, b"empty tree".to_vec()),
        1 => (tree_of_commit(session, &common[0])?, abbreviated_oid(session, &common[0])),
        _ => {
            if only_first_base {
                (tree_of_commit(session, &common[0])?, abbreviated_oid(session, &common[0]))
            } else {
                // builtin/merge.c reverses the merge-base list before passing it on, so
                // the first virtual base merged is the oldest of them.
                let reversed: Vec<Oid> = common.iter().rev().copied().collect();
                let tree = match merge_base_tree(
                    session,
                    &mut options,
                    &reversed,
                    1,
                    subtree.as_deref(),
                )? {
                    BaseTree::Tree(tree) => tree,
                    BaseTree::Failed(messages) => {
                        session.flush_messages()?;
                        write_failure_messages(session, &messages)?;
                        return Ok(StrategyResult::Unhandled { ret: 2 });
                    }
                };
                (tree, b"merged common ancestors".to_vec())
            }
        }
    };
    if let Some(prefix) = subtree.as_deref() {
        if prefix.is_empty() {
            remote_tree = shift_tree(session.odb, &session.writer, &head_tree, &remote_tree, 0)?;
            base_tree = shift_tree(session.odb, &session.writer, &head_tree, &base_tree, 0)?;
        } else {
            remote_tree =
                shift_tree_by(session.odb, &session.writer, &head_tree, &remote_tree, prefix)?;
            base_tree = shift_tree_by(session.odb, &session.writer, &head_tree, &base_tree, prefix)?;
        }
    }
    let output = match merge_ort::merge_nonrecursive(
        session.repository,
        session.environment,
        session.odb,
        &mut options,
        base_tree,
        head_tree,
        remote_tree,
        &ancestor,
        b"HEAD",
        &remote.name,
    ) {
        Ok(output) => output,
        Err(error @ Error::Unsupported(_)) => return Err(error),
        Err(error) => {
            session.flush_messages()?;
            return Err(error);
        }
    };
    if output.failed {
        session.flush_messages()?;
        write_failure_messages(session, &output.messages)?;
        return Ok(StrategyResult::Unhandled { ret: 2 });
    }
    let Some(result_tree) = output.tree else {
        return Err(Error::fatal("failure to merge"));
    };
    let index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )?;
    let dirty = dirty_worktree_paths(session, &index, &head_tree, &result_tree)?;
    if !dirty.is_empty() {
        print_local_changes(session, &dirty)?;
        return Ok(StrategyResult::Unhandled { ret: 2 });
    }
    let labels = [ancestor, b"HEAD".to_vec(), remote.name.clone()];
    match apply_result_tree(session, &head_tree, &output, &labels) {
        Ok(()) => {}
        Err(Error::Status(128)) => return Ok(StrategyResult::Unhandled { ret: 2 }),
        Err(error) => return Err(error),
    }
    display_merge_messages(session, &output)?;
    let unique: BTreeSet<Vec<u8>> = output.conflicted_files.iter().map(|c| c.path.clone()).collect();
    let conflicts = unique.len();
    if output.clean {
        Ok(StrategyResult::Clean { conflicts: 0 })
    } else {
        Ok(StrategyResult::Conflict { measure: conflicts })
    }
}

/// Upstream `checkout_fast_forward`.
pub(crate) fn checkout_fast_forward(
    session: &mut Session<'_, '_>,
    head: Oid,
    remote: Oid,
) -> Result<bool> {
    let head_tree = tree_of_commit(session, &head)?;
    let remote_tree = tree_of_commit(session, &remote)?;
    let settings = IndexSettings::from_config(&session.repository.config)?;
    let mut index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )?;
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    let _ = index.refresh(&worktree, RefreshOptions { ignore_missing: true, ..RefreshOptions::default() })?;
    let policy = WritePolicy::load(
        session.repository,
        session.environment,
        OsStr::from_bytes(b""),
        session.odb.notices(),
    )?;
    let lock = match Lock::acquire(&session.index_path, policy.lock_options()) {
        Ok(lock) => lock,
        Err(error) => {
            session.flush_messages()?;
            return Err(error);
        }
    };
    policy.prepare(&mut index)?;
    let options = UnpackOptions {
        merge: true,
        update: true,
        preserve_ignored: !session.options.overwrite_ignore,
        head_idx: 1,
        kind: Merge::TwoWay,
        ..UnpackOptions::default()
    };
    let metadata = CheckoutMetadata { ref_name: None, treeish: Some(remote), blob: None };
    let directory = session.repository.work_tree.as_deref().unwrap_or(session.directory);
    let shadow = crate::checkout::without_submodule_recurse(session.repository, session.environment, directory)?;
    let repository = shadow.as_ref().unwrap_or(session.repository);
    if let Err(error) = unpack_trees_porcelain_with_metadata(
        repository,
        session.environment,
        session.odb,
        &mut index,
        &[head_tree, remote_tree],
        &options,
        &settings,
        b"merge",
        metadata,
    ) {
        drop(lock);
        session.flush_messages()?;
        return match error {
            Error::Unsupported(what) => Err(Error::Unsupported(what)),
            _ => Ok(false),
        };
    }
    policy.mark_worktree_updated();
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    index.write(lock, &policy, &worktree, session.odb.notices(), || {
        Error::fatal("unable to write new index file")
    })?;
    Ok(true)
}

/// Applies a two-way tree update without checking content conflicts.
fn update_two_way(session: &mut Session<'_, '_>, from_tree: Oid, to_tree: Oid) -> Result<()> {
    let settings = IndexSettings::from_config(&session.repository.config)?;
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
        preserve_ignored: !session.options.overwrite_ignore,
        head_idx: 1,
        kind: Merge::TwoWay,
        ..UnpackOptions::default()
    };
    let directory = session.repository.work_tree.as_deref().unwrap_or(session.directory);
    let shadow = crate::checkout::without_submodule_recurse(session.repository, session.environment, directory)?;
    let repository = shadow.as_ref().unwrap_or(session.repository);
    if let Err(error) = unpack_trees(
        repository,
        session.environment,
        session.odb,
        &mut index,
        &[from_tree, to_tree],
        &options,
        &settings,
    ) {
        session.flush_messages()?;
        return match error {
            Error::Unsupported(what) => Err(Error::Unsupported(what)),
            _ => Err(Error::fatal("Unable to write new index file")),
        };
    }
    policy.mark_worktree_updated();
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    index.write(lock, &policy, &worktree, session.odb.notices(), || {
        Error::fatal("Unable to write new index file")
    })?;
    Ok(())
}

/// Upstream `try_merge_strategy` for the `octopus` strategy.
fn octopus(
    session: &mut Session<'_, '_>,
    _common: &[Oid],
    head: Oid,
    head_tree: Oid,
    remotes: &[Remote],
) -> Result<StrategyResult> {
    if remotes.len() < 2 {
        return Ok(StrategyResult::Unhandled { ret: 2 });
    }
    let changed = index_changes(session, &head_tree)?;
    if !changed.is_empty() {
        let mut text = b"Error: Your local changes to the following files would be overwritten by merge\n".to_vec();
        for path in &changed {
            text.extend_from_slice(b"    ");
            text.extend_from_slice(path);
            text.push(b'\n');
        }
        session.write_out(&text)?;
        return Ok(StrategyResult::Unhandled { ret: 2 });
    }
    let mut walk = Walk::new(session.odb, session.repository, session.environment, session.directory);
    let mut mrc_commits: Vec<Oid> = vec![head];
    let mut mrc: Option<Oid> = Some(head);
    let mut mrt = head_tree;
    let mut non_ff = false;
    let mut octopus_failure = false;
    for (remote_index, remote) in remotes.iter().enumerate() {
        if octopus_failure {
            session.write_out(b"Automated merge did not work.\nShould not be doing an octopus.\n")?;
            return Ok(StrategyResult::Unhandled { ret: 2 });
        }
        let pretty = remote.name.clone();
        let bases = walk.merge_bases_many(remote.commit, &mrc_commits)?;
        if bases.contains(&remote.commit) {
            let mut line = b"Already up to date with ".to_vec();
            line.extend_from_slice(&pretty);
            line.push(b'\n');
            session.write_out(&line)?;
            continue;
        }
        let Some(&base) = bases.first() else {
            let mut line = b"fatal: Unable to find common commit with ".to_vec();
            line.extend_from_slice(&pretty);
            line.push(b'\n');
            session.write_err(&line)?;
            return Ok(StrategyResult::Unhandled { ret: 1 });
        };
        if !non_ff && mrc == Some(base) {
            let mut line = b"Fast-forwarding to: ".to_vec();
            line.extend_from_slice(&pretty);
            line.push(b'\n');
            session.write_out(&line)?;
            let remote_tree = tree_of_commit(session, &remote.commit)?;
            mrc_commits.push(remote.commit);
            mrc = Some(remote.commit);
            mrt = remote_tree;
            continue;
        }
        let base_tree = tree_of_commit(session, &base)?;
        non_ff = true;
        let mut line = b"Trying simple merge with ".to_vec();
        line.extend_from_slice(&pretty);
        line.push(b'\n');
        session.write_out(&line)?;
        let remote_tree = tree_of_commit(session, &remote.commit)?;
        let (mut options, _subtree) = strategy_options(session, None, SubtreeMode::Disabled)?;
        let ancestor = abbreviated_oid(session, &base);
        let output = merge_ort::merge_nonrecursive(
            session.repository,
            session.environment,
            session.odb,
            &mut options,
            base_tree,
            mrt,
            remote_tree,
            &ancestor,
            b"HEAD",
            &pretty,
        )?;
        mrc_commits.push(remote.commit);
        mrc = Some(remote.commit);
        let Some(next_tree) = output.tree else {
            session.write_err(b"fatal: merge program failed\n")?;
            octopus_failure = true;
            continue;
        };
        if !output.clean {
            if remote_index + 1 == remotes.len() {
                display_merge_messages(session, &output)?;
                let labels = [ancestor, b"HEAD".to_vec(), pretty];
                apply_result_tree(session, &head_tree, &output, &labels)?;
                let unique: BTreeSet<Vec<u8>> =
                    output.conflicted_files.iter().map(|c| c.path.clone()).collect();
                return Ok(StrategyResult::Conflict { measure: unique.len() });
            }
            session.write_err(b"fatal: merge program failed\n")?;
            session.write_out(b"Simple merge did not work, trying automatic merge.\n")?;
            octopus_failure = true;
            continue;
        }
        mrt = next_tree;
    }
    if octopus_failure {
        return Ok(StrategyResult::Conflict { measure: 1 });
    }
    let final_tree = mrt;
    update_two_way(session, head_tree, final_tree)?;
    Ok(StrategyResult::Clean { conflicts: 0 })
}

/// Runs one named strategy.
pub(crate) fn run(
    session: &mut Session<'_, '_>,
    name: &[u8],
    common: &[Oid],
    head: Oid,
    head_tree: Oid,
    remotes: &[Remote],
) -> Result<StrategyResult> {
    refresh_index_and_write(session)?;
    match name {
        b"ort" | b"recursive" | b"subtree" => {
            if remotes.len() != 1 {
                session.write_err(b"error: Not handling anything other than two heads merge.\n")?;
                return Ok(StrategyResult::Unhandled { ret: 2 });
            }
            let mode = if name == b"subtree".as_slice() {
                SubtreeMode::Allowed(Some(Vec::new()))
            } else {
                SubtreeMode::Allowed(None)
            };
            merge_two_head(session, common, head_tree, &remotes[0], None, false, mode)
        }
        b"resolve" => {
            if remotes.len() != 1 {
                session.write_err(b"error: Not handling anything other than two heads merge.\n")?;
                return Ok(StrategyResult::Unhandled { ret: 2 });
            }
            merge_two_head(
                session,
                common,
                head_tree,
                &remotes[0],
                Some(false),
                true,
                SubtreeMode::Disabled,
            )
        }
        b"ours" => {
            if !index_changes(session, &head_tree)?.is_empty() {
                return Ok(StrategyResult::Unhandled { ret: 2 });
            }
            Ok(StrategyResult::Clean { conflicts: 0 })
        }
        b"octopus" => octopus(session, common, head, head_tree, remotes),
        other => external(session, other, common, remotes),
    }
}

/// Upstream `try_merge_command`: runs an external `git-merge-<name>` with the merge arguments.
fn external(
    session: &mut Session<'_, '_>,
    name: &[u8],
    common: &[Oid],
    remotes: &[Remote],
) -> Result<StrategyResult> {
    let mut program = b"git-merge-".to_vec();
    program.extend_from_slice(name);
    let mut arguments = vec![OsString::from_vec(program)];
    for xopt in &session.options.xopts {
        let mut word = b"--".to_vec();
        word.extend_from_slice(xopt);
        arguments.push(OsString::from_vec(word));
    }
    for base in common {
        arguments.push(OsString::from_vec(base.to_string().into_bytes()));
    }
    arguments.push(OsString::from("--"));
    arguments.push(OsString::from("HEAD"));
    for remote in remotes {
        arguments.push(OsString::from_vec(remote.commit.to_string().into_bytes()));
    }
    let notices = crate::odb::Notices::default();
    let child = crate::run_command::ChildProcess {
        class: Some("merge"),
        ..crate::run_command::ChildProcess::new(&session.child_environment, arguments)
    };
    let status = child.run(&notices);
    let mut buffer = Vec::new();
    let _ = notices.write_to(&mut buffer);
    if !buffer.is_empty() {
        session.write_err(&buffer)?;
    }
    match status {
        0 => Ok(StrategyResult::Clean { conflicts: 0 }),
        1 => {
            let index = Index::read_with_sparsity(
                session.repository,
                session.environment,
                session.odb,
                &session.index_path,
                FullIndex::NotRequired,
            )?;
            let unmerged =
                index.entries().iter().filter(|entry| entry.stage != Stage::Merged).count();
            Ok(StrategyResult::Conflict { measure: unmerged })
        }
        status if status < 0 => Ok(StrategyResult::Unhandled { ret: 2 }),
        status => Ok(StrategyResult::Unhandled { ret: status }),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::{Options, Settings};
    use super::*;
    use crate::ident::IdentSettings;
    use crate::loose;
    use crate::object::ObjectKind;
    use crate::object_name::ObjectNames;
    use crate::odb::tests::Fixture;
    use crate::stripspace;

    #[test]
    fn directory_to_symlink_result_is_not_blocked_as_dirty() {
        let fixture = Fixture::new("merge-dir-to-symlink", crate::oid::HashKind::Sha1);
        let empty = fixture.put(ObjectKind::Blob, b"");
        let link = fixture.put(ObjectKind::Blob, b"b-2");
        let c = fixture.tree(&[("100644", "d", empty)]);
        let ab = fixture.tree(&[("40000", "c", c)]);
        let ab2 = fixture.tree(&[("40000", "c", c)]);
        let old_a = fixture.tree(&[("40000", "b-2", ab2), ("40000", "b", ab)]);
        let new_a = fixture.tree(&[("40000", "b-2", ab2), ("120000", "b", link)]);
        let head_tree = fixture.tree(&[("40000", "a", old_a)]);
        let result_tree = fixture.tree(&[("40000", "a", new_a)]);

        let root = fixture.root();
        fs::create_dir_all(root.join("a/b/c")).unwrap();
        fs::create_dir_all(root.join("a/b-2/c")).unwrap();
        fs::write(root.join("a/b/c/d"), b"").unwrap();
        fs::write(root.join("a/b-2/c/d"), b"").unwrap();

        let mut index = Index::empty(fixture.hash());
        index.replace_entries(vec![
            Entry::new(b"a/b-2/c/d".to_vec(), Stage::Merged, Mode::FILE, empty),
            Entry::new(b"a/b/c/d".to_vec(), Stage::Merged, Mode::FILE, empty),
        ]);

        let refs = fixture.refs();
        let odb = fixture.odb();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let repository = &fixture.repository;
        let environment = &fixture.environment;
        let directory = fixture.root();
        let session = Session {
            repository,
            environment,
            child_environment: environment.clone(),
            directory,
            refs: &refs,
            odb: &odb,
            names: ObjectNames::new(repository, environment, directory, &refs, &odb),
            index_path: Index::path(repository, environment, directory),
            options: Options::default(),
            settings: Settings::load(&repository.config, None).unwrap(),
            comment_line: stripspace::comment_marker(&repository.config).unwrap(),
            ident_settings: IdentSettings::from_config(&repository.config).unwrap(),
            writer: loose::Writer::open(&odb, &repository.config, environment).unwrap(),
            hash: fixture.hash(),
            merge_msg: Vec::new(),
            out: &mut out,
            err: &mut err,
        };

        let dirty = dirty_worktree_paths(&session, &index, &head_tree, &result_tree).unwrap();
        assert!(dirty.is_empty(), "a/b is a new path outside the index: {dirty:?}");

        fs::write(root.join("a/b/c/d"), b"modified").unwrap();
        let dirty = dirty_worktree_paths(&session, &index, &head_tree, &result_tree).unwrap();
        assert_eq!(dirty, vec![b"a/b/c/d".to_vec()]);
    }
}
