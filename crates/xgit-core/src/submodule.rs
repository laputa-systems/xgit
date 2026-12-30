//! Submodules: `.gitmodules`, gitlinks, gitdirs and the `submodule` commands.
//!
//! Ported from upstream `submodule.c`, `submodule-config.c` and
//! `builtin/submodule--helper.c`.

mod add;
mod clone;
mod deinit;
mod foreach;
mod gitdir;
mod gitmodules;
mod init;
pub(crate) mod misc;
mod push;
mod status;
mod summary;
mod sync;
mod update;
pub(crate) mod worktree;

pub use gitdir::{
    check_name, connect_work_tree_and_git_dir, create_default_gitdir_config, gitdir_for_name,
    migrate_gitdir_configs, submodule_name_to_gitdir, submodule_path_config_enabled,
};
pub use gitmodules::{FetchRecurse, Gitmodules, Submodule, UpdateStrategy};
#[doc(inline)]
pub use gitmodules::is_active;
pub(crate) use gitmodules::is_module_active;
pub use init::{module_init, InitOptions};
pub use status::{module_status, StatusOptions};
pub use foreach::{module_foreach, ForeachOptions};
pub use sync::{module_sync, SyncOptions};
pub use deinit::{module_deinit, DeinitOptions};
pub use add::{module_add, AddOptions};
pub use clone::{module_clone, CloneHelperOptions, CloneOptions};
pub use update::{module_update, UpdateOptions};
pub use summary::{module_summary, SummaryOptions};
pub use misc::{
    module_absorbgitdirs, module_create_branch, module_get_default_remote, module_gitdir,
    module_migrate_gitdir_configs, module_push_check, module_set_branch, module_set_url,
    AbsorbOptions, PushCheckOptions, SetBranchOptions, SetUrlOptions,
};
pub(crate) use push::{
    find_unpushed_submodules, push_unpushed_submodules, write_unpushed_submodules_error,
    PushUnpushedOptions,
};

use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::{self, Config};
use crate::environment::Environment;
use crate::error::message;
use crate::index::Index;
use crate::path::relative_path;
use crate::repository::{Discovery, Repository};
use crate::{Error, Result};

/// One `.gitmodules` lookup by path or by name.
pub fn submodule_from_path(
    repository: &Repository,
    odb: &crate::odb::Odb,
    refs: &crate::refs::Refs,
    index: &Index,
    path: &[u8],
) -> Result<Option<Submodule>> {
    let modules = Gitmodules::load(repository, odb, refs, index)?;
    Ok(modules.by_path(path).cloned())
}

/// The configuration key `submodule.<name>.<variable>`.
pub fn config_key(name: &[u8], variable: &[u8]) -> Vec<u8> {
    let mut key = b"submodule.".to_vec();
    key.extend_from_slice(name);
    key.push(b'.');
    key.extend(variable.iter().map(|byte| byte.to_ascii_lowercase()));
    key
}

pub fn config_value<'a>(config: &'a Config, name: &[u8], variable: &[u8]) -> Option<&'a [u8]> {
    let key = config_key(name, variable);
    config.entries().iter().rev().find(|entry| entry.key == key).and_then(|entry| entry.value.as_deref())
}

pub fn config_string(config: &Config, name: &[u8], variable: &[u8]) -> Result<Option<Vec<u8>>> {
    let key = config_key(name, variable);
    match config.entries().iter().rev().find(|entry| entry.key == key) {
        Some(entry) => Ok(Some(entry.string()?.to_vec())),
        None => Ok(None),
    }
}

pub fn config_flag(config: &Config, name: &[u8], variable: &[u8]) -> Result<Option<bool>> {
    let key = config_key(name, variable);
    match config.entries().iter().rev().find(|entry| entry.key == key) {
        Some(entry) => Ok(Some(entry.flag()?)),
        None => Ok(None),
    }
}

/// A setting with a known value only; a name without a value is skipped like upstream's
/// `repo_config_get_bool` failure.
pub fn config_bool(config: &Config, name: &[u8], variable: &[u8]) -> Option<bool> {
    let key = config_key(name, variable);
    config.entries().iter().rev().find(|entry| entry.key == key).and_then(|entry| entry.flag().ok())
}

pub fn config_multi(config: &Config, key: &[u8]) -> Vec<Vec<u8>> {
    config
        .entries()
        .iter()
        .filter(|entry| entry.key == key)
        .filter_map(|entry| entry.value.clone())
        .collect()
}

