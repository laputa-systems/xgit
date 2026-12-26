//! `git fsck`: verify the connectivity and validity of objects in the database.
//!
//! Ported from upstream Git `builtin/fsck.c`.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::ffi::OsStringExt as _;

use xgit_core::fsck::{self, Flags};
use xgit_core::Result;

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Verbose,
    Unreachable,
    Dangling,
    Tags,
    Root,
    Cache,
    Reflogs,
    Full,
    ConnectivityOnly,
    Strict,
    LostFound,
    Progress,
    NameObjects,
    References,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git fsck [--tags] [--root] [--unreachable] [--cache] [--no-reflogs]\n         \
         [--[no-]full] [--strict] [--verbose] [--lost-found]\n         \
         [--[no-]dangling] [--[no-]progress] [--connectivity-only]\n         \
         [--[no-]name-objects] [--[no-]references] [<object>...]",
    ],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "be verbose"),
        Opt::new(Id::Unreachable, "", "unreachable", "show unreachable objects"),
        Opt::new(Id::Dangling, "", "dangling", "show dangling objects"),
        Opt::new(Id::Tags, "", "tags", "report tags"),
        Opt::new(Id::Root, "", "root", "report root nodes"),
        Opt::new(Id::Cache, "", "cache", "make index objects head nodes"),
        Opt::new(Id::Reflogs, "", "reflogs", "make reflogs head nodes (default)"),
        Opt::new(Id::Full, "", "full", "also consider packs and alternate objects"),
        Opt::new(Id::ConnectivityOnly, "", "connectivity-only", "check only connectivity"),
        Opt::new(Id::Strict, "", "strict", "enable more strict checking"),
        Opt::new(Id::LostFound, "", "lost-found", "write dangling objects in .git/lost-found"),
        Opt::new(Id::Progress, "", "progress", "show progress"),
        Opt::new(Id::NameObjects, "", "name-objects", "show verbose names for reachable objects"),
        Opt::new(Id::References, "", "references", "check reference database consistency"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut flags = Flags::default();
    for event in &parsed.events {
        let value = !event.negated;
        match event.id {
            Id::Verbose => flags.verbose = value,
            Id::Unreachable => flags.show_unreachable = value,
            Id::Dangling => flags.show_dangling = value,
            Id::Tags => flags.show_tags = value,
            Id::Root => flags.show_root = value,
            Id::Cache => flags.keep_cache_objects = value,
            Id::Reflogs => flags.include_reflogs = value,
            Id::Full => flags.full = value,
            Id::ConnectivityOnly => flags.connectivity_only = value,
            Id::Strict => flags.strict = value,
            Id::LostFound => flags.write_lost_and_found = value,
            Id::Progress => flags.show_progress = Some(value),
            Id::NameObjects => flags.name_objects = value,
            Id::References => flags.check_references = value,
        }
    }
    let directory = context.directory()?.to_path_buf();
    let repository = context.repository()?;
    let objects: Vec<Vec<u8>> =
        parsed.arguments.into_iter().map(OsString::into_vec).collect();
    let outcome = fsck::run(&repository, &context.environment, &directory, &flags, &objects)?;
    let _ = std::io::stderr().lock().write_all(&outcome.stderr);
    context.write(&outcome.stdout)?;
    Ok(outcome.status)
}
