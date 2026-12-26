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
use crate::pathspec::{Global, Magic, ParseOptions, Pathspec};
use crate::refs::{LogPolicy, NewValue, RefUpdate, Refs, SymbolicPolicy, UpdateContext};
use crate::reffilter::Workspace;
use crate::repository::{Discovery, Repository};
use crate::tree::Mode;
use crate::unpack_trees::{Merge, Reset, UnpackOptions, unpack_trees};
use crate::{Error, Result};

use super::{Options, Session};

struct Ctx<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    refs: &'a Refs,
    odb: &'a Odb,
    index_path: &'a Path,
    work_tree: &'a Path,
    prefix: &'a [u8],
}

fn split_key<'a>(key: &'a [u8], section: &[u8]) -> Option<(Option<&'a [u8]>, &'a [u8])> {
    let dot = key.iter().position(|&byte| byte == b'.')?;
    if !key[..dot].eq_ignore_ascii_case(section) {
        return None;
    }
    let rest = &key[dot + 1..];
    match rest.iter().rposition(|&byte| byte == b'.') {
        Some(last) => Some((Some(&rest[..last]), &rest[last + 1..])),
        None => Some((None, rest)),
    }
}

fn gitmodules(ctx: &Ctx<'_>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let data = match fs::read(ctx.work_tree.join(".gitmodules")) {
        Ok(data) => data,
        Err(_) => return Vec::new(),
    };
    let (entries, _) = config::parse_text(&data);
    let mut found = Vec::new();
    for entry in entries {
        let Some((Some(name), subkey)) = split_key(&entry.key, b"submodule") else { continue };
        if subkey.eq_ignore_ascii_case(b"path")
            && let Some(value) = entry.value
        {
            found.push((value, name.to_vec()));
        }
    }
    found
}

fn submodule_name(ctx: &Ctx<'_>, path: &[u8]) -> Vec<u8> {
    for (module_path, name) in gitmodules(ctx) {
        if module_path == path {
            return name;
        }
    }
    path.to_vec()
}

fn is_active(ctx: &Ctx<'_>, name: &[u8], path: &[u8]) -> Result<bool> {
    let mut url_set = false;
    let mut active_specs: Vec<Vec<u8>> = Vec::new();
    for entry in ctx.repository.config.entries() {
        if entry.key.eq_ignore_ascii_case(b"submodule.active") {
            if let Some(value) = &entry.value {
                active_specs.push(value.clone());
            }
            continue;
        }
        let Some((Some(found_name), subkey)) = split_key(&entry.key, b"submodule") else { continue };
        if found_name != name {
            continue;
        }
        if subkey.eq_ignore_ascii_case(b"active") {
            return entry.flag();
        }
        if subkey.eq_ignore_ascii_case(b"url") {
            url_set = entry.value.is_some();
        }
    }
    if !active_specs.is_empty() {
        let globals = Global::from_environment(ctx.environment)?;
        let parse_options = ParseOptions {
            flags: crate::pathspec::ParseFlags::default(),
            globals,
            prefix: None,
            work_tree: Some(ctx.work_tree),
            git_dir: None,
        };
        let refs: Vec<&[u8]> = active_specs.iter().map(Vec::as_slice).collect();
        let pathspec = Pathspec::parse(&parse_options, Magic::NONE, &refs)?;
        return Ok(pathspec.match_pathspec(path, 0, None, true).is_matched());
    }
    Ok(url_set)
}

fn modules_gitdir(ctx: &Ctx<'_>, name: &[u8]) -> PathBuf {
    ctx.repository.common_dir.join("modules").join(OsStr::from_bytes(name))
}

fn trim_newline(text: &[u8]) -> &[u8] {
    let end = text
        .iter()
        .rposition(|&byte| !matches!(byte, b'\n' | b'\r'))
        .map_or(0, |last| last + 1);
    &text[..end]
}

fn read_gitfile(work: &Path) -> Option<PathBuf> {
    let data = fs::read(work.join(".git")).ok()?;
    let target = data.strip_prefix(b"gitdir: ")?;
    let target = trim_newline(target);
    if target.is_empty() {
        return None;
    }
    let target = PathBuf::from(OsStr::from_bytes(target));
    let path = if target.is_absolute() { target } else { work.join(target) };
    fs::canonicalize(&path).ok()
}

fn has_git(work: &Path) -> bool {
    fs::symlink_metadata(work.join(".git")).is_ok()
}