pub fn set_config(repository: &Repository, environment: &Environment, name: &[u8], value: &[u8]) -> Result<()> {
    let path = repository.common_dir.join("config");
    let options = config::WriteOptions::new(environment, &repository.config)?;
    let change = config::Change {
        key: name,
        value: Some(value),
        pattern: config::Pattern::Any,
        comment: None,
        replace_all: true,
    };
    let notices = crate::odb::Notices::default();
    config::set_multivar(&path, &path, &change, options, &notices).or_else(|error| match error {
        Error::Status(status) if status == config::NOTHING_SET => Ok(()),
        other => Err(other),
    })
}

pub fn unset_config(repository: &Repository, environment: &Environment, name: &[u8]) -> Result<()> {
    let path = repository.common_dir.join("config");
    let options = config::WriteOptions::new(environment, &repository.config)?;
    let change = config::Change {
        key: name,
        value: None,
        pattern: config::Pattern::Any,
        comment: None,
        replace_all: true,
    };
    let notices = crate::odb::Notices::default();
    config::set_multivar(&path, &path, &change, options, &notices).or_else(|error| match error {
        Error::Status(status) if status == config::NOTHING_SET => Ok(()),
        other => Err(other),
    })
}

pub(crate) fn set_config_file(path: &Path, config: &Config, environment: &Environment, name: &[u8], value: &[u8]) -> Result<()> {
    let options = config::WriteOptions::new(environment, config)?;
    let change = config::Change {
        key: name,
        value: Some(value),
        pattern: config::Pattern::Any,
        comment: None,
        replace_all: true,
    };
    let notices = crate::odb::Notices::default();
    config::set_multivar(path, path, &change, options, &notices)
}

pub fn set_gitmodules_value(path: &Path, config: &Config, environment: &Environment, name: &[u8], value: &[u8]) -> Result<()> {
    let options = config::WriteOptions::new(environment, config)?;
    let change = config::Change {
        key: name,
        value: Some(value),
        pattern: config::Pattern::Any,
        comment: None,
        replace_all: true,
    };
    let notices = crate::odb::Notices::default();
    config::set_multivar(path, path, &change, options, &notices).or_else(|error| match error {
        Error::Status(status) if status == config::NOTHING_SET => Ok(()),
        other => Err(other),
    })
}

pub fn unset_gitmodules_value(path: &Path, config: &Config, environment: &Environment, name: &[u8]) -> Result<()> {
    let options = config::WriteOptions::new(environment, config)?;
    let change = config::Change {
        key: name,
        value: None,
        pattern: config::Pattern::Any,
        comment: None,
        replace_all: true,
    };
    let notices = crate::odb::Notices::default();
    config::set_multivar(path, path, &change, options, &notices).or_else(|error| match error {
        Error::Status(status) if status == config::NOTHING_SET => Ok(()),
        other => Err(other),
    })
}

pub fn gitmodules_file(work_tree: &Path) -> PathBuf {
    work_tree.join(".gitmodules")
}

/// Upstream `is_writing_gitmodules_ok`: `.gitmodules` must exist in the worktree, or be
/// absent from index and HEAD.
pub fn gitmodules_in_worktree_ok(repository: &Repository, odb: &crate::odb::Odb, index: &Index) -> Result<bool> {
    let Some(work_tree) = repository.work_tree.as_deref() else { return Ok(false) };
    let path = gitmodules_file(work_tree);
    if fs::symlink_metadata(&path).is_ok() {
        return Ok(true);
    }
    if index.find(b".gitmodules", crate::index::Stage::Merged)?.is_some() {
        return Ok(false);
    }
    let refs = crate::refs::Refs::open(repository)?;
    let crate::refs::Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? else { return Ok(true) };
    let Some(commit) = odb.commit(&oid)? else { return Ok(true) };
    let found = crate::tree::find(odb, &commit.tree, b".gitmodules").ok().flatten();
    Ok(found.is_none())
}

pub fn display_path(path: &[u8], prefix: Option<&[u8]>, super_prefix: Option<&[u8]>) -> Vec<u8> {
    let prefix = prefix.filter(|prefix| !prefix.is_empty());
    match (prefix, super_prefix) {
        (Some(prefix), None) => relative_path(path, prefix),
        (None, Some(super_prefix)) => [super_prefix, path].concat(),
        (_, None) => path.to_vec(),
        (Some(_), Some(super_prefix)) => [super_prefix, path].concat(),
    }
}

pub fn up_path(path: &[u8]) -> Vec<u8> {
    let slashes = path.iter().filter(|&&byte| byte == b'/').count();
    let mut out = b"../".repeat(slashes);
    if !path.ends_with(b"/") {
        out.extend_from_slice(b"../");
    }
    out
}

