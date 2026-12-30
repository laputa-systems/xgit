//! The smaller `submodule--helper` subcommands: `gitdir`, `get-default-remote`,
//! `migrate-gitdir-configs`, `absorbgitdirs`, `set-url`, `set-branch` and `push-check`.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::refname::RefNameOptions;
use crate::refs::{Refs, Target};
use crate::refspec::Refspec;
use crate::repository::Repository;
use crate::{Error, Result};

use super::{RepoState, SubRepo};

pub fn module_gitdir(state: &RepoState<'_>, arguments: &[Vec<u8>], out: &mut dyn std::io::Write) -> Result<u8> {
    if arguments.len() != 1 {
        return Err(Error::Usage {
            text: b"usage: git submodule--helper gitdir <name>\n".to_vec(),
            requested: false,
        });
    }
    let path = super::submodule_name_to_gitdir(state.repository, &arguments[0])?;
    super::write_line(out, path.as_os_str().as_bytes())?;
    Ok(0)
}

pub fn module_migrate_gitdir_configs(state: &RepoState<'_>) -> Result<u8> {
    super::migrate_gitdir_configs(state.repository, state.environment)?;
    Ok(0)
}

pub fn module_get_default_remote(
    state: &RepoState<'_>,
    arguments: &[Vec<u8>],
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    if arguments.len() != 1 {
        return Err(Error::Usage {
            text: b"usage: git submodule--helper get-default-remote <path>\n".to_vec(),
            requested: false,
        });
    }
    let mut path = arguments[0].clone();
    if !state.prefix.is_empty() && path.first() != Some(&b'/') {
        let mut resolved = state.prefix.clone();
        resolved.extend_from_slice(&path);
        path = resolved;
    }
    let remote = super::default_remote_for_submodule(state, &path, err)?;
    super::write_line(out, &remote)?;
    Ok(0)
}

#[derive(Clone, Debug, Default)]
pub struct SetUrlOptions {
    pub quiet: bool,
    pub path: Option<Vec<u8>>,
    pub new_url: Option<Vec<u8>>,
}

pub fn module_set_url(
    state: &RepoState<'_>,
    options: &SetUrlOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let (Some(path), Some(new_url)) = (options.path.as_deref(), options.new_url.as_deref()) else {
        return Err(Error::Usage {
            text: b"usage: git submodule set-url [--quiet] <path> <newurl>\n".to_vec(),
            requested: false,
        });
    };
    let Some(module) = state.submodule_for_path(path)? else {
        return Err(Error::Fatal(super::bytes(&[
            b"no submodule mapping found in .gitmodules for path '",
            path,
            b"'",
        ])));
    };
    let Some(work_tree) = state.repository.work_tree.as_deref() else { return Ok(1) };
    let gitmodules = work_tree.join(".gitmodules");
    if !super::gitmodules_in_worktree_ok(state.repository, state.odb, state.index)? {
        return Err(Error::Fatal(
            b"please make sure that the .gitmodules file is in the working tree".to_vec(),
        ));
    }
    let key = super::config_key(&module.name, b"url");
    super::set_gitmodules_value(&gitmodules, &state.repository.config, state.environment, &key, new_url)?;
    let sync_options = super::sync::SyncOptions {
        quiet: options.quiet,
        recursive: false,
        super_prefix: None,
        paths: Vec::new(),
    };
    super::sync::sync_submodule(state, &module.path.clone().unwrap_or_default(), &sync_options, out, err)?;
    Ok(0)
}

#[derive(Clone, Debug, Default)]
pub struct SetBranchOptions {
    pub default: bool,
    pub branch: Option<Vec<u8>>,
    pub path: Option<Vec<u8>>,
}

pub fn module_set_branch(state: &RepoState<'_>, options: &SetBranchOptions) -> Result<u8> {
    if options.branch.is_none() && !options.default {
        return Err(Error::Fatal(b"--branch or --default required".to_vec()));
    }
    if options.branch.is_some() && options.default {
        return Err(Error::Fatal(
            b"options '--branch' and '--default' cannot be used together".to_vec(),
        ));
    }
    let Some(path) = options.path.as_deref() else {
        return Err(Error::Usage {
            text: b"usage: git submodule set-branch [-q|--quiet] (-d|--default) <path>\n       or: git submodule set-branch [-q|--quiet] (-b|--branch) <branch> <path>\n".to_vec(),
            requested: false,
        });
    };
    let Some(module) = state.submodule_for_path(path)? else {
        return Err(Error::Fatal(super::bytes(&[
            b"no submodule mapping found in .gitmodules for path '",
            path,
            b"'",
        ])));
    };
    let Some(work_tree) = state.repository.work_tree.as_deref() else { return Ok(1) };
    let gitmodules = work_tree.join(".gitmodules");
    if !super::gitmodules_in_worktree_ok(state.repository, state.odb, state.index)? {
        return Err(Error::Fatal(
            b"please make sure that the .gitmodules file is in the working tree".to_vec(),
        ));
    }
    let key = super::config_key(&module.name, b"branch");
    match options.branch.as_deref() {
        Some(branch) => {
            super::set_gitmodules_value(&gitmodules, &state.repository.config, state.environment, &key, branch)?
        }
        None => super::unset_gitmodules_value(&gitmodules, &state.repository.config, state.environment, &key)?,
    }
    Ok(0)
}

