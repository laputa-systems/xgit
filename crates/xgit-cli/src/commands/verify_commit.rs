//! `git verify-commit`: check the signatures of commit objects.
//!
//! Behavior follows upstream `builtin/verify-commit.c`.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::gpg::{self, GPG_VERIFY_RAW, GPG_VERIFY_VERBOSE};
use xgit_core::object::ObjectKind;
use xgit_core::odb::{Notices, ReadError};
use xgit_core::reffilter::Workspace;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Verbose,
    Raw,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git verify-commit [-v | --verbose] [--raw] <commit>..."],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "print commit contents"),
        Opt::new(Id::Raw, "", "raw", "print raw gpg status output"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

struct Options {
    verbose: bool,
    raw: bool,
}

fn read_options(events: &[Event<Id>]) -> Options {
    let mut options = Options { verbose: false, raw: false };
    for event in events {
        match event.id {
            Id::Verbose => options.verbose = !event.negated,
            Id::Raw => options.raw = !event.negated,
        }
    }
    options
}

fn write_stderr(parts: &[&[u8]]) {
    let mut text = Vec::new();
    for part in parts {
        text.extend_from_slice(part);
    }
    text.push(b'\n');
    let _ = std::io::stderr().lock().write_all(&text);
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let options = read_options(&parsed.events);
    let repository = context.repository()?;
    if parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    let directory = context.directory()?.to_owned();
    let environment = context.environment.clone();
    let workspace = Workspace::open(&repository, &environment, &directory)?;
    let mut flags = 0u32;
    if options.verbose {
        flags |= GPG_VERIFY_VERBOSE;
    }
    if options.raw {
        flags |= GPG_VERIFY_RAW;
    }

    let notices = Notices::default();
    let mut had_error = false;
    for word in &parsed.arguments {
        let name = word.as_bytes();
        let Some(oid) = workspace.resolve_oid(name)? else {
            write_stderr(&[b"error: commit '", name, b"' not found."]);
            had_error = true;
            continue;
        };
        let kind = match workspace.odb().info(&oid) {
            Ok(Some(info)) => info.kind,
            Ok(None) => {
                write_stderr(&[b"error: ", name, b": unable to read file."]);
                had_error = true;
                continue;
            }
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        };
        if kind != ObjectKind::Commit {
            write_stderr(&[
                b"error: ",
                name,
                b": cannot verify a non-commit object of type ",
                kind.name().as_bytes(),
                b".",
            ]);
            had_error = true;
            continue;
        }
        let data = match workspace.odb().read(&oid) {
            Ok(Some(object)) => object.data,
            Ok(None) => {
                write_stderr(&[b"error: ", name, b": unable to read file."]);
                had_error = true;
                continue;
            }
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        };
        let check = gpg::check_commit_signature(
            &data,
            workspace.hash(),
            &workspace.repository.config,
            workspace.environment,
            &notices,
        )?;
        let _ = notices.write_to(&mut std::io::stderr().lock());
        if options.verbose
            && let Some(payload) = check.payload()
        {
            context.write(payload)?;
        }
        if let Some(output) = gpg::signature_output(&check, flags) {
            let _ = std::io::stderr().lock().write_all(output);
        }
        if !check.verified {
            had_error = true;
        }
    }
    Ok(if had_error { 1 } else { 0 })
}
