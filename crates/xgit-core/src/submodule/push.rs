//! Pushing changed submodules before their superproject. Ported from upstream `submodule.c`
//! and the push-side transport loops in `transport.c`.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::message;
use crate::index::Index;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{Refs, Resolution, Target};
use crate::repository::Repository;
use crate::{Error, Result};

use super::{WorkingDirectory, open_submodule_repository, submodule_env};

struct OpenedSubmodule {
    repository: Repository,
    environment: Environment,
    refs: Refs,
    odb: Odb,
    directory: PathBuf,
}

fn peel_commit(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
    Ok(odb
        .read_peeled(oid, ObjectKind::Commit)
        .map_err(Error::from)?
        .map(|(oid, _)| oid))
}

fn reachable_commits(odb: &Odb, roots: &[Oid]) -> Result<HashSet<Oid>> {
    let mut reachable = HashSet::new();
    let mut stack = Vec::new();
    for root in roots {
        if let Some(oid) = peel_commit(odb, root)? {
            stack.push(oid);
        }
    }
    while let Some(oid) = stack.pop() {
        if !reachable.insert(oid) {
            continue;
        }
        if let Some(headers) = odb.commit(&oid).map_err(Error::from)? {
            stack.extend(headers.parents);
        }
    }
    Ok(reachable)
}

fn open_submodule(
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    path: &[u8],
) -> Result<Option<OpenedSubmodule>> {
    let Some(work_tree) = repository.work_tree.as_deref() else { return Ok(None) };
    super::validate_submodule_path(work_tree, path)?;
    let index_path = Index::path(repository, environment, directory);
    let index = Index::read(&index_path, odb.hash(), odb.notices())?;
    let gitdir = match super::submodule_from_path(repository, odb, refs, &index, path)? {
        Some(module) => super::submodule_name_to_gitdir(repository, &module.name).ok(),
        None => None,
    };
    let Some(sub) = open_submodule_repository(environment, Some(work_tree), path, gitdir.as_deref())?
    else {
        return Ok(None);
    };
    let sub_environment = submodule_env(environment);
    let sub_directory = sub.work_tree.clone().unwrap_or_else(|| sub.git_dir.clone());
    let sub_refs = Refs::open(&sub)?;
    let sub_odb = Odb::open(&sub, &sub_environment, &sub_directory, &sub_refs)?;
    Ok(Some(OpenedSubmodule {
        repository: sub,
        environment: sub_environment,
        refs: sub_refs,
        odb: sub_odb,
        directory: sub_directory,
    }))
}

fn submodule_has_commits(
    sub: &OpenedSubmodule,
    path: &[u8],
    commits: &[Oid],
) -> Result<bool> {
    for oid in commits {
        match sub.odb.info(oid).map_err(Error::from)? {
            Some(info) if info.kind == ObjectKind::Commit => {}
            Some(info) => {
                return Err(Error::fatal(message([
                    &"submodule entry '" as _,
                    &path as _,
                    &"' (" as _,
                    &oid.to_string().as_bytes() as _,
                    &") is a " as _,
                    &info.kind.name().as_bytes() as _,
                    &", not a commit" as _,
                ])));
            }
            None => return Ok(false),
        }
    }
    let mut roots: Vec<Oid> = sub.refs.list(b"refs/")?.into_iter().map(|reference| reference.oid).collect();
    if let Resolution::Found { oid, .. } = sub.refs.resolve(b"HEAD")? {
        roots.push(oid);
    }
    let reachable = reachable_commits(&sub.odb, &roots)?;
    Ok(commits.iter().all(|oid| reachable.contains(oid)))
}

fn submodule_needs_pushing(
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    path: &[u8],
    commits: &[Oid],
) -> Result<bool> {
    let Some(sub) = open_submodule(environment, repository, refs, odb, directory, path)? else {
        return Ok(false);
    };
    if !submodule_has_commits(&sub, path, commits)? {
        return Ok(false);
    }
    let remote_refs = sub.refs.list(b"refs/remotes/")?;
    if remote_refs.is_empty() {
        return Ok(false);
    }
    let roots: Vec<Oid> = remote_refs.into_iter().map(|reference| reference.oid).collect();
    let reachable = reachable_commits(&sub.odb, &roots)?;
    Ok(commits.iter().any(|oid| !reachable.contains(oid)))
}