#[derive(Clone, Debug, Default)]
pub struct AbsorbOptions {
    pub super_prefix: Option<Vec<u8>>,
    pub paths: Vec<Vec<u8>>,
}

pub fn module_absorbgitdirs(
    state: &RepoState<'_>,
    options: &AbsorbOptions,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let modules = state.modules(&options.paths, err)?;
    for module in &modules {
        absorb_git_dir_into_superproject(
            state,
            &module.path,
            options.super_prefix.as_deref().or(state.super_prefix.as_deref()),
            err,
        )?;
    }
    Ok(0)
}

enum Resolved {
    Missing,
    NotRepo,
    Found(PathBuf),
}

fn resolve_gitdir(path: &Path) -> Resolved {
    match fs::symlink_metadata(path) {
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            return Resolved::Missing;
        }
        Err(_) => return Resolved::NotRepo,
        Ok(_) => {}
    }
    if super::is_git_directory_path(path) {
        return Resolved::Found(fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()));
    }
    match super::read_gitfile(path) {
        Some(target) => Resolved::Found(target),
        None => Resolved::NotRepo,
    }
}

pub(crate) fn absorb_git_dir_into_superproject(
    state: &RepoState<'_>,
    path: &[u8],
    super_prefix: Option<&[u8]>,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    super::validate_submodule_path(&state.work_tree, path)?;
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let dot_git = work.join(".git");
    let sub_git_dir = match resolve_gitdir(&dot_git) {
        Resolved::Missing => return Ok(()),
        Resolved::NotRepo => {
            let Some(module) = state.submodule_for_path(path)? else {
                return Err(Error::Fatal(super::bytes(&[
                    b"could not lookup name for submodule '",
                    path,
                    b"'",
                ])));
            };
            let target = super::submodule_name_to_gitdir(state.repository, &module.name)?;
            super::connect_work_tree_and_git_dir(state.repository, state.environment, &work, &target, false)?;
            target
        }
        Resolved::Found(found) => found,
    };
    let common = fs::canonicalize(&state.repository.common_dir)
        .unwrap_or_else(|_| state.repository.common_dir.clone());
    let real_sub = fs::canonicalize(&sub_git_dir).unwrap_or_else(|_| sub_git_dir.clone());
    if !real_sub.starts_with(&common) {
        relocate_single_git_dir_into_superproject(state, path, super_prefix, err)?;
    }
    let mut child_super = super_prefix.map(<[u8]>::to_vec).unwrap_or_default();
    child_super.extend_from_slice(path);
    child_super.push(b'/');
    let Some(sub) = SubRepo::open(state.environment, &state.work_tree, path, Some(child_super.clone()))? else {
        return Err(Error::Fatal(super::bytes(&[
            b"could not recurse into submodule '",
            path,
            b"'",
        ])));
    };
    let child = sub.state();
    let options = AbsorbOptions { super_prefix: Some(child_super), paths: Vec::new() };
    module_absorbgitdirs(&child, &options, err).map_err(|_| {
        Error::Fatal(super::bytes(&[
            b"could not recurse into submodule '",
            path,
            b"'",
        ]))
    })?;
    Ok(())
}

fn relocate_single_git_dir_into_superproject(
    state: &RepoState<'_>,
    path: &[u8],
    super_prefix: Option<&[u8]>,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let old_git_dir = work.join(".git");
    if super::read_gitfile(&old_git_dir).is_some() {
        return Ok(());
    }
    if old_git_dir.join("worktrees").is_dir()
        && fs::read_dir(old_git_dir.join("worktrees")).is_ok_and(|mut entries| entries.next().is_some())
    {
        return Err(Error::Fatal(super::bytes(&[
            b"relocate_gitdir for submodule '",
            path,
            b"' with more than one worktree not supported",
        ])));
    }
    let real_old = fs::canonicalize(&old_git_dir)
        .map_err(|error| Error::io("could not read", &old_git_dir, &error))?;
    let Some(module) = state.submodule_for_path(path)? else {
        return Err(Error::Fatal(super::bytes(&[
            b"could not lookup name for submodule '",
            path,
            b"'",
        ])));
    };
    let new_git_dir = super::submodule_name_to_gitdir(state.repository, &module.name)?;
    if let Some(parent) = new_git_dir.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            Error::io("could not create directory", parent, &error)
        })?;
    }
    let real_new = real_path_allow_missing(&new_git_dir);
    let mut line = b"Migrating git directory of '".to_vec();
    if let Some(prefix) = super_prefix {
        line.extend_from_slice(prefix);
    }
    line.extend_from_slice(path);
    line.extend_from_slice(b"' from\n'");
    line.extend_from_slice(real_old.as_os_str().as_bytes());
    line.extend_from_slice(b"' to\n'");
    line.extend_from_slice(real_new.as_os_str().as_bytes());
    line.extend_from_slice(b"'\n");
    err.write_all(&line).map_err(super::write_failure)?;
    if let Some(parent) = new_git_dir.parent() {
        fs::create_dir_all(parent).map_err(|error| Error::io("could not create directory", parent, &error))?;
    }
    fs::rename(&real_old, &new_git_dir).map_err(|error| Error::fatal(super::bytes(&[
        b"could not migrate git directory from '",
        real_old.as_os_str().as_bytes(),
        b"' to '",
        new_git_dir.as_os_str().as_bytes(),
        b"': ",
        crate::error::errno_text(&error).as_bytes(),
    ])))?;
    super::connect_work_tree_and_git_dir(state.repository, state.environment, &work, &new_git_dir, false)
}