pub fn starts_with_dot_slash(url: &[u8]) -> bool {
    url.starts_with(b"./")
}

pub fn starts_with_dot_dot_slash(url: &[u8]) -> bool {
    url.starts_with(b"../")
}

pub fn looks_like_command_line_option(value: &[u8]) -> bool {
    value.first() == Some(&b'-')
}

/// Upstream `url_is_local_not_ssh`.
fn url_is_local_not_ssh(url: &[u8]) -> bool {
    let colon = url.iter().position(|&byte| byte == b':');
    let slash = url.iter().position(|&byte| byte == b'/');
    match colon {
        None => true,
        Some(colon) => slash.is_some_and(|slash| slash < colon),
    }
}

fn chop_last_dir(remoteurl: &mut Vec<u8>, is_relative: bool) -> Result<bool> {
    if let Some(at) = remoteurl.iter().rposition(|&byte| byte == b'/') {
        remoteurl.truncate(at);
        return Ok(false);
    }
    if let Some(at) = remoteurl.iter().rposition(|&byte| byte == b':') {
        remoteurl.truncate(at);
        return Ok(true);
    }
    if is_relative || remoteurl.as_slice() == b"." {
        return Err(Error::fatal(message([
            &"cannot strip one component off url '" as _,
            &remoteurl.as_slice() as _,
            &"'" as _,
        ])));
    }
    *remoteurl = b".".to_vec();
    Ok(false)
}

/// Upstream `relative_url` in `remote.c`.
pub fn relative_url(remote_url: &[u8], url: &[u8], up_path: Option<&[u8]>) -> Result<Vec<u8>> {
    if !url_is_local_not_ssh(url) || url.first() == Some(&b'/') {
        return Ok(url.to_vec());
    }
    if remote_url.is_empty() {
        return Err(Error::fatal("invalid empty remote_url"));
    }
    let mut remoteurl = remote_url.to_vec();
    if remoteurl.last() == Some(&b'/') {
        remoteurl.pop();
    }
    let is_relative = if !url_is_local_not_ssh(&remoteurl) || remoteurl.first() == Some(&b'/') {
        false
    } else {
        if !starts_with_dot_slash(&remoteurl) && !starts_with_dot_dot_slash(&remoteurl) {
            remoteurl = [b"./".as_slice(), &remoteurl].concat();
        }
        true
    };
    let mut colonsep = false;
    let mut rest = url;
    while !rest.is_empty() {
        if rest.starts_with(b"../") {
            rest = &rest[3..];
            colonsep |= chop_last_dir(&mut remoteurl, is_relative)?;
        } else if rest.starts_with(b"./") {
            rest = &rest[2..];
        } else {
            break;
        }
    }
    let mut sb = remoteurl;
    sb.push(if colonsep { b':' } else { b'/' });
    sb.extend_from_slice(rest);
    if rest.ends_with(b"/") && !sb.is_empty() {
        sb.pop();
    }
    let out = if sb.starts_with(b"./") { sb[2..].to_vec() } else { sb };
    if let Some(up_path) = up_path
        && is_relative
    {
        let mut joined = up_path.to_vec();
        joined.extend_from_slice(&out);
        return Ok(joined);
    }
    Ok(out)
}

/// The name of the default remote of a repository, as upstream `repo_default_remote`.
pub fn default_remote(repository: &Repository, refs: &crate::refs::Refs) -> Result<Vec<u8>> {
    let branch_name = match refs.read(b"HEAD")? {
        Some(crate::refs::Target::Symbolic(name)) => name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec),
        _ => None,
    };
    if let Some(branch) = branch_name {
        let key = [b"branch.".as_slice(), &branch, b".remote".as_slice()].concat();
        if let Some(entry) = repository.config.entries().iter().rev().find(|entry| entry.key == key) {
            if let Some(value) = &entry.value {
                return Ok(value.clone());
            }
        }
    }
    let mut remotes: Vec<Vec<u8>> = Vec::new();
    for entry in repository.config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"remote.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        let name = &rest[..dot];
        if !remotes.iter().any(|remote| remote == name) {
            remotes.push(name.to_vec());
        }
    }
    if remotes.len() == 1 {
        return Ok(remotes.remove(0));
    }
    Ok(b"origin".to_vec())
}

