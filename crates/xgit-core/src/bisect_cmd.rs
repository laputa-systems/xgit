//! `git bisect`: find the commit that changed behavior. Ported from upstream
//! `builtin/bisect.c`.

mod next;
mod run;
mod state;
mod support;

use std::io::Write;
use std::path::Path;

use crate::environment::Environment;
use crate::odb::Odb;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

pub use support::Driver;

/// Upstream `enum bisect_error`. Success steps have negative codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Failed,
    OnlySkippedLeft,
    MergeBaseCheck,
    NoTestableCommit,
    FirstBadFound,
    MergeBaseTested,
}

impl Outcome {
    pub fn code(self) -> i32 {
        match self {
            Self::Ok => 0,
            Self::Failed => -1,
            Self::OnlySkippedLeft => -2,
            Self::MergeBaseCheck => -3,
            Self::NoTestableCommit => -4,
            Self::FirstBadFound => -10,
            Self::MergeBaseTested => -11,
        }
    }

    pub fn is_success(self) -> bool {
        matches!(self, Self::Ok | Self::FirstBadFound | Self::MergeBaseTested)
    }

    /// Upstream `cmd_bisect` returns `is_bisect_success(res) ? 0 : -res`.
    pub fn exit_status(self) -> u8 {
        if self.is_success() {
            0
        } else {
            (0i32.wrapping_sub(self.code())) as u8
        }
    }

    /// The code a shell status in `1..=4` stands for when it escapes as [`Error::Status`].
    pub fn from_status(status: u8) -> Option<Self> {
        match status {
            1 => Some(Self::Failed),
            2 => Some(Self::OnlySkippedLeft),
            3 => Some(Self::MergeBaseCheck),
            4 => Some(Self::NoTestableCommit),
            _ => None,
        }
    }
}

/// What one `git bisect` invocation carries while it works.
pub struct Run<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    pub driver: &'a mut dyn Driver,
}

/// Upstream `git_bisect_usage`.
pub fn usage_text() -> Vec<u8> {
    let lines = [
        "git bisect start [--term-(bad|new)=<term-new> --term-(good|old)=<term-old>]\n                 [--no-checkout] [--first-parent] [--reset-when-found[=<where>]] [<bad> [<good>...]] [--] [<pathspec>...]",
        "git bisect (bad|new|<term-new>) [<rev>]",
        "git bisect (good|old|<term-old>) [<rev>...]",
        "git bisect terms [--term-(good|old) | --term-(bad|new)]",
        "git bisect skip [(<rev>|<range>)...]",
        "git bisect next",
        "git bisect reset [<commit>]",
        "git bisect (visualize|view)",
        "git bisect replay <logfile>",
        "git bisect log",
        "git bisect run [--reset-when-found[=<where>]] <cmd> [<arg>...]",
        "git bisect help",
    ];
    let mut text = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        text.extend_from_slice(if at == 0 { b"usage: " } else { b"   or: " });
        text.extend_from_slice(line.as_bytes());
        text.push(b'\n');
    }
    text
}

pub fn usage_error(reason: Option<&[u8]>) -> Error {
    let mut text = Vec::new();
    if let Some(reason) = reason {
        text.extend_from_slice(b"error: ");
        text.extend_from_slice(reason);
        text.extend_from_slice(b"\n\n");
    }
    text.extend_from_slice(&usage_text());
    Error::Usage { text, requested: false }
}

pub fn start(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    state::start_command(run, args)
}

pub fn state(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    state::state_command(run, args)
}

pub fn skip(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    state::skip_command(run, args)
}

pub fn next(run: &mut Run<'_>) -> Result<Outcome> {
    next::next_command(run)
}

pub fn reset(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    state::reset_command(run, args)
}

pub fn log(run: &mut Run<'_>) -> Result<Outcome> {
    state::log_command(run)
}

pub fn terms(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    state::terms_command(run, args)
}

pub fn replay(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    state::replay_command(run, args)
}

pub fn visualize(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    state::visualize_command(run, args)
}

pub fn run_command(run: &mut Run<'_>, args: &[Vec<u8>]) -> Result<Outcome> {
    run::run_command(run, args)
}

/// Applies `--reset-when-found` after the first bad commit was found and maps the result to
/// the process exit status.
pub fn finalize(run: &mut Run<'_>, outcome: Result<Outcome>) -> Result<u8> {
    let outcome = outcome?;
    if outcome == Outcome::FirstBadFound
        && let Some(mode) = support::read_reset_when_found(run)?
    {
        support::reset_when_found(run, mode)?;
    }
    Ok(outcome.exit_status())
}
