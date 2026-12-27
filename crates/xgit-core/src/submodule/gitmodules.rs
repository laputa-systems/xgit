//! `.gitmodules` parsing and submodule lookup. Ported from upstream `submodule-config.c`.

use std::fs;

use crate::config::{self, TextEntry};
use crate::index::{Index, Stage};
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::tree;
use crate::{Error, Result};

use super::{check_name, looks_like_command_line_option};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateStrategy {
    Unspecified,
    Checkout,
    Merge,
    Rebase,
    None,
    Command(Vec<u8>),
}

impl UpdateStrategy {
    /// Upstream `parse_submodule_update_strategy`.
    pub fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"none" => Some(Self::None),
            b"checkout" => Some(Self::Checkout),
            b"rebase" => Some(Self::Rebase),
            b"merge" => Some(Self::Merge),
            [b'!', rest @ ..] => Some(Self::Command(rest.to_vec())),
            _ => None,
        }
    }

    pub fn type_name(&self) -> Option<&'static [u8]> {
        match self {
            Self::Checkout => Some(b"checkout"),
            Self::Merge => Some(b"merge"),
            Self::Rebase => Some(b"rebase"),
            Self::None => Some(b"none"),
            Self::Unspecified | Self::Command(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchRecurse {
    None,
    On,
    Off,
    OnDemand,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submodule {
    pub name: Vec<u8>,
    pub path: Option<Vec<u8>>,
    pub url: Option<Vec<u8>>,
    pub branch: Option<Vec<u8>>,
    pub update: UpdateStrategy,
    pub ignore: Option<Vec<u8>>,
    pub recommend_shallow: Option<bool>,
    pub fetch_recurse: FetchRecurse,
}

impl Submodule {
    fn new(name: &[u8]) -> Self {
        Self {
            name: name.to_vec(),
            path: None,
            url: None,
            branch: None,
            update: UpdateStrategy::Unspecified,
            ignore: None,
            recommend_shallow: None,
            fetch_recurse: FetchRecurse::None,
        }
    }
}

fn warn_option_like(key: &[u8], value: &[u8]) -> Vec<u8> {
    let mut text = b"ignoring '".to_vec();
    text.extend_from_slice(key);
    text.extend_from_slice(b"' which may be interpreted as a command-line option: ");
    text.extend_from_slice(value);
    text
}

#[derive(Clone, Debug, Default)]
pub struct Gitmodules {
    pub modules: Vec<Submodule>,
    pub unmerged: bool,
}

impl Gitmodules {
    /// Reads `.gitmodules` the way `repo_read_gitmodules` does: the worktree file if present,
    /// otherwise the index blob, otherwise the blob in `HEAD`.
    pub fn load(repository: &Repository, odb: &Odb, refs: &Refs, index: &Index) -> Result<Self> {
        if index
            .entries()
            .iter()
            .any(|entry| entry.path == b".gitmodules" && entry.stage != Stage::Merged)
        {
            return Ok(Self { modules: Vec::new(), unmerged: true });
        }
        let Some(work_tree) = repository.work_tree.as_deref() else { return Ok(Self::default()) };
        let path = work_tree.join(".gitmodules");
        match fs::read(&path) {
            Ok(data) => return parse_modules(&data, Some(".gitmodules"), odb),
            Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
            Err(error) => return Err(Error::io("could not read", &path, &error)),
        }
        if let Some(entry) = index.find(b".gitmodules", Stage::Merged)?
            && entry.mode.object_kind() == ObjectKind::Blob
            && let Some(object) = odb.read(&entry.oid)?
            && object.kind == ObjectKind::Blob
        {
            return parse_modules(&object.data, None, odb);
        }
        let Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? else { return Ok(Self::default()) };
        let Some(commit) = odb.commit(&oid)? else { return Ok(Self::default()) };
        let Some(located) = tree::find(odb, &commit.tree, b".gitmodules").map_err(Error::from)? else {
            return Ok(Self::default());
        };
        let Some(object) = odb.read(&located.oid)? else { return Ok(Self::default()) };
        if object.kind != ObjectKind::Blob {
            return Ok(Self::default());
        }
        parse_modules(&object.data, None, odb)
    }

    /// Reads `.gitmodules` from `commit`'s tree, as `config_from` does for a treeish.
    pub(crate) fn load_commit(odb: &Odb, commit: &crate::oid::Oid) -> Result<Option<Self>> {
        let Some(headers) = odb.commit(commit).map_err(Error::from)? else { return Ok(None) };
        let Some(located) = tree::find(odb, &headers.tree, b".gitmodules").map_err(Error::from)? else {
            return Ok(None);
        };
        let Some(object) = odb.read(&located.oid)? else { return Ok(None) };
        if object.kind != ObjectKind::Blob {
            return Ok(None);
        }
        parse_modules(&object.data, None, odb).map(Some)
    }

    pub fn by_path(&self, path: &[u8]) -> Option<&Submodule> {
        self.modules.iter().rev().find(|module| module.path.as_deref() == Some(path))
    }

    pub fn by_name(&self, name: &[u8]) -> Option<&Submodule> {
        self.modules.iter().rev().find(|module| module.name == name)
    }
}

fn parse_modules(data: &[u8], file: Option<&str>, odb: &Odb) -> Result<Gitmodules> {
    let (entries, error) = config::parse_text(data);
    if let Some(line) = error {
        let name = file.unwrap_or(".gitmodules");
        return Err(Error::Fatal(
            [b"bad config line ", line.to_string().as_bytes(), b" in file ", name.as_bytes()].concat(),
        ));
    }
    Ok(Gitmodules { modules: parse_entries(&entries, Some(odb))?, unmerged: false })
}

fn parse_entries(entries: &[TextEntry], notices: Option<&Odb>) -> Result<Vec<Submodule>> {
    let mut modules: Vec<Submodule> = Vec::new();
    for entry in entries {
        let Some(rest) = entry.key.strip_prefix(b"submodule.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        let name = &rest[..dot];
        let variable = &rest[dot + 1..];
        if !check_name(name) {
            continue;
        }
        let index = match modules.iter().position(|module| module.name == name) {
            Some(index) => index,
            None => {
                modules.push(Submodule::new(name));
                modules.len() - 1
            }
        };
        let module = &mut modules[index];
        match variable {
            b"path" => {
                let Some(value) = entry.value.as_deref() else { continue };
                if looks_like_command_line_option(value) {
                    if let Some(odb) = notices {
                        odb.notices().warning(warn_option_like(&entry.key, value));
                    }
                } else {
                    module.path = Some(value.to_vec());
                }
            }
            b"url" => {
                let Some(value) = entry.value.as_deref() else { continue };
                if looks_like_command_line_option(value) {
                    if let Some(odb) = notices {
                        odb.notices().warning(warn_option_like(&entry.key, value));
                    }
                } else {
                    module.url = Some(value.to_vec());
                }
            }
            b"branch" => {
                if let Some(value) = entry.value.as_deref() {
                    module.branch = Some(value.to_vec());
                }
            }
            b"update" => {
                let Some(value) = entry.value.as_deref() else { continue };
                let Some(strategy) = UpdateStrategy::parse(value) else {
                    return Err(invalid_update(&entry.key));
                };
                if matches!(strategy, UpdateStrategy::Command(_)) {
                    return Err(invalid_update(&entry.key));
                }
                module.update = strategy;
            }
            b"ignore" => {
                if let Some(value) = entry.value.as_deref()
                    && matches!(value, b"untracked" | b"dirty" | b"all" | b"none")
                {
                    module.ignore = Some(value.to_vec());
                }
            }
            b"shallow" => {
                if let Some(value) = entry.value.as_deref() {
                    module.recommend_shallow = config::parse_bool(value);
                }
            }
            b"fetchrecursesubmodules" => {
                if let Some(value) = entry.value.as_deref() {
                    module.fetch_recurse = parse_fetch_recurse(value);
                }
            }
            _ => {}
        }
    }
    Ok(modules)
}

fn invalid_update(key: &[u8]) -> Error {
    let mut text = b"invalid value for '".to_vec();
    text.extend_from_slice(key);
    text.push(b'\'');
    Error::Fatal(text)
}

fn parse_fetch_recurse(value: &[u8]) -> FetchRecurse {
    match config::parse_bool(value) {
        Some(true) => FetchRecurse::On,
        Some(false) => FetchRecurse::Off,
        None if value == b"on-demand" => FetchRecurse::OnDemand,
        None => FetchRecurse::Error,
    }
}

/// Whether `path` is an active submodule named `name`. Upstream `is_tree_submodule_active`
/// after the mapping from path to module.
pub(crate) fn is_active_named(
    repository: &Repository,
    environment: &crate::environment::Environment,
    name: &[u8],
    path: &[u8],
) -> Result<bool> {
    if let Some(active) = super::config_flag(&repository.config, name, b"active")? {
        return Ok(active);
    }
    let specs = super::config_multi(&repository.config, b"submodule.active");
    if !specs.is_empty() {
        let work_tree = repository.work_tree.as_deref();
        let globals = crate::pathspec::Global::from_environment(environment)?;
        let options = crate::pathspec::ParseOptions {
            flags: crate::pathspec::ParseFlags::default(),
            globals,
            prefix: None,
            work_tree,
            git_dir: Some(&repository.common_dir),
        };
        let borrowed: Vec<&[u8]> = specs.iter().map(Vec::as_slice).collect();
        let pathspec = crate::pathspec::Pathspec::parse(&options, crate::pathspec::Magic::NONE, &borrowed)?;
        return Ok(pathspec.match_pathspec(path, 0, None, true).is_matched());
    }
    Ok(super::config_value(&repository.config, name, b"url").is_some())
}

/// Whether `path` is an active submodule with this `.gitmodules` entry.
pub(crate) fn is_module_active(
    repository: &Repository,
    environment: &crate::environment::Environment,
    module: &Submodule,
    path: &[u8],
) -> Result<bool> {
    is_active_named(repository, environment, &module.name, path)
}

/// Whether `path` is an active submodule. Upstream `is_submodule_active`.
pub fn is_active(
    repository: &Repository,
    environment: &crate::environment::Environment,
    odb: &Odb,
    refs: &Refs,
    index: &Index,
    path: &[u8],
) -> Result<bool> {
    let Some(module) = super::submodule_from_path(repository, odb, refs, index, path)? else {
        return Ok(false);
    };
    is_active_named(repository, environment, &module.name, path)
}

