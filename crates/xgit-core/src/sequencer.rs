//! Cherry-pick, revert and the replay sequencer they share.
//!
//! Ported from upstream `sequencer.c`, `builtin/revert.c`, `merge.c` and the sequencer parts
//! of `builtin/commit.c`.

pub(crate) mod commit;
pub(crate) mod control;
pub(crate) mod merge;
pub(crate) mod message;
pub(crate) mod options;
pub(crate) mod pick;
pub(crate) mod state;
pub(crate) mod todo;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::advice::{Advice, Topic};
use crate::environment::Environment;
use crate::error::errno_text;
use crate::ident::IdentSettings;
use crate::index::Index;
use crate::loose;
use crate::object_name::ObjectNames;
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

pub use options::{Action, ReplayOptions};

/// Which replay operation the command asks for.
#[derive(Clone, Debug)]
pub enum Invocation {
    /// Start from commits. `single` selects the path that leaves no sequencer state.
    Revisions { single: bool, commits: Vec<Oid> },
    Continue,
    Skip,
    Abort,
    Quit,
}

/// What a replay invocation ends with. `Failed` is upstream's negative return, after the
/// command has already printed its `error:` lines; the caller dies with `<action> failed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Status(u8),
    Failed,
}

/// The external merge strategy runner, implemented by the command line layer because the
/// strategies call xgit commands. Upstream `try_merge_command`.
pub trait Strategies {
    fn run(
        &mut self,
        strategy: &[u8],
        arguments: &[Vec<u8>],
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> Result<u8>;
}

pub(crate) enum Failure {
    Printed,
    Fatal(Error),
}

impl Failure {
    pub(crate) fn into_error(self) -> Error {
        match self {
            Self::Fatal(error) => error,
            Self::Printed => Error::Status(1),
        }
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Fatal(error)
    }
}

pub(crate) type SResult<T> = std::result::Result<T, Failure>;

pub(crate) struct Session<'a, 'w> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub odb: &'a Odb,
    pub refs: &'a Refs,
    pub directory: &'a Path,
    pub index_path: PathBuf,
    pub names: ObjectNames<'a>,
    pub advice: Advice,
    pub ident_settings: IdentSettings,
    pub comment_line: Vec<u8>,
    pub out: &'w mut dyn Write,
    pub err: &'w mut dyn Write,
    pub strategies: &'w mut dyn Strategies,
    pub writer: loose::Writer<'a>,
    pub options: ReplayOptions,
    pub index: Index,
    pub message: Vec<u8>,
    pub hash: HashKind,
}

