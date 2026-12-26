//! Deleting branches. Ported from upstream `delete_branches` in `builtin/branch.c`.

use crate::advice::Topic;
use crate::oid::Oid;
use crate::reffilter::{Workspace, FILTER_REFS_BRANCHES, FILTER_REFS_REMOTES};
use crate::refs::{LogPolicy, NewValue, RefUpdate, SymbolicPolicy, Target, UpdateContext};
use crate::revwalk::Walk;
use crate::{Error, Result};

use super::diag::{advise_if_enabled, error_line, write_out};
use super::names::{local_short, ref_exists, remote_short};
use super::ops::delete_branch_config;
use super::tracking::Model;
use super::worktree::{checked_out, find_bisecting, find_checked_out, read_worktrees};

#[derive(Clone, Copy, Debug, Default)]
pub struct DeleteFlags {
    pub force: bool,
    pub quiet: bool,
    pub skip_unmerged: bool,
    pub no_head_fallback: bool,
    pub dry_run: bool,
}

fn peel_commit(workspace: &Workspace<'_>, oid: Oid) -> Option<Oid> {
    workspace.peel_to_commit(oid, true).ok().flatten()
}

fn abbreviate(workspace: &Workspace<'_>, oid: &Oid) -> Vec<u8> {
    let hex = oid.to_string();
    let least = workspace.odb().default_digits().unwrap_or(7);
    let digits = workspace.odb().unique_digits(oid, least).unwrap_or(least);
    hex.as_bytes()[..digits.min(hex.len())].to_vec()
}

