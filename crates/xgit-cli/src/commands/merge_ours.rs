//! `git merge-ours`: pretend the heads were resolved, declaring our tree wins.
//!
//! Ported from upstream `builtin/merge-ours.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::attributes::{Attributes, Sources};
use xgit_core::diff::{self, Options as DiffOptions};
use xgit_core::diff_lib::{self, DiffIndexOptions};
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::index::{FullIndex, Index};
use xgit_core::object_name::{self, Answer, ObjectNames};
use xgit_core::odb::{Odb, ReadError};
use xgit_core::refname::{self, RefNameOptions};
use xgit_core::refs::{Refs, Target};
use xgit_core::repository::Repository;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::usage_if_asked;

const USAGE: &str = "git merge-ours <base>... -- HEAD <remote>...";

/// Upstream `refs.h`: how many symbolic refs `refs_resolve_ref_unsafe` follows.
const SYMREF_MAXDEPTH: usize = 5;

const ALLOW_ONELEVEL: RefNameOptions = RefNameOptions { allow_onelevel: true, refspec_pattern: false };

/// Upstream `diagnose_missing_default` when `HEAD` does not resolve.
fn missing_head(refs: &Refs) -> Error {
    let broken = || Error::fatal("your current branch appears to be broken");
    let mut current: Vec<u8> = b"HEAD".to_vec();
    let mut symbolic = false;
    for _ in 0..SYMREF_MAXDEPTH {
        let target = match refs.read(&current) {
            Ok(target) => target,
            Err(_) => return broken(),
        };
        match target {
            Some(Target::Symbolic(next)) => {
                if !refname::check_refname_format(&next, ALLOW_ONELEVEL) {
                    return broken();
                }
                symbolic = true;
                current = next;
            }
            Some(Target::Oid(_)) | None => {
                if !symbolic {
                    return broken();
                }
                let branch = current.strip_prefix(b"refs/heads/").unwrap_or(&current);
                return Error::fatal(message([
                    &"your current branch '" as _,
                    &branch as _,
                    &"' does not have any commits yet" as _,
                ]));
            }
            Some(Target::Broken) => return broken(),
        }
    }
    broken()
}

fn merge_ours(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
) -> Result<u8> {
    let index_path = Index::path(repository, environment, directory);
    let index =
        Index::read_with_sparsity(repository, environment, odb, &index_path, FullIndex::NotRequired)?;

    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let head = match names.resolve(b"HEAD", &object_name::Options::default())? {
        Answer::Found(named) => named.oid,
        _ => return Err(missing_head(refs)),
    };
    match odb.read(&head) {
        Ok(Some(_)) => {}
        Ok(None) | Err(ReadError::Corrupt(_)) => return Err(Error::fatal("bad object HEAD")),
        Err(error) => return Err(error.into()),
    }

    let mut options = DiffOptions { quick: true, exit_with_status: true, ..DiffOptions::default() };
    options.finalize(repository.format.hash, &repository.config)?;
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let ellipsis = environment
        .get("GIT_PRINT_SHA1_ELLIPSIS")
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"yes"));
    let mut attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    if repository.work_tree.is_none() && !repository.config.flag("core.bare")?.unwrap_or(false) {
        attributes.set_direction(xgit_core::attributes::Direction::Index);
    }
    let env = diff::DiffEnv {
        odb,
        config: &repository.config,
        attributes: Some(&attributes),
        sources: Sources {
            repository: Some(repository),
            odb: Some(odb),
            index: Some(&index),
        },
        quote_path,
        ellipsis,
    };
    let flags = DiffIndexOptions { cached: true, ..DiffIndexOptions::default() };
    let mut out = Vec::new();
    diff_lib::run_diff_index(
        repository,
        environment,
        odb,
        &index,
        &head,
        b"HEAD",
        &flags,
        &mut options,
        &env,
        &mut out,
    )?;
    Ok(if options.has_changes { 2 } else { 0 })
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let environment = &context.environment;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, &directory, &refs)?;
    let result = merge_ours(&repository, environment, &directory, &refs, &odb);
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    result
}