fn changed_gitlinks(
    refs: &Refs,
    odb: &Odb,
    commits: &[Oid],
    remote_name: &[u8],
) -> Result<BTreeMap<Vec<u8>, Vec<Oid>>> {
    let mut excluded_roots = Vec::new();
    if !remote_name.is_empty() {
        let mut prefix = b"refs/remotes/".to_vec();
        prefix.extend_from_slice(remote_name);
        prefix.push(b'/');
        for reference in refs.list(&prefix)? {
            excluded_roots.push(reference.oid);
        }
    }
    let excluded = reachable_commits(odb, &excluded_roots)?;
    let mut stack = Vec::new();
    for commit in commits {
        if let Some(oid) = peel_commit(odb, commit)? {
            stack.push(oid);
        }
    }
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut changed: BTreeMap<Vec<u8>, Vec<Oid>> = BTreeMap::new();
    let add = |path: &[u8], oid: Oid, changed: &mut BTreeMap<Vec<u8>, Vec<Oid>>| {
        let list = changed.entry(path.to_vec()).or_default();
        if !list.contains(&oid) {
            list.push(oid);
        }
    };
    while let Some(oid) = stack.pop() {
        if excluded.contains(&oid) || !seen.insert(oid) {
            continue;
        }
        let Some(headers) = odb.commit(&oid).map_err(Error::from)? else { continue };
        let current = crate::fetch::gitlinks_of_commit(odb, &oid)?;
        if headers.parents.is_empty() {
            for (path, new_oid) in &current {
                add(path, *new_oid, &mut changed);
            }
        } else {
            for parent in &headers.parents {
                let parent_links = crate::fetch::gitlinks_of_commit(odb, parent)?;
                for (path, new_oid) in &current {
                    if parent_links.get(path) != Some(new_oid) {
                        add(path, *new_oid, &mut changed);
                    }
                }
            }
        }
        stack.extend(headers.parents);
    }
    Ok(changed)
}

/// Submodule paths among `commits` whose changed commits no remote ref in the submodule has.
#[allow(clippy::too_many_arguments)]
pub(crate) fn find_unpushed_submodules(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    commits: &[Oid],
    remote_name: &[u8],
) -> Result<Vec<Vec<u8>>> {
    if repository.work_tree.is_none() {
        return Ok(Vec::new());
    }
    let changed = changed_gitlinks(refs, odb, commits, remote_name)?;
    let mut needs_pushing = Vec::new();
    for (path, new_commits) in changed {
        if submodule_needs_pushing(
            environment,
            repository,
            refs,
            odb,
            directory,
            &path,
            &new_commits,
        )? {
            needs_pushing.push(path);
        }
    }
    Ok(needs_pushing)
}

/// What pushing changed submodules needs from the superproject push.
pub(crate) struct PushUnpushedOptions<'a> {
    pub environment: &'a Environment,
    pub repository: &'a Repository,
    pub directory: &'a Path,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub commits: &'a [Oid],
    pub remote_name: &'a [u8],
    pub remote_configured: bool,
    pub refspecs: &'a [Vec<u8>],
    pub push_options: &'a [Vec<u8>],
    pub dry_run: bool,
}