pub(crate) fn branch_merged(
    workspace: &Workspace<'_>,
    walk: &mut Walk<'_>,
    model: &Model,
    kind: u32,
    name: &[u8],
    rev: Oid,
    head_rev: Option<Oid>,
) -> Result<i32> {
    let mut reference_rev = None;
    let mut reference_name = None;
    if kind == FILTER_REFS_BRANCHES
        && let Some(upstream) = model.upstream(name)
        && let crate::refs::Resolution::Found { name: resolved, oid } = workspace.refs().resolve(&upstream)?
    {
        reference_name = Some(resolved);
        reference_rev = peel_commit(workspace, oid);
    }
    if reference_rev.is_none() {
        reference_rev = head_rev;
    }
    let merged = match reference_rev {
        Some(reference) => i32::from(walk.is_ancestor(rev, reference)?),
        None => 0,
    };
    if let Some(head) = head_rev
        && Some(head) != reference_rev
    {
        let expect = i32::from(walk.is_ancestor(rev, head)?);
        if expect != merged {
            let reference = reference_name.as_deref().unwrap_or_default();
            let text = if merged != 0 {
                super::cat!([
                    &"deleting branch '",
                    name,
                    &"' that has been merged to\n         '",
                    reference,
                    &"', but not yet merged to HEAD",
                ])
            } else {
                super::cat!([
                    &"not deleting branch '",
                    name,
                    &"' that is not yet merged to\n         '",
                    reference,
                    &"', even though it is merged to HEAD",
                ])
            };
            super::diag::warning_line(&mut std::io::stderr(), &text);
        }
    }
    Ok(merged)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn check_branch_commit(
    workspace: &Workspace<'_>,
    walk: &mut Walk<'_>,
    model: &Model,
    branchname: &[u8],
    refname: &[u8],
    oid: &Oid,
    head_rev: Option<Oid>,
    kind: u32,
    flags: DeleteFlags,
    err: &mut dyn std::io::Write,
) -> Result<bool> {
    let rev = peel_commit(workspace, *oid);
    if !flags.force && rev.is_none() {
        error_line(
            err,
            &super::cat!([&"couldn't look up commit object for '", refname, &"'"]),
        );
        return Ok(false);
    }
    if !flags.force
        && let Some(rev) = rev
        && branch_merged(workspace, walk, model, kind, branchname, rev, head_rev)? == 0
    {
        if !flags.skip_unmerged {
            error_line(err, &super::cat!([&"the branch '", branchname, &"' is not fully merged"]));
            let advice = super::cat!([
                &"If you are sure you want to delete it, run 'git branch -D ",
                branchname,
                &"'",
            ]);
            let _ = advise_if_enabled(
                err,
                workspace.environment,
                &workspace.repository.config,
                Topic::ForceDeleteBranch,
                &advice,
            );
        }
        return Ok(false);
    }
    Ok(true)
}

/// Upstream `delete_branches`. Returns the exit status.
pub fn delete_branches(
    workspace: &Workspace<'_>,
    names: &[Vec<u8>],
    kind: u32,
    flags: DeleteFlags,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let (prefix, remote_branch): (&[u8], bool) = match kind {
        FILTER_REFS_REMOTES => (b"refs/remotes/", true),
        FILTER_REFS_BRANCHES => (b"refs/heads/", false),
        _ => return Err(Error::fatal("cannot use -a with -d")),
    };
    let flags = if remote_branch { DeleteFlags { force: true, ..flags } } else { flags };
    let model = Model::load(workspace.repository, workspace.refs())?;
    let mut walk = Walk::new(workspace.odb(), workspace.repository, workspace.environment, workspace.directory);
    let head_rev = if !flags.force && !flags.no_head_fallback {
        super::tracking::head_ref(workspace.refs(), workspace.repository.format.hash)?
            .and_then(|(_, oid, _)| peel_commit(workspace, oid))
    } else {
        None
    };
    let worktrees = read_worktrees(workspace.repository, workspace.refs())?;
    let entries = checked_out(&worktrees);
    let hash = workspace.repository.format.hash;
    let null = Oid::null(hash);
    let mut refs_to_delete: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> = Vec::new();
    let mut ret: u8 = 0;

    for argument in names {
        let bname = if remote_branch {
            remote_short(workspace.refs(), workspace.repository, &model, argument)?
        } else {
            local_short(workspace, &model, argument)?
        };
        let name = [prefix, &bname].concat();
        if kind == FILTER_REFS_BRANCHES {
            if let Some(found) = find_bisecting(&entries, &name) {
                error_line(
                    err,
                    &super::cat!([
                        &"cannot delete branch '",
                        &bname,
                        &"' used by worktree at '",
                        &found.path,
                        &"' for bisect",
                    ]),
                );
                ret = 1;
                continue;
            }
            if let Some(found) = find_checked_out(&entries, &name) {
                error_line(
                    err,
                    &super::cat!([
                        &"cannot delete branch '",
                        &bname,
                        &"' used by worktree at '",
                        &found.path,
                        &"'",
                    ]),
                );
                ret = 1;
                continue;
            }
        }
        let (target, oid, is_symref, is_broken) = match workspace.refs().read(&name)? {
            Some(Target::Symbolic(target)) => (Some(target), null, true, false),
            Some(Target::Oid(oid)) => (Some(name.clone()), oid, false, false),
            Some(Target::Broken) => (Some(name.clone()), null, false, true),
            None => (None, null, false, false),
        };
        let Some(target_value) = target else {
            if remote_branch {
                error_line(
                    err,
                    &super::cat!([&"remote-tracking branch '", &bname, &"' not found"]),
                );
            } else {
                let virtual_name = [b"refs/remotes/".as_slice(), &bname].concat();
                let virtual_exists = workspace.refs().read(&virtual_name)?.is_some();
                if virtual_exists {
                    error_line(
                        err,
                        &super::cat!([
                            &"branch '",
                            &bname,
                            &"' not found.\nDid you forget --remote?",
                        ]),
                    );
                } else {
                    error_line(
                        err,
                        &super::cat!([&"branch '", &bname, &"' not found"]),
                    );
                }
            }
            ret = 1;
            continue;
        };
        if !(is_symref || is_broken)
            && !check_branch_commit(
                workspace,
                &mut walk,
                &model,
                &bname,
                &name,
                &oid,
                head_rev,
                kind,
                flags,
                err,
            )?
        {
            if !flags.skip_unmerged {
                ret = 1;
            }
            continue;
        }
        let describe = if is_broken {
            b"broken".to_vec()
        } else if is_symref {
            target_value
        } else {
            abbreviate(workspace, &oid)
        };
        refs_to_delete.push((name, describe, bname));
    }

    if !flags.dry_run && !refs_to_delete.is_empty() {
        let context = UpdateContext {
            repository: workspace.repository,
            environment: workspace.environment,
            odb: workspace.odb(),
        };
        let mut transaction = workspace.refs().transaction(&context);
        let mut ok = true;
        for (name, _, _) in &refs_to_delete {
            let update = RefUpdate {
                name: name.clone(),
                new: Some(NewValue::Deleted),
                old: None,
                symbolic: SymbolicPolicy::Replace,
                log: LogPolicy::Configured,
                message: Vec::new(),
            };
            if transaction.add(update).is_err() {
                ok = false;
                break;
            }
        }
        if !ok || transaction.commit().is_err() {
            ret = 1;
        }
    }

    for (name, describe, bname) in &refs_to_delete {
        if flags.dry_run {
            if !flags.quiet {
                let what: &[u8] = if remote_branch {
                    b"Would delete remote-tracking branch "
                } else {
                    b"Would delete branch "
                };
                let line = super::cat!([
                    &what,
                    bname,
                    &" (was ",
                    describe,
                    &").\n",
                ]);
                write_out(out, &line)?;
            }
        } else if !ref_exists(workspace.refs(), name)? {
            if !flags.quiet {
                let what: &[u8] = if remote_branch {
                    b"Deleted remote-tracking branch "
                } else {
                    b"Deleted branch "
                };
                let line = super::cat!([
                    &what,
                    bname,
                    &" (was ",
                    describe,
                    &").\n",
                ]);
                write_out(out, &line)?;
            }
            delete_branch_config(workspace, bname, err)?;
        }
    }
    Ok(ret)
}
