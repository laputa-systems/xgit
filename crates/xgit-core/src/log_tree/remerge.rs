//! Upstream `do_remerge_diff` in `log-tree.c`: merge a merge commit's parents again
//! and diff that result against the commit.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use crate::config::Config;
use crate::date::DateMode;
use crate::environment::Environment;
use crate::merge_ort;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pathspec::Pathspec;
use crate::pretty::{self, CommitFormat, PrettyCommit, PrettyContext};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

/// The repository and call settings a remerge needs.
pub struct Request<'a> {
    /// The repository being shown.
    pub repository: &'a Repository,
    /// The invocation's environment.
    pub environment: &'a Environment,
    /// The directory the command runs in.
    pub directory: &'a Path,
    /// The object database of the repository.
    pub odb: &'a Odb,
    /// Object name resolution for abbreviations.
    pub names: &'a ObjectNames<'a>,
    /// The effective configuration.
    pub config: &'a Config,
    /// The repository's refs.
    pub refs: &'a Refs,
    /// The current time for pretty formatting.
    pub now: i64,
}

impl fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Request")
            .field("directory", &self.directory)
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

/// The remerged tree and the `remerge CONFLICT` headers keyed by primary path.
#[derive(Debug)]
pub struct Remerge {
    /// The tree the fresh merge produced.
    pub tree: Oid,
    /// Header lines per primary path, or `None` when the pathspec matches none.
    pub headers: Option<BTreeMap<Vec<u8>, Vec<Vec<u8>>>>,
}

fn parent_description(request: &Request<'_>, oid: Oid) -> Result<Vec<u8>> {
    let commit = PrettyCommit::load(request.odb, oid, 0)?;
    let context = PrettyContext {
        format: CommitFormat::Medium,
        user_format: b"",
        date_mode: DateMode::default(),
        date_mode_explicit: false,
        abbrev: crate::diff::DEFAULT_ABBREV as i32,
        use_color: false,
        expand_tabs_in_log: 0,
        output_encoding: b"UTF-8".to_vec(),
        graph_width: 0,
        mailmap: None,
        decorations: None,
        decoration_full: false,
        sources: None,
        grep: None,
        config: request.config,
        repository: request.repository,
        environment: request.environment,
        directory: request.directory,
        odb: request.odb,
        refs: request.refs,
        names: request.names,
        now: request.now,
        rev_nr: None,
        subject_prefix: b"PATCH".to_vec(),
    };
    let mut out = Vec::new();
    pretty::format_commit_message(&context, &commit, b"%h (%s)", &mut out)?;
    Ok(out)
}

/// Upstream `do_remerge_diff` before `diff_tree_oid`: recompute the merge of two parents
/// with `remerge CONFLICT` headers and return the tree and headers it produces.
///
/// # Errors
///
/// Fails when a parent or base cannot be read, the merge cannot run, or configuration
/// supplies an unusable algorithm name.
pub fn remerge(
    request: &Request<'_>,
    parents: &[Oid],
    pathspec: &Pathspec,
) -> Result<Remerge> {
    let parent1 = parents[0];
    let parent2 = parents[1];
    let parent1_desc = parent_description(request, parent1)?;
    let parent2_desc = parent_description(request, parent2)?;
    let mut options = merge_ort::Options::default();
    if let Some(value) = request.config.string("diff.algorithm")? {
        let mut key = b"diff-algorithm=".to_vec();
        key.extend_from_slice(value);
        if !options.parse_strategy_option(&key)? {
            let mut text = b"unknown value for config 'diff.algorithm': ".to_vec();
            text.extend_from_slice(value);
            return Err(Error::Fatal(text));
        }
    }
    let bases = merge_ort::merge_bases(
        request.repository,
        request.environment,
        request.directory,
        request.odb,
        parent1,
        parent2,
    )?;
    let output = merge_ort::merge_recursive(
        request.repository,
        request.environment,
        request.directory,
        request.odb,
        &mut options,
        &bases,
        parent1,
        parent2,
        &parent1_desc,
        &parent2_desc,
    )?;
    if output.failed {
        return Err(Error::fatal("failure to merge"));
    }
    let tree = output.tree.ok_or_else(|| Error::fatal("failure to merge"))?;

    let mut headers: BTreeMap<Vec<u8>, Vec<Vec<u8>>> = BTreeMap::new();
    for message in &output.messages {
        if message.kind.omittable_hint() {
            continue;
        }
        let Some(primary) = message.paths.first() else { continue };
        let mut header = b"remerge ".to_vec();
        for &byte in &message.text {
            header.push(byte);
            if byte == b'\n' {
                header.push(b' ');
            }
        }
        headers.entry(primary.clone()).or_default().push(header);
    }
    let headers = if pathspec.items.is_empty() {
        Some(headers)
    } else {
        let filtered: BTreeMap<Vec<u8>, Vec<Vec<u8>>> = headers
            .into_iter()
            .filter(|(path, _)| pathspec.match_pathspec(path, 0, None, false).is_matched())
            .collect();
        if filtered.is_empty() { None } else { Some(filtered) }
    };
    Ok(Remerge { tree, headers })
}
