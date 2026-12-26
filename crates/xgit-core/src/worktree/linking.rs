use std::fs;
use std::path::Path;

use crate::config::{self, Change, Config, Pattern, Scope, WriteOptions};
use crate::environment::Environment;
use crate::odb::Notices;
use crate::path::relative_path;
use crate::repository::Repository;
use crate::Result;

use super::fs::{bytes, path_from, real_path_die, strip_suffix};
use super::ops::write_locked_file;

fn config_path(repository: &Repository) -> std::path::PathBuf {
    repository.common_dir.join("config")
}

fn set_config_value(
    environment: &Environment,
    repository: &Repository,
    key: &[u8],
    value: &[u8],
) -> Result<()> {
    let path = config_path(repository);
    let notices = Notices::default();
    let options = WriteOptions::new(environment, &repository.config)?;
    let change = Change {
        key,
        value: Some(value),
        pattern: Pattern::Any,
        comment: None,
        replace_all: true,
    };
    let name = Path::new(".git/config");
    config::set_multivar(&path, name, &change, options, &notices).map_err(|error| match error {
        crate::Error::Failed { message, .. } => crate::Error::Fatal(message),
        other => other,
    })
}

/// Upstream `upgrade_repository_format` for the version relative worktrees need.
fn upgrade_to_v1(environment: &Environment, repository: &Repository) -> Result<()> {
    let path = config_path(repository);
    let version = match Config::from_file(environment, &path, Scope::Local) {
        Ok(config) => config.integer("core.repositoryformatversion")?.unwrap_or(-1),
        Err(_) => -1,
    };
    if version >= 1 {
        return Ok(());
    }
    if version > 1 {
        return Err(crate::Error::fatal(format!(
            "Expected git repo version <= 1, found {version}"
        )));
    }
    set_config_value(environment, repository, b"core.repositoryformatversion", b"1")
}

/// Upstream `write_worktree_linking_files`: the `gitdir` file and the `.git` file that point at
/// each other, absolute or relative.
pub fn write_worktree_linking_files(
    environment: &Environment,
    repository: &Repository,
    dotgit: &Path,
    gitdir: &Path,
    use_relative_paths: bool,
) -> Result<()> {
    let mut path_bytes = bytes(dotgit).to_vec();
    let stripped = strip_suffix(&path_bytes, b"/.git").to_vec();
    if stripped.len() != path_bytes.len() {
        path_bytes = stripped;
    }
    let path = real_path_die(&path_from(&path_bytes), false)?;
    let mut repo_bytes = bytes(gitdir).to_vec();
    let stripped = strip_suffix(&repo_bytes, b"/gitdir").to_vec();
    if stripped.len() != repo_bytes.len() {
        repo_bytes = stripped;
    }
    let repo_path = real_path_die(&path_from(&repo_bytes), false)?;

    if use_relative_paths && !repository.format.relative_worktrees {
        upgrade_to_v1(environment, repository)?;
        set_config_value(environment, repository, b"extensions.relativeworktrees", b"true")?;
    }

    let (gitdir_contents, dotgit_contents) = if use_relative_paths {
        let mut gitdir_bytes = relative_path(bytes(&path), bytes(&repo_path));
        gitdir_bytes.extend_from_slice(b"/.git");
        let mut dotgit_bytes = b"gitdir: ".to_vec();
        dotgit_bytes.extend_from_slice(&relative_path(bytes(&repo_path), bytes(&path)));
        (gitdir_bytes, dotgit_bytes)
    } else {
        let mut gitdir_bytes = bytes(&path).to_vec();
        gitdir_bytes.extend_from_slice(b"/.git");
        let mut dotgit_bytes = b"gitdir: ".to_vec();
        dotgit_bytes.extend_from_slice(bytes(&repo_path));
        (gitdir_bytes, dotgit_bytes)
    };
    write_locked_file(repository, gitdir, &[&gitdir_contents[..], b"\n"].concat())?;
    write_locked_file(repository, dotgit, &[&dotgit_contents[..], b"\n"].concat())?;
    Ok(())
}

pub fn copy_file_plain(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    let data = fs::read(from)?;
    fs::write(to, data)
}
