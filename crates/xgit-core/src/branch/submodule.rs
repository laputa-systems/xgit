//! Creating branches across submodules. Ported from upstream `create_branches_recursively`
//! in `branch.c`, `submodules_of_tree` in `submodule-config.c` and `repo_submodule_init`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use crate::advice::{Advice, Topic};
use crate::config::Config;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::reffilter::Workspace;
use crate::repository::{Discovery, Repository};
use crate::tree::{self, Mode};
use crate::{Error, Result};


use super::diag::{advise_plain, fatal_line};
use super::ops::{create_branch, dwim_branch_start};
use super::tracking::{split_key, Model, Track};
use super::upstream::setup_tracking;
use super::Settings;

#[derive(Clone, Debug)]
struct SubmoduleConfig {
    name: Vec<u8>,
    path: Vec<u8>,
}

struct TreeSubmodule {
    name: Vec<u8>,
    path: Vec<u8>,
    oid: Oid,
}

fn load_modules(workspace: &Workspace<'_>, root: Oid) -> Result<Vec<SubmoduleConfig>> {
    let Some(located) = tree::find(workspace.odb(), &root, b".gitmodules").map_err(Error::from)? else {
        return Ok(Vec::new());
    };
    let Some(object) = workspace.odb().read(&located.oid).map_err(Error::from)? else {
        return Ok(Vec::new());
    };
    if object.kind != ObjectKind::Blob {
        return Ok(Vec::new());
    }
    let (entries, _) = crate::config::parse_text(&object.data);
    let mut modules: Vec<SubmoduleConfig> = Vec::new();
    for entry in entries {
        let Some((Some(name), subkey)) = split_key(&entry.key, b"submodule") else { continue };
        if !subkey.eq_ignore_ascii_case(b"path") {
            continue;
        }
        let Some(value) = entry.value else { continue };
        match modules.iter_mut().find(|module| module.name == name) {
            Some(module) => module.path = value,
            None => modules.push(SubmoduleConfig { name: name.to_vec(), path: value }),
        }
    }
    Ok(modules)
}

fn config_flag(config: &Config, section: &[u8], name: &[u8], key: &[u8]) -> Result<Option<bool>> {
    for entry in config.entries().iter().rev() {
        let Some((Some(sub), suffix)) = split_key(&entry.key, section) else { continue };
        if sub == name && suffix.eq_ignore_ascii_case(key) {
            return entry.flag().map(Some);
        }
    }
    Ok(None)
}

fn config_strings(config: &Config, section: &[u8], key: &[u8]) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    for entry in config.entries() {
        let Some((None, suffix)) = split_key(&entry.key, section) else { continue };
        if suffix.eq_ignore_ascii_case(key)
            && let Some(value) = &entry.value
        {
            found.push(value.clone());
        }
    }
    found
}

fn config_has_string(config: &Config, section: &[u8], name: &[u8], key: &[u8]) -> bool {
    config.entries().iter().any(|entry| {
        matches!(split_key(&entry.key, section), Some((Some(sub), suffix)) if sub == name && suffix.eq_ignore_ascii_case(key))
            && entry.value.is_some()
    })
}

fn pathspec_matches(pattern: &[u8], path: &[u8]) -> bool {
    if pattern.is_empty() || pattern == b"." || pattern == b":" {
        return true;
    }
    let flags = crate::wildmatch::Flags { pathname: true, ignore_case: false };
    crate::wildmatch::matches(pattern, path, flags)
        || (pattern.ends_with(b"/") && path.starts_with(pattern))
}

fn is_active(config: &Config, module: &SubmoduleConfig, path: &[u8]) -> Result<bool> {
    if let Some(flag) = config_flag(config, b"submodule", &module.name, b"active")? {
        return Ok(flag);
    }
    let active = config_strings(config, b"submodule", b"active");
    if !active.is_empty() {
        return Ok(active.iter().any(|pattern| pathspec_matches(pattern, path)));
    }
    Ok(config_has_string(config, b"submodule", &module.name, b"url"))
}