/// Upstream `resolve_relative_url` in `builtin/submodule--helper.c`.
pub fn resolve_relative_url(
    repository: &Repository,
    environment: &Environment,
    refs: &crate::refs::Refs,
    rel_url: &[u8],
    up_path: Option<&[u8]>,
    quiet: bool,
    err: &mut dyn std::io::Write,
) -> Result<Vec<u8>> {
    let remote = default_remote(repository, refs)?;
    let key = [b"remote.".as_slice(), &remote, b".url".as_slice()].concat();
    let remote_url = match repository.config.entries().iter().rev().find(|entry| entry.key == key) {
        Some(entry) => match &entry.value {
            Some(value) => value.clone(),
            None => {
                let _ = environment;
                return Err(Error::fatal("missing value for 'remote.url'"));
            }
        },
        None => {
            if !quiet {
                let mut text = b"warning: could not look up configuration '".to_vec();
                text.extend_from_slice(&key);
                text.extend_from_slice(b"'. Assuming this repository is its own authoritative upstream.\n");
                let _ = err.write_all(&text);
            }
            current_directory_bytes(repository)
        }
    };
    relative_url(&remote_url, rel_url, up_path)
}

fn current_directory_bytes(repository: &Repository) -> Vec<u8> {
    let path = repository.work_tree.clone().unwrap_or_else(|| repository.git_dir.clone());
    let canonical = fs::canonicalize(&path).unwrap_or(path);
    canonical.as_os_str().as_bytes().to_vec()
}

/// The environment of a child command in a submodule: no repository settings of the parent.
pub fn submodule_env(environment: &Environment) -> Environment {
    let mut env = environment.clone();
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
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

/// Discovers the repository rooted at `directory` without climbing to the superproject.
pub(crate) fn discover_submodule(environment: &Environment, directory: &Path) -> Result<Discovery> {
    let mut env = environment.clone();
    if let Some(parent) = directory.parent() {
        env.set("GIT_CEILING_DIRECTORIES", parent.as_os_str());
    }
    Repository::discover(&env, directory)
}

/// Opens the repository of a submodule at `path` in the superproject's worktree.
pub fn open_submodule_at(
    environment: &Environment,
    work_tree: &Path,
    path: &[u8],
) -> Result<Option<Repository>> {
    if !is_submodule_populated(work_tree, path) {
        return Ok(None);
    }
    let directory = work_tree.join(OsStr::from_bytes(path));
    let env = submodule_env(environment);
    match discover_submodule(&env, &directory)? {
        Discovery::Found(repository) => Ok(Some(repository)),
        Discovery::NotFound(_) => Ok(None),
    }
}

/// Reads a `.git` file's target, relative to the directory that holds it. Upstream
/// `read_gitfile` without following an empty or malformed file.
pub fn read_gitfile(path: &Path) -> Option<PathBuf> {
    let data = fs::read(path).ok()?;
    let target = data.strip_prefix(b"gitdir: ")?;
    let end = target
        .iter()
        .rposition(|&byte| !matches!(byte, b'\n' | b'\r'))
        .map_or(0, |last| last + 1);
    let target = &target[..end];
    if target.is_empty() {
        return None;
    }
    let target = PathBuf::from(OsStr::from_bytes(target));
    let joined = if target.is_absolute() {
        target
    } else {
        path.parent().unwrap_or(Path::new(".")).join(target)
    };
    if !is_git_directory_path(&joined) {
        return None;
    }
    fs::canonicalize(&joined).ok()
}

/// Upstream `submodule_to_gitdir`: the gitdir path of a populated submodule, or its configured
/// location if it is not populated.
pub fn submodule_to_gitdir(repository: &Repository, odb: &crate::odb::Odb, refs: &crate::refs::Refs, index: &Index, path: &[u8]) -> Result<Option<PathBuf>> {
    let Some(work_tree) = repository.work_tree.as_deref() else { return Ok(None) };
    validate_submodule_path(work_tree, path)?;
    let dot_git = work_tree.join(OsStr::from_bytes(path)).join(".git");
    if let Some(target) = read_gitfile(&dot_git) {
        return Ok(Some(target));
    }
    if is_git_directory_path(&dot_git) {
        return Ok(Some(dot_git));
    }
    let Some(sub) = submodule_from_path(repository, odb, refs, index, path)? else { return Ok(None) };
    let name = sub.name.clone();
    let gitdir = submodule_name_to_gitdir(repository, &name)?;
    Ok(Some(gitdir))
}

pub fn is_git_directory_path(path: &Path) -> bool {
    path.join("HEAD").is_file() && path.join("objects").is_dir()
}

/// Upstream `validate_submodule_path`: no component of the path may be a symbolic link.
pub fn validate_submodule_path(work_tree: &Path, path: &[u8]) -> Result<()> {
    let mut start = 0usize;
    while let Some(at) = path[start..].iter().position(|&byte| byte == b'/') {
        let end = start + at;
        let prefix = work_tree.join(OsStr::from_bytes(&path[..end]));
        if let Ok(meta) = fs::symlink_metadata(&prefix)
            && meta.file_type().is_symlink()
        {
            return Err(Error::Failed {
                message: message([
                    &"expected '" as _,
                    &&path[..end] as _,
                    &"' in submodule path '" as _,
                    &path as _,
                    &"' not to be a symbolic link" as _,
                ]),
                status: 128,
            });
        }
        start = end + 1;
    }
    let full = work_tree.join(OsStr::from_bytes(path));
    if let Ok(meta) = fs::symlink_metadata(&full)
        && meta.file_type().is_symlink()
    {
        return Err(Error::Failed {
            message: message([
                &"expected submodule path '" as _,
                &path as _,
                &"' not to be a symbolic link" as _,
            ]),
            status: 128,
        });
    }
    Ok(())
}

/// True when a path is a populated submodule with a resolvable gitdir.
pub fn is_submodule_populated(work_tree: &Path, path: &[u8]) -> bool {
    let dot_git = work_tree.join(OsStr::from_bytes(path)).join(".git");
    match fs::symlink_metadata(&dot_git) {
        Ok(meta) if meta.is_dir() => is_git_directory_path(&dot_git),
        Ok(_) => read_gitfile(&dot_git).is_some(),
        Err(_) => false,
    }
}

pub fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub fn is_directory(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_dir())
}

