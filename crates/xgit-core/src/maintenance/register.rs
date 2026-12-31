//! `git maintenance register` and `unregister`.

use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::{Change, Config, NOTHING_SET, Pattern, Scope, WriteOptions, global_config_file, set_multivar};
use crate::environment::Environment;
use crate::odb::Notices;
use crate::repository::Repository;
use crate::{Error, Result};

use super::write_error;

fn maintpath(repository: &Repository) -> Vec<u8> {
    let path = repository.work_tree.as_ref().unwrap_or(&repository.git_dir);
    let resolved = std::fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.clone());
    resolved.as_os_str().as_bytes().to_vec()
}

fn local_config(repository: &Repository, directory: &Path) -> (PathBuf, PathBuf) {
    let path = repository.common_dir.join("config");
    let name = path
        .strip_prefix(directory)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| path.clone());
    (path, name)
}

fn repo_set(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    notices: &Notices,
    key: &[u8],
    value: &[u8],
) -> Result<()> {
    let (path, name) = local_config(repository, directory);
    let options = WriteOptions::new(environment, &repository.config)?;
    let change = Change {
        key,
        value: Some(value),
        pattern: Pattern::Any,
        comment: None,
        replace_all: false,
    };
    match set_multivar(&path, &name, &change, options, notices) {
        Ok(()) => Ok(()),
        Err(Error::Status(status)) if status == NOTHING_SET => Ok(()),
        Err(error) => Err(error),
    }
}

fn collect_repo_entries(
    config: &Config,
    stderr: &mut dyn Write,
) -> Result<Vec<Vec<u8>>> {
    let mut values = Vec::new();
    let mut missing = false;
    for entry in config.get_all("maintenance.repo") {
        match &entry.value {
            Some(value) => values.push(value.clone()),
            None => missing = true,
        }
    }
    if missing {
        write_error(stderr, b"missing value for 'maintenance.repo'");
        values.clear();
    }
    Ok(values)
}

fn target_config(
    environment: &Environment,
    notices: &Notices,
    config_file: Option<&Path>,
) -> Result<PathBuf> {
    if let Some(path) = config_file {
        return Ok(path.to_path_buf());
    }
    global_config_file(environment, notices).ok_or_else(|| Error::Fatal(b"$HOME not set".to_vec()))
}

/// Adds the repository to the global `maintenance.repo` list and sets its maintenance config.
///
/// # Errors
/// Returns an error if the repository or global configuration cannot be updated.
pub fn register(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    config_file: Option<&Path>,
    stderr: &mut dyn Write,
) -> Result<()> {
    let notices = Notices::default();
    let path = maintpath(repository);
    repo_set(repository, environment, directory, &notices, b"maintenance.auto", b"false")?;
    if repository.config.get("maintenance.strategy").is_none() {
        repo_set(repository, environment, directory, &notices, b"maintenance.strategy", b"incremental")?;
    }
    let existing = collect_repo_entries(&repository.config, stderr)?;
    let found = existing.iter().any(|value| *value == path);
    if !found {
        let target = target_config(environment, &notices, config_file)?;
        let options = WriteOptions::new(environment, &repository.config)?;
        let change = Change {
            key: b"maintenance.repo",
            value: Some(&path),
            pattern: Pattern::Never,
            comment: None,
            replace_all: false,
        };
        if set_multivar(&target, &target, &change, options, &notices).is_err() {
            let mut message = b"unable to add 'maintenance.repo' value of '".to_vec();
            message.extend_from_slice(&path);
            message.push(b'\'');
            let _ = notices.write_to(stderr);
            return Err(Error::Fatal(message));
        }
    }
    let _ = notices.write_to(stderr);
    Ok(())
}

/// Removes the repository from the global `maintenance.repo` list.
///
/// # Errors
/// Returns an error when the repository is not registered unless `force` is set, or when
/// the configuration cannot be updated.
pub fn unregister(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    config_file: Option<&Path>,
    force: bool,
    stderr: &mut dyn Write,
) -> Result<()> {
    let _ = directory;
    let notices = Notices::default();
    let path = maintpath(repository);
    let values = if let Some(file) = config_file {
        let config = Config::from_file(environment, file, Scope::Local)?;
        collect_repo_entries(&config, stderr)?
    } else {
        collect_repo_entries(&repository.config, stderr)?
    };
    let found = values.iter().any(|value| *value == path);
    if found {
        let target = target_config(environment, &notices, config_file)?;
        let options = WriteOptions::new(environment, &repository.config)?;
        let change = Change {
            key: b"maintenance.repo",
            value: None,
            pattern: Pattern::Fixed(&path),
            comment: None,
            replace_all: true,
        };
        match set_multivar(&target, &target, &change, options, &notices) {
            Ok(()) => {}
            Err(Error::Status(status)) if status == NOTHING_SET => {
                let _ = notices.write_to(stderr);
                let mut message = b"unable to unset 'maintenance.repo' value of '".to_vec();
                message.extend_from_slice(&path);
                message.push(b'\'');
                return Err(Error::Fatal(message));
            }
            Err(Error::Status(_)) if force => {}
            Err(error) => {
                if force {
                    let _ = notices.write_to(stderr);
                } else {
                    let _ = notices.write_to(stderr);
                    return Err(error);
                }
            }
        }
    } else if !force {
        let _ = notices.write_to(stderr);
        let mut message = b"repository '".to_vec();
        message.extend_from_slice(&path);
        message.extend_from_slice(b"' is not registered");
        return Err(Error::Fatal(message));
    }
    let _ = notices.write_to(stderr);
    Ok(())
}
