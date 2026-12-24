//! Which configuration a command line is about.

use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use xgit_core::config::{
    Config, Reader, Scope, Source, global_config_file, normalize_path, system_config_path,
};
use xgit_core::environment::Environment;
use xgit_core::odb::Notices;
use xgit_core::repository::{RepositoryForConfig, RepositoryView};
use xgit_core::{Error, Result};

use super::options::{Settings, misuse};
use crate::context::Context;

enum Target {
    AllScopes,
    File { name: PathBuf, scope: Scope },
    Stdin,
    Blob(Vec<u8>),
}

/// Upstream `struct config_location_options` after `location_options_init`.
pub struct Location {
    repository: Option<RepositoryForConfig>,
    /// What file names start from.
    directory: PathBuf,
    target: Target,
    includes: bool,
}

/// A config file to change: its path, and what messages call it.
pub struct File {
    pub path: PathBuf,
    pub name: PathBuf,
}

/// What to call the operations that need a file.
#[derive(Clone, Copy)]
pub enum Purpose {
    Write,
    Edit,
}

impl Location {
    pub fn new(context: &Context<'_>, notices: &Notices, settings: &Settings) -> Result<Self> {
        let environment = &context.environment;
        let file = settings.file.as_deref().or_else(|| environment.get("GIT_CONFIG"));
        let chosen = [
            settings.global,
            settings.system,
            settings.local,
            settings.worktree,
            file.is_some(),
            settings.blob.is_some(),
        ];
        if chosen.into_iter().filter(|&chosen| chosen).count() > 1 {
            return Err(misuse("only one config file at a time"));
        }
        let repository = context.repository_for_config(notices)?;
        let view = repository.as_ref().map(RepositoryForConfig::view);
        let current = context.directory()?;
        let directory = view.map_or(current, |repository| &repository.setup.directory).to_owned();
        let needs_repository = |option: &str| {
            let outside = || Error::fatal(format!("{option} can only be used inside a git repository"));
            view.ok_or_else(outside)
        };
        let target = if settings.global {
            let name = global_config_file(environment, notices).ok_or_else(|| Error::fatal("$HOME not set"))?;
            Target::File { name, scope: Scope::Global }
        } else if settings.system {
            Target::File { name: normalize_path(&system_config_path(environment)), scope: Scope::System }
        } else if settings.local {
            Target::File { name: needs_repository("--local")?.setup.config(), scope: Scope::Local }
        } else if settings.worktree {
            Target::File { name: worktree_file(needs_repository("--worktree")?)?, scope: Scope::Local }
        } else if let Some(blob) = &settings.blob {
            needs_repository("--blob")?;
            Target::Blob(blob.as_bytes().to_vec())
        } else if file.is_some_and(|file| file == "-") {
            Target::Stdin
        } else if let Some(file) = file {
            let prefix = current.strip_prefix(&directory).unwrap_or(Path::new(""));
            Target::File { name: prefix.join(file), scope: Scope::Command }
        } else {
            Target::AllScopes
        };
        let includes = settings.includes.unwrap_or(!matches!(target, Target::File { .. }));
        Ok(Self { repository, directory, target, includes })
    }

    pub fn reader<'a>(&'a self, environment: &'a Environment) -> Reader<'a> {
        let mut reader = Reader::new(environment, self.repository.as_ref().map(RepositoryForConfig::view));
        reader.directory = &self.directory;
        reader.includes = self.includes;
        reader.source = match &self.target {
            Target::AllScopes => Source::AllScopes,
            Target::File { name, scope } => Source::File { name, scope: *scope },
            Target::Stdin => Source::Stdin,
            Target::Blob(name) => Source::Blob(name),
        };
        reader
    }

    /// The one file that was chosen.
    pub fn file_name(&self) -> Option<&Path> {
        match &self.target {
            Target::File { name, .. } => Some(name),
            Target::AllScopes | Target::Stdin | Target::Blob(_) => None,
        }
    }

    pub fn is_global(&self) -> bool {
        matches!(self.target, Target::File { scope: Scope::Global, .. })
    }

    /// The file to change, by default the repository's. Upstream `check_write`.
    pub fn file(&self, purpose: Purpose) -> Result<File> {
        if self.file_name().is_none() && self.repository.is_none() {
            return Err(Error::fatal("not in a git directory"));
        }
        let name = match (&self.target, &self.repository, purpose) {
            (Target::File { name, .. }, _, _) => name.clone(),
            (Target::AllScopes, Some(repository), _) => repository.view().setup.config(),
            (Target::AllScopes, None, _) => return Err(Error::fatal("not in a git directory")),
            (Target::Stdin, _, Purpose::Write) => return Err(Error::fatal("writing to stdin is not supported")),
            (Target::Stdin, _, Purpose::Edit) => return Err(Error::fatal("editing stdin is not supported")),
            (Target::Blob(_), _, Purpose::Write) => {
                return Err(Error::fatal("writing config blobs is not supported"));
            }
            (Target::Blob(_), _, Purpose::Edit) => return Err(Error::fatal("editing blobs is not supported")),
        };
        Ok(File { path: self.directory.join(&name), name })
    }

    /// The settings in effect, whatever was chosen.
    pub fn effective_config(&self, environment: &Environment) -> Result<Config> {
        match &self.repository {
            Some(repository) => repository.config(environment),
            None => Config::load(environment, None),
        }
    }
}

fn worktree_file(repository: RepositoryView<'_>) -> Result<PathBuf> {
    if repository.worktree_config {
        return Ok(repository.setup.worktree_config());
    }
    if has_linked_worktrees(repository) {
        return Err(Error::fatal(
            "--worktree cannot be used with multiple working trees unless the config\n\
             extension worktreeConfig is enabled. Please read \"CONFIGURATION FILE\"\n\
             section in \"git help worktree\" for details",
        ));
    }
    Ok(repository.setup.config())
}

/// Whether upstream `get_worktrees` lists more than the main worktree: it skips an entry whose
/// `gitdir` file is missing or empty.
fn has_linked_worktrees(repository: RepositoryView<'_>) -> bool {
    let Ok(entries) = fs::read_dir(repository.common_dir.join("worktrees")) else { return false };
    entries.flatten().any(|entry| fs::read(entry.path().join("gitdir")).is_ok_and(|text| !text.is_empty()))
}
