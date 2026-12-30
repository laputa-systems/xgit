//! `git submodule update`: clone and check out submodules at their index commits.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;

use crate::config::Config;
use crate::environment::Environment;
use crate::fetch;
use crate::index::Index;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{Refs, Resolution, Target};
use crate::repository::{Discovery, Repository};
use crate::{Error, Result};

use super::clone::{clone_submodule, CloneOptions};
use super::init::init_submodule;
use super::{RepoState, Submodule, SubRepo, UpdateStrategy};

#[derive(Clone, Debug)]
pub struct UpdateOptions {
    pub super_prefix: Option<Vec<u8>>,
    pub force: bool,
    pub init: bool,
    pub remote: bool,
    pub recursive: bool,
    pub nofetch: bool,
    pub update_default: UpdateStrategy,
    pub references: Vec<Vec<u8>>,
    pub ref_storage_format: Option<Vec<u8>>,
    pub object_storage_format: Option<Vec<u8>>,
    pub dissociate: bool,
    pub depth: i64,
    pub max_jobs: Option<i64>,
    pub recommend_shallow: i32,
    pub quiet: bool,
    pub progress: bool,
    pub require_init: bool,
    pub single_branch: i32,
    pub filter: Option<Vec<u8>>,
    pub paths: Vec<Vec<u8>>,
}

impl Default for UpdateOptions {
    fn default() -> Self {
        Self {
            super_prefix: None,
            force: false,
            init: false,
            remote: false,
            recursive: false,
            nofetch: false,
            update_default: UpdateStrategy::Unspecified,
            references: Vec::new(),
            ref_storage_format: None,
            object_storage_format: None,
            dissociate: false,
            depth: 0,
            max_jobs: None,
            recommend_shallow: -1,
            quiet: false,
            progress: false,
            require_init: false,
            single_branch: -1,
            filter: None,
            paths: Vec::new(),
        }
    }
}

pub fn module_update(
    state: &RepoState<'_>,
    options: &UpdateOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let mut options = options.clone();
    if options.require_init {
        options.init = true;
    }
    if options.filter.is_some() && !options.init {
        return Err(Error::Usage {
            text: super::bytes(&[
                b"usage: git submodule [--quiet] update [--init [--filter=<filter-spec>]] [--remote] \
                  [-N|--no-fetch] [-f|--force] [--checkout|--merge|--rebase] \
                  [--[no-]recommend-shallow] [--reference <repository>] [--recursive] \
                  [--[no-]single-branch] [--] [<path>...]\n",
            ]),
            requested: false,
        });
    }
    let requested_jobs = options.max_jobs;
    let mut configured_jobs = fetch_jobs_from_gitmodules(state)?;
    if let Some(entry) = state.repository.config.get("submodule.fetchjobs") {
        configured_jobs = Some(normalize_fetch_jobs(entry.small_integer()?)?);
    }
    options.max_jobs = Some(match requested_jobs {
        Some(jobs) if jobs < 0 => {
            return Err(Error::Fatal(b"'--jobs' cannot be negative".to_vec()));
        }
        Some(0) => online_cpus(),
        Some(jobs) => jobs,
        None => configured_jobs.unwrap_or(1),
    });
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
    let modules = state.modules(&options.paths, err)?;
    let warn_if_uninitialized = !options.paths.is_empty();
    if options.init {
        let list = if options.paths.is_empty() && state.config_has_key(b"submodule.active") {
            state.modules_active(modules.clone())?
        } else {
            modules.clone()
        };
        for module in &list {
            init_submodule(
                state,
                &module.path,
                options.quiet,
                options.super_prefix.as_deref().or(state.super_prefix.as_deref()),
                err,
            )?;
        }
    }
    let refreshed = super::repository_with_fresh_config(state)?;
    let refreshed_state = RepoState {
        repository: &refreshed,
        environment: state.environment,
        refs: state.refs,
        odb: state.odb,
        index: state.index,
        work_tree: state.work_tree.clone(),
        prefix: state.prefix.clone(),
        super_prefix: state.super_prefix.clone(),
    };
    let state = &refreshed_state;
    update_submodules(&state, &modules, &options, warn_if_uninitialized, out, err)
}

