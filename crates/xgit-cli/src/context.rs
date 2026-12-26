use std::cell::Cell;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use xgit_core::config::Config;
use xgit_core::environment::Environment;
use xgit_core::error::errno_text;
use xgit_core::odb::Notices;
use xgit_core::repository::{Discovery, Repository, RepositoryForConfig};
use xgit_core::{Error, Result, trace, trace2};

/// Everything one invocation may use. There is no global state beside it.
pub struct Context<'a> {
    pub environment: Environment,
    /// `git --bare`: the repository has no worktree, whatever its settings say.
    pub is_forced_bare: bool,
    directory: Result<PathBuf>,
    /// Buffered standard output, flushed when the command ends.
    pub out: &'a mut dyn Write,
    setup_traced: Cell<bool>,
}

#[allow(dead_code, reason = "setup steps, available to every command")]
impl<'a> Context<'a> {
    pub fn new(environment: Environment, out: &'a mut dyn Write) -> Self {
        let directory = current_directory().map_err(|e| {
            Error::fatal(format!("Unable to read current working directory: {}", errno_text(&e)))
        });
        Self { environment, is_forced_bare: false, directory, out, setup_traced: Cell::new(false) }
    }

    /// The current directory, absolute and free of symlinks. Commands that do not need one
    /// also run in a directory that has been deleted.
    pub fn directory(&self) -> Result<&Path> {
        self.directory.as_deref().map_err(Clone::clone)
    }

    /// The repository, or the error upstream prints when there is none.
    pub fn repository(&self) -> Result<Repository> {
        match self.discover()? {
            Discovery::Found(repository) => Ok(repository),
            Discovery::NotFound(error) => Err(error),
        }
    }

    /// For commands that also work outside a repository.
    pub fn repository_if_any(&self) -> Result<Option<Repository>> {
        match self.discover()? {
            Discovery::Found(repository) => Ok(Some(repository)),
            Discovery::NotFound(_) => Ok(None),
        }
    }

    fn discover(&self) -> Result<Discovery> {
        let discovery = Repository::discover(&self.environment, self.directory()?)?;
        if let Discovery::Found(repository) = &discovery {
            trace2::define_repository(repository);
            self.trace_repo_setup(repository);
        }
        Ok(discovery)
    }

    /// Upstream `trace_repo_setup`: the five `setup:` lines on `GIT_TRACE_SETUP`.
    fn trace_repo_setup(&self, repository: &Repository) {
        if self.setup_traced.get() || !trace::SETUP.want() {
            return;
        }
        let Ok(original) = self.directory() else { return };
        self.setup_traced.set(true);
        let prefix = repository.prefix(original).filter(|prefix| !prefix.is_empty());
        let line = |label: &str, value: &[u8]| {
            let mut line = b"setup: ".to_vec();
            line.extend_from_slice(label.as_bytes());
            line.extend_from_slice(b": ");
            quote_crnl(value, &mut line);
            line.push(b'\n');
            trace::SETUP.printf(&line);
        };
        line("git_dir", repository.setup.git_dir.as_os_str().as_bytes());
        line("git_common_dir", repository.setup.common_dir.as_os_str().as_bytes());
        line(
            "worktree",
            repository.work_tree.as_deref().map_or(b"(null)" as &[u8], |path| path.as_os_str().as_bytes()),
        );
        line("cwd", repository.setup.directory.as_os_str().as_bytes());
        line("prefix", prefix.as_deref().map_or(b"(null)" as &[u8], |prefix| prefix.as_bytes()));
    }

    /// Names the command in the trace, together with the settings the user asked to see there.
    #[track_caller]
    pub fn trace_command(&mut self, name: &[u8]) {
        trace2::command_name(&mut self.environment, name);
        trace2::parameters(&self.environment, || {
            let directory = self.directory().ok()?;
            match Repository::discover(&self.environment, directory) {
                Ok(Discovery::Found(repository)) => Some(repository.config),
                _ => Config::load(&self.environment, None).ok(),
            }
        });
    }

    /// For `git config` alone, see [`RepositoryForConfig`].
    pub fn repository_for_config(&self, notices: &Notices) -> Result<Option<RepositoryForConfig>> {
        let found = RepositoryForConfig::discover(&self.environment, self.directory()?, notices)?;
        if let Some(Ok(repository)) = found.as_ref().map(|found| found.view().contents()) {
            trace2::define_repository(repository);
            self.trace_repo_setup(repository);
        }
        Ok(found)
    }

    /// The settings in effect, with or without a repository.
    pub fn config(&self) -> Result<Config> {
        match self.repository_if_any()? {
            Some(repository) => Ok(repository.config),
            None => Config::load(&self.environment, None),
        }
    }

    /// Moves to the worktree root, where all repository paths are relative, and returns the
    /// prefix that command-line paths need. Upstream `setup_git_directory` plus
    /// `setup_work_tree`.
    pub fn enter_work_tree(&mut self, repository: &Repository) -> Result<OsString> {
        if repository.worktree_config_is_bogus {
            return Err(Error::fatal("unable to set up work tree using invalid config"));
        }
        let Some(root) = &repository.work_tree else {
            return Err(Error::fatal("this operation must be run in a work tree"));
        };
        let prefix = repository.prefix(self.directory()?).unwrap_or_default();
        self.change_directory(root)?;
        Ok(prefix)
    }

    /// Moves to the root of the worktree if the current directory is below it, as upstream does for
    /// every command that looks for a repository, and returns the current directory from there.
    pub fn follow_setup(&mut self, repository: &Repository) -> Result<OsString> {
        let Some(prefix) = repository.prefix(self.directory()?) else { return Ok(OsString::new()) };
        if let Some(root) = &repository.work_tree {
            self.change_directory(root)?;
        }
        Ok(prefix)
    }

    pub fn change_directory(&mut self, path: &Path) -> Result<()> {
        self.try_change_directory(path).map_err(|e| Error::io("cannot change to", path, &e))
    }

    /// The raw failure, for callers with their own wording.
    pub fn try_change_directory(&mut self, path: &Path) -> std::io::Result<()> {
        std::env::set_current_dir(path)?;
        self.directory = Ok(current_directory()?);
        Ok(())
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes).map_err(|e| write_error(&e))
    }
}

fn quote_crnl(text: &[u8], out: &mut Vec<u8>) {
    for &byte in text {
        match byte {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            _ => out.push(byte),
        }
    }
}

fn current_directory() -> std::io::Result<PathBuf> {
    std::env::current_dir().and_then(std::fs::canonicalize)
}

pub fn write_error(error: &std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        return Error::ClosedOutput;
    }
    Error::fatal(format!("write failure on standard output: {}", errno_text(error)))
}
