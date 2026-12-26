//! Combined diffs of merges, ported from upstream `combine-diff.c`.
//!
//! The rendering of one combined path lives in `diff::combine`. This module drives the walk
//! and the per-parent diffcore passes around it.

use crate::diff::{self, combine, DiffEnv, Options};
use crate::diffcore;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::{Error, Result};

/// What a combined diff compares: a result tree against each parent tree.
pub struct CombinedDiff<'a> {
    pub parents: &'a [Oid],
    pub result: Oid,
    pub dense: bool,
    pub combined_all_paths: bool,
    pub max_depth: i64,
}

/// Upstream `diff_tree_combined`: intersect the changes of every parent and show them together.
pub fn tree_combined(
    odb: &Odb,
    request: &CombinedDiff<'_>,
    options: &mut Options,
    env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let num_parent = request.parents.len();
    if num_parent == 0 {
        return Ok(());
    }
    if options.pickaxe.is_some() {
        return Err(Error::fatal(
            "combined diff and '--ignore-matching-lines' cannot be used together",
        ));
    }
    let result = request.result;
    if odb.read_peeled(&result, ObjectKind::Tree)?.is_none() {
        return Err(Error::fatal(format!("unable to read tree ({result})")));
    }
    let output_format = options.output_format;
    let recursive = options.recursive;
    options.recursive = true;
    let mut paths: Vec<combine::CombinedPath> = Vec::new();
    for (index, parent) in request.parents.iter().enumerate() {
        let stat_opt = output_format & diff::STAT_FORMAT_MASK;
        if index == 0 && stat_opt != 0 {
            options.output_format = stat_opt;
        } else {
            options.output_format = diff::DIFF_FORMAT_NO_OUTPUT;
        }
        let mut pairs = Vec::new();
        diff::diff_trees(odb, &mut pairs, Some(*parent), Some(result), b"", options, request.max_depth)?;
        diffcore::standard(options, &mut pairs, odb)?;
        combine::intersect_paths(
            &mut paths,
            &pairs,
            index,
            num_parent,
            request.combined_all_paths,
            odb.hash(),
        );
        diff::flush(options, &pairs, env, out)?;
    }
    options.output_format = output_format;
    options.recursive = recursive;
    if paths.is_empty() {
        return Ok(());
    }
    let mut needsep = false;
    if output_format
        & (diff::DIFF_FORMAT_RAW | diff::DIFF_FORMAT_NAME | diff::DIFF_FORMAT_NAME_STATUS)
        != 0
    {
        combine::show_raw(&paths, options, env, request.combined_all_paths, out)?;
        needsep = true;
    } else if output_format & diff::STAT_FORMAT_MASK != 0 {
        needsep = true;
    }
    if output_format & diff::DIFF_FORMAT_PATCH != 0 {
        if needsep {
            out.extend_from_slice(&options.line_prefix);
            out.push(options.line_termination);
        }
        combine::show_patch(
            &paths,
            options,
            env,
            request.dense,
            request.combined_all_paths,
            out,
        )?;
    }
    if !paths.is_empty() {
        options.has_changes = true;
        options.found_changes = true;
    }
    let _ = num_parent;
    Ok(())
}