pub fn is_empty_directory(path: &Path) -> bool {
    fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

pub fn read_current_directory() -> Vec<u8> {
    std::env::current_dir()
        .map(|path| path.as_os_str().as_bytes().to_vec())
        .unwrap_or_default()
}

pub fn file_not_found(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// One `.git` gitlink in the index, as the module-list commands see it.
#[derive(Clone, Debug)]
pub struct ModuleEntry {
    pub path: Vec<u8>,
    pub oid: crate::oid::Oid,
    pub stage: crate::index::Stage,
}

/// Everything one submodule command needs in the repository it runs in.
pub struct RepoState<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub refs: &'a crate::refs::Refs,
    pub odb: &'a crate::odb::Odb,
    pub index: &'a Index,
    pub work_tree: PathBuf,
    pub prefix: Vec<u8>,
    pub super_prefix: Option<Vec<u8>>,
}

/// An opened repository of a nested submodule, for recursion inside this process.
pub struct SubRepo {
    pub repository: Repository,
    pub environment: Environment,
    pub refs: crate::refs::Refs,
    pub odb: crate::odb::Odb,
    pub index: Index,
    pub work_tree: PathBuf,
    pub prefix: Vec<u8>,
    pub super_prefix: Option<Vec<u8>>,
}

impl SubRepo {
    /// Opens the populated submodule at `path` in `work_tree`.
    pub fn open(
        environment: &Environment,
        work_tree: &Path,
        path: &[u8],
        super_prefix: Option<Vec<u8>>,
    ) -> Result<Option<Self>> {
        let directory = work_tree.join(OsStr::from_bytes(path));
        let env = submodule_env(environment);
        let repository = match Repository::discover(&env, &directory)? {
            Discovery::Found(repository) => repository,
            Discovery::NotFound(_) => return Ok(None),
        };
        let sub_work_tree = repository.work_tree.clone().unwrap_or_else(|| directory.clone());
        let refs = crate::refs::Refs::open(&repository)?;
        let odb = crate::odb::Odb::open(&repository, &env, &directory, &refs)?;
        let index_path = Index::path(&repository, &env, &directory);
        let index = Index::read_with_sparsity(
            &repository,
            &env,
            &odb,
            &index_path,
            crate::index::FullIndex::NotRequired,
        )?;
        Ok(Some(Self {
            repository,
            environment: env,
            refs,
            odb,
            index,
            work_tree: sub_work_tree,
            prefix: Vec::new(),
            super_prefix,
        }))
    }

    pub fn state(&self) -> RepoState<'_> {
        RepoState {
            repository: &self.repository,
            environment: &self.environment,
            refs: &self.refs,
            odb: &self.odb,
            index: &self.index,
            work_tree: self.work_tree.clone(),
            prefix: self.prefix.clone(),
            super_prefix: self.super_prefix.clone(),
        }
    }
}

