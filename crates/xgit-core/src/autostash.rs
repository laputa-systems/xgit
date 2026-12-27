//! Autostash for merge, rebase and reset: creating, saving and applying `MERGE_AUTOSTASH`.
//!
//! Ported from upstream `sequencer.c` and `reset.c`; the work lives in `checkout`'s autostash.

use std::io::Write;
use std::path::Path;

use crate::checkout;
use crate::environment::Environment;
use crate::index::Index;
use crate::odb::Odb;
use crate::refs::Refs;
use crate::reffilter::Workspace;
use crate::repository::Repository;
use crate::Result;

fn run_save(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    refname: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let index_path = Index::path(repository, environment, directory);
    let workspace = Workspace::open(repository, environment, directory)?;
    let mut session = checkout::Session {
        workspace: &workspace,
        repository,
        environment,
        refs,
        odb,
        index_path: &index_path,
        original_directory: directory,
        prefix: Vec::new(),
        out,
        err,
    };
    checkout::autostash::save_ref(&mut session, refname)
}

/// Upstream `save_autostash_ref`: keeps the pending autostash in the stash reflog.
pub fn save_merge_autostash(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    run_save(repository, environment, refs, odb, directory, "MERGE_AUTOSTASH", out, err)
}

/// Upstream `apply_autostash_ref` for `MERGE_AUTOSTASH`.
pub fn apply_merge_autostash(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let index_path = Index::path(repository, environment, directory);
    let workspace = Workspace::open(repository, environment, directory)?;
    let mut session = checkout::Session {
        workspace: &workspace,
        repository,
        environment,
        refs,
        odb,
        index_path: &index_path,
        original_directory: directory,
        prefix: Vec::new(),
        out,
        err,
    };
    let options = checkout::Options::checkout();
    let labels = checkout::autostash::Labels { base: None, ours: None, theirs: None };
    match checkout::autostash::apply_ref(&mut session, &options, "MERGE_AUTOSTASH", &labels, b"autostash") {
        Ok(_) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Upstream `create_autostash_ref` for `MERGE_AUTOSTASH`.
pub fn create_merge_autostash(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<()> {
    let index_path = Index::path(repository, environment, directory);
    let workspace = Workspace::open(repository, environment, directory)?;
    let mut session = checkout::Session {
        workspace: &workspace,
        repository,
        environment,
        refs,
        odb,
        index_path: &index_path,
        original_directory: directory,
        prefix: Vec::new(),
        out,
        err,
    };
    checkout::autostash::create_ref(&mut session, "MERGE_AUTOSTASH", b"autostash", false)
}
