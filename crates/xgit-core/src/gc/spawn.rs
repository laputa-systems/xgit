//! Starting this binary's maintenance subcommands and the detached background gc.
//!
//! Ported from upstream Git `builtin/gc.c` (`run_command`, `daemonize`).

use std::ffi::OsString;
use std::fs::File;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::Stdio;

use crate::environment::Environment;
use crate::{Error, Result};

fn locate() -> Result<OsString> {
    crate::run_command::git_executable()
        .map(OsString::from)
        .map_err(|error| Error::fatal(format!("cannot locate git: {error}")))
}

fn words(arguments: &[Vec<u8>]) -> Vec<OsString> {
    arguments.iter().map(|argument| OsString::from_vec(argument.clone())).collect()
}

/// Runs `git <arguments>` from this binary's own executable, inheriting the three streams.
/// Returns the child's exit status.
pub fn git(environment: &Environment, directory: &Path, arguments: &[Vec<u8>]) -> Result<i32> {
    let exe = locate()?;
    let arguments = words(arguments);
    let trace = crate::trace2::child_start(&crate::trace2::ChildCommand {
        class: None,
        hook: None,
        directory: None,
        git: true,
        shell: false,
        arguments: &arguments,
    });
    let mut command = environment.command(&exe);
    command.args(&arguments);
    command.current_dir(directory);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            trace.exit(None, -1);
            let name = arguments.first().map_or(&[][..], |word| word.as_bytes());
            return Err(Error::fatal(format!("cannot run {}: {error}", String::from_utf8_lossy(name))));
        }
    };
    let pid = child.id();
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => {
            trace.exit(Some(pid), -1);
            return Err(Error::fatal(format!("wait error: {error}")));
        }
    };
    let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or_default());
    trace.exit(Some(pid), code);
    Ok(code)
}

/// Starts the background gc as a new process with only its standard error kept: the caller's
/// file receives everything the background gc and its children print.
pub fn background(
    environment: &Environment,
    directory: &Path,
    arguments: &[OsString],
    stderr: File,
) -> Result<()> {
    let exe = locate()?;
    let mut command = environment.command(&exe);
    command.args(arguments);
    command.current_dir(directory);
    command.stdin(Stdio::null());
    command.stdout(Stdio::null());
    command.stderr(Stdio::from(stderr));
    command.spawn().map(|_| ()).map_err(|error| {
        Error::fatal(format!("cannot start background gc: {error}"))
    })
}

pub fn bytes(text: &[u8]) -> OsString {
    OsString::from_vec(text.to_vec())
}

pub fn prefixed(prefix: &[u8], value: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(prefix.len() + value.len());
    result.extend_from_slice(prefix);
    result.extend_from_slice(value);
    result
}
