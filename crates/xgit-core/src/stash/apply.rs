//! Applying a stash entry to the index and working tree.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::entry::Checkout;
use crate::environment::Environment;
use crate::index::{
    AddOptions, Entry, Index, RefreshOptions, Settings as IndexSettings, Stage, Worktree,
    WritePolicy,
};
use crate::lockfile::Lock;
use crate::loose;
use crate::merge_ort;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::unpack_trees::{self, Merge, Reset, UnpackOptions};
use crate::{Error, Result};

use super::{
    StashInfo, failed, flatten_tree, refresh_and_write_index, write_index_tree,
};

/// Options of `stash apply` and `stash pop`.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub index: bool,
    pub quiet: bool,
    pub label_ours: Option<Vec<u8>>,
    pub label_theirs: Option<Vec<u8>>,
    pub label_base: Option<Vec<u8>>,
}

/// What `apply` did; `status` is upstream's return value after mapping conflicts to 1.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub status: u8,
    pub already_up_to_date: bool,
    pub index_not_unstashed: bool,
    pub messages: Vec<u8>,
}

fn unpack_two_way(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    trees: &[Oid],
    update: bool,
    kind: Merge,
    porcelain: Option<&[u8]>,
) -> Result<()> {
    let settings = IndexSettings::from_config(&repository.config)?;
    let options = UnpackOptions {
        merge: true,
        update,
        preserve_ignored: false,
        clone: false,
        index_only: false,
        trivial_merges_only: false,
        verbose_update: false,
        aggressive: false,
        skip_unmerged: false,
        initial_checkout: false,
        diff_index_cached: false,
        skip_sparse_checkout: false,
        quiet: false,
        exiting_early: false,
        dry_run: false,
        skip_cache_tree_update: false,
        reset: Reset::None,
        prefix: None,
        head_idx: 1,
        kind,
        super_prefix: None,
        recurse_submodules: false,
        worktree_cow_commit: None,
    };
    match porcelain {
        Some(command) => unpack_trees::unpack_trees_porcelain(
            repository,
            environment,
            odb,
            index,
            trees,
            &options,
            &settings,
            command,
        ),
        None => unpack_trees::unpack_trees(repository, environment, odb, index, trees, &options, &settings),
    }
}

fn record_conflicts(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    conflicts: &[merge_ort::ConflictFile],
) -> Result<()> {
    crate::merge_ort::record_conflicted_index_entries(repository, environment, odb, index, conflicts)
}

/// Restores the index to `tree` without touching the worktree. Upstream `reset_tree`.
pub fn reset_index_to_tree(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    tree: &Oid,
) -> Result<()> {
    unpack_two_way(repository, environment, odb, index, &[*tree], false, Merge::OneWay, None)
}

