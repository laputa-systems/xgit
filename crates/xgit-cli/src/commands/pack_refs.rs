//! `git pack-refs`: store loose refs in `packed-refs` or compact reftables.
//!
//! Behavior follows upstream `builtin/pack-refs.c` and `pack-refs.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::odb::Odb;
use xgit_core::refs::{Effort, OptimizeOptions, Refs, UpdateContext};
use xgit_core::Result;

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    All,
    Prune,
    Auto,
    Include,
    Exclude,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git pack-refs [--all] [--no-prune] [--auto] [--include <pattern>] [--exclude <pattern>]"],
    options: &[
        Opt::new(Id::All, "", "all", "pack everything"),
        Opt::new(Id::Prune, "", "prune", "prune loose refs (default)"),
        Opt::new(Id::Auto, "", "auto", "auto-pack refs as needed"),
        Opt::new(Id::Include, "", "include", "references to include").takes("pattern"),
        Opt::new(Id::Exclude, "", "exclude", "references to exclude").takes("pattern"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(Some(b"too many arguments")));
    }
    let mut all = false;
    let mut prune = true;
    let mut auto = false;
    let mut includes: Vec<Vec<u8>> = Vec::new();
    let mut excludes: Vec<Vec<u8>> = Vec::new();
    for event in &parsed.events {
        match event.id {
            Id::All => all = !event.negated,
            Id::Prune => prune = !event.negated,
            Id::Auto => auto = !event.negated,
            Id::Include => {
                if event.negated {
                    includes.clear();
                } else if let Some(value) = &event.value {
                    includes.push(value.as_bytes().to_vec());
                }
            }
            Id::Exclude => {
                if event.negated {
                    excludes.clear();
                } else if let Some(value) = &event.value {
                    excludes.push(value.as_bytes().to_vec());
                }
            }
        }
    }
    if all {
        includes.push(b"*".to_vec());
    }
    if includes.is_empty() {
        includes.push(b"refs/tags/*".to_vec());
    }
    let include_patterns: Vec<&[u8]> = includes.iter().map(Vec::as_slice).collect();
    let exclude_patterns: Vec<&[u8]> = excludes.iter().map(Vec::as_slice).collect();
    let options = OptimizeOptions {
        effort: if auto { Effort::Auto } else { Effort::Full },
        prune,
        includes: &include_patterns,
        excludes: &exclude_patterns,
    };

    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, directory.as_path(), &refs)?;
    let update_context = UpdateContext { repository: &repository, environment: &context.environment, odb: &odb };
    let result = refs.optimize(&options, &update_context);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result?;
    Ok(0)
}
