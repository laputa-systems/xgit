//! `git maintenance`: run optimization tasks and manage background schedules.
//!
//! Ported from upstream Git `builtin/gc.c` (`cmd_maintenance` and its helpers) in Git 2.98.

mod config;
mod register;
mod schedule;
mod tasks;

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use crate::environment::Environment;
use crate::repository::Repository;
use crate::{Error, Result};

#[doc(inline)]
pub use schedule::scheduled_start as start;
#[doc(inline)]
pub use schedule::scheduled_stop as stop;
#[doc(inline)]
pub use register::{register, unregister};

pub(crate) const DAEMONIZED: &str = "XGIT_MAINTENANCE_DAEMONIZED";
pub(crate) const DAEMON_LOCK: &str = "XGIT_MAINTENANCE_LOCK";
pub(crate) const DAEMON_HOOK: &str = "XGIT_MAINTENANCE_HOOK";

/// How often a scheduled maintenance task runs, ordered as upstream's priority enum.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Schedule {
    #[default]
    None = 0,
    Weekly = 1,
    Daily = 2,
    Hourly = 3,
}

impl Schedule {
    /// Parses `hourly`, `daily`, or `weekly` case-insensitively.
    pub fn parse(value: &[u8]) -> Option<Self> {
        if value.eq_ignore_ascii_case(b"hourly") {
            Some(Self::Hourly)
        } else if value.eq_ignore_ascii_case(b"daily") {
            Some(Self::Daily)
        } else if value.eq_ignore_ascii_case(b"weekly") {
            Some(Self::Weekly)
        } else {
            None
        }
    }

    /// The name the schedulers write into unit and plist files.
    pub fn frequency(self) -> Option<&'static str> {
        match self {
            Self::Hourly => Some("hourly"),
            Self::Daily => Some("daily"),
            Self::Weekly => Some("weekly"),
            Self::None => None,
        }
    }
}

/// One maintenance task, in the order tasks run within a phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskLabel {
    Prefetch,
    LooseObjects,
    IncrementalRepack,
    GeometricRepack,
    Gc,
    CommitGraph,
    PackRefs,
    ReflogExpire,
    WorktreePrune,
    RerereGc,
}

impl TaskLabel {
    /// Every task in the order the configuration and task files list them.
    pub const ALL: [TaskLabel; 10] = [
        Self::Prefetch,
        Self::LooseObjects,
        Self::IncrementalRepack,
        Self::GeometricRepack,
        Self::Gc,
        Self::CommitGraph,
        Self::PackRefs,
        Self::ReflogExpire,
        Self::WorktreePrune,
        Self::RerereGc,
    ];

    /// The task name used on the command line and in configuration keys.
    pub fn name(self) -> &'static str {
        match self {
            Self::Prefetch => "prefetch",
            Self::LooseObjects => "loose-objects",
            Self::IncrementalRepack => "incremental-repack",
            Self::GeometricRepack => "geometric-repack",
            Self::Gc => "gc",
            Self::CommitGraph => "commit-graph",
            Self::PackRefs => "pack-refs",
            Self::ReflogExpire => "reflog-expire",
            Self::WorktreePrune => "worktree-prune",
            Self::RerereGc => "rerere-gc",
        }
    }

    /// Parses a task name case-insensitively.
    pub fn parse(value: &[u8]) -> Option<Self> {
        Self::ALL.into_iter().find(|task| task.name().as_bytes().eq_ignore_ascii_case(value))
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|task| *task == self).unwrap_or(0)
    }
}

const SCHEDULED: u8 = 1 << 0;
const MANUAL: u8 = 1 << 1;

#[derive(Clone, Copy, Default)]
struct StrategyTask {
    kind: u8,
    schedule: Schedule,
}

fn strategy(name: &str) -> Result<[StrategyTask; 10]> {
    let mut tasks = [StrategyTask::default(); 10];
    let mut set = |label: TaskLabel, kind: u8, schedule: Schedule| {
        tasks[label.index()] = StrategyTask { kind, schedule };
    };
    match name.to_ascii_lowercase().as_str() {
        "incremental" => {
            set(TaskLabel::CommitGraph, SCHEDULED, Schedule::Hourly);
            set(TaskLabel::Prefetch, SCHEDULED, Schedule::Hourly);
            set(TaskLabel::IncrementalRepack, SCHEDULED, Schedule::Daily);
            set(TaskLabel::LooseObjects, SCHEDULED, Schedule::Daily);
            set(TaskLabel::PackRefs, SCHEDULED, Schedule::Weekly);
            set(TaskLabel::Gc, MANUAL, Schedule::None);
        }
        "gc" => {
            set(TaskLabel::Gc, SCHEDULED | MANUAL, Schedule::Daily);
        }
        "geometric" => {
            set(TaskLabel::CommitGraph, SCHEDULED | MANUAL, Schedule::Hourly);
            set(TaskLabel::GeometricRepack, SCHEDULED | MANUAL, Schedule::Daily);
            set(TaskLabel::PackRefs, SCHEDULED | MANUAL, Schedule::Daily);
            set(TaskLabel::RerereGc, SCHEDULED | MANUAL, Schedule::Weekly);
            set(TaskLabel::ReflogExpire, SCHEDULED | MANUAL, Schedule::Weekly);
            set(TaskLabel::WorktreePrune, SCHEDULED | MANUAL, Schedule::Weekly);
        }
        other => {
            return Err(Error::Fatal(
                format!("unknown maintenance strategy: '{other}'").into_bytes(),
            ));
        }
    }
    Ok(tasks)
}

