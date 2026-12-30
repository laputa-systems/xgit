//! `git submodule add`: clone a repository, add it to the index and `.gitmodules`.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::add as add_core;
use crate::config::{Config, Scope};
use crate::environment::Environment;
use crate::index::{FullIndex, Index, Worktree, WritePolicy};
use crate::lockfile::Lock;
use crate::odb::{Notices, Odb};
use crate::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use crate::refs::{Refs, Resolution};
use crate::repository::{Discovery, Repository};
use crate::{Error, Result};

use super::clone::{clone_submodule, CloneOptions};
use super::RepoState;

#[derive(Clone, Debug, Default)]
pub struct AddOptions {
    pub branch: Option<Vec<u8>>,
    pub force: bool,
    pub quiet: bool,
    pub progress: bool,
    pub reference: Option<Vec<u8>>,
    pub dissociate: bool,
    pub name: Option<Vec<u8>>,
    pub depth: i64,
    pub ref_storage_format: Option<Vec<u8>>,
    pub object_storage_format: Option<Vec<u8>>,
    pub repository: Option<Vec<u8>>,
    pub path: Option<Vec<u8>>,
}

pub fn module_add(
    state: &RepoState<'_>,
    options: &AddOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    if !super::gitmodules_in_worktree_ok(state.repository, state.odb, state.index)? {
        return Err(Error::Fatal(
            b"please make sure that the .gitmodules file is in the working tree".to_vec(),
        ));
    }
    let Some(repo_url) = options.repository.clone() else {
        return Err(Error::Usage {
            text: b"usage: git submodule add [<options>] [--] <repository> [<path>]\n".to_vec(),
            requested: false,
        });
    };
    if let Some(format) = &options.ref_storage_format
        && crate::repository::ref_storage(format).is_none()
    {
        return Err(Error::Fatal(super::bytes(&[b"unknown ref storage format '", format, b"'"])));
    }
    if let Some(format) = &options.object_storage_format
        && crate::repository::object_storage_by_name(format).is_none()
    {
        return Err(Error::Fatal(super::bytes(&[b"unknown object storage format '", format, b"'"])));
    }
    let mut sm_path = match options.path.clone() {
        Some(path) => path,
        None => crate::clone::url_basename(&repo_url, false, false)?,
    };
    if sm_path.first() == Some(&b'/') {
        sm_path = crate::path::prefix_path(state.repository, b"", &sm_path)?;
    }
    if !state.prefix.is_empty() && sm_path.first() != Some(&b'/') {
        let mut prefixed = state.prefix.clone();
        prefixed.extend_from_slice(&sm_path);
        sm_path = prefixed;
    }
    let realrepo = if super::starts_with_dot_dot_slash(&repo_url) || super::starts_with_dot_slash(&repo_url) {
        if !state.prefix.is_empty() {
            return Err(Error::Fatal(
                b"Relative path can only be used from the toplevel of the working tree".to_vec(),
            ));
        }
        super::resolve_relative_url(state.repository, state.environment, state.refs, &repo_url, None, true, err)?
    } else if repo_url.first() == Some(&b'/') || repo_url.contains(&b':') {
        repo_url.clone()
    } else {
        return Err(Error::Fatal(super::bytes(&[
            b"repo URL: '",
            &repo_url,
            b"' must be absolute or begin with ./|../",
        ])));
    };
    sm_path = normalize_submodule_path(&sm_path)?;
    super::validate_submodule_path(&state.work_tree, &sm_path)?;
    die_on_index_match(state, &sm_path, options.force)?;
    die_on_repo_without_commits(state, &sm_path)?;
    if !options.force {
        let status = stage_paths(
            state,
            &[sm_path.clone()],
            StageOptions { dry_run: true, force: false, ignore_missing: true, warn_embedded: false },
            out,
            err,
        )?;
        if status != 0 {
            return Ok(status);
        }
    }
    let mut name = options.name.clone().unwrap_or_else(|| sm_path.clone());
    let gitmodules = state.gitmodules()?;
    if let Some(existing) = gitmodules.by_name(&name).cloned()
        && let Some(existing_path) = existing.path.as_deref()
        && existing_path != sm_path.as_slice()
    {
        if !options.force {
            return Err(Error::Fatal(super::bytes(&[
                b"submodule name '",
                &name,
                b"' already used for path '",
                existing_path,
                b"'",
            ])));
        }
        let mut suffix = 1usize;
        loop {
            let mut candidate = name.clone();
            candidate.extend_from_slice(suffix.to_string().as_bytes());
            if gitmodules.by_name(&candidate).is_none() {
                name = candidate;
                break;
            }
            suffix += 1;
        }
    }
    if !super::check_name(&name) {
        return Err(Error::Fatal(super::bytes(&[
            b"'",
            &name,
            b"' is not a valid submodule name",
        ])));
    }
    if state.repository.format.submodule_path_config {
        super::create_default_gitdir_config(state.repository, state.environment, &name)?;
    }
    let reference = options.reference.clone().map(|reference| {
        if !state.prefix.is_empty() && reference.first() != Some(&b'/') {
            let mut resolved = state.prefix.clone();
            resolved.extend_from_slice(&reference);
            resolved
        } else {
            reference
        }
    });
    add_submodule(state, &name, &sm_path, &realrepo, &repo_url, options, reference.as_deref(), out, err)?;
    configure_added_submodule(
        state,
        &name,
        &sm_path,
        &repo_url,
        &realrepo,
        options,
        out,
        err,
    )?;
    Ok(0)
}

