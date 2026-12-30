//! The summary line and shortstat that `git commit` prints after a successful commit.
//!
//! Ported from upstream `print_commit_summary` in `sequencer.c` and `log-tree.c`.

use std::path::Path;

use crate::advice::{Advice, Topic};
use crate::attributes::{Attributes, Sources};
use crate::commit_object::{Commit, Headers};
use crate::diff::{self, Options as DiffOptions};
use crate::diffcore;
use crate::environment::Environment;
use crate::ident;
use crate::object::ObjectKind;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::commit::{committer_ident_sufficiently_given, implicit_ident_advice, show_ident_date};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, Default)]
pub struct SummaryFlags {
    pub initial: bool,
    pub show_author_date: bool,
}

fn person(split: &ident::IdentSplit<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(split.name);
    out.extend_from_slice(b" <");
    out.extend_from_slice(split.mail);
    out.push(b'>');
    out
}

fn commit_tree_of(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
    let Some((peeled, object)) = odb.read_peeled(oid, ObjectKind::Commit)? else { return Ok(None) };
    Ok(Some(Headers::parse(&peeled, &object.data)?.tree))
}

/// Prints the summary of the newly created commit `oid` into `out`.
#[allow(clippy::too_many_arguments)]
pub fn print_commit_summary(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    directory: &Path,
    oid: &Oid,
    flags: SummaryFlags,
    out: &mut Vec<u8>,
) -> Result<()> {
    let Some((peeled, object)) = odb.read_peeled(oid, ObjectKind::Commit)? else {
        return Err(Error::fatal("couldn't look up newly created commit"));
    };
    let commit = Commit::parse(&object.data, repository.format.hash)
        .map_err(|_| Error::fatal("could not parse newly created commit"))?;
    let author_split = ident::split_ident_line(&commit.author)
        .ok_or_else(|| Error::fatal("could not parse newly created commit"))?;
    let committer_split = ident::split_ident_line(&commit.committer)
        .ok_or_else(|| Error::fatal("could not parse newly created commit"))?;
    let author_ident = person(&author_split);
    let committer_ident = person(&committer_split);

    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let abbreviated = names.abbreviate(&peeled, None)?;
    let subject = crate::commit::format_subject(&commit.message, b" ");

    let head = match refs.resolve(b"HEAD")? {
        Resolution::Found { name, .. } => {
            if name == b"HEAD" {
                b"detached HEAD".to_vec()
            } else if let Some(rest) = name.strip_prefix(b"refs/heads/") {
                rest.to_vec()
            } else {
                name
            }
        }
        _ => return Err(Error::fatal("unable to resolve HEAD after creating commit")),
    };
    out.push(b'[');
    out.extend_from_slice(&head);
    if flags.initial {
        out.extend_from_slice(b" (root-commit)");
    }
    out.push(b' ');
    out.extend_from_slice(&abbreviated);
    out.extend_from_slice(b"] ");
    out.extend_from_slice(&subject);
    if author_ident != committer_ident {
        out.extend_from_slice(b"\n Author: ");
        out.extend_from_slice(&author_ident);
    }
    if flags.show_author_date {
        out.extend_from_slice(b"\n Date: ");
        out.extend_from_slice(&show_ident_date(&author_split));
    }
    if !committer_ident_sufficiently_given(environment, &repository.config) {
        out.extend_from_slice(b"\n Committer: ");
        out.extend_from_slice(&committer_ident);
        let advice = Advice::load(environment, &repository.config)?;
        if advice.is_enabled(Topic::ImplicitIdentity) {
            out.push(b'\n');
            out.extend_from_slice(implicit_ident_advice(environment));
        }
    }
    out.push(b'\n');

    let old_tree = match commit.parents.first() {
        Some(parent) => commit_tree_of(odb, parent)?,
        None => None,
    };
    let mut options = DiffOptions::new();
    options.read_basic_config(&repository.config)?;
    options.set_runtime(environment, repository, odb.notices())?;
    options.output_format = diff::DIFF_FORMAT_SHORTSTAT | diff::DIFF_FORMAT_SUMMARY;
    options.detect_rename = 1;
    if options.rename_limit < 0 {
        options.rename_limit = repository.config.integer("diff.renamelimit")?.unwrap_or(1000);
    }
    options.finalize(repository.format.hash, &repository.config)?;
    let max_depth = repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH);
    let mut pairs = Vec::new();
    diff::diff_trees(odb, &mut pairs, old_tree, Some(commit.tree), b"", &mut options, max_depth)?;
    diffcore::standard(&mut options, &mut pairs, odb)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let diff_env = diff::DiffEnv {
        odb,
        config: &repository.config,
        attributes: Some(&attributes),
        sources: Sources { repository: Some(repository), odb: Some(odb), index: None },
        quote_path,
        ellipsis: false,
    };
    diff::flush(&mut options, &pairs, &diff_env, out)?;
    Ok(())
}
