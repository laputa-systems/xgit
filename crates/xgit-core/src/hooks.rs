//! The programs that a repository runs at certain points.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use crate::environment::Environment;
use crate::error::message;
use crate::repository::Repository;
use crate::{Error, Result};

/// Fails if the repository has a program for the hook `name`, because xgit cannot run it yet and
/// what it does or forbids must not be skipped. The search is that of upstream `list_hooks`.
pub fn refuse(repository: &Repository, environment: &Environment, name: &str) -> Result<()> {
    let config = &repository.config;
    let is_configured = config.entries().iter().any(|entry| {
        entry.key.starts_with(b"hook.")
            && entry.key.ends_with(b".event")
            && entry.value.as_deref() == Some(name.as_bytes())
    });
    let configured = config.get("core.hookspath").map(|entry| entry.path(environment)).transpose()?;
    let directory = match configured.flatten() {
        Some(path) => repository.work_tree.as_deref().unwrap_or(&repository.git_dir).join(path),
        None => repository.common_dir.join("hooks"),
    };
    let is_program = |meta: fs::Metadata| meta.is_file() && meta.permissions().mode() & 0o111 != 0;
    if is_configured || fs::metadata(directory.join(name)).is_ok_and(is_program) {
        return Err(Error::Unsupported(message([&"running the hook " as _, &name as _])));
    }
    Ok(())
}