/// Builds a session for a caller that drives the sequencer steps itself, as `git rebase` does.
#[allow(clippy::too_many_arguments)]
pub(crate) fn open<'a, 'w>(
    repository: &'a Repository,
    environment: &'a Environment,
    odb: &'a Odb,
    refs: &'a Refs,
    directory: &'a Path,
    options: ReplayOptions,
    strategies: &'w mut dyn Strategies,
    out: &'w mut dyn Write,
    err: &'w mut dyn Write,
) -> Result<Session<'a, 'w>> {
    let advice = Advice::load(environment, &repository.config)?;
    let ident_settings = IdentSettings::from_config(&repository.config)?;
    let comment_line = crate::stripspace::comment_marker(&repository.config)?;
    let index_path = Index::path(repository, environment, directory);
    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    let hash = repository.format.hash;
    Ok(Session {
        repository,
        environment,
        odb,
        refs,
        directory,
        index_path,
        names,
        advice,
        ident_settings,
        comment_line,
        out,
        err,
        strategies,
        writer,
        options,
        index: Index::empty(hash),
        message: Vec::new(),
        hash,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn run<'a, 'w>(
    repository: &'a Repository,
    environment: &'a Environment,
    odb: &'a Odb,
    refs: &'a Refs,
    directory: &'a Path,
    options: &ReplayOptions,
    invocation: Invocation,
    strategies: &'w mut dyn Strategies,
    out: &'w mut dyn Write,
    err: &'w mut dyn Write,
) -> Result<Outcome> {
    options.validate_signing(environment)?;
    let mut session = open(
        repository,
        environment,
        odb,
        refs,
        directory,
        options.clone(),
        strategies,
        out,
        err,
    )?;
    let result = session.dispatch(invocation);
    let flushed = session.flush_notices();
    match result {
        Ok(outcome) => {
            flushed?;
            Ok(outcome)
        }
        Err(Failure::Printed) => {
            let _ = flushed;
            Ok(Outcome::Failed)
        }
        Err(Failure::Fatal(error)) => {
            let _ = flushed;
            Err(error)
        }
    }
}

impl<'a, 'w> Session<'a, 'w> {
    fn dispatch(&mut self, invocation: Invocation) -> SResult<Outcome> {
        match invocation {
            Invocation::Quit => {
                self.sequencer_remove_state()?;
                self.remove_branch_state()?;
                Ok(Outcome::Status(0))
            }
            Invocation::Abort => {
                self.sequencer_rollback()?;
                Ok(Outcome::Status(0))
            }
            Invocation::Continue => Ok(Outcome::Status(self.sequencer_continue()?)),
            Invocation::Skip => Ok(Outcome::Status(self.sequencer_skip()?)),
            Invocation::Revisions { single, commits } => {
                let status = if single {
                    let Some(&commit) = commits.first() else {
                        self.error_line(b"empty commit set passed")?;
                        return Err(Failure::Printed);
                    };
                    self.single_pick(commit)?
                } else {
                    self.sequencer_pick_revisions(commits)?
                };
                Ok(Outcome::Status(status))
            }
        }
    }

    pub(crate) fn action_name(&self) -> &'static [u8] {
        self.options.action.name()
    }

    pub(crate) fn flush_notices(&mut self) -> Result<()> {
        self.odb
            .notices()
            .write_to(self.err)
            .map_err(|error| write_error(&error))
    }

    pub(crate) fn write_out(&mut self, bytes: &[u8]) -> SResult<()> {
        self.out.write_all(bytes).map_err(|error| Failure::Fatal(write_error(&error)))
    }

    pub(crate) fn write_err(&mut self, bytes: &[u8]) -> SResult<()> {
        let _ = self.out.flush();
        self.err.write_all(bytes).map_err(|error| Failure::Fatal(write_error(&error)))
    }

    pub(crate) fn error_line(&mut self, text: &[u8]) -> SResult<()> {
        self.write_err(b"error: ")?;
        self.write_err(text)?;
        self.write_err(b"\n")
    }

    pub(crate) fn warning_line(&mut self, text: &[u8]) -> SResult<()> {
        self.write_err(b"warning: ")?;
        self.write_err(text)?;
        self.write_err(b"\n")
    }

    /// Upstream `advise`: hint lines without the "disable this message" instruction.
    pub(crate) fn advise_plain(&mut self, topic: Topic, text: &[u8]) -> SResult<()> {
        if !self.advice.is_enabled(topic) {
            return Ok(());
        }
        for line in text.strip_suffix(b"\n").unwrap_or(text).split(|&byte| byte == b'\n') {
            self.write_err(b"hint:")?;
            if !line.is_empty() {
                self.write_err(b" ")?;
                self.write_err(line)?;
            }
            self.write_err(b"\n")?;
        }
        Ok(())
    }

    /// Upstream `advise_if_enabled`.
    pub(crate) fn advise(&mut self, topic: Topic, text: &[u8]) -> SResult<()> {
        let notices = Notices::default();
        self.advice.give(topic, text, &notices);
        let mut buffer = Vec::new();
        let _ = notices.write_to(&mut buffer);
        self.write_err(&buffer)
    }
}

pub(crate) fn write_error(error: &std::io::Error) -> Error {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        return Error::ClosedOutput;
    }
    Error::fatal(format!("write failure: {}", errno_text(error)))
}

pub(crate) fn errno_action(action: &str, path: &Path, error: &std::io::Error) -> Error {
    Error::io(action, path, error)
}

/// Writes `data` to `path` through its lock, as upstream `write_file` and `write_message`.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> SResult<()> {
    let _ = fs::create_dir_all(path.parent().unwrap_or(Path::new(".")));
    let mut lock = crate::lockfile::Lock::acquire(path, crate::lockfile::LockOptions::default())
        .map_err(|error| Failure::Fatal(error))?;
    lock.write_all(data).map_err(|error| Failure::Fatal(Error::io("could not write to", path, &error)))?;
    lock.commit().map_err(|error| Failure::Fatal(Error::io("failed to finalize", path, &error)))
}

pub(crate) fn read_optional(path: &Path) -> SResult<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::Fatal(errno_action("could not read", path, &error))),
    }
}

pub(crate) fn unlink(path: &Path) {
    let _ = fs::remove_file(path);
}

pub(crate) fn is_directory(path: &Path) -> bool {
    fs::metadata(path).map(|meta| meta.is_dir()).unwrap_or(false)
}
