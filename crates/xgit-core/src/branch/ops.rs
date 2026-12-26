//! Creating branches and changing their upstream configuration.
//!
//! Ported from upstream `branch.c`.


use crate::advice::{Advice, Topic};
use crate::oid::Oid;
use crate::reffilter::Workspace;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, SymbolicPolicy, UpdateContext};
use crate::refspec::RefspecItem;
use crate::revwalk::Walk;
use crate::{Error, Result};

use super::config_write::ConfigFile;
use super::diag::{advise_if_enabled, fatal_line, fatal_with_advice, warning_line, write_err, write_out};
use super::names::{local_branch_ref, local_short, ref_exists};
use super::tracking::{AutoRebase, Model, Track};
use super::upstream::{die_if_upstream_looks_like_remote, setup_tracking};
use super::worktree::{checked_out, find_checked_out, read_worktrees};

const UPSTREAM_ADVICE: &[u8] = b"\nIf you are planning on basing your work on an upstream\n\
branch that already exists at the remote, you may need to\n\
run \"git fetch\" to retrieve it.\n\
\n\
If you are planning to push out a new local branch that\n\
will track its remote counterpart, you may want to use\n\
\"git push -u\" to set the upstream config as you push.";

fn peel_commit(workspace: &Workspace<'_>, oid: Oid) -> Option<Oid> {
    workspace.peel_to_commit(oid, true).ok().flatten()
}

fn resolve_committish(workspace: &Workspace<'_>, name: &[u8]) -> Result<Option<Oid>> {
    let Some(oid) = workspace.resolve_oid(name)? else { return Ok(None) };
    Ok(peel_commit(workspace, oid))
}

fn resolve_mb(workspace: &Workspace<'_>, name: &[u8]) -> Result<Option<Oid>> {
    if let Some(dots) = name.windows(3).position(|window| window == b"...") {
        let left: &[u8] = &name[..dots];
        let right: &[u8] = &name[dots + 3..];
        let left = if left.is_empty() { resolve_committish(workspace, b"HEAD")? } else { resolve_committish(workspace, left)? };
        let right = if right.is_empty() { resolve_committish(workspace, b"HEAD")? } else { resolve_committish(workspace, right)? };
        let (Some(left), Some(right)) = (left, right) else { return Ok(None) };
        let mut walk = Walk::new(workspace.odb(), workspace.repository, workspace.environment, workspace.directory);
        let mut bases = walk.merge_bases(left, right)?;
        if bases.len() != 1 {
            return Ok(None);
        }
        return Ok(bases.pop());
    }
    workspace.resolve_oid(name)
}