struct UpdateEntry {
    path: Vec<u8>,
    oid: Oid,
    just_cloned: bool,
}

fn online_cpus() -> i64 {
    std::thread::available_parallelism().map_or(1, |count| count.get() as i64)
}

fn normalize_fetch_jobs(jobs: i64) -> Result<i64> {
    if jobs < 0 {
        return Err(Error::Fatal(
            b"negative values not allowed for submodule.fetchJobs".to_vec(),
        ));
    }
    Ok(if jobs == 0 { online_cpus() } else { jobs })
}

fn fetch_jobs_from_gitmodules(state: &RepoState<'_>) -> Result<Option<i64>> {
    let Some(data) = gitmodules_config_text(state)? else { return Ok(None) };
    let (entries, error) = crate::config::parse_text(&data);
    if let Some(line) = error {
        return Err(Error::Fatal(super::bytes(&[
            b"bad config line ",
            line.to_string().as_bytes(),
            b" in file .gitmodules",
        ])));
    }
    let mut jobs = None;
    for entry in &entries {
        if entry.key != b"submodule.fetchjobs" {
            continue;
        }
        let config_entry = crate::config::Entry {
            key: entry.key.clone(),
            value: entry.value.clone(),
            scope: crate::config::Scope::Local,
            origin: crate::config::Origin::File {
                path: std::path::Path::new(".gitmodules").into(),
                line: entry.line,
            },
        };
        jobs = Some(normalize_fetch_jobs(config_entry.small_integer()?)?);
    }
    Ok(jobs)
}

/// The `.gitmodules` contents as `config_from_gitmodules` reads them: the worktree file, else
/// the index blob, else the blob in `HEAD`.
fn gitmodules_config_text(state: &RepoState<'_>) -> Result<Option<Vec<u8>>> {
    let path = state.work_tree.join(".gitmodules");
    match fs::read(&path) {
        Ok(data) => return Ok(Some(data)),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
        Err(error) => return Err(Error::io("could not read", &path, &error)),
    }
    if let Some(entry) = state.index.find(b".gitmodules", crate::index::Stage::Merged)?
        && entry.mode.object_kind() == crate::object::ObjectKind::Blob
        && let Some(object) = state.odb.read(&entry.oid)?
        && object.kind == crate::object::ObjectKind::Blob
    {
        return Ok(Some(object.data));
    }
    let Resolution::Found { oid, .. } = state.refs.resolve(b"HEAD")? else { return Ok(None) };
    let Some(commit) = state.odb.commit(&oid)? else { return Ok(None) };
    let Some(located) = crate::tree::find(state.odb, &commit.tree, b".gitmodules").map_err(Error::from)? else {
        return Ok(None);
    };
    let Some(object) = state.odb.read(&located.oid)? else { return Ok(None) };
    if object.kind != crate::object::ObjectKind::Blob {
        return Ok(None);
    }
    Ok(Some(object.data))
}

struct PendingClone {
    name: Vec<u8>,
    clone: CloneOptions,
}

