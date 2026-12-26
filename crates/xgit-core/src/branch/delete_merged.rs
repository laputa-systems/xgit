//! `git branch --delete-merged` and the `--forked` pattern expansion it shares with listing.
//! Ported from upstream `builtin/branch.c` and `ref_filter_forked_add` in `ref-filter.c`.

use std::collections::BTreeSet;

use crate::config::Config;
use crate::reffilter::{
    filter_and_format_refs, Filter, Format, FormatVerifyError, Workspace, FILTER_REFS_BRANCHES,
};
use crate::refs::Resolution;
use crate::revwalk::Walk;
use crate::{Error, Result};

use super::config_write::ConfigFile;
use super::delete::{check_branch_commit, delete_branches, DeleteFlags};
use super::diag::{error_line};
use super::names::{forked_pattern, ref_exists};
use super::tracking::{branch_pushes_to_upstream, split_key, Model};
use super::worktree::{checked_out, find_checked_out, read_worktrees};

fn format_error(error: FormatVerifyError) -> Error {
    match error {
        FormatVerifyError::Fatal(error) | FormatVerifyError::Usage(error) => error,
        FormatVerifyError::Malformed(text) => Error::fatal(super::cat!([&"malformed format string ", &text])),
    }
}

fn pattern_lines(workspace: &Workspace<'_>, filter: &Filter) -> Result<Vec<Vec<u8>>> {
    let mut format = Format { format: Some(b"%(refname)".to_vec()), ..Format::default() };
    format.verify(workspace).map_err(format_error)?;
    let mut out = Vec::new();
    filter_and_format_refs(workspace, filter, FILTER_REFS_BRANCHES, None, &mut format, &mut out)?;
    if out.last() == Some(&b'\n') {
        out.pop();
    }
    if out.is_empty() {
        return Ok(Vec::new());
    }
    Ok(out.split(|&byte| byte == b'\n').map(<[u8]>::to_vec).collect())
}

fn delete_merged_disabled(config: &Config, name: &[u8]) -> Result<bool> {
    for entry in config.entries().iter().rev() {
        let Some((Some(sub), subkey)) = split_key(&entry.key, b"branch") else { continue };
        if sub == name && subkey.eq_ignore_ascii_case(b"deletemerged") {
            return entry.flag().map(|flag| !flag);
        }
    }
    Ok(false)
}

pub fn delete_merged_branches(
    workspace: &Workspace<'_>,
    upstreams: &[Vec<u8>],
    patterns: &[Vec<u8>],
    flags: DeleteFlags,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let mut filter = Filter::new();
    for upstream in upstreams {
        match forked_pattern(workspace, upstream)? {
            Some(pattern) => filter.forked.push(pattern),
            None => {
                return Err(Error::Fatal(super::cat!([
                    &"'",
                    upstream,
                    &"' is not a valid branch or pattern",
                ])));
            }
        }
    }
    filter.name_patterns = patterns.to_vec();
    let candidates = pattern_lines(workspace, &filter)?;
    let model = Model::load(workspace.repository, workspace.refs())?;
    let mut walk = Walk::new(workspace.odb(), workspace.repository, workspace.environment, workspace.directory);
    let worktrees = read_worktrees(workspace.repository, workspace.refs())?;
    let entries = checked_out(&worktrees);
    let mut deletable: BTreeSet<Vec<u8>> = BTreeSet::new();
    for refname in &candidates {
        let Some(branch_name) = refname.strip_prefix(b"refs/heads/") else { continue };
        if find_checked_out(&entries, refname).is_some() {
            continue;
        }
        let Some(upstream_ref) = model.upstream(branch_name) else { continue };
        if !ref_exists(workspace.refs(), &upstream_ref)? {
            continue;
        }
        let branch = model.branch_or_new(branch_name);
        if branch_pushes_to_upstream(&model, &branch, &upstream_ref) {
            continue;
        }
        let Resolution::Found { oid, .. } = workspace.refs().resolve(refname)? else { continue };
        if !check_branch_commit(
            workspace,
            &mut walk,
            &model,
            branch_name,
            branch_name,
            &oid,
            None,
            FILTER_REFS_BRANCHES,
            DeleteFlags { skip_unmerged: true, ..DeleteFlags::default() },
            err,
        )? {
            continue;
        }
        if delete_merged_disabled(&workspace.repository.config, branch_name)? {
            if !flags.quiet {
                error_line(
                    err,
                    &super::cat!([
                        &"Skipping '",
                        branch_name,
                        &"' (branch.",
                        branch_name,
                        &".deleteMerged is false)",
                    ]),
                );
            }
            continue;
        }
        deletable.insert(branch_name.to_vec());
    }

    let mut protected: BTreeSet<Vec<u8>> = BTreeSet::new();
    for reference in workspace.refs().list(b"refs/heads/")? {
        let Some(branch_name) = reference.name.strip_prefix(b"refs/heads/") else { continue };
        if deletable.contains(branch_name) {
            continue;
        }
        let Some(upstream) = model.upstream(branch_name) else { continue };
        let Some(upstream_name) = upstream.strip_prefix(b"refs/heads/") else { continue };
        if deletable.contains(upstream_name) {
            protected.insert(upstream_name.to_vec());
        }
    }
    for name in &protected {
        deletable.remove(name);
    }

    let branches: Vec<Vec<u8>> = deletable.iter().cloned().collect();
    let mut ret = 0u8;
    if !branches.is_empty() {
        ret = delete_branches(
            workspace,
            &branches,
            FILTER_REFS_BRANCHES,
            DeleteFlags {
                skip_unmerged: true,
                no_head_fallback: true,
                ..flags
            },
            out,
            err,
        )?;
    }
    if ret == 0 && !flags.dry_run {
        let config = ConfigFile::new(
            workspace.repository,
            workspace.environment,
            workspace.directory,
            workspace.refs().notices(),
        )?;
        for name in &protected {
            let Some(upstream) = model.upstream(name) else { continue };
            let Some(upstream_name) = upstream.strip_prefix(b"refs/heads/") else { continue };
            if !deletable.contains(upstream_name) {
                continue;
            }
            let mut key = b"branch.".to_vec();
            key.extend_from_slice(name);
            let _ = config.set(&[&key[..], b".merge"].concat(), None);
            let _ = config.set(&[&key[..], b".remote"].concat(), None);
        }
    }
    Ok(ret)
}
