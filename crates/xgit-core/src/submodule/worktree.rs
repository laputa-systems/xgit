//! Moving submodule worktrees while switching the superproject with `--recurse-submodules`.
//!
//! Ported from upstream `submodule.c` (`submodule_move_head`), `entry.c` and `unpack-trees.c`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::{self, Change, Pattern, WriteOptions};
use crate::environment::Environment;
use crate::index::{Index, Settings, Worktree, WritePolicy};
use crate::lockfile::Lock;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pathspec::Pathspec;
use crate::refs::{LogPolicy, NewValue, RefUpdate, Refs, SymbolicPolicy, UpdateContext};
use crate::reffilter::Workspace;
use crate::repository::{Discovery, Repository};
use crate::tree::Mode;
use crate::unpack_trees::{Merge, Reset, UnpackOptions, unpack_trees};
use crate::{Error, Result};

use super::{Gitmodules, gitmodules, read_gitfile};

pub(crate) struct Ctx<'a> {
    pub(crate) repository: &'a Repository,
    pub(crate) environment: &'a Environment,
    pub(crate) refs: &'a Refs,
    pub(crate) odb: &'a Odb,
    pub(crate) work_tree: &'a Path,
}

/// A copy of the repository whose configuration reports `submodule.recurse=false`.
///
/// The shared checkout entry writer refuses gitlinks while that setting is on, since
/// commands without submodule support cannot update them. This module does update them,
/// so it unpacks with this view while the caller's own decision keeps the real value.
pub(crate) fn without_submodule_recurse(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
) -> Result<Option<Repository>> {
    if !repository.config.flag("submodule.recurse")?.unwrap_or(false) {
        return Ok(None);
    }
    let mut shadow_environment = environment.clone();
    shadow_environment.push_config(b"submodule.recurse", Some(b"false"));
    match Repository::discover(&shadow_environment, directory)? {
        Discovery::Found(found) => Ok(Some(found)),
        Discovery::NotFound(_) => Ok(None),
    }
}

fn submodule_name(gitmodules: &Gitmodules, path: &[u8]) -> Vec<u8> {
    match gitmodules.by_path(path) {
        Some(module) => module.name.clone(),
        None => path.to_vec(),
    }
}

fn is_active(ctx: &Ctx<'_>, name: &[u8], path: &[u8]) -> Result<bool> {
    gitmodules::is_active_named(ctx.repository, ctx.environment, name, path)
}

fn modules_gitdir(ctx: &Ctx<'_>, name: &[u8]) -> Result<PathBuf> {
    super::submodule_name_to_gitdir(ctx.repository, name)
}

fn has_git(work: &Path) -> bool {
    fs::symlink_metadata(work.join(".git")).is_ok()
}

fn set_core_worktree(ctx: &Ctx<'_>, gitdir: &Path, value: Option<&[u8]>) {
    let path = gitdir.join("config");
    let Ok(options) = WriteOptions::new(ctx.environment, &ctx.repository.config) else { return };
    let change = Change {
        key: b"core.worktree",
        value,
        pattern: Pattern::Any,
        comment: None,
        replace_all: true,
    };
    let _ = config::set_multivar(&path, &path, &change, options, ctx.odb.notices());
}

fn connect_gitfile(ctx: &Ctx<'_>, path: &[u8], gitdir: &Path) -> Result<()> {
    let work = ctx.work_tree.join(OsStr::from_bytes(path));
    super::connect_work_tree_and_git_dir(ctx.repository, ctx.environment, &work, gitdir, false)
}

fn absorb_gitdir(ctx: &Ctx<'_>, path: &[u8], name: &[u8]) -> Result<PathBuf> {
    let work = ctx.work_tree.join(OsStr::from_bytes(path));
    let source = work.join(".git");
    let target = modules_gitdir(ctx, name)?;
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if target.exists() {
        let _ = fs::remove_dir_all(&target);
    }
    fs::rename(&source, &target)
        .map_err(|error| Error::io("unable to move submodule git dir", &source, &error))?;
    connect_gitfile(ctx, path, &target)?;
    Ok(target)
}