fn normalize_submodule_path(path: &[u8]) -> Result<Vec<u8>> {
    let Some((mut normalized, _)) = crate::path::prefix_path_gently(b"", 0, path, None) else {
        return Err(Error::Fatal(super::bytes(&[b"invalid path '", path, b"'"])));
    };
    while normalized.len() > 1 && normalized.ends_with(b"/") {
        normalized.pop();
    }
    Ok(normalized)
}

fn pathspec_for(state: &RepoState<'_>, paths: &[Vec<u8>], prefer_cwd: bool) -> Result<Pathspec> {
    let flags = ParseFlags { prefer_cwd, ..Default::default() };
    let options = ParseOptions {
        flags,
        globals: Global::from_environment(state.environment)?,
        prefix: None,
        work_tree: Some(&state.work_tree),
        git_dir: Some(&state.repository.common_dir),
    };
    let borrowed: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    Pathspec::parse(&options, Magic::NONE, &borrowed)
}

fn die_on_index_match(state: &RepoState<'_>, path: &[u8], force: bool) -> Result<()> {
    let pathspec = pathspec_for(state, &[path.to_vec()], true)?;
    if pathspec.items.is_empty() {
        return Ok(());
    }
    for entry in state.index.entries() {
        if pathspec
            .match_pathspec(&entry.path, 0, None, entry.mode.is_directory() || entry.mode == crate::tree::Mode::GITLINK)
            .is_matched()
        {
            if !force {
                return Err(Error::Fatal(super::bytes(&[
                    b"'",
                    path,
                    b"' already exists in the index",
                ])));
            }
            if entry.mode != crate::tree::Mode::GITLINK {
                return Err(Error::Fatal(super::bytes(&[
                    b"'",
                    path,
                    b"' already exists in the index and is not a submodule",
                ])));
            }
            break;
        }
    }
    Ok(())
}

fn die_on_repo_without_commits(state: &RepoState<'_>, path: &[u8]) -> Result<()> {
    let full = state.work_tree.join(OsStr::from_bytes(path));
    if !is_nonbare_repository_dir(state.environment, &full)? {
        return Ok(());
    }
    let env = super::submodule_env(state.environment);
    let Ok(Discovery::Found(repository)) = Repository::discover(&env, &full) else {
        return Ok(());
    };
    let refs = Refs::open(&repository)?;
    let resolved = refs.resolve(b"HEAD")?;
    let ok = match resolved {
        Resolution::Found { oid, .. } => {
            let odb = Odb::open(&repository, &env, &full, &refs)?;
            odb.commit(&oid)?.is_some()
        }
        _ => false,
    };
    if !ok {
        return Err(Error::Fatal(super::bytes(&[
            b"'",
            path,
            b"' does not have a commit checked out",
        ])));
    }
    Ok(())
}

fn is_nonbare_repository_dir(environment: &Environment, path: &Path) -> Result<bool> {
    if fs::symlink_metadata(path.join(".git")).is_err() {
        return Ok(false);
    }
    let env = super::submodule_env(environment);
    match Repository::discover(&env, path)? {
        Discovery::Found(repository) => Ok(repository.work_tree.is_some()),
        Discovery::NotFound(_) => Ok(false),
    }
}

struct StageOptions {
    dry_run: bool,
    force: bool,
    ignore_missing: bool,
    warn_embedded: bool,
}