fn update_submodules(
    state: &RepoState<'_>,
    modules: &[super::ModuleEntry],
    options: &UpdateOptions,
    warn_if_uninitialized: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    crate::trace::TRACE.printf(
        format!(
            "run_processes_parallel: preparing to run up to {} tasks",
            options.max_jobs.unwrap_or(1)
        )
        .as_bytes(),
    );
    let mut entries: Vec<UpdateEntry> = Vec::new();
    let mut failures: Vec<PendingClone> = Vec::new();
    for module in modules {
        let displaypath = super::display_path(
            &module.path,
            Some(&state.prefix),
            options.super_prefix.as_deref().or(state.super_prefix.as_deref()),
        );
        if module.stage != crate::index::Stage::Merged {
            let mut line = b"Skipping unmerged submodule ".to_vec();
            line.extend_from_slice(&displaypath);
            line.push(b'\n');
            let _ = err.write_all(&line);
            continue;
        }
        let Some(sub) = state.submodule_for_path(&module.path)? else {
            warn_missing(warn_if_uninitialized, &displaypath, err);
            continue;
        };
        let update_type = update_type_for(state, &sub)?;
        if matches!(options.update_default, UpdateStrategy::None)
            || (options.update_default == UpdateStrategy::Unspecified
                && update_type == UpdateStrategy::None)
        {
            let mut line = b"Skipping submodule '".to_vec();
            line.extend_from_slice(&displaypath);
            line.extend_from_slice(b"'\n");
            let _ = err.write_all(&line);
            continue;
        }
        if !state.is_active(&module.path)? {
            warn_missing(warn_if_uninitialized, &displaypath, err);
            continue;
        }
        let url = match super::config_value(&state.repository.config, &sub.name, b"url") {
            Some(url) => url.to_vec(),
            None => match sub.url.as_deref() {
                Some(url) if super::starts_with_dot_slash(url) || super::starts_with_dot_dot_slash(url) => {
                    super::resolve_relative_url(
                        state.repository,
                        state.environment,
                        state.refs,
                        url,
                        None,
                        false,
                        err,
                    )?
                }
                Some(url) => url.to_vec(),
                None => {
                    return Err(Error::Fatal(super::bytes(&[
                        b"cannot clone submodule '",
                        &sub.name,
                        b"' without a URL",
                    ])));
                }
            },
        };
        let dot_git = state.work_tree.join(OsStr::from_bytes(&module.path)).join(".git");
        let just_cloned = fs::symlink_metadata(&dot_git).is_err();
        if just_cloned {
            let mut clone = CloneOptions::new(&sub.path.clone().unwrap_or_else(|| module.path.clone()), &sub.name, &url);
            clone.quiet = options.quiet;
            clone.progress = options.progress;
            clone.require_init = options.require_init;
            clone.dissociate = options.dissociate;
            clone.ref_storage_format = options.ref_storage_format.clone();
            clone.object_storage_format = options.object_storage_format.clone();
            clone.filter = options.filter.clone();
            clone.single_branch = match options.single_branch {
                1 => Some(true),
                0 => Some(false),
                _ => None,
            };
            if options.recommend_shallow != 0 && sub.recommend_shallow == Some(true) {
                clone.depth = 1;
            } else if options.depth > 0 {
                clone.depth = options.depth;
            }
            let mut references = options.references.clone();
            for reference in &mut references {
                if !state.prefix.is_empty() && reference.first() != Some(&b'/') {
                    let mut resolved = state.prefix.clone();
                    resolved.extend_from_slice(reference);
                    *reference = resolved;
                }
            }
            clone.references = references;
            let shown = sub.path.clone().unwrap_or_else(|| module.path.clone());
            if let Err(error) = clone_submodule(state, &clone, err) {
                super::write_error_line(err, &error)?;
                let mut line = b"Failed to clone '".to_vec();
                line.extend_from_slice(&shown);
                line.extend_from_slice(b"'. Retry scheduled\n");
                let _ = err.write_all(&line);
                failures.push(PendingClone { name: shown, clone });
            }
        }
        entries.push(UpdateEntry { path: module.path.clone(), oid: module.oid, just_cloned });
    }
    for failure in &failures {
        if let Err(error) = clone_submodule(state, &failure.clone, err) {
            super::write_error_line(err, &error)?;
            let mut line = b"Failed to clone '".to_vec();
            line.extend_from_slice(&failure.name);
            line.extend_from_slice(b"' a second time, aborting\n");
            let _ = err.write_all(&line);
            return Ok(1);
        }
    }
    let mut ret: u8 = 0;
    for entry in &entries {
        match update_entry(state, entry, options, out, err) {
            Ok(()) => {}
            Err(Error::Status(code)) if code != 128 => {
                if ret == 0 {
                    ret = code;
                }
            }
            Err(Error::Status(code)) => return Ok(code),
            Err(error) => return Err(error),
        }
    }
    Ok(ret)
}

fn warn_missing(warn: bool, displaypath: &[u8], err: &mut dyn std::io::Write) {
    if !warn {
        return;
    }
    let mut line = b"Submodule path '".to_vec();
    line.extend_from_slice(displaypath);
    line.extend_from_slice(b"' not initialized\nMaybe you want to use 'update --init'?\n");
    let _ = err.write_all(&line);
}

