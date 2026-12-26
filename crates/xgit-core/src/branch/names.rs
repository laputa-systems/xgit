//! Branch names as `git branch` interprets them: local `@{-N}` and tracking marks, and remote
//! deletion names where only a remote-tracking expansion counts.
//!
//! Ported from upstream `refs.c` (`copy_branchname`, `check_branch_ref`) and `object-name.c`.

use crate::object_name::{branch_ref, BranchRef};
use crate::reffilter::Workspace;
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::{Error, Result};

use super::tracking::Model;


fn expand_local_tracking(workspace: &Workspace<'_>, model: &Model, name: &[u8]) -> Result<Vec<u8>> {
    let refs = workspace.refs();
    let end = name.iter().position(|&byte| byte == b':').unwrap_or(name.len());
    for at in 0..end {
        if name[at] != b'@' {
            continue;
        }
        let Some((mark, length)) = mark_at(name, at) else { continue };
        let branch_name = if at > 0 { Some(&name[..at]) } else { None };
        let is_upstream = mark.starts_with("@{u");
        let value = if is_upstream {
            match branch_name {
                None => model.branch_get(None).and_then(|branch| model.upstream(&branch.name)),
                Some(branch) => model.upstream(branch),
            }
        } else {
            push_for(model, branch_name)
        };
        let Some(value) = value else {
            if is_upstream {
                let branch = branch_name
                    .map(<[u8]>::to_vec)
                    .or_else(|| model.branch_get(None).map(|branch| branch.name))
                    .unwrap_or_default();
                return Err(Error::Fatal(super::cat!([
                    &"no upstream configured for branch '",
                    &branch,
                    &"'",
                ])));
            }
            return Err(Error::fatal("branch has no remote for pushing"));
        };
        if !value.starts_with(b"refs/heads/") {
            continue;
        }
        let short = refs.shorten(&value, false)?;
        let mut result = short;
        result.extend_from_slice(&name[at + length..]);
        return Ok(result);
    }
    Ok(name.to_vec())
}

/// Upstream `copy_branchname` for a local branch name: the expanded short name.
pub(crate) fn local_short(workspace: &Workspace<'_>, model: &Model, name: &[u8]) -> Result<Vec<u8>> {
    let base = branch_ref(Some(workspace.refs()), name)?;
    let short = base
        .name
        .strip_prefix(b"refs/heads/")
        .unwrap_or(&base.name)
        .to_vec();
    expand_local_tracking(workspace, model, &short)
}

/// Upstream `check_branch_ref` with the tracking marks of local branches expanded.
pub(crate) fn local_branch_ref(
    workspace: &Workspace<'_>,
    model: &Model,
    name: &[u8],
) -> Result<BranchRef> {
    let base = branch_ref(Some(workspace.refs()), name)?;
    let short = base
        .name
        .strip_prefix(b"refs/heads/")
        .unwrap_or(&base.name)
        .to_vec();
    let expanded = expand_local_tracking(workspace, model, &short)?;
    let full = [b"refs/heads/".as_slice(), &expanded].concat();
    let keep = base.is_valid || expanded != short;
    let is_valid = keep
        && !name.starts_with(b"-")
        && expanded != b"HEAD"
        && crate::refname::check_refname_format(&full, crate::refname::RefNameOptions::default());
    Ok(BranchRef { name: full, is_valid })
}

fn short_refs_name(refs: &Refs, full: &[u8]) -> Result<Vec<u8>> {
    refs.shorten(full, false)
}

fn mark_at(text: &[u8], at: usize) -> Option<(&'static str, usize)> {
    let marks = ["@{upstream}", "@{u}", "@{push}", "@{p}"];
    for mark in marks {
        let bytes = mark.as_bytes();
        if text.len() >= at + bytes.len() && text[at..at + bytes.len()].eq_ignore_ascii_case(bytes) {
            return Some((mark, bytes.len()));
        }
    }
    None
}