fn stage_paths(
    state: &RepoState<'_>,
    paths: &[Vec<u8>],
    options: StageOptions,
    _out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let repository = state.repository;
    let environment = state.environment;
    let refs = Refs::open(repository)?;
    let notices = Notices::default();
    let odb = Odb::open(repository, environment, &state.work_tree, &refs)?;
    let index_path = Index::path(repository, environment, &state.work_tree);
    let policy = WritePolicy::load(repository, environment, OsStr::new(""), &notices)?;
    let lock = Lock::acquire(&index_path, policy.lock_options())?;
    let mut index = Index::read_with_sparsity(repository, environment, &odb, &index_path, FullIndex::NotRequired)?;
    policy.prepare(&mut index)?;
    let worktree = Worktree::open(repository, environment, &odb)?;
    worktree.begin_transaction()?;
    let pathspec = pathspec_for(state, paths, false)?;
    let add_options = add_core::Options {
        verbose: false,
        dry_run: options.dry_run,
        ignore_add_errors: false,
        intent_to_add: false,
        take_worktree_changes: false,
        addremove: true,
        add_renormalize: false,
        add_resolved: false,
        refresh_only: false,
        ignored_too: options.force,
        include_sparse: false,
        ignore_missing: options.ignore_missing,
        warn_on_embedded_repo: options.warn_embedded,
        chmod: None,
        prefix: Vec::new(),
        require_pathspec: false,
    };
    let mut discard = Vec::new();
    let outcome = add_core::run(repository, environment, &odb, &mut index, &worktree, &pathspec, &add_options, &mut discard);
    let result = match outcome {
        Ok(status) => {
            worktree.commit_transaction()?;
            if !options.dry_run && index.is_changed() {
                index.write(lock, &policy, &worktree, &notices, || {
                    Error::Fatal(b"unable to write new index file".to_vec())
                })?;
            }
            Ok(status)
        }
        Err(error) => {
            worktree.abort_transaction();
            Err(error)
        }
    };
    let _ = odb.notices().write_to(err);
    let _ = notices.write_to(err);
    let status = result?;
    Ok(status)
}

#[allow(clippy::too_many_arguments)]
fn add_submodule(
    state: &RepoState<'_>,
    name: &[u8],
    sm_path: &[u8],
    realrepo: &[u8],
    repo_url: &[u8],
    options: &AddOptions,
    reference: Option<&[u8]>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let work = state.work_tree.join(OsStr::from_bytes(sm_path));
    if super::is_directory(&work) {
        if !is_nonbare_repository_dir(state.environment, &work)? {
            return Err(Error::Fatal(super::bytes(&[
                b"'",
                sm_path,
                b"' already exists and is not a valid git repo",
            ])));
        }
        let mut line = b"Adding existing repo at '".to_vec();
        line.extend_from_slice(sm_path);
        line.extend_from_slice(b"' to the index\n");
        out.write_all(&line).map_err(super::write_failure)?;
    } else {
        let submod_gitdir = super::submodule_name_to_gitdir(state.repository, name)?;
        if super::is_directory(&submod_gitdir) {
            if !options.force {
                let mut message = b"A git directory for '".to_vec();
                message.extend_from_slice(name);
                message.extend_from_slice(b"' is found locally with remote(s):\n");
                append_fetch_remotes(&mut message, &submod_gitdir, state.environment);
                message.extend_from_slice(
                    b"If you want to reuse this local git directory instead of cloning again from\n  ",
                );
                message.extend_from_slice(realrepo);
                message.extend_from_slice(
                    b"\nuse the '--force' option. If the local git directory is not the correct repo\n\
                      or you are unsure what this means choose another name with the '--name' option.",
                );
                return Err(Error::Fatal(message));
            }
            let mut line = b"Reactivating local git directory for submodule '".to_vec();
            line.extend_from_slice(name);
            line.extend_from_slice(b"'\n");
            out.write_all(&line).map_err(super::write_failure)?;
        }
        let mut clone = CloneOptions::new(sm_path, name, realrepo);
        clone.quiet = options.quiet;
        clone.progress = options.progress;
        clone.depth = if options.depth >= 0 { options.depth } else { 0 };
        clone.dissociate = options.dissociate;
        clone.ref_storage_format = options.ref_storage_format.clone();
        clone.object_storage_format = options.object_storage_format.clone();
        if let Some(reference) = reference {
            clone.references.push(reference.to_vec());
        }
        clone_submodule(state, &clone, err)?;
        checkout_submodule(state, sm_path, options.branch.as_deref(), err)?;
        let _ = repo_url;
    }
    Ok(())
}

fn append_fetch_remotes(message: &mut Vec<u8>, gitdir: &Path, environment: &Environment) {
    let config_path = gitdir.join("config");
    let Ok(config) = Config::from_file(environment, &config_path, Scope::Local) else { return };
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"remote.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        if &rest[dot + 1..] != b"url" {
            continue;
        }
        let Some(value) = entry.value.as_deref() else { continue };
        message.extend_from_slice(b"  ");
        message.extend_from_slice(&rest[..dot]);
        message.push(b'\t');
        message.extend_from_slice(value);
        message.extend_from_slice(b" (fetch)\n");
    }
}

