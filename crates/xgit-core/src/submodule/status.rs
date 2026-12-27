//! `git submodule status` and the status helpers.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::describe::{self, Describe, Options as DescribeOptions};
use crate::object_name::ObjectNames;
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::{Error, Result};

use super::{RepoState, SubRepo};

#[derive(Clone, Debug, Default)]
pub struct StatusOptions {
    pub quiet: bool,
    pub cached: bool,
    pub recursive: bool,
    pub paths: Vec<Vec<u8>>,
}

pub fn module_status(
    state: &RepoState<'_>,
    options: &StatusOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let modules = state.modules(&options.paths, err)?;
    for module in &modules {
        status_submodule(state, &module.path, &module.oid, module.stage, options, out, err)?;
    }
    Ok(0)
}

fn status_submodule(
    state: &RepoState<'_>,
    path: &[u8],
    ce_oid: &crate::oid::Oid,
    stage: crate::index::Stage,
    options: &StatusOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    super::validate_submodule_path(&state.work_tree, path)?;
    let Some(_module) = state.submodule_for_path(path)? else {
        return Err(Error::Fatal(super::bytes(&[
            b"no submodule mapping found in .gitmodules for path '",
            path,
            b"'",
        ])));
    };
    let displaypath = state.display(path);
    if stage != crate::index::Stage::Merged {
        print_status(options.quiet, b'U', &crate::oid::Oid::null(ce_oid.kind()), &displaypath, None, out)?;
        return Ok(());
    }
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let dot_git = work.join(".git");
    let git_dir = super::read_gitfile(&dot_git).unwrap_or_else(|| dot_git.clone());
    if !state.is_active(path)? || !super::is_git_directory_path(&git_dir) {
        print_status(options.quiet, b'-', ce_oid, &displaypath, None, out)?;
        return Ok(());
    }
    let head = submodule_head(state.environment, &work, path)?;
    let modified = head.as_ref() != Some(ce_oid);
    if !modified {
        let name = rev_name(state, &work, ce_oid)?;
        print_status(options.quiet, b' ', ce_oid, &displaypath, name.as_deref(), out)?;
    } else if !options.cached {
        let Some(head) = head else {
            return Err(Error::Fatal(super::bytes(&[
                b"could not resolve HEAD ref inside the submodule '",
                path,
                b"'",
            ])));
        };
        let name = rev_name(state, &work, &head)?;
        print_status(options.quiet, b'+', &head, &displaypath, name.as_deref(), out)?;
    } else {
        let name = rev_name(state, &work, ce_oid)?;
        print_status(options.quiet, b'+', ce_oid, &displaypath, name.as_deref(), out)?;
    }
    if options.recursive {
        let mut super_prefix = displaypath.clone();
        super_prefix.push(b'/');
        let Some(sub) = SubRepo::open(state.environment, &state.work_tree, path, Some(super_prefix))? else {
            return Err(Error::Fatal(super::bytes(&[
                b"failed to recurse into submodule '",
                path,
                b"'",
            ])));
        };
        let child = sub.state();
        let child_options = StatusOptions {
            quiet: options.quiet,
            cached: options.cached,
            recursive: true,
            paths: Vec::new(),
        };
        module_status(&child, &child_options, out, err).map_err(|error| match error {
            Error::Status(_) => Error::Fatal(super::bytes(&[
                b"failed to recurse into submodule '",
                path,
                b"'",
            ])),
            other => other,
        })?;
    }
    Ok(())
}

pub fn submodule_head(
    environment: &crate::environment::Environment,
    work: &Path,
    path: &[u8],
) -> Result<Option<crate::oid::Oid>> {
    let env = super::submodule_env(environment);
    let repository = match crate::repository::Repository::discover(&env, work)? {
        crate::repository::Discovery::Found(repository) => repository,
        crate::repository::Discovery::NotFound(_) => return Ok(None),
    };
    let refs = Refs::open(&repository)?;
    match refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } => Ok(Some(oid)),
        _ => {
            let _ = path;
            Ok(None)
        }
    }
}