fn push_for(model: &Model, branch: Option<&[u8]>) -> Option<Vec<u8>> {
    let branch = model.branch(branch)?;
    let remote_name = {
        if let Some(name) = &branch.pushremote {
            name.clone()
        } else if let Some(name) = &model.pushremote {
            name.clone()
        } else {
            super::tracking::remote_for_branch(model, branch)
        }
    };
    let remote = model.remote(&remote_name)?;
    let refname = branch.refname.clone();
    if !remote.push.is_empty() {
        let dst = remote.push.apply(&refname).ok()??;
        return remote.fetch.apply(&dst).ok()?;
    }
    match model.push_default {
        super::tracking::PushDefault::Nothing => None,
        super::tracking::PushDefault::Matching
        | super::tracking::PushDefault::Current => remote.fetch.apply(&refname).ok()?,
        super::tracking::PushDefault::Upstream => model.upstream(&branch.name),
        super::tracking::PushDefault::Simple | super::tracking::PushDefault::Unspecified => {
            let up = model.upstream(&branch.name);
            let current = remote.fetch.apply(&refname).ok()??;
            if let Some(up) = up
                && up != current
            {
                return None;
            }
            Some(current)
        }
    }
}

fn expand_mark(
    refs: &Refs,
    repository: &Repository,
    model: &Model,
    name: &[u8],
) -> Result<Option<(usize, Vec<u8>)>> {
    let end = name.iter().position(|&byte| byte == b':').unwrap_or(name.len());
    for at in 0..end {
        if name[at] != b'@' {
            continue;
        }
        let Some((mark, length)) = mark_at(name, at) else { continue };
        let branch_name = if at > 0 { Some(&name[..at]) } else { None };
        let is_upstream = mark.starts_with("@{u");
        let value = if is_upstream {
            match branch_name {
                None => model.branch(None).and_then(|branch| model.upstream(&branch.name)),
                Some(branch) => model.upstream(branch),
            }
        } else {
            push_for(model, branch_name)
        };
        let value = match value {
            Some(value) => value,
            None => {
                let what: &[u8] = if is_upstream { b"@{upstream}" } else { b"@{push}" };
                let _ = repository;
                return Err(Error::Fatal([
                    b"fatal: no upstream configured for branch '".as_slice(),
                    what,
                    b"'",
                ]
                .concat()));
            }
        };
        if !value.starts_with(b"refs/remotes/") {
            continue;
        }
        let short = short_refs_name(refs, &value)?;
        let mut result = short;
        result.extend_from_slice(&name[at + length..]);
        return Ok(Some((0, result)));
    }
    Ok(None)
}

/// Upstream `copy_branchname` with `INTERPRET_BRANCH_REMOTE`: only a tracking mark that leads
/// to `refs/remotes/` expands; `@{-N}` is not expanded.
pub(crate) fn remote_short(
    refs: &Refs,
    repository: &Repository,
    model: &Model,
    name: &[u8],
) -> Result<Vec<u8>> {
    match expand_mark(refs, repository, model, name)? {
        Some((_, expanded)) => Ok(expanded),
        None => Ok(name.to_vec()),
    }
}

/// Whether a ref exists as a branch, i.e. resolves to an object id.
pub(crate) fn ref_exists(refs: &Refs, full: &[u8]) -> Result<bool> {
    Ok(matches!(refs.resolve(full)?, Resolution::Found { .. }))
}

/// Upstream `ref_filter_forked_add`: a glob stays as written; a literal is resolved through
/// `dwim_ref` and kept only when it names a local or remote-tracking branch.
pub fn forked_pattern(workspace: &Workspace<'_>, arg: &[u8]) -> Result<Option<Vec<u8>>> {
    if arg.iter().any(|&byte| matches!(byte, b'*' | b'?' | b'[')) {
        return Ok(Some(arg.to_vec()));
    }
    let found = workspace.names().dwim_ref(arg)?;
    if found.len() == 1 {
        let full = &found[0].0;
        if full.starts_with(b"refs/heads/") || full.starts_with(b"refs/remotes/") {
            return Ok(Some(full.clone()));
        }
    }
    Ok(None)
}