impl<'a> RepoState<'a> {
    pub fn open(
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &Path,
    ) -> Result<(crate::refs::Refs, crate::odb::Odb, Index)> {
        let refs = crate::refs::Refs::open(repository)?;
        let odb = crate::odb::Odb::open(repository, environment, directory, &refs)?;
        let index_path = Index::path(repository, environment, directory);
        let index = Index::read_with_sparsity(
            repository,
            environment,
            &odb,
            &index_path,
            crate::index::FullIndex::NotRequired,
        )?;
        Ok((refs, odb, index))
    }

    pub fn gitmodules(&self) -> Result<Gitmodules> {
        Gitmodules::load(self.repository, self.odb, self.refs, self.index)
    }

    pub fn submodule_for_path(&self, path: &[u8]) -> Result<Option<Submodule>> {
        submodule_from_path(self.repository, self.odb, self.refs, self.index, path)
    }

    pub fn is_active(&self, path: &[u8]) -> Result<bool> {
        gitmodules::is_active(self.repository, self.environment, self.odb, self.refs, self.index, path)
    }

    pub fn display(&self, path: &[u8]) -> Vec<u8> {
        display_path(path, Some(&self.prefix), self.super_prefix.as_deref())
    }

    /// Upstream `module_list_compute`: gitlink entries matching the path arguments.
    pub fn modules(&self, arguments: &[Vec<u8>], err: &mut dyn std::io::Write) -> Result<Vec<ModuleEntry>> {
        let options = crate::pathspec::ParseOptions {
            flags: crate::pathspec::ParseFlags { prefer_full: true, ..Default::default() },
            globals: crate::pathspec::Global::from_environment(self.environment)?,
            prefix: (!self.prefix.is_empty()).then_some(self.prefix.as_slice()),
            work_tree: Some(&self.work_tree),
            git_dir: Some(&self.repository.common_dir),
        };
        let borrowed: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
        let pathspec = crate::pathspec::Pathspec::parse(&options, crate::pathspec::Magic::NONE, &borrowed)?;
        let mut seen = vec![crate::pathspec::Match::NONE; pathspec.items.len()];
        let mut modules = Vec::new();
        let mut previous: Option<&[u8]> = None;
        for entry in self.index.entries() {
            if previous == Some(entry.path.as_slice()) {
                continue;
            }
            previous = Some(entry.path.as_slice());
            let matched = if pathspec.items.is_empty() {
                true
            } else {
                pathspec
                    .match_pathspec(&entry.path, 0, Some(&mut seen), true)
                    .is_matched()
            };
            if !matched || entry.mode != crate::tree::Mode::GITLINK {
                continue;
            }
            modules.push(ModuleEntry { path: entry.path.clone(), oid: entry.oid, stage: entry.stage });
        }
        let unmatched = pathspec.unmatched(&seen);
        if !unmatched.is_empty() {
            for item in unmatched {
                let mut line = b"error: pathspec '".to_vec();
                line.extend_from_slice(item);
                line.extend_from_slice(b"' did not match any file(s) known to git\n");
                let _ = err.write_all(&line);
            }
            return Err(Error::Status(1));
        }
        Ok(modules)
    }

    pub fn modules_active(&self, modules: Vec<ModuleEntry>) -> Result<Vec<ModuleEntry>> {
        let mut active = Vec::new();
        for module in modules {
            if self.is_active(&module.path)? {
                active.push(module);
            }
        }
        Ok(active)
    }

    pub fn config_has_key(&self, key: &[u8]) -> bool {
        self.repository.config.entries().iter().any(|entry| entry.key == key)
    }
}

pub(crate) fn write_failure(error: std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        return Error::ClosedOutput;
    }
    Error::fatal(format!("write error: {error}"))
}

pub fn write_line(out: &mut dyn std::io::Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(write_failure)?;
    out.write_all(b"\n").map_err(write_failure)
}

pub fn write_err_line(err: &mut dyn std::io::Write, bytes: &[u8]) -> Result<()> {
    err.write_all(bytes).map_err(write_failure)?;
    err.write_all(b"\n").map_err(write_failure)
}

pub(crate) fn write_fatal_line(err: &mut dyn std::io::Write, bytes: &[u8]) -> Result<()> {
    err.write_all(b"fatal: ").map_err(write_failure)?;
    err.write_all(bytes).map_err(write_failure)?;
    err.write_all(b"\n").map_err(write_failure)
}