fn resolve_tasks(
    config: &crate::config::Config,
    schedule: Schedule,
    selected: &[TaskLabel],
) -> Result<Vec<TaskLabel>> {
    if !selected.is_empty() {
        return Ok(selected.to_vec());
    }
    let mut strategy_tasks = if schedule != Schedule::None {
        [StrategyTask::default(); 10]
    } else {
        strategy("geometric")?
    };
    let kind = if schedule != Schedule::None { SCHEDULED } else { MANUAL };
    if let Some(entry) = config.get("maintenance.strategy") {
        let value = entry.string()?;
        let name = std::str::from_utf8(value).unwrap_or("");
        strategy_tasks = strategy(name)?;
    }
    let mut tasks = Vec::new();
    for label in TaskLabel::ALL {
        let index = label.index();
        let enabled_key = format!("maintenance.{}.enabled", label.name());
        if let Some(entry) = config.get(&enabled_key) {
            strategy_tasks[index].kind = if entry.flag()? { kind } else { 0 };
        }
        if strategy_tasks[index].kind & kind == 0 {
            continue;
        }
        if schedule != Schedule::None {
            let schedule_key = format!("maintenance.{}.schedule", label.name());
            if let Some(entry) = config.get(&schedule_key) {
                let value = entry.string()?;
                strategy_tasks[index].schedule = Schedule::parse(value).unwrap_or(Schedule::None);
            }
            if strategy_tasks[index].schedule < schedule {
                continue;
            }
        }
        tasks.push(label);
    }
    Ok(tasks)
}

/// Parsed options of `git maintenance run`.
#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    pub auto: bool,
    pub detach: Option<bool>,
    pub quiet: bool,
    pub schedule: Schedule,
    pub tasks: Vec<TaskLabel>,
}

/// Parsed options of `git maintenance is-needed`.
#[derive(Clone, Debug, Default)]
pub struct IsNeededOptions {
    pub auto: bool,
    pub tasks: Vec<TaskLabel>,
}

pub(super) fn object_dir(repository: &Repository, environment: &Environment, directory: &Path) -> Result<PathBuf> {
    let refs = crate::refs::Refs::open(repository)?;
    let odb = crate::odb::Odb::open(repository, environment, directory, &refs)?;
    Ok(odb.directory().0.to_owned())
}

/// Runs the selected maintenance tasks, returning the process exit status.
///
/// # Errors
/// Returns an error for fatal configuration or object database failures.
pub fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    options: &RunOptions,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let gc_config = config::load(repository, environment)?;
    let tasks = resolve_tasks(&repository.config, options.schedule, &options.tasks)?;
    tasks::run(
        repository,
        environment,
        directory,
        &gc_config,
        &tasks,
        options,
        stderr,
    )
}

/// Reports whether `--auto` conditions currently want any selected task to run.
///
/// # Errors
/// Returns an error for fatal configuration or object database failures.
pub fn is_needed(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    options: &IsNeededOptions,
) -> Result<bool> {
    let gc_config = config::load(repository, environment)?;
    let tasks = resolve_tasks(&repository.config, Schedule::None, &options.tasks)?;
    if !options.auto {
        return Ok(true);
    }
    tasks::any_needed(repository, environment, directory, &gc_config, &tasks)
}

