//! `git verify-tag`: check the signatures of tag objects.
//!
//! Behavior follows upstream `builtin/verify-tag.c`.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::error::message;
use xgit_core::gpg::{self, GPG_VERIFY_OMIT_STATUS, GPG_VERIFY_RAW, GPG_VERIFY_VERBOSE};
use xgit_core::object::ObjectKind;
use xgit_core::odb::{Notices, ReadError};
use xgit_core::reffilter::{self, Format, FormatVerifyError, Workspace};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Verbose,
    Raw,
    Format,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git verify-tag [-v | --verbose] [--format=<format>] [--raw] <tag>..."],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "print tag contents"),
        Opt::new(Id::Raw, "", "raw", "print raw gpg status output"),
        Opt::new(Id::Format, "", "format", "format to use for the output").takes("format"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

struct Options {
    verbose: bool,
    raw: bool,
    format: Option<Vec<u8>>,
}

fn read_options(events: &[Event<Id>]) -> Options {
    let mut options = Options { verbose: false, raw: false, format: None };
    for event in events {
        match event.id {
            Id::Verbose => options.verbose = !event.negated,
            Id::Raw => options.raw = !event.negated,
            Id::Format => {
                options.format = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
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

fn verify_format(
    workspace: &Workspace<'_>,
    format: Option<&Vec<u8>>,
) -> Result<Option<Format>> {
    let Some(text) = format else { return Ok(None) };
    let mut parsed = Format::default();
    parsed.format = Some(text.clone());
    if let Err(error) = parsed.verify(workspace) {
        return Err(match error {
            FormatVerifyError::Fatal(error) | FormatVerifyError::Usage(error) => error,
            FormatVerifyError::Malformed(text) => {
                SYNTAX.misuse(Some(&message([&"malformed format string " as _, &text as _])))
            }
        });
    }
    Ok(Some(parsed))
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
    let ref_format = verify_format(&workspace, options.format.as_ref())?;
    let mut flags = 0u32;
    if options.verbose {
        flags |= GPG_VERIFY_VERBOSE;
    }
    if options.raw {
        flags |= GPG_VERIFY_RAW;
    }
    if ref_format.is_some() {
        flags |= GPG_VERIFY_OMIT_STATUS;
    }

    let notices = Notices::default();
    let mut had_error = false;
    for word in &parsed.arguments {
        let name = word.as_bytes();
        let Some(oid) = workspace.resolve_oid(name)? else {
            write_stderr(&[b"error: tag '", name, b"' not found."]);
            had_error = true;
            continue;
        };
        let kind = match workspace.odb().info(&oid) {
            Ok(Some(info)) => info.kind,
            Ok(None) => {
                write_stderr(&[b"error: ", name, b": cannot verify a non-tag object of type bad."]);
                had_error = true;
                continue;
            }
            Err(ReadError::Failed(error)) => return Err(error),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        };
        if kind != ObjectKind::Tag {
            write_stderr(&[
                b"error: ",
                name,
                b": cannot verify a non-tag object of type ",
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
        let outcome = gpg::run_gpg_verify(
            &data,
            flags,
            &workspace.repository.config,
            workspace.environment,
            &notices,
        )?;
        let _ = notices.write_to(&mut std::io::stderr().lock());
        context.write(&outcome.stdout)?;
        if !outcome.stderr.is_empty() {
            let _ = std::io::stderr().lock().write_all(&outcome.stderr);
        }
        if outcome.missing {
            write_stderr(&[b"error: no signature found"]);
        }
        if !outcome.verified {
            had_error = true;
            continue;
        }
        if let Some(format) = &ref_format {
            let mut line = Vec::new();
            reffilter::pretty_print_ref(&workspace, name, oid, None, format, &mut line)?;
            context.write(&line)?;
        }
    }
    Ok(if had_error { 1 } else { 0 })
}