pub(crate) fn write_error_line(err: &mut dyn std::io::Write, error: &Error) -> Result<()> {
    match error {
        Error::Fatal(text) => write_fatal_line(err, text),
        Error::Failed { message, .. } => {
            err.write_all(b"error: ").map_err(write_failure)?;
            err.write_all(message).map_err(write_failure)?;
            err.write_all(b"\n").map_err(write_failure)
        }
        Error::Unsupported(what) => {
            err.write_all(b"xgit: unsupported: ").map_err(write_failure)?;
            err.write_all(what).map_err(write_failure)?;
            err.write_all(b"\n").map_err(write_failure)
        }
        Error::Status(_) | Error::Usage { .. } | Error::ClosedOutput => Ok(()),
    }
}

pub fn split_path_arguments(arguments: &[Vec<u8>]) -> (&[Vec<u8>], &[Vec<u8>]) {
    (arguments, &[])
}

pub fn bytes(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

/// The process stays in the worktree root of the repository the command entered. Moving into
/// a submodule's worktree for an in-process checkout puts the checked-out files there.
pub(crate) struct WorkingDirectory {
    previous: PathBuf,
}

impl WorkingDirectory {
    pub(crate) fn enter(path: &Path) -> Result<Self> {
        let previous = std::env::current_dir()
            .map_err(|error| Error::io("unable to get current directory", path, &error))?;
        std::env::set_current_dir(path)
            .map_err(|error| Error::io("cannot change to", path, &error))?;
        Ok(Self { previous })
    }
}

impl Drop for WorkingDirectory {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.previous);
    }
}

/// The repository with its configuration read again after this command wrote to it.
pub fn repository_with_fresh_config(state: &RepoState<'_>) -> Result<Repository> {
    let config = Config::load(state.environment, Some(state.repository.into()))?;
    Ok(Repository {
        git_dir: state.repository.git_dir.clone(),
        common_dir: state.repository.common_dir.clone(),
        work_tree: state.repository.work_tree.clone(),
        worktree_config_is_bogus: state.repository.worktree_config_is_bogus,
        format: state.repository.format.clone(),
        config,
        setup: state.repository.setup.clone(),
    })
}

fn rewrite_url(config: &Config, url: &[u8]) -> Option<Vec<u8>> {
    let mut best: Option<(usize, Vec<u8>)> = None;
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"url.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        if &rest[dot + 1..] != b"insteadof" {
            continue;
        }
        let base = &rest[..dot];
        let Some(prefix) = entry.value.as_deref() else { continue };
        if prefix.is_empty() || !url.starts_with(prefix) {
            continue;
        }
        if best.as_ref().is_none_or(|(length, _)| prefix.len() > *length) {
            let mut rewritten = base.to_vec();
            rewritten.extend_from_slice(&url[prefix.len()..]);
            best = Some((prefix.len(), rewritten));
        }
    }
    best.map(|(_, rewritten)| rewritten)
}

fn remote_from_url(repository: &Repository, url: &[u8]) -> Option<Vec<u8>> {
    let mut wanted = vec![url.to_vec()];
    if let Some(rewritten) = rewrite_url(&repository.config, url) {
        wanted.push(rewritten);
    }
    for entry in repository.config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"remote.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        if &rest[dot + 1..] != b"url" {
            continue;
        }
        let Some(value) = entry.value.as_deref() else { continue };
        if wanted.iter().any(|wanted| wanted.as_slice() == value) {
            return Some(rest[..dot].to_vec());
        }
        if let Some(rewritten) = rewrite_url(&repository.config, value)
            && wanted.iter().any(|wanted| wanted.as_slice() == rewritten.as_slice())
        {
            return Some(rest[..dot].to_vec());
        }
    }
    None
}

fn default_remote_repository(repository: &Repository, refs: &crate::refs::Refs) -> Result<Vec<u8>> {
    let branch_name = match refs.read(b"HEAD")? {
        Some(crate::refs::Target::Symbolic(name)) => name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec),
        _ => None,
    };
    if let Some(branch) = branch_name {
        let key = [b"branch.".as_slice(), &branch, b".remote".as_slice()].concat();
        if let Some(entry) = repository.config.entries().iter().rev().find(|entry| entry.key == key) {
            if let Some(value) = &entry.value {
                return Ok(value.clone());
            }
        }
    }
    let mut remotes: Vec<Vec<u8>> = Vec::new();
    for entry in repository.config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"remote.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        if &rest[dot + 1..] != b"url" {
            continue;
        }
        let name = &rest[..dot];
        if !remotes.iter().any(|remote| remote == name) {
            remotes.push(name.to_vec());
        }
    }
    if remotes.len() == 1 {
        return Ok(remotes.remove(0));
    }
    Ok(b"origin".to_vec())
}

