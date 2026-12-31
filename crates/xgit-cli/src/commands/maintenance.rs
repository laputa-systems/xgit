//! `git maintenance`: run tasks and manage background schedules.
//!
//! Ported from upstream Git `builtin/gc.c` (`cmd_maintenance`, option tables only).

use std::ffi::OsString;
use std::io::{self, IsTerminal as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use xgit_core::maintenance::{self, IsNeededOptions, RunOptions, Schedule, TaskLabel};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

const TOP_USAGE: &str = "git maintenance <subcommand> [<options>]";

#[derive(Clone, Copy, PartialEq, Eq)]
enum TopId {}

static TOP: Syntax<TopId> = Syntax {
    usage: &[TOP_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunId {
    Auto,
    Detach,
    Schedule,
    Quiet,
    Task,
}

static RUN: Syntax<RunId> = Syntax {
    usage: &["git maintenance run [--auto] [--[no-]quiet] [--task=<task>] [--schedule]"],
    options: &[
        Opt::new(RunId::Auto, "", "auto", "run tasks based on the state of the repository"),
        Opt::new(RunId::Detach, "", "detach", "perform maintenance in the background"),
        Opt::new(RunId::Schedule, "", "schedule", "run tasks based on frequency").takes("frequency"),
        Opt::new(RunId::Quiet, "", "quiet", "do not report progress or other information over stderr"),
        Opt::new(RunId::Task, "", "task", "run a specific task").takes("task").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum NeededId {
    Auto,
    Task,
}

static NEEDED: Syntax<NeededId> = Syntax {
    usage: &["git maintenance is-needed [--task=<task>] [--schedule]"],
    options: &[
        Opt::new(NeededId::Auto, "", "auto", "run tasks based on the state of the repository"),
        Opt::new(NeededId::Task, "", "task", "check a specific task").takes("task").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SchedulerId {
    Scheduler,
}

static START: Syntax<SchedulerId> = Syntax {
    usage: &["git maintenance start [--scheduler=<scheduler>]"],
    options: &[Opt::new(
        SchedulerId::Scheduler,
        "",
        "scheduler",
        "scheduler to trigger git maintenance run",
    )
    .takes("scheduler")
    .no_negation()],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopId {}

static STOP: Syntax<StopId> = Syntax {
    usage: &["git maintenance stop"],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigId {
    ConfigFile,
    Force,
}

static REGISTER: Syntax<ConfigId> = Syntax {
    usage: &["git maintenance register [--config-file <path>]"],
    options: &[Opt::new(ConfigId::ConfigFile, "", "config-file", "use given config file").takes("file")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static UNREGISTER: Syntax<ConfigId> = Syntax {
    usage: &["git maintenance unregister [--config-file <path>] [--force]"],
    options: &[
        Opt::new(ConfigId::ConfigFile, "", "config-file", "use given config file").takes("file"),
        Opt::new(ConfigId::Force, "f", "force", "return success even if repository was not registered"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let Some(first) = arguments.first() else {
        return Err(TOP.misuse(Some(b"need a subcommand")));
    };
    let name = first.as_bytes();
    if name == b"-h" || name == b"--help-all" {
        let _ = TOP.parse(&context.environment, arguments)?;
        return Ok(0);
    }
    if name.starts_with(b"-") {
        let _ = TOP.parse(&context.environment, arguments)?;
        return Err(TOP.misuse(None));
    }
    let rest = &arguments[1..];
    match name {
        b"run" => run_tasks(context, rest),
        b"is-needed" => is_needed(context, rest),
        b"start" => start(context, rest),
        b"stop" => stop(context, rest),
        b"register" => register(context, rest),
        b"unregister" => unregister(context, rest),
        _ => {
            let mut message = b"unknown subcommand: `".to_vec();
            message.extend_from_slice(name);
            message.push(b'\'');
            Err(TOP.misuse(Some(&message)))
        }
    }
}

fn parse_task(value: &[u8]) -> Result<TaskLabel> {
    TaskLabel::parse(value).ok_or_else(|| {
        let mut message = b"'".to_vec();
        message.extend_from_slice(value);
        message.extend_from_slice(b"' is not a valid task");
        Error::Failed { message, status: 129 }
    })
}

fn duplicate_task(value: &[u8]) -> Error {
    let mut message = b"task '".to_vec();
    message.extend_from_slice(value);
    message.extend_from_slice(b"' cannot be selected multiple times");
    Error::Failed { message, status: 129 }
}

fn parse_schedule(value: &[u8]) -> Result<Schedule> {
    Schedule::parse(value).ok_or_else(|| {
        let mut message = b"unrecognized --schedule argument '".to_vec();
        message.extend_from_slice(value);
        message.push(b'\'');
        Error::Fatal(message)
    })
}

fn run_tasks(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = RUN.parse(&context.environment, arguments)?;
    let mut auto = false;
    let mut detach = None;
    let mut schedule = Schedule::None;
    let mut quiet = !io::stderr().is_terminal();
    let mut tasks: Vec<TaskLabel> = Vec::new();
    for event in &parsed.events {
        let on = !event.negated;
        match event.id {
            RunId::Auto => auto = on,
            RunId::Detach => detach = Some(on),
            RunId::Schedule => {
                if event.negated {
                    return Err(Error::Fatal(b"--no-schedule is not allowed".to_vec()));
                }
                let value = event.value.as_ref().ok_or_else(|| RUN.misuse(None))?;
                schedule = parse_schedule(value.as_bytes())?;
            }
            RunId::Quiet => quiet = on,
            RunId::Task => {
                let value = event.value.as_ref().ok_or_else(|| RUN.misuse(None))?;
                let bytes = value.as_bytes();
                let task = parse_task(bytes)?;
                if tasks.contains(&task) {
                    return Err(duplicate_task(bytes));
                }
                tasks.push(task);
            }
        }
    }
    if !parsed.arguments.is_empty() {
        return Err(RUN.misuse(None));
    }
    if auto && schedule != Schedule::None {
        return Err(Error::Fatal(b"options '--auto' and '--schedule=' cannot be used together".to_vec()));
    }
    if !tasks.is_empty() && schedule != Schedule::None {
        return Err(Error::Fatal(b"options '--task=' and '--schedule=' cannot be used together".to_vec()));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let options = RunOptions { auto, detach, quiet, schedule, tasks };
    let mut stderr = io::stderr().lock();
    maintenance::run(&repository, &context.environment, &directory, &options, &mut stderr)
}

fn is_needed(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = NEEDED.parse(&context.environment, arguments)?;
    let mut auto = false;
    let mut tasks: Vec<TaskLabel> = Vec::new();
    for event in &parsed.events {
        match event.id {
            NeededId::Auto => auto = !event.negated,
            NeededId::Task => {
                let value = event.value.as_ref().ok_or_else(|| NEEDED.misuse(None))?;
                let bytes = value.as_bytes();
                let task = parse_task(bytes)?;
                if tasks.contains(&task) {
                    return Err(duplicate_task(bytes));
                }
                tasks.push(task);
            }
        }
    }
    if !parsed.arguments.is_empty() {
        return Err(NEEDED.misuse(None));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let options = IsNeededOptions { auto, tasks };
    let needed = maintenance::is_needed(&repository, &context.environment, &directory, &options)?;
    Ok(if needed { 0 } else { 1 })
}

fn start(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = START.parse(&context.environment, arguments)?;
    let mut scheduler = None;
    for event in &parsed.events {
        match event.id {
            SchedulerId::Scheduler => {
                scheduler = event.value.as_ref().map(|value| value.as_bytes().to_vec());
            }
        }
    }
    if !parsed.arguments.is_empty() {
        return Err(START.misuse(None));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let mut stderr = io::stderr().lock();
    maintenance::start(&repository, &context.environment, &directory, scheduler.as_deref(), &mut stderr)?;
    Ok(0)
}

fn stop(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = STOP.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(STOP.misuse(None));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let mut stderr = io::stderr().lock();
    maintenance::stop(&repository, &context.environment, &directory, &mut stderr)?;
    Ok(0)
}

fn config_options(parsed: &crate::options::Parsed<ConfigId>, unregister: bool) -> (Option<PathBuf>, bool) {
    let mut config_file = None;
    let mut force = false;
    for event in &parsed.events {
        match event.id {
            ConfigId::ConfigFile => {
                config_file = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(PathBuf::from)
                };
            }
            ConfigId::Force => force = !event.negated && unregister,
        }
    }
    (config_file, force)
}

fn register(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = REGISTER.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(REGISTER.misuse(None));
    }
    let (config_file, _) = config_options(&parsed, false);
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let mut stderr = io::stderr().lock();
    maintenance::register(&repository, &context.environment, &directory, config_file.as_deref(), &mut stderr)?;
    Ok(0)
}

fn unregister(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = UNREGISTER.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(UNREGISTER.misuse(None));
    }
    let (config_file, force) = config_options(&parsed, true);
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let mut stderr = io::stderr().lock();
    maintenance::unregister(
        &repository,
        &context.environment,
        &directory,
        config_file.as_deref(),
        force,
        &mut stderr,
    )?;
    Ok(0)
}