fn update_type_for(state: &RepoState<'_>, sub: &Submodule) -> Result<UpdateStrategy> {
    if let Some(value) = super::config_value(&state.repository.config, &sub.name, b"update") {
        if let Some(strategy) = UpdateStrategy::parse(value) {
            return Ok(strategy);
        }
        return Err(Error::Fatal(super::bytes(&[
            b"Invalid update mode '",
            value,
            b"' configured for submodule path '",
            sub.path.as_deref().unwrap_or(b""),
            b"'",
        ])));
    }
    Ok(sub.update.clone())
}

fn update_entry(
    state: &RepoState<'_>,
    entry: &UpdateEntry,
    options: &UpdateOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    super::validate_submodule_path(&state.work_tree, &entry.path)?;
    ensure_core_worktree(state, &entry.path)?;
    let displaypath = super::display_path(
        &entry.path,
        Some(&state.prefix),
        options.super_prefix.as_deref().or(state.super_prefix.as_deref()),
    );
    let result = update_submodule(state, entry, &displaypath, options, out, err);
    match result {
        Ok(()) => Ok(()),
        Err(error @ Error::Status(_)) => Err(error),
        Err(error) => Err(error),
    }
}

fn ensure_core_worktree(state: &RepoState<'_>, path: &[u8]) -> Result<()> {
    let Some(sub) = open_submodule_repository(state, path)? else {
        return Err(Error::Fatal(super::bytes(&[
            b"could not get a repository handle for submodule '",
            path,
            b"'",
        ])));
    };
    let (repository, environment, refs) = sub;
    if repository.config.get("core.worktree").is_some() {
        return Ok(());
    }
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let abs = fs::canonicalize(&work).unwrap_or(work.clone());
    let gitdir = fs::canonicalize(&repository.git_dir).unwrap_or_else(|_| repository.git_dir.clone());
    let mut prefix = gitdir.as_os_str().as_bytes().to_vec();
    if !prefix.ends_with(b"/") {
        prefix.push(b'/');
    }
    let rel = crate::path::relative_path(abs.as_os_str().as_bytes(), &prefix);
    let config_path = gitdir.join("config");
    let config = Config::from_file(&environment, &config_path, crate::config::Scope::Local)?;
    super::set_config_file(&config_path, &config, &environment, b"core.worktree", &rel)?;
    let _ = refs;
    Ok(())
}

fn open_submodule_repository(
    state: &RepoState<'_>,
    path: &[u8],
) -> Result<Option<(Repository, Environment, Refs)>> {
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let env = super::submodule_env(state.environment);
    if fs::symlink_metadata(work.join(".git")).is_ok()
        && let Discovery::Found(repository) = Repository::discover(&env, &work)?
    {
        let refs = Refs::open(&repository)?;
        return Ok(Some((repository, env, refs)));
    }
    if let Some(module) = state.submodule_for_path(path)?
        && let Ok(gitdir) = super::submodule_name_to_gitdir(state.repository, &module.name)
        && super::is_git_directory_path(&gitdir)
    {
        let mut env = env;
        env.set("GIT_DIR", gitdir.as_os_str());
        if let Discovery::Found(repository) = Repository::discover(&env, &gitdir)? {
            let refs = Refs::open(&repository)?;
            return Ok(Some((repository, env, refs)));
        }
    }
    Ok(None)
}

fn determine_update_strategy(
    state: &RepoState<'_>,
    just_cloned: bool,
    path: &[u8],
    default: &UpdateStrategy,
    sub: &Submodule,
) -> Result<UpdateStrategy> {
    let mut strategy = if *default != UpdateStrategy::Unspecified {
        default.clone()
    } else if let Some(value) = super::config_value(&state.repository.config, &sub.name, b"update") {
        match UpdateStrategy::parse(value) {
            Some(strategy) => strategy,
            None => {
                return Err(Error::Fatal(super::bytes(&[
                    b"Invalid update mode '",
                    value,
                    b"' configured for submodule path '",
                    path,
                    b"'",
                ])));
            }
        }
    } else if sub.update != UpdateStrategy::Unspecified {
        sub.update.clone()
    } else {
        UpdateStrategy::Checkout
    };
    if just_cloned
        && matches!(
            strategy,
            UpdateStrategy::Merge | UpdateStrategy::Rebase | UpdateStrategy::None
        )
    {
        strategy = UpdateStrategy::Checkout;
    }
    Ok(strategy)
}