/// Upstream `unstage_changes_unless_new`: after a clean merge, restore the original index
/// entries for paths that existed in the pre-merge tree, leaving newly added paths staged.
/// Modifications to skip-worktree paths are written to the worktree and their mark cleared.
pub fn unstage_changes_unless_new(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    orig_tree: &Oid,
) -> Result<()> {
    let settings = IndexSettings::from_config(&repository.config)?;
    let orig = flatten_tree(odb, orig_tree)?;
    let mut options = crate::diff::Options::default();
    options.output_format = crate::diff::DIFF_FORMAT_NAME;
    options.line_termination = 0;
    options.detect_rename = 0;
    let flags = crate::diff_lib::DiffIndexOptions { cached: true, ..Default::default() };
    let diff_env = crate::diff::DiffEnv {
        odb,
        config: &repository.config,
        attributes: None,
        sources: crate::attributes::Sources { repository: Some(repository), odb: Some(odb), index: Some(index) },
        quote_path: true,
        ellipsis: false,
    };
    let mut out = Vec::new();
    crate::diff_lib::run_diff_index(
        repository,
        environment,
        odb,
        index,
        orig_tree,
        b"",
        &flags,
        &mut options,
        &diff_env,
        &mut out,
    )?;
    let icase = repository.config.flag("core.ignorecase")?.unwrap_or(false);
    let mut checkout = Checkout::new(repository, environment, odb)?;
    checkout.force = true;
    checkout.quiet = true;
    checkout.refresh_cache = true;
    for path in out.split(|&byte| byte == 0).filter(|path| !path.is_empty()) {
        index.expand_to_path(repository, environment, odb, path, icase)?;
        let entry = index.find(path, Stage::Merged)?.cloned();
        if let Some(entry) = entry
            && entry.skip_worktree
        {
            let root = repository.work_tree.as_deref().unwrap_or(repository.git_dir.as_path());
            let full = root.join(OsStr::from_bytes(path));
            if std::fs::symlink_metadata(&full).is_ok() {
                let mut stem = path.to_vec();
                stem.extend_from_slice(b".stash.");
                let mut absolute_stem = root.as_os_str().as_bytes().to_vec();
                if !absolute_stem.ends_with(b"/") {
                    absolute_stem.push(b'/');
                }
                let prefix_len = absolute_stem.len();
                absolute_stem.extend_from_slice(&stem);
                let (full_relocated, _file) = crate::tempfile::create(&absolute_stem).map_err(|error| {
                    Error::io("could not create temporary file for", Path::new(OsStr::from_bytes(path)), &error)
                })?;
                std::fs::rename(&full, Path::new(OsStr::from_bytes(&full_relocated))).map_err(|error| {
                    Error::io("Failed to move", Path::new(OsStr::from_bytes(path)), &error)
                })?;
                let mut text = b"WARNING: Untracked file in way of tracked file! Renaming\n ".to_vec();
                text.extend_from_slice(b"          ");
                text.extend_from_slice(path);
                text.extend_from_slice(b" -> ");
                text.extend_from_slice(&full_relocated[prefix_len..]);
                text.extend_from_slice(b"\n         to make room.\n");
                odb.notices().push(crate::odb::Notice::Plain(text));
            }
            checkout.checkout_entry(index, &entry, None)?;
            index.set_flag(path, crate::index::Flag::SkipWorktree, false);
        }
        if let Some(&(mode, oid)) = orig.get(path) {
            let entry = Entry::new(path.to_vec(), Stage::Merged, mode, oid);
            index.add(entry, AddOptions { add: true, replace: true }, &settings)?;
        }
    }
    Ok(())
}

