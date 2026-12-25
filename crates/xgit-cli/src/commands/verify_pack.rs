//! `git verify-pack`: check pack files and their indexes.
//!
//! Ported from upstream Git `builtin/verify-pack.c`.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use xgit_core::config::Config;
use xgit_core::error::message;
use xgit_core::index_pack::{self, Checks, Display, Listing, Options, Purpose, Settings, Source};
use xgit_core::oid::HashKind;
use xgit_core::packidx::{IndexOptions, Version};
use xgit_core::repository::Repository;
use xgit_core::{Error, Result, trace2};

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
    let mut object_format: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            Id::Verbose => flags.verbose = !event.negated,
            Id::StatOnly => flags.stat_only = !event.negated,
            Id::ObjectFormat => {
                object_format = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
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

/// Verifies one pack and returns whether it passed.
fn verify_one_pack(
    context: &mut Context<'_>,
    argument: &OsStr,
    flags: Flags,
    object_format: Option<&[u8]>,
) -> Result<bool> {
    let pack = normalize_pack(argument);
    match attempt(context, &pack, flags, object_format)? {
        Outcome::Verified => {
            if flags.verbose && !flags.stat_only {
                write_stdout(context, &pack, b": ok\n")?;
            }
            Ok(true)
        }
        Outcome::Failed(error) => {
            report(&error);
            if flags.verbose || flags.stat_only {
                write_stdout(context, &pack, b": bad\n")?;
            }
            Ok(false)
        }
        Outcome::OutputFailed(error) => Err(error),
    }
}

fn write_stdout(context: &mut Context<'_>, pack: &Path, suffix: &[u8]) -> Result<()> {
    context.write(&[pack.as_os_str().as_bytes(), suffix].concat())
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

enum Outcome {
    Verified,
    Failed(Error),
    OutputFailed(Error),
}

struct Prepared {
    options: Options,
    settings: Settings,
    repository: Option<Repository>,
    environment: xgit_core::environment::Environment,
    directory: PathBuf,
}

fn attempt(
    context: &mut Context<'_>,
    pack: &Path,
    flags: Flags,
    object_format: Option<&[u8]>,
) -> Result<Outcome> {
    let prepared = match prepare(context, pack, flags, object_format) {
        Ok(prepared) => prepared,
        Err(error) => return Ok(Outcome::Failed(error)),
    };
    let Prepared { options, settings, repository, environment, directory } = prepared;
    let mut write_failure = None;
    let result = {
        let mut stderr = io::stderr().lock();
        let mut out = |bytes: &[u8]| {
            let result = context.write(bytes);
            if let Err(error) = &result {
                write_failure = Some(error.clone());
            }
            result
        };
        index_pack::run(
            &options,
            &settings,
            repository.as_ref(),
            &environment,
            &directory,
            &mut out,
            &mut stderr,
        )
    };
    if let Some(error) = write_failure {
        return Ok(Outcome::OutputFailed(error));
    }
    match result {
        Ok(_) => Ok(Outcome::Verified),
        Err(error @ Error::ClosedOutput) => Ok(Outcome::OutputFailed(error)),
        Err(error) => Ok(Outcome::Failed(error)),
    }
}

fn prepare(
    context: &Context<'_>,
    pack: &Path,
    flags: Flags,
    object_format: Option<&[u8]>,
) -> Result<Prepared> {
    let repository = context.repository_if_any()?;
    let config = match &repository {
        Some(repository) => repository.config.clone(),
        None => Config::load(&context.environment, None)?,
    };
    let settings = Settings::from_config(&config)?;
    check_threads(&config)?;
    let hash = match object_format {
        Some(name) => HashKind::from_name(name).ok_or_else(|| {
            Error::fatal(message([&"unknown hash algorithm '" as _, &name as _, &"'" as _]))
        })?,
        None => repository.as_ref().map_or(HashKind::Sha1, |repository| repository.format.hash),
    };
    let mut format = IndexOptions::default();
    for entry in config.get_all("pack.indexversion") {
        let number = entry.integer()? as u32;
        let refuse = || Error::fatal(format!("bad pack.indexVersion={number}"));
        format.version = index_version(number).ok_or_else(refuse)?;
    }
    let mut reverse_index = config.flag("pack.writereverseindex")?.unwrap_or(true);
    if context.environment.flag("GIT_TEST_NO_WRITE_REV_INDEX", false)? {
        reverse_index = false;
    }
    let listing = if flags.stat_only {
        Listing::Summary
    } else if flags.verbose {
        Listing::Objects
    } else {
        Listing::Nothing
    };
    let options = Options {
        source: Source::File(pack.to_owned()),
        index: None,
        purpose: Purpose::Verify(listing),
        hash,
        format,
        reverse_index,
        checks: Checks::default(),
        keep: None,
        promisor: None,
        start: Vec::new(),
        max_input_size: None,
        display: Display::default(),
    };
    Ok(Prepared {
        options,
        settings,
        repository,
        environment: context.environment.clone(),
        directory: context.directory()?.to_owned(),
    })
}

fn check_threads(config: &Config) -> Result<()> {
    for entry in config.get_all("pack.threads") {
        let threads = entry.integer()?;
        if threads < 0 {
            return Err(Error::fatal(format!("invalid number of threads specified ({threads})")));
        }
    }
    Ok(())
}

/// Upstream gives a version 0 index the layout of version 1.
fn index_version(number: u32) -> Option<Version> {
    match number {
        0 | 1 => Some(Version::One),
        2 => Some(Version::Two),
        _ => None,
    }
}

/// Upstream accepts `<name>.pack`, `<name>.idx` and `<name>` and verifies `<name>.pack`.
fn normalize_pack(argument: &OsStr) -> PathBuf {
    let bytes = argument.as_bytes();
    let bytes = bytes.strip_suffix(b".idx").unwrap_or(bytes);
    if bytes.ends_with(b".pack") {
        return OsString::from_vec(bytes.to_vec()).into();
    }
    let mut pack = bytes.to_vec();
    pack.extend_from_slice(b".pack");
    OsString::from_vec(pack).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_names_are_normalized_like_upstream() {
        let normalize = |name: &str| normalize_pack(OsStr::new(name));
        assert_eq!(normalize("foo"), PathBuf::from("foo.pack"));
        assert_eq!(normalize("foo.pack"), PathBuf::from("foo.pack"));
        assert_eq!(normalize("foo.idx"), PathBuf::from("foo.pack"));
        assert_eq!(normalize("foo.idx.pack"), PathBuf::from("foo.idx.pack"));
        assert_eq!(normalize("dir/foo.idx"), PathBuf::from("dir/foo.pack"));
        assert_eq!(normalize(""), PathBuf::from(".pack"));
    }
}