fn update_submodule(
    state: &RepoState<'_>,
    entry: &UpdateEntry,
    displaypath: &[u8],
    options: &UpdateOptions,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let Some(sub) = state.submodule_for_path(&entry.path)? else {
        return Err(Error::Fatal(b"update_submodule assumes a submodule exists".to_vec()));
    };
    let strategy = determine_update_strategy(state, entry.just_cloned, &entry.path, &options.update_default, &sub)?;
    let mut oid = entry.oid;
    let suboid = if entry.just_cloned {
        Some(Oid::null(entry.oid.kind()))
    } else {
        submodule_head(state, &entry.path)?
    };

    if options.remote {
        let remote_name = super::default_remote_for_submodule(state, &entry.path, err)?;
        let branch = remote_submodule_branch(state, &entry.path, &sub, err)?;
        let mut remote_ref = b"refs/remotes/".to_vec();
        remote_ref.extend_from_slice(&remote_name);
        remote_ref.push(b'/');
        remote_ref.extend_from_slice(&branch);
        if !options.nofetch && !fetch_in_submodule(state, &entry.path, options.depth, false, None, err) {
            return Err(Error::Fatal(super::bytes(&[
                b"Unable to fetch in submodule path '",
                &entry.path,
                b"'",
            ])));
        }
        let Some(head) = resolve_in_submodule(state, &entry.path, &remote_ref)? else {
            return Err(Error::Fatal(super::bytes(&[
                b"Unable to find ",
                &remote_ref,
                b" revision in submodule path '",
                &entry.path,
                b"'",
            ])));
        };
        oid = head;
    }
    let suboid = match suboid {
        Some(oid) => oid,
        None => {
            return Err(Error::Fatal(super::bytes(&[
                b"Unable to find current revision in submodule path '",
                displaypath,
                b"'",
            ])));
        }
    };
    if oid != suboid || options.force {
        let subforce = suboid.is_null() || options.force;
        if !options.nofetch {
            if !is_tip_reachable(state, &entry.path, &oid)? {
                if !fetch_in_submodule(state, &entry.path, options.depth, options.quiet, None, err)
                    && !options.quiet
                {
                    let mut line = b"Unable to fetch in submodule path '".to_vec();
                    line.extend_from_slice(displaypath);
                    line.extend_from_slice(b"'; trying to directly fetch ");
                    line.extend_from_slice(oid.to_string().as_bytes());
                    line.extend_from_slice(b":\n");
                    let _ = err.write_all(&line);
                }
                if !is_tip_reachable(state, &entry.path, &oid)?
                    && !fetch_in_submodule(
                        state,
                        &entry.path,
                        options.depth,
                        options.quiet,
                        Some(&oid),
                        err,
                    )
                {
                    return Err(Error::Fatal(super::bytes(&[
                        b"Fetched in submodule path '",
                        displaypath,
                        b"', but it did not contain ",
                        oid.to_string().as_bytes(),
                        b". Direct fetching of that commit failed.",
                    ])));
                }
            }
        }
        run_update_command(state, entry, displaypath, &strategy, &oid, subforce, options.quiet, out, err)?;
    }
    if options.recursive {
        let mut child_super = displaypath.to_vec();
        child_super.push(b'/');
        let Some(child_repo) = SubRepo::open(state.environment, &state.work_tree, &entry.path, Some(child_super))? else {
            return Err(Error::Fatal(super::bytes(&[
                b"Failed to recurse into submodule path '",
                displaypath,
                b"'",
            ])));
        };
        let child = child_repo.state();
        let mut child_options = options.clone();
        child_options.super_prefix = child.super_prefix.clone();
        child_options.paths = Vec::new();
        child_options.recursive = true;
        child_options.update_default = UpdateStrategy::Unspecified;
        let child_status = match module_update(&child, &child_options, out, err) {
            Ok(status) => status,
            Err(error) => {
                super::write_error_line(err, &error)?;
                128
            }
        };
        if child_status != 0 {
            super::write_fatal_line(
                err,
                &super::bytes(&[
                    b"Failed to recurse into submodule path '",
                    displaypath,
                    b"'",
                ]),
            )?;
            return Err(Error::Status(if child_status == 128 { 128 } else { child_status }));
        }
    }
    Ok(())
}