fn ensure_gitdir(ctx: &Ctx<'_>, path: &[u8], name: &[u8]) -> Result<Option<PathBuf>> {
    let work = ctx.work_tree.join(OsStr::from_bytes(path));
    let dotgit = work.join(".git");
    match fs::symlink_metadata(&dotgit) {
        Ok(meta) if meta.is_dir() => {
            let target = absorb_gitdir(ctx, path, name)?;
            Ok(Some(target))
        }
        Ok(_) => {
            if let Some(valid) = read_gitfile(&dotgit) {
                let modules = modules_gitdir(ctx, name)?;
                if fs::canonicalize(&modules).ok().as_deref() == Some(valid.as_path())
                    || valid.starts_with(&modules)
                {
                    connect_gitfile(ctx, path, &valid)?;
                    return Ok(Some(valid));
                }
                if valid.is_dir() {
                    connect_gitfile(ctx, path, &valid)?;
                    return Ok(Some(valid));
                }
            }
            let modules = modules_gitdir(ctx, name)?;
            if modules.is_dir() {
                connect_gitfile(ctx, path, &modules)?;
                let canonical = fs::canonicalize(&modules).unwrap_or(modules);
                return Ok(Some(canonical));
            }
            Ok(None)
        }
        Err(_) => {
            let modules = modules_gitdir(ctx, name)?;
            if modules.is_dir() {
                connect_gitfile(ctx, path, &modules)?;
                let canonical = fs::canonicalize(&modules).unwrap_or(modules);
                return Ok(Some(canonical));
            }
            Ok(None)
        }
    }
}

fn open_submodule(
    ctx: &Ctx<'_>,
    gitdir: &Path,
    work: &Path,
) -> Result<Option<(Repository, Environment, PathBuf)>> {
    let work = match fs::canonicalize(work) {
        Ok(path) => path,
        Err(_) => return Ok(None),
    };
    let gitdir = fs::canonicalize(gitdir).unwrap_or_else(|_| gitdir.to_path_buf());
    let mut environment = ctx.environment.clone();
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
    ] {
        environment.remove(name);
    }
    environment.set("GIT_DIR", gitdir.as_os_str());
    environment.set("GIT_WORK_TREE", work.as_os_str());
    let repository = match Repository::discover(&environment, &work)? {
        Discovery::Found(repository) => repository,
        Discovery::NotFound(_) => return Ok(None),
    };
    let index_path = repository.git_dir.join("index");
    Ok(Some((repository, environment, index_path)))
}

struct Chdir {
    previous: PathBuf,
}

impl Chdir {
    fn enter(path: &Path) -> Result<Self> {
        let previous = std::env::current_dir()
            .map_err(|error| Error::io("unable to get current directory", path, &error))?;
        std::env::set_current_dir(path)
            .map_err(|error| Error::io("cannot change to", path, &error))?;
        Ok(Self { previous })
    }
}

impl Drop for Chdir {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.previous);
    }
}

fn empty_tree(odb: &Odb) -> Result<Oid> {
    crate::object::hash_object(odb.hash(), ObjectKind::Tree, b"")
}

fn commit_tree(odb: &Odb, oid: &Oid, path: &[u8]) -> Result<Oid> {
    let missing = || Error::Failed {
        message: super::bytes(&[b"Submodule '", path, b"' could not be updated."]),
        status: 1,
    };
    let Some(object) = odb.read(oid).map_err(|_| missing())? else { return Err(missing()) };
    if object.kind != ObjectKind::Commit {
        return Err(missing());
    }
    let commit =
        crate::commit_object::Commit::parse(&object.data, odb.hash()).map_err(|_| missing())?;
    Ok(commit.tree)
}

fn gitlinks_of(entries: &[crate::index::Entry]) -> BTreeMap<Vec<u8>, Oid> {
    let mut map: BTreeMap<Vec<u8>, Oid> = BTreeMap::new();
    for entry in entries {
        if entry.stage == crate::index::Stage::Merged && entry.mode == Mode::GITLINK {
            map.insert(entry.path.clone(), entry.oid);
        }
    }
    map
}

struct TreeGitlinks {
    pub links: BTreeMap<Vec<u8>, Oid>,
    pub non_dir_paths: std::collections::BTreeSet<Vec<u8>>,
}

fn tree_gitlinks(odb: &Odb, tree_oid: Oid) -> Result<TreeGitlinks> {
    let mut info = TreeGitlinks {
        links: BTreeMap::new(),
        non_dir_paths: std::collections::BTreeSet::new(),
    };
    let pathspec = Pathspec::default();
    let mut visit =
        |entry: &crate::tree::Entry<'_>, _base: &[u8], path: &[u8]| -> Result<crate::tree::Visit> {
            if entry.mode == Mode::DIRECTORY {
                return Ok(crate::tree::Visit::Recurse);
            }
            info.non_dir_paths.insert(path.to_vec());
            if entry.mode == Mode::GITLINK {
                info.links.insert(path.to_vec(), entry.oid);
            }
            Ok(crate::tree::Visit::Skip)
        };
    crate::tree::read_tree(odb, &tree_oid, &pathspec, i64::MAX, &mut visit)?;
    Ok(info)
}

