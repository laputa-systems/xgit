//! `git verify-pack`: check pack files and their indexes.
//!
//! Ported from upstream Git `builtin/verify-pack.c`.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use xgit_core::error::message;
use xgit_core::{Error, Result, trace2};

use super::index_pack;
use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Verbose,
    StatOnly,
    ObjectFormat,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git verify-pack [-v | --verbose] [-s | --stat-only] [--] <pack>.idx..."],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "verbose"),
        Opt::new(Id::StatOnly, "s", "stat-only", "show statistics only"),
        Opt::new(Id::ObjectFormat, "", "object-format", "specify the hash algorithm to use").takes("hash"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, Default)]
struct Flags {
    verbose: bool,
    stat_only: bool,
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    if parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    let mut flags = Flags::default();
    let mut object_format: Option<OsString> = None;
    for event in &parsed.events {
        match event.id {
            Id::Verbose => flags.verbose = !event.negated,
            Id::StatOnly => flags.stat_only = !event.negated,
            Id::ObjectFormat => {
                object_format = if event.negated {
                    None
                } else {
                    event.value.clone()
                };
            }
        }
    }
    let mut err = false;
    for argument in &parsed.arguments {
        if !verify_one_pack(context, argument, flags, object_format.as_deref())? {
            err = true;
        }
    }
    Ok(u8::from(err))
}

/// Runs `index-pack` on one pack, a child process upstream, and returns whether it passed.
fn verify_one_pack(
    context: &mut Context<'_>,
    argument: &OsStr,
    flags: Flags,
    object_format: Option<&OsStr>,
) -> Result<bool> {
    let pack = pack_name(argument);
    let mode = match flags {
        Flags { stat_only: true, .. } => "--verify-stat-only",
        Flags { verbose: true, .. } => "--verify-stat",
        Flags { .. } => "--verify",
    };
    let mut words = vec![OsString::from(mode)];
    if let Some(name) = object_format {
        let mut word = OsString::from("--object-format=");
        word.push(name);
        words.push(word);
    }
    words.push(pack.clone());
    let passed = match index_pack::run(context, &words) {
        Ok(status) => status == 0,
        Err(Error::ClosedOutput) => return Err(Error::ClosedOutput),
        Err(error) => {
            report(&error);
            false
        }
    };
    let verdict: Option<&[u8]> = match (passed, flags) {
        (false, Flags { verbose: true, .. } | Flags { stat_only: true, .. }) => Some(b": bad\n"),
        (true, Flags { verbose: true, stat_only: false }) => Some(b": ok\n"),
        _ => None,
    };
    if let Some(verdict) = verdict {
        context.write(&[pack.as_bytes(), verdict].concat())?;
    }
    Ok(passed)
}

/// Reports the diagnostic that the child `index-pack` process would have printed.
fn report(error: &Error) {
    match error {
        Error::Fatal(text) | Error::Failed { message: text, .. } => trace2::error(text, None),
        Error::Unsupported(what) => {
            trace2::error(&message([&"unsupported: " as _, what as _]), None);
        }
        Error::Usage { .. } | Error::Status(_) | Error::ClosedOutput => {}
    }
    crate::report(error);
}

/// `<name>.pack` for `<name>.idx`, `<name>.pack` and `<name>`.
fn pack_name(argument: &OsStr) -> OsString {
    let bytes = argument.as_bytes();
    let name = match bytes.strip_suffix(b".idx") {
        None if bytes.ends_with(b".pack") => bytes.to_vec(),
        stripped => [stripped.unwrap_or(bytes), b".pack"].concat(),
    };
    OsString::from_vec(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_names_follow_upstream() {
        for (name, pack) in [
            ("foo", "foo.pack"),
            ("foo.pack", "foo.pack"),
            ("dir/foo.idx", "dir/foo.pack"),
            ("foo.idx.pack", "foo.idx.pack"),
            ("foo.pack.idx", "foo.pack.pack"),
            ("", ".pack"),
        ] {
            assert_eq!(pack_name(OsStr::new(name)), pack);
        }
    }
}
