//! `git http-backend`: the CGI program that serves Git over HTTP.
//!
//! Ported from upstream `http-backend.c`.

use std::ffi::OsString;
use std::io;
use std::os::fd::AsFd as _;

use xgit_core::Result;
use xgit_core::error::errno_text;

use crate::context::Context;

fn stdin_file() -> Result<std::fs::File> {
    let fd = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|error| xgit_core::Error::fatal(format!("cannot clone standard input: {}", errno_text(&error))))?;
    Ok(std::fs::File::from(fd))
}

pub fn run(context: &mut Context<'_>, _arguments: &[OsString]) -> Result<u8> {
    let input = stdin_file()?;
    // A dashed alias such as libexec/git-core/git-http-backend would dispatch back here by name.
    let program = std::env::current_exe()
        .ok()
        .map(|exe| std::fs::canonicalize(&exe).unwrap_or(exe));
    let mut stderr = io::stderr().lock();
    xgit_core::http_backend::run_with_program(
        &context.environment,
        input,
        &mut *context.out,
        &mut stderr,
        program.as_deref(),
    )
}