fn submodule_head(state: &RepoState<'_>, path: &[u8]) -> Result<Option<Oid>> {
    resolve_in_submodule(state, path, b"HEAD")
}

fn resolve_in_submodule(state: &RepoState<'_>, path: &[u8], name: &[u8]) -> Result<Option<Oid>> {
    let Some((repository, _environment, refs)) = open_submodule_repository(state, path)? else {
        return Ok(None);
    };
    let _ = repository;
    match refs.resolve(name)? {
        Resolution::Found { oid, .. } => Ok(Some(oid)),
        _ => Ok(None),
    }
}

fn remote_submodule_branch(
    state: &RepoState<'_>,
    _path: &[u8],
    sub: &Submodule,
    err: &mut dyn std::io::Write,
) -> Result<Vec<u8>> {
    let branch = match super::config_value(&state.repository.config, &sub.name, b"branch") {
        Some(branch) => Some(branch.to_vec()),
        None => sub.branch.clone(),
    };
    let Some(branch) = branch else { return Ok(b"HEAD".to_vec()) };
    if branch == b"." {
        let name = match state.refs.read(b"HEAD")? {
            Some(Target::Symbolic(name)) => name,
            _ => {
                return Err(Error::Fatal(super::bytes(&[
                    b"Submodule (",
                    &sub.name,
                    b") branch configured to inherit branch from superproject, but the superproject is not on any branch",
                ])));
            }
        };
        if name == b"HEAD" {
            return Err(Error::Fatal(super::bytes(&[
                b"Submodule (",
                &sub.name,
                b") branch configured to inherit branch from superproject, but the superproject is not on any branch",
            ])));
        }
        let Some(short) = name.strip_prefix(b"refs/heads/") else {
            return Err(Error::Fatal(super::bytes(&[
                b"Expecting a full ref name, got ",
                &name,
            ])));
        };
        return Ok(short.to_vec());
    }
    let _ = err;
    Ok(branch)
}

fn fetch_in_submodule(
    state: &RepoState<'_>,
    path: &[u8],
    depth: i64,
    quiet: bool,
    oid: Option<&Oid>,
    err: &mut dyn std::io::Write,
) -> bool {
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let env = super::submodule_env(state.environment);
    let Ok(Discovery::Found(repository)) = Repository::discover(&env, &work) else {
        return false;
    };
    let mut args = fetch::Args::default();
    if quiet {
        args.verbosity = -1;
    }
    if depth > 0 {
        args.depth = Some(depth.to_string().into_bytes());
    }
    let mut positionals: Vec<OsString> = Vec::new();
    if let Some(oid) = oid {
        let remote = match super::default_remote_for_submodule(state, path, err) {
            Ok(remote) => remote,
            Err(_) => return false,
        };
        positionals.push(OsString::from(OsStr::from_bytes(&remote)));
        positionals.push(OsString::from(oid.to_string()));
    }
    let argv = vec![OsString::from("fetch")];
    let mut discard = Vec::new();
    match fetch::run(&env, &repository, &work, &args, &argv, &positionals, &mut discard, err) {
        Ok(0) => true,
        Ok(_) => false,
        Err(error) => {
            let _ = discard_notice(err, &error);
            false
        }
    }
}

fn discard_notice(err: &mut dyn std::io::Write, error: &Error) -> std::io::Result<()> {
    if let Error::Fatal(message) = error {
        err.write_all(b"fatal: ")?;
        err.write_all(message)?;
        err.write_all(b"\n")?;
    }
    Ok(())
}

fn is_tip_reachable(state: &RepoState<'_>, path: &[u8], oid: &Oid) -> Result<bool> {
    let Some((repository, environment, refs)) = open_submodule_repository(state, path)? else {
        return Ok(false);
    };
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let odb = Odb::open(&repository, &environment, &work, &refs)?;
    if !odb.exists(oid).unwrap_or(false) {
        return Ok(false);
    }
    let settings = crate::reachable::Settings {
        mark_reflogs: false,
        mark_recent: None,
        exclude_promisor_objects: false,
    };
    let mut reach = crate::reachable::Reachability::new(
        &odb,
        &repository,
        &environment,
        &work,
        &refs,
        &repository.config,
        settings,
        None,
    );
    for reference in refs.list(b"refs/")? {
        reach.add_root(reference.oid, &reference.name)?;
    }
    reach.contains(oid)
}

