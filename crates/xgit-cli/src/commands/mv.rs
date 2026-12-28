//! `git mv`: move or rename files in the index and worktree.
//!
//! Ported from upstream Git `builtin/mv.c`.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::convert::Precompose;
use xgit_core::index::{FullIndex, Index, Worktree, WritePolicy};
use xgit_core::lockfile::Lock;
use xgit_core::mv as core_mv;
use xgit_core::odb::{Notices, Odb};
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Verbose,
    DryRun,
    Force,
    IgnoreErrors,
    Sparse,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git mv [-v] [-f] [-n] [-k] <source> <destination>",
        "git mv [-v] [-f] [-n] [-k] <source>... <destination-directory>",
    ],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "be verbose"),
        Opt::new(Id::DryRun, "n", "dry-run", "dry run"),
        Opt::new(Id::Force, "f", "force", "force move/rename even if target exists"),
        Opt::new(Id::IgnoreErrors, "k", "", "skip move/rename errors"),
        Opt::new(
            Id::Sparse,
            "",
            "sparse",
            "allow updating entries outside of the sparse-checkout cone",
        ),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn apply(options: &mut core_mv::Options, event: &Event<Id>) {
    let on = !event.negated;
    match event.id {
        Id::Verbose => options.verbose = on,
        Id::DryRun => options.show_only = on,
        Id::Force => options.force = on,
        Id::IgnoreErrors => options.ignore_errors = on,
        Id::Sparse => options.ignore_sparse = on,
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = core_mv::Options::default();
    for event in &parsed.events {
        apply(&mut options, event);
    }
    if parsed.arguments.len() < 2 {
        return Err(SYNTAX.misuse(None));
    }
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let original_directory = context.directory()?.to_owned();
    let index_path = Index::path(&repository, &context.environment, &original_directory);
    let prefix = precompose.os_str(&context.enter_work_tree(&repository)?).as_bytes().to_vec();
    let arguments = precompose.arguments(&parsed.arguments);
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let result = execute(
        context,
        &repository,
        &odb,
        &index_path,
        &prefix,
        &arguments,
        options,
    );
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result
}

fn execute(
    context: &mut Context<'_>,
    repository: &Repository,
    odb: &Odb,
    index_path: &Path,
    prefix: &[u8],
    arguments: &[OsString],
    options: core_mv::Options,
) -> Result<u8> {
    let prefix_os = OsStr::from_bytes(prefix);
    let policy = WritePolicy::load(repository, &context.environment, prefix_os, &Notices::default())?;
    let lock = Lock::acquire(index_path, policy.lock_options())?;
    let mut index = Index::read_with_sparsity(
        repository,
        &context.environment,
        odb,
        index_path,
        FullIndex::Required,
    )?;
    policy.prepare(&mut index)?;
    let worktree = Worktree::open(repository, &context.environment, odb)?;
    let outcome = core_mv::run(
        repository,
        &context.environment,
        odb,
        &mut index,
        &worktree,
        prefix,
        arguments,
        &options,
        context.out,
    );
    let status = outcome?;
    if status == 0 && !options.show_only && index.is_changed() {
        index.write(lock, &policy, &worktree, odb.notices(), || {
            Error::fatal("Unable to write new index file")
        })?;
    }
    Ok(status)
}