fn validate_remote_tracking_branch(model: &Model, full: &[u8]) -> Result<bool> {
    for remote in &model.remotes {
        let mut query = RefspecItem::query(None, Some(full.to_vec()));
        if remote.fetch.find_match(&mut query)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What `dwim_branch_start` resolved: the commit and the branch or remote-tracking ref the
/// start point came from.
pub(crate) struct Start {
    pub oid: Oid,
    pub real_ref: Option<Vec<u8>>,
}

pub(crate) fn dwim_branch_start(
    workspace: &Workspace<'_>,
    model: &Model,
    start_name: &[u8],
    explicit_tracking: bool,
    err: &mut dyn std::io::Write,
) -> Result<Start> {
    let Some(oid) = resolve_mb(workspace, start_name)? else {
        if explicit_tracking {
            let text = super::cat!([
                &"the requested upstream branch '",
                start_name,
                &"' does not exist",
            ]);
            return Err(fatal_with_advice(
                err,
                workspace.environment,
                &workspace.repository.config,
                &text,
                Topic::SetUpstreamFailure,
                UPSTREAM_ADVICE,
            ));
        }
        return Err(Error::Fatal(super::cat!([
            &"not a valid object name: '",
            start_name,
            &"'",
        ])));
    };
    let found = workspace.names().dwim_ref(start_name)?;
    let real_ref = match found.len() {
        0 => {
            if explicit_tracking {
                return Err(Error::Fatal(super::cat!([
                    &"cannot set up tracking information; starting point '",
                    start_name,
                    &"' is not a branch",
                ])));
            }
            None
        }
        1 => {
            let full = found[0].0.clone();
            if !full.starts_with(b"refs/heads/") && validate_remote_tracking_branch(model, &full)? {
                if explicit_tracking {
                    return Err(Error::Fatal(super::cat!([
                        &"cannot set up tracking information; starting point '",
                        start_name,
                        &"' is not a branch",
                    ])));
                }
                None
            } else {
                Some(full)
            }
        }
        _ => {
            return Err(Error::Fatal(super::cat!([
                &"ambiguous object name: '",
                start_name,
                &"'",
            ])));
        }
    };
    let Some(commit) = peel_commit(workspace, oid) else {
        return Err(Error::Fatal(super::cat!([
            &"not a valid branch point: '",
            start_name,
            &"'",
        ])));
    };
    Ok(Start { oid: commit, real_ref })
}

fn validate_branchname(
    workspace: &Workspace<'_>,
    model: &Model,
    name: &[u8],
    err: &mut dyn std::io::Write,
) -> Result<(Vec<u8>, bool)> {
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
    let exists = ref_exists(workspace.refs(), &checked.name)?;
    Ok((checked.name, exists))
}

fn short(full: &[u8]) -> &[u8] {
    full.strip_prefix(b"refs/heads/").unwrap_or(full)
}

/// Upstream `validate_new_branchname`: returns the full ref name and whether it existed.
pub(crate) fn validate_new_branchname(
    workspace: &Workspace<'_>,
    model: &Model,
    name: &[u8],
    force: bool,
    err: &mut dyn std::io::Write,
) -> Result<(Vec<u8>, bool)> {
    let (full, exists) = validate_branchname(workspace, model, name, err)?;
    if !exists {
        return Ok((full, false));
    }
    if !force {
        return Err(Error::Fatal(super::cat!([
            &"a branch named '",
            short(&full),
            &"' already exists",
        ])));
    }
    let worktrees = read_worktrees(workspace.repository, workspace.refs())?;
    let entries = checked_out(&worktrees);
    if let Some(found) = find_checked_out(&entries, &full) {
        return Err(Error::Fatal(super::cat!([
            &"cannot force update the branch '",
            short(&full),
            &"' used by worktree at '",
            &found.path,
            &"'",
        ])));
    }
    Ok((full, true))
}

/// Upstream `create_branch`. Returns the command status: 0 normally, 1 when tracking
/// configuration could not be written.
#[allow(clippy::too_many_arguments)]
pub fn create_branch(
    workspace: &Workspace<'_>,
    name: &[u8],
    start_name: &[u8],
    force: bool,
    reflog: bool,
    quiet: bool,
    track: Track,
    auto_rebase: AutoRebase,
    dry_run: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    if track == Track::Override {
        return Err(Error::unsupported("--set-upstream with branch creation"));
    }
    let model = Model::load(workspace.repository, workspace.refs())?;
    let (refname, forcing) = validate_new_branchname(workspace, &model, name, force, err)?;
    let explicit = track == Track::Explicit;
    let start = dwim_branch_start(workspace, &model, start_name, explicit, err)?;
    if dry_run {
        return Ok(0);
    }
    let message_text = if forcing {
        super::cat!([&"branch: Reset to ", start_name])
    } else {
        super::cat!([&"branch: Created from ", start_name])
    };
    let context = UpdateContext {
        repository: workspace.repository,
        environment: workspace.environment,
        odb: workspace.odb(),
    };
    let update = RefUpdate {
        name: refname.clone(),
        new: Some(NewValue::Oid(start.oid)),
        old: if forcing { None } else { Some(OldValue::Missing) },
        symbolic: SymbolicPolicy::Replace,
        log: if reflog { LogPolicy::Always } else { LogPolicy::Configured },
        message: message_text,
    };
    match workspace.refs().update(vec![update], &context) {
        Ok(()) => {}
        Err(error) => return Err(error),
    }
    if let Some(real_ref) = start.real_ref
        && track != Track::Never
    {
        let local = short(&refname);
        match setup_tracking(
            workspace,
            &model,
            local,
            &real_ref,
            track,
            quiet,
            auto_rebase,
            out,
            err,
        ) {
            Ok(()) => {}
            Err(Error::Status(1)) => return Ok(1),
            Err(error) => return Err(error),
        }
    }
    Ok(0)
}

/// Upstream `dwim_and_setup_tracking`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dwim_and_setup_tracking(
    workspace: &Workspace<'_>,
    model: &Model,
    new_ref: &[u8],
    orig_ref: &[u8],
    track: Track,
    quiet: bool,
    auto_rebase: AutoRebase,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let explicit = track == Track::Explicit || track == Track::Override;
    let start = dwim_branch_start(workspace, model, orig_ref, explicit, err)?;
    let real_ref = start
        .real_ref
        .unwrap_or_else(|| orig_ref.to_vec());
    setup_tracking(workspace, model, new_ref, &real_ref, track, quiet, auto_rebase, out, err)
}

pub fn set_upstream(
    workspace: &Workspace<'_>,
    arguments: &[Vec<u8>],
    new_upstream: &[u8],
    quiet: bool,
    auto_rebase: AutoRebase,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    if arguments.len() > 1 {
        return Err(Error::fatal("too many arguments to set new upstream"));
    }
    let model = Model::load(workspace.repository, workspace.refs())?;
    let branch = if arguments.is_empty() {
        model.branch_get(None)
    } else {
        let name = local_short(workspace, &model, &arguments[0])?;
        model.branch_get(Some(&name))
    };
    let Some(branch) = branch else {
        if arguments.is_empty() || arguments[0] == b"HEAD" {
            return Err(Error::Fatal(super::cat!([
                &"could not set upstream of HEAD to ",
                new_upstream,
                &" when it does not point to any branch",
            ])));
        }
        return Err(Error::Fatal(super::cat!([
            &"no such branch '",
            &arguments[0],
            &"'",
        ])));
    };
    if !ref_exists(workspace.refs(), &branch.refname)? {
        let worktrees = read_worktrees(workspace.repository, workspace.refs())?;
        let entries = checked_out(&worktrees);
        let checked = find_checked_out(&entries, &branch.refname).is_some();
        if arguments.is_empty() || checked {
            return Err(Error::Fatal(super::cat!([
                &"no commit on branch '",
                &branch.name,
                &"' yet",
            ])));
        }
        let advice = Advice::load(workspace.environment, &workspace.repository.config)?;
        if arguments.len() == 1
            && advice.is_enabled(Topic::SetUpstreamFailure)
            && let Some(stop) =
                die_if_upstream_looks_like_remote(workspace, &model, new_upstream, &arguments[0], err)?
        {
            return Err(stop);
        }
        return Err(Error::Fatal(super::cat!([
            &"branch '",
            &branch.name,
            &"' does not exist",
        ])));
    }
    match dwim_and_setup_tracking(
        workspace,
        &model,
        &branch.name,
        new_upstream,
        Track::Override,
        quiet,
        auto_rebase,
        out,
        err,
    ) {
        Ok(()) => Ok(0),
        Err(Error::Status(1)) => Ok(1),
        Err(error) => Err(error),
    }
}

pub fn unset_upstream(
    workspace: &Workspace<'_>,
    arguments: &[Vec<u8>],
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let _ = err;
    if arguments.len() > 1 {
        return Err(Error::fatal("too many arguments to unset upstream"));
    }
    let model = Model::load(workspace.repository, workspace.refs())?;
    let branch = if arguments.is_empty() {
        model.branch_get(None)
    } else {
        let name = local_short(workspace, &model, &arguments[0])?;
        model.branch_get(Some(&name))
    };
    let Some(branch) = branch else {
        if arguments.is_empty() || arguments[0] == b"HEAD" {
            return Err(Error::fatal("could not unset upstream of HEAD when it does not point to any branch"));
        }
        return Err(Error::Fatal(super::cat!([
            &"no such branch '",
            &arguments[0],
            &"'",
        ])));
    };
    if !model.has_merge_config(&branch.name) {
        return Err(Error::Fatal(super::cat!([
            &"branch '",
            &branch.name,
            &"' has no upstream information",
        ])));
    }
    let config = ConfigFile::new(
        workspace.repository,
        workspace.environment,
        workspace.directory,
        workspace.refs().notices(),
    )?;
    let mut key = b"branch.".to_vec();
    key.extend_from_slice(&branch.name);
    config.remove_all(&[&key[..], b".remote"].concat())?;
    config.remove_all(&[&key[..], b".merge"].concat())?;
    Ok(0)
}

/// Upstream `delete_branch_config`: removes the branch's section, warning when it fails.
pub(crate) fn delete_branch_config(
    workspace: &Workspace<'_>,
    branchname: &[u8],
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let config = ConfigFile::new(
        workspace.repository,
        workspace.environment,
        workspace.directory,
        workspace.refs().notices(),
    )?;
    let mut section = b"branch.".to_vec();
    section.extend_from_slice(branchname);
    if config.rename_section(&section, None).is_err() {
        warning_line(err, b"update of config-file failed");
    }
    Ok(())
}

/// Upstream `edit_branch_description`; reads and writes the description through the editor.
pub fn edit_branch_description(
    workspace: &Workspace<'_>,
    branch_name: &[u8],
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let config = ConfigFile::new(
        workspace.repository,
        workspace.environment,
        workspace.directory,
        workspace.refs().notices(),
    )?;
    let mut key = b"branch.".to_vec();
    key.extend_from_slice(branch_name);
    key.extend_from_slice(b".description");
    let existing = lookup_string(&workspace.repository.config, &key);
    let mut buf = existing.clone().unwrap_or_default();
    if !buf.is_empty() && buf.last() != Some(&b'\n') {
        buf.push(b'\n');
    }
    let marker = crate::stripspace::comment_marker(&workspace.repository.config)?;
    let prompt = super::cat!([
        &"Please edit the description for the branch\n  ",
        branch_name,
        &"\nLines starting with '",
        &marker,
        &"' will be stripped.\n",
    ]);
    buf.extend_from_slice(&crate::stripspace::comment(&prompt, &marker));
    let path = workspace.repository.git_dir.join("EDIT_DESCRIPTION");
    std::fs::write(&path, &buf).map_err(|error| Error::io("could not write", &path, &error))?;
    let Some(command) = crate::editor::command(workspace.environment, &workspace.repository.config)? else {
        return Ok(1);
    };
    if command != b":" {
        let real = std::fs::canonicalize(&path).unwrap_or(path.clone());
        let arguments = vec![
            std::ffi::OsString::from(String::from_utf8_lossy(&command).into_owned()),
            real.into_os_string(),
        ];
        let process = crate::run_command::ChildProcess {
            shell: true,
            class: Some("editor"),
            ..crate::run_command::ChildProcess::new(workspace.environment, arguments)
        };
        let running = match process.start(workspace.refs().notices()) {
            Ok(running) => running,
            Err(_) => {
                warning_line(err, b"unable to start editor");
                return Ok(1);
            }
        };
        if running.finish() != 0 {
            warning_line(err, b"there was a problem with the editor");
            return Ok(1);
        }
    }
    let edited = std::fs::read(&path).map_err(|error| Error::io("could not read", &path, &error))?;
    let cleaned = crate::stripspace::strip(&edited, Some(&marker));
    if !cleaned.is_empty() || existing.is_some() {
        let value = if cleaned.is_empty() { None } else { Some(cleaned.as_slice()) };
        let _ = config.set(&key, value);
    }
    let _ = out;
    Ok(0)
}

fn lookup_string(config: &crate::config::Config, key: &[u8]) -> Option<Vec<u8>> {
    config
        .entries()
        .iter()
        .rev()
        .find(|entry| entry.key == key)
        .and_then(|entry| entry.value.clone())
}

/// Writes a warning that an editor could not be started; kept for the exact upstream text.
#[allow(dead_code)]
fn editor_warning(err: &mut dyn std::io::Write, command: &[u8]) {
    write_err(err, &super::cat!([&"warning: unable to start editor '", command, &"'\n"]));
    let _ = write_out;
    let _ = fatal_line;
    let _ = advise_if_enabled;
}
