//! Sparse-checkout configuration: worktree config files and the settings that turn
//! sparse-checkout and the sparse index on and off.
//!
//! Ported from upstream Git `worktree.c` (`init_worktree_config`), `config.c`
//! (`repo_config_set_worktree_gently`) and `sparse-index.c` (`set_sparse_index_config`).

use std::path::{Path, PathBuf};

use crate::config::{self, Change, Config, Pattern, Scope, WriteOptions};
use crate::environment::Environment;
use crate::odb::Notices;
use crate::repository::Repository;
use crate::{Error, Result};

/// The per-worktree sparse-checkout pattern file, `info/sparse-checkout`.
pub fn sparse_checkout_file(repository: &Repository) -> PathBuf {
    repository.git_dir.join("info/sparse-checkout")
}

/// Which configuration file a sparse-checkout setting goes into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigFile {
    /// The per-worktree `config.worktree`.
    Worktree,
    /// The shared `config`.
    Common,
}

fn set_in_file(
    environment: &Environment,
    repository: &Repository,
    path: &Path,
    key: &[u8],
    value: Option<&[u8]>,
    notices: &Notices,
) -> Result<()> {
    let options = WriteOptions::new(environment, &repository.config)?;
    let change = Change { key, value, pattern: Pattern::Any, comment: None, replace_all: true };
    config::set_multivar(path, path, &change, options, notices)
}

/// Upstream `init_worktree_config`: turns on `extensions.worktreeConfig` and moves the
/// settings that must stay in the main worktree's file. Returns where later settings go.
///
/// # Errors
///
/// Fails when the common configuration cannot be locked or rewritten.
pub fn ensure_worktree_config(
    repository: &Repository,
    environment: &Environment,
    notices: &Notices,
) -> Result<ConfigFile> {
    if repository.format.worktree_config {
        return Ok(ConfigFile::Worktree);
    }
    let common = repository.common_dir.join("config");
    set_in_file(environment, repository, &common, b"extensions.worktreeConfig", Some(b"true"), notices)?;
    let main = repository.git_dir.join("config.worktree");
    let parsed = Config::from_file(environment, &common, Scope::Local)?;
    if let Some(entry) = parsed.get("core.bare")
        && entry.flag()?
    {
        set_in_file(environment, repository, &main, b"core.bare", Some(b"true"), notices)?;
        set_in_file(environment, repository, &common, b"core.bare", None, notices)?;
    }
    if let Some(entry) = parsed.get("core.worktree") {
        let value = entry.string()?.to_vec();
        set_in_file(environment, repository, &main, b"core.worktree", Some(&value), notices)?;
        set_in_file(environment, repository, &common, b"core.worktree", None, notices)?;
    }
    Ok(ConfigFile::Worktree)
}

/// Upstream `repo_config_set_worktree_gently`: writes `config.worktree` once the extension
/// is enabled, and the common file otherwise.
/// Sets one key in the chosen configuration file.
///
/// # Errors
///
/// Fails when the configuration file cannot be locked or rewritten.
pub fn set_worktree_config(
    repository: &Repository,
    environment: &Environment,
    notices: &Notices,
    file: ConfigFile,
    key: &[u8],
    value: &[u8],
) -> Result<()> {
    let path = match file {
        ConfigFile::Worktree => repository.git_dir.join("config.worktree"),
        ConfigFile::Common => repository.common_dir.join("config"),
    };
    set_in_file(environment, repository, &path, key, Some(value), notices)
}

/// Upstream `set_sparse_index_config` with a true value.
///
/// # Errors
///
/// Fails when the configuration file cannot be locked or rewritten.
pub fn enable_sparse_index_config(
    repository: &Repository,
    environment: &Environment,
    notices: &Notices,
    file: ConfigFile,
) -> Result<()> {
    set_worktree_config(repository, environment, notices, file, b"index.sparse", b"true")
}

/// Upstream `set_sparse_index_config` with a false value.
///
/// # Errors
///
/// Fails when the configuration file cannot be locked or rewritten.
pub fn disable_sparse_index_config(
    repository: &Repository,
    environment: &Environment,
    notices: &Notices,
    file: ConfigFile,
) -> Result<()> {
    set_worktree_config(repository, environment, notices, file, b"index.sparse", b"false")
}

/// Renders a configuration write failure the way `sparse-checkout` reports it.
pub fn config_error(error: Error) -> Error {
    match error {
        Error::Failed { message, .. } => Error::Fatal(message),
        other => other,
    }
}