fn remove_gitlinks(
    ctx: &Ctx<'_>,
    gitmodules: &Gitmodules,
    old_entries: &[crate::index::Entry],
    new_tree: Oid,
) -> Result<()> {
    let info = tree_gitlinks(ctx.odb, new_tree)?;
    let old_map = gitlinks_of(old_entries);
    for path in old_map.keys() {
        if info.links.contains_key(path) || info.non_dir_paths.contains(path) {
            continue;
        }
        let full = ctx.work_tree.join(OsStr::from_bytes(path));
        if !has_git(&full) {
            continue;
        }
        let name = submodule_name(gitmodules, path);
        if !is_active(ctx, &name, path)? {
            continue;
        }
        remove_submodule_worktree(ctx, path, &name)?;
    }
    Ok(())
}

/// Upstream `submodule_move_head(path, super_prefix, "HEAD", NULL, ...)`: clears the
/// submodule worktree and index, removes its gitfile/directory and unsets core.worktree.
fn remove_submodule_worktree(ctx: &Ctx<'_>, path: &[u8], name: &[u8]) -> Result<()> {
    super::validate_submodule_path(ctx.work_tree, path)?;
    let work = ctx.work_tree.join(OsStr::from_bytes(path));
    let gitdir = match ensure_gitdir(ctx, path, name)? {
        Some(gitdir) => gitdir,
        None => {
            let _ = fs::remove_file(work.join(".git"));
            let _ = fs::remove_dir(&work);
            return Ok(());
        }
    };
    if work.is_dir()
        && let Some((repository, environment, index_path)) = open_submodule(ctx, &gitdir, &work)?
    {
        let work_tree = repository.work_tree.clone().unwrap_or_else(|| work.clone());
        let _chdir = Chdir::enter(&work_tree)?;
        let workspace = Workspace::open(&repository, &environment, &work_tree)?;
        let sub_index_path = index_path;
        let sub_ctx = Ctx {
            repository: &repository,
            environment: &environment,
            refs: workspace.refs(),
            odb: workspace.odb(),
            work_tree: &work_tree,
        };
        let policy = WritePolicy::load(
            sub_ctx.repository,
            sub_ctx.environment,
            OsStr::new(""),
            sub_ctx.odb.notices(),
        )?;
        let lock = Lock::acquire(&sub_index_path, policy.lock_options())?;
        let mut index = Index::read_with_sparsity(
            sub_ctx.repository,
            sub_ctx.environment,
            sub_ctx.odb,
            &sub_index_path,
            crate::index::FullIndex::NotRequired,
        )?;
        policy.prepare(&mut index)?;
        let old_sub_entries = index.entries().to_vec();
        let settings = Settings::from_config(&sub_ctx.repository.config)?;
        let tree = empty_tree(sub_ctx.odb)?;
        let child_modules = Gitmodules::load(sub_ctx.repository, sub_ctx.odb, sub_ctx.refs, &index)?;
        remove_gitlinks(&sub_ctx, &child_modules, &old_sub_entries, tree)?;
        let unpack_options = UnpackOptions {
            merge: true,
            update: true,
            preserve_ignored: false,
            reset: Reset::OverwriteUntracked,
            kind: Merge::OneWay,
            head_idx: 1,
            quiet: true,
            skip_unmerged: false,
            ..UnpackOptions::default()
        };
        let shadow = without_submodule_recurse(sub_ctx.repository, sub_ctx.environment, &work_tree)?;
        let unpack_repository = shadow.as_ref().unwrap_or(sub_ctx.repository);
        unpack_trees(
            unpack_repository,
            sub_ctx.environment,
            sub_ctx.odb,
            &mut index,
            &[tree],
            &unpack_options,
            &settings,
        )?;
        let updated_modules = Gitmodules::load(sub_ctx.repository, sub_ctx.odb, sub_ctx.refs, &index)?;
        update_submodules(&sub_ctx, &updated_modules, &old_sub_entries, index.entries(), true, true)?;
        let worktree = Worktree::open(sub_ctx.repository, sub_ctx.environment, sub_ctx.odb)?;
        index.write(lock, &policy, &worktree, sub_ctx.odb.notices(), || {
            Error::failed(super::bytes(&[b"could not reset submodule index of '", path, b"'"]))
        })?;
    }
    let _ = fs::remove_file(work.join(".git"));
    let _ = fs::remove_dir(&work);
    set_core_worktree(ctx, &gitdir, None);
    Ok(())
}