fn walk_tree(
    workspace: &Workspace<'_>,
    treeish: Oid,
    prefix: &[u8],
    modules: &[SubmoduleConfig],
    out: &mut Vec<TreeSubmodule>,
) -> Result<()> {
    let Some((_, object)) = workspace
        .odb()
        .read_peeled(&treeish, ObjectKind::Tree)
        .map_err(Error::from)?
    else {
        return Ok(());
    };
    let hash = workspace.repository.format.hash;
    for entry in tree::entries(&object.data, hash) {
        let entry = entry?;
        let path = if prefix.is_empty() {
            entry.name.to_vec()
        } else {
            [prefix, b"/", entry.name].concat()
        };
        if entry.mode == Mode::GITLINK {
            let Some(module) = modules.iter().find(|module| module.path == path) else { continue };
            if is_active(&workspace.repository.config, module, &path)? {
                out.push(TreeSubmodule { name: module.name.clone(), path, oid: entry.oid });
            }
        } else if entry.mode.is_directory() {
            walk_tree(workspace, entry.oid, &path, modules, out)?;
        }
    }
    Ok(())
}

fn discover_submodule(
    environment: &crate::environment::Environment,
    superproject: &Repository,
    module: &TreeSubmodule,
) -> Option<Repository> {
    let mut env = environment.clone();
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY"] {
        env.remove(name);
    }
    if let Some(root) = &superproject.work_tree {
        let dir = root.join(OsStr::from_bytes(&module.path));
        if dir.join(".git").exists()
            && let Ok(Discovery::Found(repository)) = Repository::discover(&env, &dir)
        {
            return Some(repository);
        }
    }
    let gitdir = superproject
        .common_dir
        .join("modules")
        .join(OsStr::from_bytes(&module.name));
    if !gitdir.is_dir() {
        return None;
    }
    let mut inner = environment.clone();
    for name in ["GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY"] {
        inner.remove(name);
    }
    inner.set("GIT_DIR", gitdir.as_os_str());
    inner.set("GIT_IMPLICIT_WORK_TREE", "false");
    let base = superproject.work_tree.clone().unwrap_or_else(|| PathBuf::from("/"));
    match Repository::discover(&inner, &base) {
        Ok(Discovery::Found(repository)) => Some(repository),
        _ => None,
    }
}

fn prefixed_lines(writer: &mut dyn std::io::Write, name: &[u8], bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let text = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    for line in text.split(|&byte| byte == b'\n') {
        let out = super::cat!["submodule '", name, "': ", line, "\n"];
        let _ = writer.write_all(&out);
    }
}

fn error_lines(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) => super::cat!["fatal: ", text, "\n"],
        Error::Failed { message, .. } => super::cat!["error: ", message, "\n"],
        Error::Unsupported(what) => super::cat!["xgit: unsupported: ", what, "\n"],
        Error::Usage { text, requested: false } => text.clone(),
        _ => Vec::new(),
    }
}

