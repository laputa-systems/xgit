//! `git patch-id`: compute unique IDs for patches read from standard input.

use std::ffi::OsString;
use std::io::{self, BufRead as _};

use xgit_core::error::errno_text;
use xgit_core::oid::{HashKind, Oid};
use xgit_core::patch_id::{Mode, Scanner};
use xgit_core::{Error, Result};

use crate::context::{write_error, Context};
use crate::options::{Opt, Rules, Syntax};

static SYNTAX: Syntax<Mode> = Syntax {
    usage: &["git patch-id [--stable | --unstable | --verbatim]"],
    options: &[
        Opt::new(Mode::Unstable, "", "unstable", "use the unstable patch ID algorithm").mode(),
        Opt::new(Mode::Stable, "", "stable", "use the stable patch ID algorithm").mode(),
        Opt::new(Mode::Verbatim, "", "verbatim", "don't strip whitespace from the patch").mode(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let config = context.config()?;
    let mut stable = false;
    let mut verbatim = false;
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"patchid.stable" => stable = entry.flag()?,
            b"patchid.verbatim" => verbatim = entry.flag()?,
            _ => {}
        }
    }
    if verbatim {
        stable = true;
    }
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mode = match parsed.events.last().map(|event| event.id) {
        Some(mode) => mode,
        None if verbatim => Mode::Verbatim,
        None if stable => Mode::Stable,
        None => Mode::Unstable,
    };
    let kind = match context.repository_if_any()? {
        Some(repository) => repository.format.hash,
        None => HashKind::Sha1,
    };
    let mut scanner = Scanner::new(kind, mode);
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = input.read_until(b'\n', &mut line).map_err(|error| {
            Error::fatal(format!("could not read the input: {}", errno_text(&error)))
        })?;
        if read == 0 {
            break;
        }
        if let Some((patch, commit)) = scanner.push_line(&line)? {
            emit(context, patch, commit)?;
        }
    }
    if let Some((patch, commit)) = scanner.finish()? {
        emit(context, patch, commit)?;
    }
    Ok(0)
}

fn emit(context: &mut Context<'_>, patch: Oid, commit: Oid) -> Result<()> {
    let text = format!("{patch} {commit}\n");
    context.write(text.as_bytes())?;
    context.out.flush().map_err(|error| write_error(&error))
}