/// Opens the submodule repository at `path`.
///
/// As upstream `repo_submodule_init`, tries the populated worktree first and then
/// `gitdir_fallback` without a worktree.
///
/// # Errors
///
/// Returns an error when the repository cannot be discovered or its configuration is invalid.
pub fn open_submodule_repository(
    environment: &Environment,
    work_tree: Option<&Path>,
    path: &[u8],
    gitdir_fallback: Option<&Path>,
) -> Result<Option<Repository>> {
    let env = submodule_env(environment);
    if let Some(work_tree) = work_tree {
        let work = work_tree.join(OsStr::from_bytes(path));
        if fs::symlink_metadata(work.join(".git")).is_ok() {
            if let Discovery::Found(repository) = discover_submodule(&env, &work)? {
                return Ok(Some(repository));
            }
        }
    }
    if let Some(gitdir) = gitdir_fallback
        && is_git_directory_path(gitdir)
    {
        let mut env = env;
        env.set("GIT_DIR", gitdir.as_os_str());
        env.set("GIT_IMPLICIT_WORK_TREE", "0");
        if let Discovery::Found(repository) = Repository::discover(&env, gitdir)? {
            return Ok(Some(repository));
        }
    }
    Ok(None)
}

/// Upstream `get_default_remote_submodule`.
pub fn default_remote_for_submodule(
    state: &RepoState<'_>,
    path: &[u8],
    err: &mut dyn std::io::Write,
) -> Result<Vec<u8>> {
    let module = state.submodule_for_path(path)?;
    let url = match module.as_ref().and_then(|module| module.url.clone()) {
        Some(raw) if starts_with_dot_dot_slash(&raw) || starts_with_dot_slash(&raw) => Some(
            resolve_relative_url(
                state.repository,
                state.environment,
                state.refs,
                &raw,
                None,
                true,
                err,
            )?,
        ),
        Some(raw) => Some(raw),
        None => None,
    };
    let gitdir_fallback = match &module {
        Some(module) => submodule_name_to_gitdir(state.repository, &module.name).ok(),
        None => None,
    };
    let Some(repository) = open_submodule_repository(
        state.environment,
        Some(&state.work_tree),
        path,
        gitdir_fallback.as_deref(),
    )? else {
        return Err(Error::Fatal(bytes(&[
            b"could not get a repository handle for submodule '",
            path,
            b"'",
        ])));
    };
    let refs = crate::refs::Refs::open(&repository)?;
    if let Some(url) = url
        && let Some(remote) = remote_from_url(&repository, &url)
    {
        return Ok(remote);
    }
    default_remote_repository(&repository, &refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_url_matches_upstream_cases() {
        assert_eq!(
            relative_url(b"/a/b/repo", b"../sub", None).unwrap(),
            b"/a/b/sub"
        );
        assert_eq!(
            relative_url(b"ssh://host/x/repo", b"../sub", None).unwrap(),
            b"ssh://host/x/sub"
        );
        assert_eq!(
            relative_url(b"host:repo", b"../sub", None).unwrap(),
            b"host:sub"
        );
        assert_eq!(
            relative_url(b"../base", b"../sub", None).unwrap(),
            b"../sub"
        );
        assert_eq!(
            relative_url(b"https://host/a/b", b"../c", None).unwrap(),
            b"https://host/a/c"
        );
        assert_eq!(
            relative_url(b"/a/b", b"./c", Some(b"../")).unwrap(),
            b"/a/b/c"
        );
        assert_eq!(
            relative_url(b"./base/repo", b"../c", Some(b"up/")).unwrap(),
            b"up/base/c"
        );
    }

    #[test]
    fn up_path_has_one_step_per_component() {
        assert_eq!(up_path(b"sub"), b"../");
        assert_eq!(up_path(b"dir/sub"), b"../../");
        assert_eq!(up_path(b"dir/sub/"), b"../../");
    }

    #[test]
    fn display_path_is_relative_to_the_command_prefix() {
        assert_eq!(display_path(b"sm1", Some(b"sub/"), None), b"../sm1");
        assert_eq!(display_path(b"sub/sm1", Some(b"sub/"), None), b"sm1");
        assert_eq!(display_path(b"sm1", Some(b""), Some(b"outer/")), b"outer/sm1");
        assert_eq!(display_path(b"sm1", None, None), b"sm1");
    }
}