/// Writes every path of `tree` missing from the worktree, as upstream `restore_untracked`
/// does through a temporary index and `git checkout-index --all`.
pub fn restore_untracked(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    tree: &Oid,
) -> Result<()> {
    let entries = flatten_tree(odb, tree)?;
    let settings = IndexSettings::from_config(&repository.config)?;
    let mut temp = Index::empty(odb.hash());
    for (path, (mode, oid)) in &entries {
        let entry = Entry::new(path.clone(), Stage::Merged, *mode, *oid);
        temp.add(entry, AddOptions { add: true, replace: true }, &settings)?;
    }
    let mut checkout = Checkout::new(repository, environment, odb)?;
    let snapshot: Vec<Entry> = temp.entries().to_vec();
    for entry in &snapshot {
        if !checkout.checkout_entry(&mut temp, entry, None)? {
            return Err(failed(b"could not restore untracked files from stash"));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn merge_state(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    mut index: Index,
    lock: Lock,
    policy: &WritePolicy<'_>,
    info: &StashInfo,
    c_tree: &Oid,
    options: &Options,
) -> Result<(Index, Outcome)> {
    let mut merge_options = merge_ort::Options::default();
    if options.quiet {
        merge_options.verbosity = Some(0);
    }
    let mut has_index = options.index;
    let mut index_tree = None;
    if options.index {
        if info.b_tree == info.i_tree || *c_tree == info.i_tree {
            has_index = false;
        } else {
            let mut index_merge = merge_options.clone();
            index_merge.verbosity = Some(0);
            let outcome = merge_ort::merge_nonrecursive(
                repository,
                environment,
                odb,
                &mut index_merge,
                info.b_tree,
                *c_tree,
                info.i_tree,
                b"Stash base",
                b"Current index",
                b"Stashed index changes",
            )?;
            if !outcome.clean {
                return Err(failed(b"conflicts in index. Try without --index."));
            }
            index_tree = outcome.tree;
        }
    }
    if info.b_tree == info.w_tree {
        drop(lock);
        return Ok((
            index,
            Outcome { status: 0, already_up_to_date: true, ..Outcome::default() },
        ));
    }
    let mut branch1 = options.label_ours.clone().unwrap_or_else(|| b"Updated upstream".to_vec());
    let branch2 = options.label_theirs.clone().unwrap_or_else(|| b"Stashed changes".to_vec());
    let ancestor = options.label_base.clone().unwrap_or_else(|| b"Stash base".to_vec());
    if info.b_tree == *c_tree {
        branch1 = b"Version stash was based on".to_vec();
    }
    let output = merge_ort::merge_nonrecursive(
        repository,
        environment,
        odb,
        &mut merge_options,
        info.b_tree,
        *c_tree,
        info.w_tree,
        &ancestor,
        &branch1,
        &branch2,
    )?;
    let Some(result_tree) = output.tree else {
        return Err(Error::fatal("failed to merge"));
    };
    let mut messages = Vec::new();
    if !options.quiet && merge_options.verbosity != Some(0) {
        merge_ort::display_messages(&output, false, &mut messages);
    }
    let unpack_result = unpack_two_way(
        repository,
        environment,
        odb,
        &mut index,
        &[*c_tree, result_tree],
        true,
        Merge::TwoWay,
        Some(b"merge"),
    );
    let conflict = !output.clean;
    let mut outcome = Outcome { status: u8::from(conflict), messages, ..Outcome::default() };
    if unpack_result.is_err() {
        return Err(Error::Status(128));
    }
    if conflict {
        record_conflicts(repository, environment, odb, &mut index, &output.conflicted_files)?;
    } else if has_index {
        if let Some(tree) = index_tree {
            reset_index_to_tree(repository, environment, odb, &mut index, &tree)?;
        }
    } else {
        unstage_changes_unless_new(repository, environment, odb, &mut index, c_tree)?;
    }
    if conflict && options.index {
        outcome.index_not_unstashed = true;
    }
    let worktree = Worktree::open(repository, environment, odb)?;
    let _ = index.refresh(&worktree, RefreshOptions::default())?;
    if index.is_changed() {
        index.write(
            lock,
            policy,
            &worktree,
            odb.notices(),
            || failed("could not write index"),
        )?;
    } else {
        drop(lock);
    }
    Ok((index, outcome))
}

/// Upstream `do_apply_stash`.
#[allow(clippy::too_many_arguments)]
pub fn apply_stash(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    index_path: &Path,
    prefix: &OsStr,
    info: &StashInfo,
    options: &Options,
) -> Result<Outcome> {
    let _ = refs;
    let mut index = refresh_and_write_index(repository, environment, odb, index_path, prefix, odb.notices())?;
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    let c_tree = match write_index_tree(&mut index, odb, &writer) {
        Ok(tree) => tree,
        Err(_) => return Err(failed(b"cannot apply a stash in the middle of a merge")),
    };
    let (lock, policy) = super::lock_index(repository, environment, prefix, index_path, odb.notices())?;
    policy.prepare(&mut index)?;
    let outcome = match merge_state(
        repository,
        environment,
        odb,
        index,
        lock,
        &policy,
        info,
        &c_tree,
        options,
    ) {
        Ok((_index, outcome)) => outcome,
        Err(error) => return Err(error),
    };
    if let Some(tree) = &info.u_tree {
        restore_untracked(repository, environment, odb, tree)?;
    }
    Ok(outcome)
}