/// Runs the configured auto-maintenance command after a user-facing Git command.
///
/// # Errors
/// Returns an error if configuration cannot be read or the maintenance process cannot start.
pub fn run_auto_maintenance(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    quiet: bool,
    redirect_stdout: bool,
) -> Result<i32> {
    let config = &repository.config;
    let enabled = if let Some(entry) = config.get("maintenance.auto") {
        entry.flag()?
    } else if let Some(entry) = config.get("gc.auto") {
        entry.small_integer()? > 0
    } else {
        true
    };
    if !enabled {
        return Ok(0);
    }
    let auto_detach = if let Some(entry) = config.get("maintenance.autodetach") {
        entry.flag()?
    } else if let Some(entry) = config.get("gc.autodetach") {
        entry.flag()?
    } else {
        environment.flag("GIT_TEST_MAINT_AUTO_DETACH", true)?
    };
    let mut arguments: Vec<Vec<u8>> = vec![b"maintenance".to_vec(), b"run".to_vec(), b"--auto".to_vec()];
    arguments.push(if quiet { b"--quiet".to_vec() } else { b"--no-quiet".to_vec() });
    arguments.push(if auto_detach { b"--detach".to_vec() } else { b"--no-detach".to_vec() });
    spawn_git_streams(environment, directory, &arguments, redirect_stdout)
}

pub(super) fn spawn_git_streams(
    environment: &Environment,
    directory: &Path,
    arguments: &[Vec<u8>],
    redirect_stdout: bool,
) -> Result<i32> {
    let words: Vec<OsString> = arguments.iter().map(|argument| os_string(argument)).collect();
    let child_trace = crate::trace2::child_start(&crate::trace2::ChildCommand {
        class: None,
        hook: None,
        directory: None,
        git: true,
        shell: false,
        arguments: &words,
    });
    let exe = crate::run_command::git_executable().map_err(|error| Error::fatal(format!("cannot locate git: {error}")))?;
    let mut command = environment.command(&exe);
    command.args(&words);
    command.current_dir(directory);
    if redirect_stdout {
        if let Ok(stderr) = rustix::io::dup(std::io::stderr()) {
            command.stdout(Stdio::from(stderr));
        } else {
            command.stdout(Stdio::null());
        }
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            child_trace.exit(None, -1);
            let name = arguments.first().map_or(&b""[..], Vec::as_slice);
            return Err(Error::fatal(format!("cannot run {}: {error}", String::from_utf8_lossy(name))));
        }
    };
    let pid = child.id();
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => {
            child_trace.exit(Some(pid), -1);
            return Err(Error::fatal(format!("wait error: {error}")));
        }
    };
    let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or_default());
    child_trace.exit(Some(pid), code);
    Ok(code)
}

pub(super) struct RunningGit {
    pub child: std::process::Child,
    trace: crate::trace2::Child,
}

impl RunningGit {
    pub fn finish(mut self) -> Result<i32> {
        let pid = self.child.id();
        let status = match self.child.wait() {
            Ok(status) => status,
            Err(error) => {
                self.trace.exit(Some(pid), -1);
                return Err(Error::fatal(format!("wait error: {error}")));
            }
        };
        let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or_default());
        self.trace.exit(Some(pid), code);
        Ok(code)
    }
}

pub(super) fn spawn_git_child(
    environment: &Environment,
    directory: &Path,
    arguments: &[Vec<u8>],
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
) -> Result<RunningGit> {
    let words: Vec<OsString> = arguments.iter().map(|argument| os_string(argument)).collect();
    let child_trace = crate::trace2::child_start(&crate::trace2::ChildCommand {
        class: None,
        hook: None,
        directory: None,
        git: true,
        shell: false,
        arguments: &words,
    });
    let exe = crate::run_command::git_executable().map_err(|error| Error::fatal(format!("cannot locate git: {error}")))?;
    let mut command = environment.command(&exe);
    command.args(&words);
    command.current_dir(directory);
    command.stdin(stdin);
    command.stdout(stdout);
    command.stderr(stderr);
    match command.spawn() {
        Ok(child) => Ok(RunningGit { child, trace: child_trace }),
        Err(error) => {
            child_trace.exit(None, -1);
            let name = arguments.first().map_or(&b""[..], Vec::as_slice);
            Err(Error::fatal(format!("cannot run {}: {error}", String::from_utf8_lossy(name))))
        }
    }
}

pub(super) fn os_string(bytes: &[u8]) -> OsString {
    use std::os::unix::ffi::OsStringExt as _;
    OsString::from_vec(bytes.to_vec())
}

pub(super) fn write_line(stderr: &mut dyn Write, parts: &[&[u8]]) {
    let mut line = Vec::new();
    for part in parts {
        line.extend_from_slice(part);
    }
    let _ = stderr.write_all(&line);
}

pub(super) fn write_warning(stderr: &mut dyn Write, message: &[u8]) {
    write_line(stderr, &[b"warning: ", message, b"\n"]);
}

pub(super) fn write_error(stderr: &mut dyn Write, message: &[u8]) {
    write_line(stderr, &[b"error: ", message, b"\n"]);
}