/// Pushes every unpushed submodule before its superproject; `false` when one failed.
pub(crate) fn push_unpushed_submodules(
    options: &PushUnpushedOptions<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool> {
    let needs_pushing = find_unpushed_submodules(
        options.environment,
        options.repository,
        options.directory,
        options.refs,
        options.odb,
        options.commits,
        options.remote_name,
    )?;
    if needs_pushing.is_empty() {
        return Ok(true);
    }
    let Some(work_tree) = options.repository.work_tree.as_deref() else { return Ok(true) };
    if options.remote_configured {
        let superproject_head = match options.refs.read(b"HEAD")? {
            Some(Target::Symbolic(name)) => name,
            Some(Target::Oid(_)) => b"HEAD".to_vec(),
            _ => return Err(Error::fatal("Failed to resolve HEAD as a valid ref.")),
        };
        for path in &needs_pushing {
            super::validate_submodule_path(work_tree, path)?;
            let Some(sub) = open_submodule(
                options.environment,
                options.repository,
                options.refs,
                options.odb,
                options.directory,
                path,
            )?
            else {
                continue;
            };
            if let Err(error) = super::misc::check_push(
                &sub.repository,
                &sub.refs,
                &superproject_head,
                options.remote_name,
                options.refspecs,
            ) {
                let (prefix, text): (&[u8], &[u8]) = match &error {
                    Error::Fatal(text) => (b"fatal: ", text),
                    Error::Failed { message, .. } => (b"error: ", message),
                    Error::Unsupported(what) => (b"xgit: unsupported: ", what),
                    _ => return Err(error),
                };
                let _ = err.write_all(prefix);
                let _ = err.write_all(&crate::ctype::without_controls(text));
                let _ = err.write_all(b"\n");
                return Err(Error::fatal(message([
                    &"process for submodule '" as _,
                    &path.as_slice() as _,
                    &"' failed" as _,
                ])));
            }
        }
    }
    for path in needs_pushing {
        super::validate_submodule_path(work_tree, &path)?;
        let mut line = b"Pushing submodule '".to_vec();
        line.extend_from_slice(&path);
        line.extend_from_slice(b"'\n");
        let _ = err.write_all(&line);
        let Some(sub) = open_submodule(
            options.environment,
            options.repository,
            options.refs,
            options.odb,
            options.directory,
            &path,
        )?
        else {
            continue;
        };
        if sub.refs.list(b"refs/remotes/")?.is_empty() {
            continue;
        }
        let mut child_args = crate::push::Args::default();
        child_args.recurse_only_is_on_demand = true;
        child_args.dry_run = options.dry_run;
        child_args.push_options = options.push_options.to_vec();
        let mut positionals = Vec::new();
        if options.remote_configured {
            positionals.push(options.remote_name.to_vec());
            positionals.extend(options.refspecs.iter().cloned());
        }
        let status = {
            let _chdir = WorkingDirectory::enter(&sub.directory)?;
            crate::push::run(
                &sub.environment,
                &sub.repository,
                &sub.directory,
                &child_args,
                &positionals,
                out,
                err,
            )?
        };
        if status != 0 {
            let mut line = b"Unable to push submodule '".to_vec();
            line.extend_from_slice(&path);
            line.extend_from_slice(b"'\n");
            let _ = err.write_all(&line);
            return Ok(false);
        }
    }
    Ok(true)
}

/// Reports submodule paths with commits missing on every remote, as upstream does before dying.
pub(crate) fn write_unpushed_submodules_error(needs_pushing: &[Vec<u8>], err: &mut dyn Write) -> Result<()> {
    err.write_all(
        b"The following submodule paths contain changes that can\nnot be found on any remote:\n",
    )
    .map_err(|error| Error::fatal(format!("write failure: {error}")))?;
    for path in needs_pushing {
        err.write_all(b"  ").map_err(|error| Error::fatal(format!("write failure: {error}")))?;
        err.write_all(path).map_err(|error| Error::fatal(format!("write failure: {error}")))?;
        err.write_all(b"\n").map_err(|error| Error::fatal(format!("write failure: {error}")))?;
    }
    err.write_all(
        b"\nPlease try\n\n\tgit push --recurse-submodules=on-demand\n\nor cd to the path and use\n\n\tgit push\n\nto push them to a remote.\n\n",
    )
    .map_err(|error| Error::fatal(format!("write failure: {error}")))?;
    Ok(())
}