fn print_status(
    quiet: bool,
    state: u8,
    oid: &crate::oid::Oid,
    displaypath: &[u8],
    name: Option<&[u8]>,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    if quiet {
        return Ok(());
    }
    let mut line = vec![state];
    line.extend_from_slice(oid.to_string().as_bytes());
    line.push(b' ');
    line.extend_from_slice(displaypath);
    if matches!(state, b' ' | b'+')
        && let Some(name) = name
    {
        line.extend_from_slice(b" (");
        line.extend_from_slice(name);
        line.push(b')');
    }
    super::write_line(out, &line)
}

fn describe_options(tags: bool, all: bool, always: bool) -> DescribeOptions {
    DescribeOptions {
        debug: false,
        all,
        tags,
        long_format: false,
        first_parent: false,
        abbrev: -1,
        max_candidates: 10,
        patterns: Vec::new(),
        exclude_patterns: Vec::new(),
        always,
    }
}

fn rev_name(state: &RepoState<'_>, work: &Path, oid: &crate::oid::Oid) -> Result<Option<Vec<u8>>> {
    let env = super::submodule_env(state.environment);
    let repository = match crate::repository::Repository::discover(&env, work)? {
        crate::repository::Discovery::Found(repository) => repository,
        crate::repository::Discovery::NotFound(_) => return Ok(None),
    };
    let refs = Refs::open(&repository)?;
    let odb = crate::odb::Odb::open(&repository, &env, work, &refs)?;
    let names = ObjectNames::new(&repository, &env, work, &refs, &odb);
    let argument = oid.to_string().into_bytes();
    if let Some(name) = try_describe(&repository, &env, work, &refs, &odb, &names, &argument, describe_options(false, false, false))? {
        return Ok(Some(name));
    }
    if let Some(name) = try_describe(&repository, &env, work, &refs, &odb, &names, &argument, describe_options(true, false, false))? {
        return Ok(Some(name));
    }
    if let Some(name) = try_contains(&repository, &env, work, &refs, &odb, &names, &argument)? {
        return Ok(Some(name));
    }
    try_describe(&repository, &env, work, &refs, &odb, &names, &argument, describe_options(false, true, true))
}

#[allow(clippy::too_many_arguments)]
fn try_describe(
    repository: &Repository,
    environment: &crate::environment::Environment,
    work: &Path,
    refs: &Refs,
    odb: &crate::odb::Odb,
    names: &ObjectNames<'_>,
    argument: &[u8],
    options: DescribeOptions,
) -> Result<Option<Vec<u8>>> {
    let mut describe = match Describe::new(repository, environment, work, refs, odb, names, &options) {
        Ok(describe) => describe,
        Err(_) => return Ok(None),
    };
    match describe.describe_one(argument, None) {
        Ok(mut text) => {
            while text.last() == Some(&b'\n') {
                text.pop();
            }
            Ok(Some(text))
        }
        Err(_) => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
fn try_contains(
    repository: &Repository,
    environment: &crate::environment::Environment,
    work: &Path,
    refs: &Refs,
    odb: &crate::odb::Odb,
    names: &ObjectNames<'_>,
    argument: &[u8],
) -> Result<Option<Vec<u8>>> {
    let options = describe_options(false, false, false);
    let mut args = Vec::new();
    args.push(OsString::from(OsStr::from_bytes(argument)));
    let mut out = Vec::new();
    let status = match describe::describe_contains(
        repository,
        environment,
        work,
        refs,
        odb,
        names,
        &options,
        &args,
        &mut out,
    ) {
        Ok(status) => status,
        Err(_) => return Ok(None),
    };
    if status != 0 || out.is_empty() {
        return Ok(None);
    }
    while out.last() == Some(&b'\n') {
        out.pop();
    }
    Ok(Some(out))
}
