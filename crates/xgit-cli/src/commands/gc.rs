//! `git gc`: clean up and optimize a repository.
//!
//! Ported from upstream Git `builtin/gc.c` (option table only; behavior lives in
//! `xgit-core::gc`).

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config::parse_integer;
use xgit_core::gc::{Options, Prune};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

const USAGE: &str = "git gc [<options>]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Quiet,
    Prune,
    Cruft,
    MaxCruftSize,
    Aggressive,
    Auto,
    Detach,
    Force,
    KeepLargestPack,
    ExpireTo,
    SkipForegroundTasks,
    Daemonized,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[USAGE],
    options: &[
        Opt::new(Id::Quiet, "q", "quiet", "suppress progress reporting"),
        Opt::new(Id::Prune, "", "prune", "prune unreferenced objects").may_take("date"),
        Opt::new(Id::Cruft, "", "cruft", "pack unreferenced objects separately"),
        Opt::new(Id::MaxCruftSize, "", "max-cruft-size", "with --cruft, limit the size of new cruft packs")
            .takes("n")
            .no_negation(),
        Opt::new(Id::Aggressive, "", "aggressive", "be more thorough (increased runtime)"),
        Opt::new(Id::Auto, "", "auto", "enable auto-gc mode"),
        Opt::new(Id::Detach, "", "detach", "perform garbage collection in the background"),
        Opt::new(Id::Force, "", "force", "force running gc even if there may be another gc running"),
        Opt::new(Id::KeepLargestPack, "", "keep-largest-pack", "repack all other packs except the largest pack"),
        Opt::new(Id::ExpireTo, "", "expire-to", "pack prefix to store a pack containing pruned objects")
            .takes("dir"),
        Opt::new(
            Id::SkipForegroundTasks,
            "",
            "skip-foreground-tasks",
            "skip maintenance tasks typically done in the foreground",
        )
        .hidden(),
        Opt::new(Id::Daemonized, "", "daemonized", "run as the background gc child").hidden(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn parse_size(name: &str, value: &[u8]) -> Result<u64> {
    parse_integer(value)
        .filter(|number| *number >= 0)
        .map(|number| number as u64)
        .ok_or_else(|| Error::Usage {
            text: format!("option `{name}' expects a numerical value").into_bytes(),
            requested: false,
        })
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    let mut options = Options { replay: arguments.to_vec(), ..Options::default() };
    for event in &parsed.events {
        let on = !event.negated;
        match event.id {
            Id::Quiet => options.quiet = on,
            Id::Prune => {
                options.prune = if event.negated {
                    Prune::Never
                } else if let Some(value) = &event.value {
                    Prune::Date(value.as_bytes().to_vec())
                } else {
                    Prune::Unset
                };
            }
            Id::Cruft => options.cruft = Some(on),
            Id::MaxCruftSize => {
                let value = event
                    .value
                    .as_deref()
                    .ok_or_else(|| SYNTAX.misuse(Some(b"option `max-cruft-size' requires a value")))?;
                options.max_cruft_size = Some(parse_size("max-cruft-size", value.as_bytes())?);
            }
            Id::Aggressive => options.aggressive = on,
            Id::Auto => options.auto = on,
            Id::Detach => options.detach = Some(on),
            Id::Force => options.force = on,
            Id::KeepLargestPack => options.keep_largest_pack = Some(on),
            Id::ExpireTo => {
                options.expire_to = if on { event.value.as_ref().map(|value| value.as_bytes().to_vec()) } else { None };
            }
            Id::SkipForegroundTasks => options.skip_foreground_tasks = on,
            Id::Daemonized => options.daemonized = on,
        }
    }
    let repository = context.repository()?;
    let environment = context.environment.clone();
    let directory = context.directory()?.to_owned();
    let mut stderr = io::stderr().lock();
    xgit_core::gc::run(&repository, &environment, &directory, &options, &mut stderr)
}
