//! Copying and renaming branches. Ported from upstream `copy_or_rename_branch` in
//! `builtin/branch.c`.

use crate::advice::Topic;
use crate::reffilter::Workspace;
use crate::refs::{UpdateContext};
use crate::{Error, Result};

use super::config_write::ConfigFile;
use super::diag::{fatal_with_advice, warning_line};
use super::names::{local_branch_ref, ref_exists};
use super::ops::validate_new_branchname;
use super::tracking::Model;
use super::worktree::{
    read_worktrees, reject_rebased_or_bisected, replace_worktree_heads, Worktree,
};

fn check_old_name(
    workspace: &Workspace<'_>,
    model: &Model,
    name: &[u8],
    err: &mut dyn std::io::Write,
) -> Result<(Vec<u8>, bool)> {
    let checked = local_branch_ref(workspace, model, name)?;
    if checked.is_valid {
        return Ok((checked.name, false));
    }
    if ref_exists(workspace.refs(), &checked.name)? {
        return Ok((checked.name, true));
    }
    let text = super::cat!([&"invalid branch name: '", name, &"'"]);
    Err(fatal_with_advice(
        err,
        workspace.environment,
        &workspace.repository.config,
        &text,
        Topic::RefSyntax,
        b"See 'git help check-ref-format'",
    ))
}

fn validate_existing_name(
    workspace: &Workspace<'_>,
    model: &Model,
    name: &[u8],
    err: &mut dyn std::io::Write,
) -> Result<Vec<u8>> {
    let checked = local_branch_ref(workspace, model, name)?;
    if !checked.is_valid {
        let text = super::cat!([&"'", name, &"' is not a valid branch name"]);
        return Err(fatal_with_advice(
            err,
            workspace.environment,
            &workspace.repository.config,
            &text,
            Topic::RefSyntax,
            b"See 'git help check-ref-format'",
        ));
    }
    Ok(checked.name)
}

fn short(full: &[u8]) -> &[u8] {
    full.strip_prefix(b"refs/heads/").unwrap_or(full)
}

pub fn copy_or_rename_branch(
    workspace: &Workspace<'_>,
    oldname: &[u8],
    newname: &[u8],
    copy: bool,
    force: bool,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let model = Model::load(workspace.repository, workspace.refs())?;
    let (oldref, recovery) = check_old_name(workspace, &model, oldname, err)?;
    let worktrees: Vec<Worktree> = read_worktrees(workspace.repository, workspace.refs())?;
    let mut usage_head = false;
    let mut usage_orphan = false;
    for wt in &worktrees {
        if wt.head_ref.as_deref() == Some(oldref.as_slice()) {
            usage_head = true;
            if wt.head_oid.is_null() {
                usage_orphan = true;
            }
            break;
        }
    }
    if (copy || !usage_head) && !ref_exists(workspace.refs(), &oldref)? {
        if usage_head {
            return Err(Error::Fatal(super::cat!([
                &"no commit on branch '",
                oldname,
                &"' yet",
            ])));
        }
        return Err(Error::Fatal(super::cat!([&"no branch named '", oldname, &"'"])));
    }
    let newref = if oldname == newname {
        validate_existing_name(workspace, &model, newname, err)?
    } else {
        validate_new_branchname(workspace, &model, newname, force, err)?.0
    };
    reject_rebased_or_bisected(&worktrees, &oldref)?;
    let old_short = short(&oldref);
    let new_short = short(&newref);
    let logmsg = if copy {
        super::cat!([&"Branch: copied ", &oldref, &" to ", &newref])
    } else {
        super::cat!([&"Branch: renamed ", &oldref, &" to ", &newref])
    };
    let context = UpdateContext {
        repository: workspace.repository,
        environment: workspace.environment,
        odb: workspace.odb(),
    };
    if oldref != newref {
        if !copy && !usage_orphan {
            workspace
                .refs()
                .rename(&oldref, &newref, &logmsg, &context)
                .map_err(|_| Error::fatal("branch rename failed"))?;
        }
        if copy {
            workspace
                .refs()
                .copy(&oldref, &newref, &logmsg, &context)
                .map_err(|_| Error::fatal("branch copy failed"))?;
        }
    }
    if recovery {
        let warning = if copy {
            super::cat!([
                &"created a copy of a misnamed branch '",
                old_short,
                &"'",
            ])
        } else {
            super::cat!([&"renamed a misnamed branch '", old_short, &"' away"])
        };
        warning_line(err, &warning);
    }
    if !copy
        && usage_head
        && !replace_worktree_heads(
            &context,
            &worktrees,
            &oldref,
            &newref,
            &logmsg,
            err,
        )?
    {
        return Err(Error::Fatal(super::cat!([
            &"branch renamed to ",
            newname,
            &", but HEAD is not updated",
        ])));
    }
    let config = ConfigFile::new(
        workspace.repository,
        workspace.environment,
        workspace.directory,
        workspace.refs().notices(),
    )?;
    let oldsection = [b"branch.".as_slice(), old_short].concat();
    let newsection = [b"branch.".as_slice(), new_short].concat();
    if !copy && config.rename_section(&oldsection, Some(&newsection)).is_err() {
        return Err(Error::fatal("branch is renamed, but update of config-file failed"));
    }
    if copy
        && old_short != new_short
        && config.copy_section(&oldsection, &newsection).is_err()
    {
        return Err(Error::fatal("branch is copied, but update of config-file failed"));
    }
    Ok(0)
}