#[allow(clippy::too_many_arguments)]
fn create_submodule_branch(
    environment: &crate::environment::Environment,
    repository: &Repository,
    entry: &TreeSubmodule,
    name: &[u8],
    tracking_name: &[u8],
    force: bool,
    reflog: bool,
    quiet: bool,
    track: Track,
    dry_run: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let settings = Settings::load(&repository.config)?;
    let child_track = match track {
        Track::Never => Track::Never,
        Track::Always | Track::Explicit => Track::Explicit,
        Track::Inherit => Track::Inherit,
        Track::Override => return Err(Error::unsupported("branch tracking override in a submodule")),
        Track::Remote | Track::Simple => settings.track,
    };
    let directory = repository
        .work_tree
        .clone()
        .unwrap_or_else(|| repository.common_dir.clone());
    let workspace = Workspace::open(repository, environment, &directory)?;
    let mut child_out = Vec::new();
    let mut child_err = Vec::new();
    if !quiet && !dry_run {
        child_out.extend_from_slice(&super::cat!["creating branch '", name, "'\n"]);
    }
    let start = entry.oid.to_string();
    let result = create_branches_recursively(
        &workspace,
        name,
        start.as_bytes(),
        Some(tracking_name),
        force,
        reflog,
        quiet,
        child_track,
        settings.auto_rebase,
        dry_run,
        &mut child_out,
        &mut child_err,
    );
    match result {
        Ok(_) => {
            let mut all = child_out;
            all.extend_from_slice(&child_err);
            prefixed_lines(out, &entry.name, &all);
            Ok(())
        }
        Err(error) => {
            if child_err.is_empty() {
                child_err.extend_from_slice(&error_lines(&error));
            }
            let mut all = child_out;
            all.extend_from_slice(&child_err);
            prefixed_lines(err, &entry.name, &all);
            Err(Error::Status(1))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn create_branches_recursively(
    workspace: &Workspace<'_>,
    name: &[u8],
    start_committish: &[u8],
    tracking_name: Option<&[u8]>,
    force: bool,
    reflog: bool,
    quiet: bool,
    track: Track,
    auto_rebase: super::AutoRebase,
    dry_run: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let model = Model::load(workspace.repository, workspace.refs())?;
    let start = dwim_branch_start(workspace, &model, start_committish, false, err)?;
    let tracking = match tracking_name {
        Some(tracking) => Some(tracking.to_vec()),
        None => start.real_ref.clone(),
    };
    let modules = load_modules(workspace, start.oid)?;
    let mut tree_entries = Vec::new();
    walk_tree(workspace, start.oid, b"", &modules, &mut tree_entries)?;
    let mut submodules = Vec::new();
    for entry in tree_entries {
        let Some(repository) = discover_submodule(workspace.environment, workspace.repository, &entry) else {
            let text = super::cat!["submodule '", &entry.name, "': unable to find submodule"];
            fatal_line(err, &text);
            let advice = super::cat![
                "You may try updating the submodules using 'git checkout --no-recurse-submodules ",
                start_committish,
                " && git submodule update --init'"
            ];
            let loaded = Advice::load(workspace.environment, &workspace.repository.config)?;
            if loaded.is_enabled(Topic::SubmodulesNotUpdated) {
                advise_plain(err, &advice);
            }
            return Err(Error::Status(128));
        };
        submodules.push((entry, repository));
    }
    let tracking_bytes = tracking.clone().unwrap_or_default();
    for (entry, repository) in &submodules {
        if create_submodule_branch(
            workspace.environment,
            repository,
            entry,
            name,
            &tracking_bytes,
            force,
            reflog,
            quiet,
            track,
            true,
            out,
            err,
        )
        .is_err()
        {
            return Err(Error::Fatal(super::cat![
                "submodule '",
                &entry.name,
                "': cannot create branch '",
                name,
                "'"
            ]));
        }
    }
    create_branch(
        workspace,
        name,
        start_committish,
        force,
        reflog,
        quiet,
        Track::Never,
        auto_rebase,
        dry_run,
        out,
        err,
    )?;
    if dry_run {
        return Ok(0);
    }
    if let Some(tracking) = &tracking
        && track != Track::Never
    {
        setup_tracking(
            workspace,
            &model,
            name,
            tracking,
            track,
            quiet,
            auto_rebase,
            out,
            err,
        )?;
    }
    for (entry, repository) in &submodules {
        if create_submodule_branch(
            workspace.environment,
            repository,
            entry,
            name,
            &tracking_bytes,
            force,
            reflog,
            quiet,
            track,
            false,
            out,
            err,
        )
        .is_err()
        {
            return Err(Error::Fatal(super::cat![
                "submodule '",
                &entry.name,
                "': cannot create branch '",
                name,
                "'"
            ]));
        }
    }
    Ok(0)
}