fn run_update_command(
    state: &RepoState<'_>,
    entry: &UpdateEntry,
    displaypath: &[u8],
    strategy: &UpdateStrategy,
    oid: &Oid,
    force: bool,
    quiet: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let oid_text = oid.to_string();
    match strategy {
        UpdateStrategy::Checkout => {
            if let Err(error) = checkout_commit(state, &entry.path, &oid_text, force, quiet, err) {
                let status = match &error {
                    Error::Status(code) if *code != 0 => *code,
                    _ => 1,
                };
                super::write_fatal_line(
                    err,
                    &super::bytes(&[
                        b"Unable to checkout '",
                        oid_text.as_bytes(),
                        b"' in submodule path '",
                        displaypath,
                        b"'",
                    ]),
                )?;
                return Err(Error::Status(status));
            }
            if !quiet {
                let mut line = b"Submodule path '".to_vec();
                line.extend_from_slice(displaypath);
                line.extend_from_slice(b"': checked out '");
                line.extend_from_slice(oid_text.as_bytes());
                line.extend_from_slice(b"'\n");
                let _ = out.write_all(&line);
            }
        }
        UpdateStrategy::Command(command) => {
            let work = state.work_tree.join(OsStr::from_bytes(&entry.path));
            let env = super::submodule_env(state.environment);
            let mut script = command.clone();
            script.push(b' ');
            script.extend_from_slice(oid_text.as_bytes());
            let child = crate::run_command::ChildProcess {
                arguments: vec![OsString::from(OsStr::from_bytes(&script))],
                shell: true,
                environment: std::borrow::Cow::Owned(env),
                directory: Some(&work),
                ..crate::run_command::ChildProcess::new(state.environment, Vec::new())
            };
            let notices = crate::odb::Notices::default();
            let status = child.run(&notices);
            if status != 0 {
                super::write_fatal_line(
                    err,
                    &super::bytes(&[
                        b"Execution of '",
                        command,
                        b" ",
                        oid_text.as_bytes(),
                        b"' failed in submodule path '",
                        displaypath,
                        b"'",
                    ]),
                )?;
                return Err(Error::Status(128));
            }
            if !quiet {
                let mut line = b"Submodule path '".to_vec();
                line.extend_from_slice(displaypath);
                line.extend_from_slice(b"': '");
                line.extend_from_slice(command);
                line.push(b' ');
                line.extend_from_slice(oid_text.as_bytes());
                line.extend_from_slice(b"'\n");
                let _ = out.write_all(&line);
            }
        }
        UpdateStrategy::Merge => {
            let Some((repository, environment, refs)) = open_submodule_repository(state, &entry.path)? else {
                super::write_fatal_line(
                    err,
                    &super::bytes(&[
                        b"Unable to merge '",
                        oid_text.as_bytes(),
                        b"' in submodule path '",
                        displaypath,
                        b"'",
                    ]),
                )?;
                return Err(Error::Status(128));
            };
            let work = repository.work_tree.clone().unwrap_or_else(|| {
                state.work_tree.join(OsStr::from_bytes(&entry.path))
            });
            let odb = Odb::open(&repository, &environment, &work, &refs)?;
            let branch = crate::merge_cmd::current_branch(&refs)?;
            let settings = crate::merge_cmd::Settings::load(&repository.config, branch.as_deref())?;
            let mut merge_options = crate::merge_cmd::Options::default();
            merge_options.apply_settings(&settings);
            if quiet {
                merge_options.verbosity -= 1;
            }
            merge_options.finalize(&settings, &environment)?;
            let arguments = vec![oid_text.as_bytes().to_vec()];
            let result = crate::merge_cmd::run(
                &repository,
                &environment,
                &work,
                &refs,
                &odb,
                merge_options,
                settings,
                &arguments,
                out,
                err,
            );
            let _ = odb.notices().write_to(err);
            let status = match result {
                Ok(status) => status,
                Err(error) => {
                    super::write_error_line(err, &error)?;
                    1
                }
            };
            if status != 0 {
                super::write_fatal_line(
                    err,
                    &super::bytes(&[
                        b"Unable to merge '",
                        oid_text.as_bytes(),
                        b"' in submodule path '",
                        displaypath,
                        b"'",
                    ]),
                )?;
                return Err(Error::Status(128));
            }
            if !quiet {
                let mut line = b"Submodule path '".to_vec();
                line.extend_from_slice(displaypath);
                line.extend_from_slice(b"': merged in '");
                line.extend_from_slice(oid_text.as_bytes());
                line.extend_from_slice(b"'\n");
                let _ = out.write_all(&line);
            }
        }
        UpdateStrategy::Rebase => {
            let Some((repository, environment, refs)) = open_submodule_repository(state, &entry.path)? else {
                super::write_fatal_line(
                    err,
                    &super::bytes(&[
                        b"Unable to rebase '",
                        oid_text.as_bytes(),
                        b"' in submodule path '",
                        displaypath,
                        b"'",
                    ]),
                )?;
                return Err(Error::Status(128));
            };
            let work = repository.work_tree.clone().unwrap_or_else(|| {
                state.work_tree.join(OsStr::from_bytes(&entry.path))
            });
            let odb = Odb::open(&repository, &environment, &work, &refs)?;
            let notices = crate::odb::Notices::default();
            let mut options = crate::rebase::Options::load_config(&repository.config, &notices)?;
            if quiet {
                options.flags &=
                    !(crate::rebase::NO_QUIET | crate::rebase::VERBOSE | crate::rebase::DIFFSTAT);
            }
            let mut strategies = RebaseStrategies;
            let arguments = vec![oid_text.as_bytes().to_vec()];
            let _chdir = super::WorkingDirectory::enter(&work)?;
            let result = crate::rebase::run(
                &repository,
                &environment,
                &odb,
                &refs,
                &work,
                &mut options,
                &arguments,
                &mut strategies,
                out,
                err,
            );
            let _ = odb.notices().write_to(err);
            let status = match result {
                Ok(status) => status,
                Err(error) => {
                    super::write_error_line(err, &error)?;
                    1
                }
            };
            if status != 0 {
                super::write_fatal_line(
                    err,
                    &super::bytes(&[
                        b"Unable to rebase '",
                        oid_text.as_bytes(),
                        b"' in submodule path '",
                        displaypath,
                        b"'",
                    ]),
                )?;
                return Err(Error::Status(128));
            }
            if !quiet {
                let mut line = b"Submodule path '".to_vec();
                line.extend_from_slice(displaypath);
                line.extend_from_slice(b"': rebased into '");
                line.extend_from_slice(oid_text.as_bytes());
                line.extend_from_slice(b"'\n");
                let _ = out.write_all(&line);
            }
        }
        UpdateStrategy::Unspecified | UpdateStrategy::None => {}
    }
    Ok(())
}

