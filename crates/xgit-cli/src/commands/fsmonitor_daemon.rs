//! `git fsmonitor--daemon`: the built-in file system monitor's control and server commands.
//!
//! Ported from upstream `builtin/fsmonitor--daemon.c`.

use std::ffi::OsString;
use std::io::Write as _;

use xgit_core::fsmonitor::daemon;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Detach,
    IpcThreads,
    StartTimeout,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git fsmonitor--daemon start [<options>]",
        "git fsmonitor--daemon run [<options>]",
        "git fsmonitor--daemon stop",
        "git fsmonitor--daemon status",
    ],
    options: &[
        Opt::new(Id::Detach, "", "detach", "detach from console"),
        Opt::new(Id::IpcThreads, "", "ipc-threads", "use <n> ipc worker threads").takes("n"),
        Opt::new(Id::StartTimeout, "", "start-timeout", "max seconds to wait for background daemon startup")
            .takes("n"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn announce(context: &mut Context<'_>, action: &str, worktree: &[u8]) -> Result<()> {
    let mut line = action.as_bytes().to_vec();
    line.extend_from_slice(b" fsmonitor-daemon in '");
    line.extend_from_slice(worktree);
    line.extend_from_slice(b"'\n");
    std::io::stderr().lock().write_all(&line).map_err(|error| Error::failed(format!("write error: {error}")))?;
    let _ = context;
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut detach = false;
    let mut ipc_threads: Option<i64> = None;
    let mut start_timeout: Option<i64> = None;
    for event in &parsed.events {
        fold(event, &mut detach, &mut ipc_threads, &mut start_timeout)?;
    }
    let repository = context.repository()?;
    let config = &repository.config;

    let mut configured_threads = match config.integer("fsmonitor.ipcthreads")? {
        Some(value) => value,
        None => 8,
    };
    let mut configured_timeout = match config.integer("fsmonitor.starttimeout")? {
        Some(value) => value,
        None => 60,
    };
    let announce_startup = match config.get("fsmonitor.announcestartup") {
        None => 0,
        Some(entry) => {
            let value = entry.string()?;
            if let Some(flag) = xgit_core::config::parse_bool(value) {
                i64::from(flag)
            } else if let Some(number) = xgit_core::config::parse_integer(value) {
                number
            } else {
                return Err(Error::failed(format!(
                    "value of 'fsmonitor.announcestartup' not bool or int: {}",
                    String::from_utf8_lossy(value)
                )));
            }
        }
    };
    if let Some(value) = ipc_threads {
        configured_threads = value;
    }
    if let Some(value) = start_timeout {
        configured_timeout = value;
    }
    if configured_threads < 1 {
        return Err(Error::fatal(format!("invalid 'ipc-threads' value ({configured_threads})")));
    }

    let [subcommand] = parsed.arguments.as_slice() else {
        return Err(SYNTAX.misuse(None));
    };
    let subcommand = subcommand.as_os_str().as_encoded_bytes();

    daemon::check_compatible(&repository)?;
    let worktree = daemon::worktree_display(&repository);

    match subcommand {
        b"start" => {
            if announce_startup != 0 {
                announce(context, "starting", &worktree)?;
            }
            daemon::start(&repository, &context.environment, configured_threads, configured_timeout)?;
            Ok(0)
        }
        b"run" => {
            if announce_startup != 0 {
                announce(context, "running", &worktree)?;
            }
            daemon::run(&repository, &context.environment, detach, configured_threads)?;
            Ok(0)
        }
        b"stop" => {
            daemon::stop(&repository)?;
            Ok(0)
        }
        b"status" => {
            let watching = daemon::status(&repository);
            let mut text = if watching {
                b"fsmonitor-daemon is watching '".to_vec()
            } else {
                b"fsmonitor-daemon is not watching '".to_vec()
            };
            text.extend_from_slice(&worktree);
            text.extend_from_slice(b"'\n");
            context.write(&text)?;
            Ok(u8::from(!watching))
        }
        _ => {
            let mut text = b"Unhandled subcommand '".to_vec();
            text.extend_from_slice(subcommand);
            text.push(b'\'');
            Err(Error::fatal(text))
        }
    }
}

fn fold(
    event: &Event<Id>,
    detach: &mut bool,
    ipc_threads: &mut Option<i64>,
    start_timeout: &mut Option<i64>,
) -> Result<()> {
    match event.id {
        Id::Detach => *detach = !event.negated,
        Id::IpcThreads => {
            let value = event.value.as_deref().ok_or_else(|| SYNTAX.misuse(None))?;
            *ipc_threads = Some(options::integer("option `ipc-threads'", value)?);
        }
        Id::StartTimeout => {
            let value = event.value.as_deref().ok_or_else(|| SYNTAX.misuse(None))?;
            *start_timeout = Some(options::integer("option `start-timeout'", value)?);
        }
    }
    Ok(())
}
