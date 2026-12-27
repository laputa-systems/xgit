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

/// Which sparse-checkout configuration a command asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SparseMode {
    No,
    All,
    Cone,
}

/// Writes the sparse-checkout mode into worktree configuration, enabling worktree config first.
pub fn set_config(
    repository: &Repository,
    environment: &Environment,
    notices: &Notices,
    mode: SparseMode,
) -> Result<ConfigFile> {
    let file = ensure_worktree_config(repository, environment, notices).map_err(config_error)?;
    let apply: &[u8] = if matches!(mode, SparseMode::No) { b"false" } else { b"true" };
    set_worktree_config(repository, environment, notices, file, b"core.sparseCheckout", apply)
        .map_err(config_error)?;
    let cone: &[u8] = if matches!(mode, SparseMode::Cone) { b"true" } else { b"false" };
    set_worktree_config(repository, environment, notices, file, b"core.sparseCheckoutCone", cone)
        .map_err(config_error)?;
    if matches!(mode, SparseMode::No) {
        disable_sparse_index_config(repository, environment, notices, file).map_err(config_error)?;
    }
    Ok(file)
}

/// Applies the requested cone and sparse-index modes, recording the mode when sparse checkout
/// was off. Upstream `update_modes`.
pub fn update_modes(
    repository: &Repository,
    environment: &Environment,
    notices: &Notices,
    cone_mode: Option<bool>,
    sparse_index: Option<bool>,
    settings: &mut super::update::SparseSettings,
) -> Result<()> {
    let record_mode = cone_mode.is_some() || !settings.apply_sparse_checkout;
    let cone = match cone_mode {
        Some(cone) => cone,
        None => {
            if settings.apply_sparse_checkout {
                settings.core_sparse_checkout_cone
            } else {
                true
            }
        }
    };
    settings.apply_sparse_checkout = true;
    settings.core_sparse_checkout_cone = cone;
    let mode = if cone { SparseMode::Cone } else { SparseMode::All };
    let file = if record_mode {
        set_config(repository, environment, notices, mode)?
    } else if repository.format.worktree_config {
        ConfigFile::Worktree
    } else {
        ConfigFile::Common
    };
    if let Some(enable) = sparse_index {
        if enable {
            enable_sparse_index_config(repository, environment, notices, file).map_err(config_error)?;
        } else {
            disable_sparse_index_config(repository, environment, notices, file).map_err(config_error)?;
        }
        settings.sparse_index = enable;
    }
    Ok(())
}

/// Renders a configuration write failure the way `sparse-checkout` reports it.
pub fn config_error(error: Error) -> Error {
    match error {
        Error::Failed { message, .. } => Error::Fatal(message),
        other => other,
    }
}
