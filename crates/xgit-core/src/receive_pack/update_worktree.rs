//! `receive.denyCurrentBranch=updateInstead`: updating the worktree of a checked-out branch.
//! Ported from `update_worktree`, `push_to_checkout` and `push_to_deploy` of upstream
//! `builtin/receive-pack.c`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::attributes::{Attributes, Sources};
use crate::cache_tree::{self, Answer, WriteFlags};
use crate::config::Config;
use crate::diff::{self, Options as DiffOptions};
use crate::diff_lib::{self, DiffFilesOptions, DiffIndexOptions};
use crate::environment::Environment;
use crate::index::{FullIndex, Index, RefreshOptions, Settings as UnpackSettings, Worktree, WritePolicy};
use crate::lockfile::Lock;
use crate::loose;
use crate::object::{self, ObjectKind};
use crate::odb::{Notices, Odb};
use crate::oid::Oid;
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::unpack_trees::{Merge, Reset, UnpackOptions, unpack_trees};
use crate::{Error, Result};

use super::run_hooks;
use super::updates::Worktree as WorktreeEntry;
use super::wire::Diagnostics;

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir().map(|directory| directory.join(path)).unwrap_or_else(|_| path.to_path_buf())
}

/// Runs the update for a checked-out branch whose new value is `new_oid`.
/// Returns the `ng` reason on failure, as upstream's returned string.
pub(super) fn update_worktree(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    config: &Config,
    worktree: &WorktreeEntry,
    new_oid: &Oid,
    diag: &mut Diagnostics<'_>,
) -> Result<Option<Vec<u8>>> {
    if worktree.is_bare {
        return Ok(Some(b"denyCurrentBranch = updateInstead needs a worktree".to_vec()));
    }
    let git_dir = absolute(&worktree.git_dir);
    let mut hook_environment = environment.clone();
    hook_environment.set("GIT_DIR", absolute(&git_dir).into_os_string());
    hook_environment.set("GIT_WORK_TREE", absolute(&worktree.path).into_os_string());
    let arguments = vec![OsString::from(new_oid.to_string())];
    let outcome = run_hooks::run_hook(
        repository,
        config,
        directory,
        "push-to-checkout",
        &arguments,
        None,
        &hook_environment,
        diag,
    )?;
    if outcome.invoked {
        if outcome.status != 0 {
            return Ok(Some(b"push-to-checkout hook declined".to_vec()));
        }
        return Ok(None);
    }
    push_to_deploy(environment, &git_dir, &worktree.path, new_oid, diag)
}

struct RestoreDirectory(PathBuf);

impl Drop for RestoreDirectory {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

fn push_to_deploy(
    environment: &Environment,
    git_dir: &Path,
    worktree_path: &Path,
    new_oid: &Oid,
    diag: &mut Diagnostics<'_>,
) -> Result<Option<Vec<u8>>> {
    let mut view_environment = environment.clone();
    view_environment.set("GIT_DIR", absolute(git_dir).into_os_string());
    view_environment.remove("GIT_WORK_TREE");
    view_environment.remove("GIT_INDEX_FILE");
    let repository = match Repository::discover(&view_environment, worktree_path)? {
        crate::repository::Discovery::Found(repository) => repository,
        crate::repository::Discovery::NotFound(error) => return Err(error),
    };
    // The commands upstream runs here move to the worktree `core.worktree` names.
    let root = repository.work_tree.as_deref().unwrap_or(worktree_path);
    let original_directory = std::env::current_dir().map_err(|error| Error::io("cannot read", root, &error))?;
    std::env::set_current_dir(root).map_err(|error| Error::io("cannot change to", root, &error))?;
    let _restore = RestoreDirectory(original_directory);
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &view_environment, root, &refs)?;
    let index_path = Index::path(&repository, &view_environment, root);
    let notices = odb.notices().clone();
    let worktree = Worktree::open(&repository, &view_environment, &odb)?;

    let mut index = Index::read_with_sparsity(
        &repository,
        &view_environment,
        &odb,
        &index_path,
        FullIndex::NotRequired,
    )?;
    let stale = index.refresh(&worktree, RefreshOptions { ignore_submodules: true, ..RefreshOptions::default() })?;
    if !stale.is_empty() {
        return Ok(Some(b"Up-to-date check failed".to_vec()));
    }