struct RebaseStrategies;

impl crate::sequencer::Strategies for RebaseStrategies {
    fn run(
        &mut self,
        strategy: &[u8],
        _arguments: &[Vec<u8>],
        _out: &mut dyn std::io::Write,
        _err: &mut dyn std::io::Write,
    ) -> Result<u8> {
        Err(Error::unsupported(format!(
            "merge strategy '{}'",
            String::from_utf8_lossy(strategy)
        )))
    }
}

fn checkout_commit(
    state: &RepoState<'_>,
    path: &[u8],
    oid_text: &str,
    force: bool,
    quiet: bool,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let work = state.work_tree.join(OsStr::from_bytes(path));
    let env = super::submodule_env(state.environment);
    let repository = match Repository::discover(&env, &work)? {
        Discovery::Found(repository) => repository,
        Discovery::NotFound(_) => return Err(Error::Status(1)),
    };
    let work_tree = repository.work_tree.clone().unwrap_or_else(|| work.clone());
    let workspace = crate::reffilter::Workspace::open(&repository, &env, &work_tree)?;
    let index_path = Index::path(&repository, &env, &work_tree);
    let mut options = crate::checkout::Options::checkout();
    options.force = force;
    options.quiet = true;
    let _ = quiet;
    let arguments = vec![OsString::from(oid_text)];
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
    if status == 0 { Ok(()) } else { Err(Error::Status(status)) }
}
