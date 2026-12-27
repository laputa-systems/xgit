//! Submodule ignore settings and dirty-state detection.

use std::fs;
use std::os::unix::ffi::OsStrExt as _;

use crate::config::{self, Config};
use crate::environment::Environment;
use crate::index::{Index, Stage, Worktree};
use crate::odb::Odb;
use crate::refs::Refs;
use crate::repository::{Discovery, Repository};
use crate::Result;
use crate::tree::Mode;

use super::{DIRTY_SUBMODULE_MODIFIED, DIRTY_SUBMODULE_UNTRACKED, Status};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ignore {
    #[default]
    None,
    Untracked,
    Dirty,
    All,
}

pub fn parse_ignore(value: &[u8]) -> Result<Ignore> {
    match value {
        b"none" => Ok(Ignore::None),
        b"untracked" => Ok(Ignore::Untracked),
        b"dirty" => Ok(Ignore::Dirty),
        b"all" => Ok(Ignore::All),
        _ => Err(crate::Error::Fatal(crate::error::message([
            &"bad --ignore-submodules argument: " as _,
            &value as _,
        ]))),
    }
}

fn parse_ignore_opt(value: Option<&[u8]>) -> Result<Option<Ignore>> {
    match value {
        None => Ok(None),
        Some(value) => Ok(Some(parse_ignore(value)?)),
    }
}

pub(crate) fn gitmodules_entries_for_summary(work_tree: &std::path::Path) -> Vec<config::TextEntry> {
    let Ok(text) = fs::read(work_tree.join(".gitmodules")) else { return Vec::new() };
    config::parse_text(&text).0
}

pub(crate) fn submodule_name_for_path(entries: &[config::TextEntry], path: &[u8]) -> Option<Vec<u8>> {
    for entry in entries {
        let Some(key) = entry.key.strip_prefix(b"submodule.") else { continue };
        let Some(dot) = key.iter().rposition(|&b| b == b'.') else { continue };
        if &key[dot + 1..] != b"path" {
            continue;
        }
        if entry.value.as_deref() == Some(path) {
            return Some(key[..dot].to_vec());
        }
    }
    None
}

pub(crate) fn config_ignore(config: &Config, name: &[u8]) -> Result<Option<Ignore>> {
    let key = [b"submodule.".as_slice(), name, b".ignore".as_slice()].concat();
    let entry = config.entries().iter().rev().find(|entry| entry.key == key);
    match entry {
        Some(entry) => parse_ignore_opt(Some(entry.string()?)),
        None => Ok(None),
    }
}

pub(crate) fn gitmodules_ignore(entries: &[config::TextEntry], name: &[u8]) -> Result<Option<Ignore>> {
    let key = [b"submodule.".as_slice(), name, b".ignore".as_slice()].concat();
    let entry = entries.iter().rev().find(|entry| entry.key == key);
    match entry {
        Some(entry) => parse_ignore_opt(entry.value.as_deref()),
        None => Ok(None),
    }
}

fn gitmodules_unmerged(index: &Index) -> bool {
    index
        .entries()
        .iter()
        .any(|entry| entry.path == b".gitmodules" && entry.stage != Stage::Merged)
}

pub fn configured_ignore(status: &Status<'_>, index: &Index, path: &[u8]) -> Result<Ignore> {
    let Some(work_tree) = status.repository.work_tree.as_deref() else { return Ok(Ignore::None) };
    let entries = gitmodules_entries_for_summary(work_tree);
    let Some(name) = submodule_name_for_path(&entries, path) else {
        let config = &status.repository.config;
        let direct = config_ignore_for_path(config, path)?;
        return Ok(direct.unwrap_or(Ignore::None));
    };
    if let Some(ignore) = config_ignore(&status.repository.config, &name)? {
        return Ok(ignore);
    }
    if let Some(ignore) = gitmodules_ignore(&entries, &name)? {
        return Ok(ignore);
    }
    if gitmodules_unmerged(index) {
        return Ok(Ignore::All);
    }
    Ok(Ignore::None)
}