    let attributes = Attributes::load(
        &view_environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let diff_env = diff::DiffEnv {
        odb: &odb,
        config: &repository.config,
        attributes: Some(&attributes),
        sources: Sources {
            repository: Some(&repository),
            odb: Some(&odb),
            index: Some(&index),
        },
        quote_path,
        ellipsis: false,
    };
    let hash = repository.format.hash;

    let mut unstaged_options = DiffOptions::new();
    unstaged_options.output_format = diff::DIFF_FORMAT_RAW;
    crate::diff::options::handle_ignore_submodules_arg(&mut unstaged_options, b"all")?;
    unstaged_options.finalize(hash, &repository.config)?;
    let flags = DiffFilesOptions {
        unmerged_stage: 2,
        ita_invisible_in_index: false,
        combine_merges: false,
        dense_combined: false,
        combined_all_paths: false,
    };
    let mut unstaged = Vec::new();
    diff_lib::run_diff_files(
        &repository,
        &view_environment,
        &odb,
        &index,
        &flags,
        &mut unstaged_options,
        &diff_env,
        &mut unstaged,
    )?;
    if !unstaged.is_empty() {
        return Ok(Some(b"Working directory has unstaged changes".to_vec()));
    }

    let head_oid = match refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } if !oid.is_null() => Some(oid),
        _ => None,
    };
    let empty_tree = object::hash_object(hash, ObjectKind::Tree, b"")?;
    let (tree_oid, tree_label): (Oid, Vec<u8>) = match head_oid {
        Some(oid) => (oid, b"HEAD".to_vec()),
        None => (empty_tree, empty_tree.to_string().into_bytes()),
    };
    let mut staged_options = DiffOptions::new();
    staged_options.output_format = diff::DIFF_FORMAT_RAW;
    crate::diff::options::handle_ignore_submodules_arg(&mut staged_options, b"all")?;
    staged_options.finalize(hash, &repository.config)?;
    let index_flags = DiffIndexOptions {
        cached: true,
        match_missing: false,
        ita_invisible_in_index: false,
        combine_merges: false,
    };
    let mut staged = Vec::new();
    diff_lib::run_diff_index(
        &repository,
        &view_environment,
        &odb,
        &index,
        &tree_oid,
        &tree_label,
        &index_flags,
        &mut staged_options,
        &diff_env,
        &mut staged,
    )?;
    if !staged.is_empty() {
        return Ok(Some(b"Working directory has staged changes".to_vec()));
    }

    let update_tree = match odb.read_peeled(new_oid, ObjectKind::Tree)? {
        Some((tree_oid, _)) => tree_oid,
        None => return Ok(Some(b"Could not update working tree to new HEAD".to_vec())),
    };
    let policy = WritePolicy::load(&repository, &view_environment, &OsString::new(), &Notices::default())?;
    let lock = Lock::acquire(&index_path, policy.lock_options())?;
    policy.prepare(&mut index)?;
    index.clear_resolve_undo();
    let settings = UnpackSettings::from_config(&repository.config)?;
    let recurse_submodules = repository.config.flag("submodule.recurse")?.unwrap_or(false);
    let unpack_options = UnpackOptions {
        merge: true,
        update: true,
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
        quiet: true,
        exiting_early: false,
        dry_run: false,
        skip_cache_tree_update: true,
        reset: Reset::None,
        prefix: None,
        head_idx: 1,
        kind: Merge::OneWay,
        super_prefix: None,
        recurse_submodules,
        worktree_cow_commit: None,
    };
    let result = unpack_trees(
        &repository,
        &view_environment,
        &odb,
        &mut index,
        &[update_tree],
        &unpack_options,
        &settings,
    );
    let _ = notices.write_to(&mut *diag.err);
    if let Err(error) = result {
        return match error {
            Error::Unsupported(text) => Err(Error::Unsupported(text)),
            _ => Ok(Some(b"Could not update working tree to new HEAD".to_vec())),
        };
    }
    let writer = loose::Writer::open(&odb, &repository.config, &view_environment)?;
    let flags = WriteFlags { missing_ok: true, ..WriteFlags::default() };
    match cache_tree::write_tree(&mut index, &odb, &writer, flags, None) {
        Ok(Answer::Tree(_)) => {}
        Ok(Answer::UnmergedIndex | Answer::PrefixNotFound) => {
            return Ok(Some(b"Could not update working tree to new HEAD".to_vec()));
        }
        Err(Error::Unsupported(text)) => return Err(Error::Unsupported(text)),
        Err(_) => return Ok(Some(b"Could not update working tree to new HEAD".to_vec())),
    }
    if let Err(error) = index.write(lock, &policy, &worktree, &notices, || {
        Error::fatal("unable to write new index file")
    }) {
        return match error {
            Error::Unsupported(text) => Err(Error::Unsupported(text)),
            _ => Ok(Some(b"Could not update working tree to new HEAD".to_vec())),
        };
    }
    Ok(None)
}