fn real_path_allow_missing(path: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(path) {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => {
            if let Ok(real_parent) = fs::canonicalize(parent) {
                return real_parent.join(name);
            }
        }
        _ => {}
    }
    path.to_path_buf()
}

#[derive(Clone, Debug, Default)]
pub struct PushCheckOptions {
    pub superproject_head: Option<Vec<u8>>,
    pub remote: Option<Vec<u8>>,
    pub refspecs: Vec<Vec<u8>>,
}

pub fn module_push_check(state: &RepoState<'_>, options: &PushCheckOptions) -> Result<u8> {
    let (Some(superproject_head), Some(remote)) =
        (options.superproject_head.as_deref(), options.remote.as_deref())
    else {
        return Err(Error::Fatal(
            b"submodule--helper push-check requires at least 2 arguments".to_vec(),
        ));
    };
    check_push(
        state.repository,
        state.refs,
        superproject_head,
        remote,
        &options.refspecs,
    )?;
    Ok(0)
}

/// Whether a superproject push can propagate its remote and refspecs into this repository.
/// Upstream `submodule--helper push-check`.
pub(crate) fn check_push(
    repository: &Repository,
    refs: &Refs,
    superproject_head: &[u8],
    remote: &[u8],
    refspecs: &[Vec<u8>],
) -> Result<()> {
    let (head, detached) = match refs.read(b"HEAD")? {
        Some(Target::Symbolic(name)) => (name, false),
        Some(Target::Oid(_)) => (b"HEAD".to_vec(), true),
        _ => return Err(Error::Fatal(b"Failed to resolve HEAD as a valid ref.".to_vec())),
    };
    let configured = repository.config.entries().iter().any(|entry| {
        let Some(rest) = entry.key.strip_prefix(b"remote.") else { return false };
        rest.len() > remote.len() && rest.starts_with(remote) && rest.get(remote.len()) == Some(&b'.')
    });
    if !configured {
        return Err(Error::Fatal(super::bytes(&[b"remote '", remote, b"' not configured"])));
    }
    if refspecs.is_empty() {
        return Ok(());
    }
    let mut parsed = Refspec::new_push(repository.format.hash);
    for spec in refspecs {
        parsed.append(spec)?;
    }
    let local: Vec<Vec<u8>> = refs
        .list(b"refs/")?
        .into_iter()
        .map(|reference| reference.name)
        .filter(|name| {
            name.len() > 5
                && crate::refname::check_refname_format(&name[5..], RefNameOptions::default())
        })
        .collect();
    for item in parsed.items() {
        if item.pattern || item.matching {
            continue;
        }
        let src = item.src.as_deref().unwrap_or(b"");
        match count_refspec_match(src, &local) {
            1 => {}
            0 if src == b"HEAD" => {
                if !detached && head.as_slice() == superproject_head {
                    continue;
                }
                return Err(Error::Fatal(
                    b"HEAD does not match the named branch in the superproject".to_vec(),
                ));
            }
            _ => {
                return Err(Error::Fatal(super::bytes(&[
                    b"src refspec '",
                    src,
                    b"' must name a ref",
                ])));
            }
        }
    }
    Ok(())
}

fn count_refspec_match(pattern: &[u8], local: &[Vec<u8>]) -> usize {
    let mut strong = 0usize;
    let mut weak = 0usize;
    for name in local {
        if crate::remote::refname_match(pattern, name) == 0 {
            continue;
        }
        let is_strong = name.len() == pattern.len()
            || (name.len() > 5 && pattern.len() == name.len() - 5)
            || name.starts_with(b"refs/heads/")
            || name.starts_with(b"refs/tags/");
        if is_strong {
            strong += 1;
        } else {
            weak += 1;
        }
    }
    if strong > 0 { strong } else { weak }
}

pub fn module_create_branch(
    _state: &RepoState<'_>,
    _arguments: &[Vec<u8>],
    _out: &mut dyn std::io::Write,
    _err: &mut dyn std::io::Write,
) -> Result<u8> {
    Err(Error::unsupported("submodule--helper create-branch"))
}
