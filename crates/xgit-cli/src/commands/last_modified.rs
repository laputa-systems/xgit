//! `git last-modified`: which commit last modified each path. Ported from upstream
//! `builtin/last-modified.c`.

use std::ffi::OsString;

use xgit_core::last_modified::{self, Options};
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax, integer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Recursive,
    ShowTrees,
    MaxDepth,
    Nul,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[last_modified::USAGE],
    options: &[
        Opt::new(Id::Recursive, "r", "recursive", "recurse into subtrees"),
        Opt::new(
            Id::ShowTrees,
            "t",
            "show-trees",
            "show tree entries when recursing into subtrees",
        ),
        Opt::new(Id::MaxDepth, "", "max-depth", "maximum tree depth to recurse")
            .takes("n")
            .no_negation(),
        Opt::new(Id::Nul, "z", "", "lines are separated with NUL character"),
    ],
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: true },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options::default();
    for event in &parsed.events {
        match event.id {
            Id::Recursive => options.max_depth = if event.negated { 0 } else { -1 },
            Id::ShowTrees => options.show_trees = !event.negated,
            Id::MaxDepth => {
                let value = event.value.as_deref().ok_or_else(|| {
                    Error::Fatal(b"option `max-depth' requires a value".to_vec())
                })?;
                options.max_depth = integer("option `max-depth'", value)?;
            }
            Id::Nul => options.nul_termination = !event.negated,
        }
    }

    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let result = last_modified::run(
        &repository,
        &context.environment,
        &directory,
        &odb,
        &refs,
        &parsed.arguments,
        &options,
    );
    let _ = odb.notices().write_to(&mut std::io::stderr().lock());
    let output = result?;
    context.write(&output)?;
    Ok(0)
}