/// Called before the superproject index and worktree are updated, for gitlinks that
/// disappear in the target tree without a non-directory entry taking their place.
pub(crate) fn remove_before_switch(
    ctx: &Ctx<'_>,
    gitmodules: &Gitmodules,
    old_entries: &[crate::index::Entry],
    new_tree: Oid,
) -> Result<()> {
    remove_gitlinks(ctx, gitmodules, old_entries, new_tree)
}

fn update_submodules(
    ctx: &Ctx<'_>,
    gitmodules: &Gitmodules,
    old_entries: &[crate::index::Entry],
    new_entries: &[crate::index::Entry],
    force: bool,
    recurse: bool,
) -> Result<()> {
    if !recurse {
        return Ok(());
    }
    let old_map = gitlinks_of(old_entries);
    let new_map = gitlinks_of(new_entries);
    for (path, oid) in &new_map {
        let old_oid = old_map.get(path).copied();
        if old_oid == Some(*oid) && !force {
            continue;
        }
        let oid = *oid;
        let name = submodule_name(gitmodules, path);
        if !is_active(ctx, &name, path)? {
            continue;
        }
        super::validate_submodule_path(ctx.work_tree, path)?;
        let work = ctx.work_tree.join(OsStr::from_bytes(path));
        let was_populated = has_git(&work);
        let gitdir = match ensure_gitdir(ctx, path, &name)? {
            Some(gitdir) => gitdir,
            None => continue,
        };
        let Some((repository, environment, index_path)) = open_submodule(ctx, &gitdir, &work)? else {
            continue;
        };
        let work_tree = repository.work_tree.clone().unwrap_or_else(|| work.clone());
        let _chdir = Chdir::enter(&work_tree)?;
        let workspace = Workspace::open(&repository, &environment, &work_tree)?;
        let sub_index_path = index_path;
        let sub_ctx = Ctx {
            repository: &repository,
            environment: &environment,
            refs: workspace.refs(),
            odb: workspace.odb(),
            work_tree: &work_tree,
        };
        let policy = WritePolicy::load(
            sub_ctx.repository,
            sub_ctx.environment,
            OsStr::new(""),
            sub_ctx.odb.notices(),
        )?;
        let lock = Lock::acquire(&sub_index_path, policy.lock_options())?;
        let mut index = if was_populated {
            Index::read_with_sparsity(
                sub_ctx.repository,
                sub_ctx.environment,
                sub_ctx.odb,
                &sub_index_path,
                crate::index::FullIndex::NotRequired,
            )?
        } else {
            Index::empty(sub_ctx.odb.hash())
        };
        policy.prepare(&mut index)?;
        let old_sub_entries = index.entries().to_vec();
        let settings = Settings::from_config(&sub_ctx.repository.config)?;
        let tree = commit_tree(sub_ctx.odb, &oid, path)?;
        let unpack_options = UnpackOptions {
            merge: true,
            update: true,
            preserve_ignored: false,
            reset: Reset::OverwriteUntracked,
            kind: Merge::OneWay,
            head_idx: 1,
            quiet: true,
            skip_unmerged: false,
            ..UnpackOptions::default()
        };
        let shadow = without_submodule_recurse(sub_ctx.repository, sub_ctx.environment, &work_tree)?;
        let unpack_repository = shadow.as_ref().unwrap_or(sub_ctx.repository);
        unpack_trees(
            unpack_repository,
            sub_ctx.environment,
            sub_ctx.odb,
            &mut index,
            &[tree],
            &unpack_options,
            &settings,
        )?;
        let child_modules =
            Gitmodules::load(sub_ctx.repository, sub_ctx.odb, sub_ctx.refs, &index)?;
        update_submodules(&sub_ctx, &child_modules, &old_sub_entries, index.entries(), true, true)?;
        let worktree = Worktree::open(sub_ctx.repository, sub_ctx.environment, sub_ctx.odb)?;
        index.write(lock, &policy, &worktree, sub_ctx.odb.notices(), || {
            Error::failed(super::bytes(&[
                b"could not update submodule index of '",
                path,
                b"'",
            ]))
        })?;
        let context = UpdateContext {
            repository: sub_ctx.repository,
            environment: sub_ctx.environment,
            odb: sub_ctx.odb,
        };
        let update = RefUpdate {
            name: b"HEAD".to_vec(),
            new: Some(NewValue::Oid(oid)),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: b"".to_vec(),
        };
        sub_ctx.refs.update(vec![update], &context)?;
    }
    Ok(())
}

pub(crate) fn update_after_switch(
    ctx: &Ctx<'_>,
    gitmodules: &Gitmodules,
    old_entries: &[crate::index::Entry],
    new_entries: &[crate::index::Entry],
    force: bool,
) -> Result<()> {
    update_submodules(ctx, gitmodules, old_entries, new_entries, force, true)
}