fn relative_path(input: &Path, prefix: &Path) -> Vec<u8> {
    crate::path::relative_path(input.as_os_str().as_bytes(), prefix.as_os_str().as_bytes())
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
    fs::create_dir_all(&work).map_err(|error| Error::io("cannot create directory", &work, &error))?;
    let gitdir = fs::canonicalize(gitdir).unwrap_or_else(|_| gitdir.to_path_buf());
    let work_abs = fs::canonicalize(&work).unwrap_or(work);
    let relative = relative_path(&gitdir, &work_abs);
    let mut content = b"gitdir: ".to_vec();
    content.extend_from_slice(&relative);
    content.push(b'\n');
    fs::write(work_abs.join(".git"), content)
        .map_err(|error| Error::io("unable to write gitdir file", &work_abs.join(".git"), &error))?;
    let core_worktree = relative_path(&work_abs, &gitdir);
    set_core_worktree(ctx, &gitdir, Some(&core_worktree));
    Ok(())
}

fn absorb_gitdir(ctx: &Ctx<'_>, path: &[u8], name: &[u8]) -> Result<PathBuf> {
    let work = ctx.work_tree.join(OsStr::from_bytes(path));
    let source = work.join(".git");
    let target = modules_gitdir(ctx, name);
    if let Some(parent) = target.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if target.exists() {
        let _ = fs::remove_dir_all(&target);
    }
    fs::rename(&source, &target).map_err(|error| Error::io("unable to move submodule git dir", &source, &error))?;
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
            if let Some(valid) = read_gitfile(&work) {
                let modules = modules_gitdir(ctx, name);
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
            let modules = modules_gitdir(ctx, name);
            if modules.is_dir() {
                connect_gitfile(ctx, path, &modules)?;
                let canonical = fs::canonicalize(&modules).unwrap_or(modules);
                return Ok(Some(canonical));
            }
            Ok(None)
        }
        Err(_) => {
            let modules = modules_gitdir(ctx, name);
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

fn empty_tree(odb: &Odb) -> Result<Oid> {
    crate::object::hash_object(odb.hash(), ObjectKind::Tree, b"")
}

fn commit_tree(odb: &Odb, oid: &Oid, path: &[u8]) -> Result<Oid> {
    let missing = || {
        Error::Failed {
            message: super::cat(&[b"Submodule '", path, b"' could not be updated."]),
            status: 1,
        }
    };
    let Some(object) = odb.read(oid).map_err(|_| missing())? else { return Err(missing()) };
    if object.kind != ObjectKind::Commit {
        return Err(missing());
    }
    let commit = crate::commit_object::Commit::parse(&object.data, odb.hash()).map_err(|_| missing())?;
    Ok(commit.tree)
}

fn update_submodules(
    ctx: &Ctx<'_>,
    old_entries: &[crate::index::Entry],
    new_entries: &[crate::index::Entry],
    force: bool,
    recurse: bool,
) -> Result<()> {
    if !recurse {
        return Ok(());
    }
    let gitlinks = |entries: &[crate::index::Entry]| {
        let mut map: BTreeMap<Vec<u8>, Oid> = BTreeMap::new();
        for entry in entries {
            if entry.stage == crate::index::Stage::Merged && entry.mode == Mode::GITLINK {
                map.insert(entry.path.clone(), entry.oid);
            }
        }
        map
    };
    let old_map = gitlinks(old_entries);
    let new_map = gitlinks(new_entries);
    let mut paths: Vec<Vec<u8>> = old_map.keys().chain(new_map.keys()).cloned().collect();
    paths.sort();
    paths.dedup();
    for path in paths {
        let old_oid = old_map.get(&path).copied();
        let new_oid = new_map.get(&path).copied();
        if old_oid == new_oid && !(force && new_oid.is_some()) {
            continue;
        }
        let name = submodule_name(ctx, &path);
        if !is_active(ctx, &name, &path)? {
            continue;
        }
        let work = ctx.work_tree.join(OsStr::from_bytes(&path));
        match new_oid {
            Some(oid) => {
                let was_populated = has_git(&work);
                let gitdir = match ensure_gitdir(ctx, &path, &name)? {
                    Some(gitdir) => gitdir,
                    None => continue,
                };
                let Some((repository, environment, index_path)) = open_submodule(ctx, &gitdir, &work)? else {
                    continue;
                };
                let work_tree = repository.work_tree.clone().unwrap_or_else(|| work.clone());
                let workspace = Workspace::open(&repository, &environment, &work_tree)?;
                let sub_gitdir = repository.git_dir.clone();
                let sub_index_path = index_path;
                let sub_ctx = Ctx {
                    repository: &repository,
                    environment: &environment,
                    refs: workspace.refs(),
                    odb: workspace.odb(),
                    index_path: &sub_index_path,
                    work_tree: &work_tree,
                    prefix: b"",
                };
                let policy = WritePolicy::load(
                    sub_ctx.repository,
                    sub_ctx.environment,
                    OsStr::new(""),
                    sub_ctx.odb.notices(),
                )?;
                let lock = Lock::acquire(sub_ctx.index_path, policy.lock_options())?;
                let mut index = if was_populated {
                    Index::read_with_sparsity(
                        sub_ctx.repository,
                        sub_ctx.environment,
                        sub_ctx.odb,
                        sub_ctx.index_path,
                        crate::index::FullIndex::NotRequired,
                    )?
                } else {
                    Index::empty(sub_ctx.odb.hash())
                };
                policy.prepare(&mut index)?;
                let old_sub_entries = index.entries().to_vec();
                let settings = Settings::from_config(&sub_ctx.repository.config)?;
                let tree = commit_tree(sub_ctx.odb, &oid, &path)?;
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
                unpack_trees(
                    sub_ctx.repository,
                    sub_ctx.environment,
                    sub_ctx.odb,
                    &mut index,
                    &[tree],
                    &unpack_options,
                    &settings,
                )?;
                update_submodules(&sub_ctx, &old_sub_entries, index.entries(), true, true)?;
                let worktree = Worktree::open(sub_ctx.repository, sub_ctx.environment, sub_ctx.odb)?;
                index.write(lock, &policy, &worktree, sub_ctx.odb.notices(), || {
                    Error::failed(super::cat(&[b"could not reset submodule index of '", &path, b"'"]))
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
                let _ = sub_gitdir;
            }
            None => {
                if old_oid.is_none() {
                    continue;
                }
                let populated = has_git(&work);
                let gitdir = ensure_gitdir(ctx, &path, &name).ok().flatten();
                if populated && work.is_dir() {
                    if let Some(gitdir) = gitdir.as_deref() {
                        let Some((repository, environment, index_path)) = open_submodule(ctx, gitdir, &work)? else {
                            continue;
                        };
                        let work_tree = repository.work_tree.clone().unwrap_or_else(|| work.clone());
                        let workspace = Workspace::open(&repository, &environment, &work_tree)?;
                        let sub_index_path = index_path;
                        let sub_ctx = Ctx {
                            repository: &repository,
                            environment: &environment,
                            refs: workspace.refs(),
                            odb: workspace.odb(),
                            index_path: &sub_index_path,
                            work_tree: &work_tree,
                            prefix: b"",
                        };
                        let policy = WritePolicy::load(
                            sub_ctx.repository,
                            sub_ctx.environment,
                            OsStr::new(""),
                            sub_ctx.odb.notices(),
                        )?;
                        let lock = Lock::acquire(sub_ctx.index_path, policy.lock_options())?;
                        let mut index = Index::read_with_sparsity(
                            sub_ctx.repository,
                            sub_ctx.environment,
                            sub_ctx.odb,
                            sub_ctx.index_path,
                            crate::index::FullIndex::NotRequired,
                        )?;
                        policy.prepare(&mut index)?;
                        let old_sub_entries = index.entries().to_vec();
                        let settings = Settings::from_config(&sub_ctx.repository.config)?;
                        let tree = empty_tree(sub_ctx.odb)?;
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
                        unpack_trees(
                            sub_ctx.repository,
                            sub_ctx.environment,
                            sub_ctx.odb,
                            &mut index,
                            &[tree],
                            &unpack_options,
                            &settings,
                        )?;
                        update_submodules(&sub_ctx, &old_sub_entries, index.entries(), true, true)?;
                        let worktree = Worktree::open(sub_ctx.repository, sub_ctx.environment, sub_ctx.odb)?;
                        index.write(lock, &policy, &worktree, sub_ctx.odb.notices(), || {
                            Error::failed(super::cat(&[b"could not reset submodule index of '", &path, b"'"]))
                        })?;
                    }
                }
                let _ = fs::remove_file(work.join(".git"));
                let _ = fs::remove_dir(&work);
                if let Some(gitdir) = gitdir.as_deref() {
                    set_core_worktree(ctx, gitdir, None);
                }
            }
        }
    }
    Ok(())
}

pub(super) fn update_after_switch(
    session: &mut Session<'_, '_>,
    options: &Options,
    old_entries: &[crate::index::Entry],
    new_entries: &[crate::index::Entry],
    force: bool,
) -> Result<()> {
    let recurse = match &options.recurse_submodules {
        Some(Some(value)) => match value.as_slice() {
            b"checkout" | b"true" => true,
            b"on-demand" | b"no" | b"false" => false,
            other => match crate::config::parse_bool(other) {
                Some(value) => value,
                None => {
                    return Err(Error::fatal(super::cat(&[
                        b"bad --recurse-submodules argument: ",
                        other,
                    ])));
                }
            },
        },
        Some(None) => true,
        None => session.repository.config.flag("submodule.recurse")?.unwrap_or(false),
    };
    if !recurse {
        return Ok(());
    }
    let Some(work_tree) = session.repository.work_tree.as_deref() else { return Ok(()) };
    let ctx = Ctx {
        repository: session.repository,
        environment: session.environment,
        refs: session.refs,
        odb: session.odb,
        index_path: session.index_path,
        work_tree,
        prefix: &session.prefix,
    };
    update_submodules(&ctx, old_entries, new_entries, force, true)
}