pub fn checkout_submodule(
    state: &RepoState<'_>,
    path: &[u8],
    branch: Option<&[u8]>,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let env = super::submodule_env(state.environment);
    let repository = match Repository::discover(&env, &work)? {
        Discovery::Found(repository) => repository,
        Discovery::NotFound(_) => {
            return Err(Error::Fatal(super::bytes(&[b"unable to checkout submodule '", path, b"'"])));
        }
    };
    let work_tree = repository.work_tree.clone().unwrap_or_else(|| work.clone());
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &env, &work_tree, &refs)?;
    let workspace = crate::reffilter::Workspace::open(&repository, &env, &work_tree)?;
    let index_path = Index::path(&repository, &env, &work_tree);
    let mut options = crate::checkout::Options::checkout();
    options.force = true;
    options.quiet = true;
    if let Some(branch) = branch {
        options.new_branch_force = Some(branch.to_vec());
    }
    let arguments: Vec<std::ffi::OsString> = match branch {
        Some(branch) => {
            let mut start = b"origin/".to_vec();
            start.extend_from_slice(branch);
            vec![std::ffi::OsString::from(OsStr::from_bytes(&start))]
        }
        None => Vec::new(),
    };
    let mut discard = Vec::new();
    let _chdir = super::WorkingDirectory::enter(&work_tree)?;
    let status = crate::checkout::run(
        &workspace,
        &index_path,
        &work_tree,
        b"",
        options,
        &arguments,
        &mut discard,
        err,
    )?;
    drop(_chdir);
    let _ = (refs, odb);
    if status != 0 {
        return Err(Error::Fatal(super::bytes(&[b"unable to checkout submodule '", path, b"'"])));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn configure_added_submodule(
    state: &RepoState<'_>,
    name: &[u8],
    sm_path: &[u8],
    repo_url: &[u8],
    realrepo: &[u8],
    options: &AddOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let url_key = super::config_key(name, b"url");
    super::set_config(state.repository, state.environment, &url_key, realrepo).map_err(|_| {
        Error::Fatal(super::bytes(&[b"Failed to register submodule '", sm_path, b"'"]))
    })?;
    let status = stage_paths(
        state,
        &[sm_path.to_vec()],
        StageOptions { dry_run: false, force: options.force, ignore_missing: false, warn_embedded: false },
        out,
        err,
    )?;
    if status != 0 {
        return Err(Error::Fatal(super::bytes(&[b"Failed to add submodule '", sm_path, b"'"])));
    }
    let work_tree = state.repository.work_tree.as_deref().ok_or_else(|| {
        Error::Fatal(b"this operation must be run in a work tree".to_vec())
    })?;
    let gitmodules = work_tree.join(".gitmodules");
    let config = Config::load(state.environment, Some(state.repository.into()))?;
    let path_key = super::config_key(name, b"path");
    let url_gitmodules_key = super::config_key(name, b"url");
    super::set_gitmodules_value(&gitmodules, &config, state.environment, &path_key, sm_path)?;
    super::set_gitmodules_value(&gitmodules, &config, state.environment, &url_gitmodules_key, repo_url)?;
    if let Some(branch) = &options.branch {
        let branch_key = super::config_key(name, b"branch");
        super::set_gitmodules_value(&gitmodules, &config, state.environment, &branch_key, branch)?;
    }
    let status = stage_paths(
        state,
        &[b".gitmodules".to_vec()],
        StageOptions { dry_run: false, force: true, ignore_missing: false, warn_embedded: false },
        out,
        err,
    )?;
    if status != 0 {
        return Err(Error::Fatal(super::bytes(&[b"Failed to register submodule '", sm_path, b"'"])));
    }
    let active_key = b"submodule.active";
    let has_active = state.repository.config.entries().iter().any(|entry| entry.key == active_key);
    let active_values: Vec<Vec<u8>> = state
        .repository
        .config
        .entries()
        .iter()
        .filter(|entry| entry.key == active_key)
        .map(|entry| entry.value.clone().unwrap_or_default())
        .collect();
    let missing_value = state
        .repository
        .config
        .entries()
        .iter()
        .any(|entry| entry.key == active_key && entry.value.is_none());
    let covered = has_active
        && !missing_value
        && active_values.iter().any(|pattern| {
            crate::wildmatch::matches(
                pattern,
                sm_path,
                crate::wildmatch::Flags { pathname: false, ignore_case: false },
            )
        });
    if !covered {
        let key = super::config_key(name, b"active");
        super::set_config(state.repository, state.environment, &key, b"true")?;
    }
    Ok(())
}