fn config_ignore_for_path(config: &Config, path: &[u8]) -> Result<Option<Ignore>> {
    let mut name = None;
    for entry in config.entries() {
        let Some(key) = entry.key.strip_prefix(b"submodule.") else { continue };
        let Some(dot) = key.iter().rposition(|&b| b == b'.') else { continue };
        if &key[dot + 1..] == b"path" && entry.value.as_deref() == Some(path) {
            name = Some(key[..dot].to_vec());
        }
    }
    match name {
        Some(name) => config_ignore(config, &name),
        None => Ok(None),
    }
}

pub(crate) fn submodule_env(status: &Status<'_>) -> Environment {
    let mut env = status.environment.clone();
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        env.remove(name);
    }
    env
}

pub(crate) fn submodule_directory(status: &Status<'_>, path: &[u8]) -> Option<std::path::PathBuf> {
    let root = status.repository.work_tree.as_deref()?;
    Some(root.join(std::ffi::OsStr::from_bytes(path)))
}

pub(crate) fn open_submodule(
    status: &Status<'_>,
    path: &[u8],
    env: &Environment,
) -> Result<Option<(Repository, Refs, Odb)>> {
    let Some(root) = status.repository.work_tree.as_deref() else { return Ok(None) };
    let directory = root.join(std::ffi::OsStr::from_bytes(path));
    let dot_git = directory.join(".git");
    if fs::symlink_metadata(&dot_git).is_err() {
        return Ok(None);
    }
    let repository = match crate::submodule::discover_submodule(env, &directory)? {
        Discovery::Found(repository) => repository,
        Discovery::NotFound(error) => {
            if dot_git.is_dir() {
                return Err(crate::Error::Fatal(crate::error::message([
                    &"'" as _,
                    &dot_git.as_os_str().as_bytes() as _,
                    &"' not recognized as a git repository" as _,
                ])));
            }
            let _ = error;
            return Ok(None);
        }
    };
    if repository.work_tree.is_none() {
        return Ok(None);
    }
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, env, &directory, &refs)?;
    Ok(Some((repository, refs, odb)))
}

pub fn is_modified(status: &Status<'_>, path: &[u8], ignore_untracked: bool) -> Result<u8> {
    let env = submodule_env(status);
    let Some((repository, refs, odb)) = open_submodule(status, path, &env)? else { return Ok(0) };
    let directory = submodule_directory(status, path).unwrap_or_else(|| repository.git_dir.clone());
    let index_path = Index::path(&repository, &env, &directory);
    let index = Index::read_with_sparsity(
        &repository,
        &env,
        &odb,
        &index_path,
        crate::index::FullIndex::NotRequired,
    )?;
    let worktree = Worktree::open(&repository, &env, &odb)?;
    let mut child = Status::new(&repository, &env, &odb, &refs, b"")?;
    child.show_untracked_files = if ignore_untracked {
        super::ShowUntracked::No
    } else {
        super::ShowUntracked::Normal
    };
    child.status_format = super::Format::PorcelainV2;
    child.relative_paths = false;
    child.hints = false;
    child.collect(&index, &worktree)?;
    let mut dirty = 0u8;
    if !child.untracked.is_empty() {
        dirty |= DIRTY_SUBMODULE_UNTRACKED;
    }
    for data in child.change.values() {
        if data.stagemask != 0 {
            dirty |= DIRTY_SUBMODULE_MODIFIED;
            continue;
        }
        if data.index_status == 0 && data.worktree_status == 0 {
            continue;
        }
        let gitlink = [data.mode_head, data.mode_index, data.mode_worktree]
            .iter()
            .any(|&mode| Mode::from_bits(mode) == Mode::GITLINK && mode != 0);
        let token_untracked_only = gitlink
            && !data.new_submodule_commits
            && data.dirty_submodule == DIRTY_SUBMODULE_UNTRACKED;
        if token_untracked_only {
            dirty |= DIRTY_SUBMODULE_UNTRACKED;
        } else {
            dirty |= DIRTY_SUBMODULE_MODIFIED;
        }
    }
    Ok(dirty)
}


pub(crate) fn ignore_for_summary(
    status: &Status<'_>,
    entries: &[config::TextEntry],
    name: &[u8],
) -> Result<Option<Ignore>> {
    if let Some(ignore) = config_ignore(&status.repository.config, name)? {
        return Ok(Some(ignore));
    }
    gitmodules_ignore(entries, name)
}
