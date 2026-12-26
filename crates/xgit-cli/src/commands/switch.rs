//! Switching branches: `git switch`.
//!
//! Ported from upstream `builtin/checkout.c`, with the shared machinery from `checkout`.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::advice::Topic;
use xgit_core::branch::Track;
use xgit_core::checkout::{Options, Session};
use xgit_core::index::Index;
use xgit_core::object_name;
use xgit_core::oid::Oid;
use xgit_core::refs::Resolution;
use xgit_core::reffilter::Workspace;
use xgit_core::wt_status::Status;
use xgit_core::xmerge::ConflictStyle;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Create,
    ForceCreate,
    Guess,
    DiscardChanges,
    Quiet,
    RecurseSubmodules,
    Progress,
    Merge,
    Conflict,
    Detach,
    Track,
    Force,
    Orphan,
    OverwriteIgnore,
    IgnoreOtherWorktrees,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git switch [<options>] [<branch>]"],
    options: &[
        Opt::new(Id::Create, "c", "create", "create and switch to a new branch").takes("branch"),
        Opt::new(Id::ForceCreate, "C", "force-create", "create/reset and switch to a branch").takes("branch"),
        Opt::new(Id::Guess, "", "guess", "second guess 'git switch <no-such-branch>'"),
        Opt::new(Id::DiscardChanges, "", "discard-changes", "throw away local modifications"),
        Opt::new(Id::Quiet, "q", "quiet", "suppress progress reporting"),
        Opt::new(
            Id::RecurseSubmodules,
            "",
            "recurse-submodules",
            "control recursive updating of submodules",
        )
        .may_take("checkout"),
        Opt::new(Id::Progress, "", "progress", "force progress reporting"),
        Opt::new(Id::Merge, "m", "merge", "perform a 3-way merge with the new branch"),
        Opt::new(Id::Conflict, "", "conflict", "conflict style (merge, diff3, or zdiff3)").takes("style"),
        Opt::new(Id::Detach, "d", "detach", "detach HEAD at named commit"),
        Opt::new(Id::Track, "t", "track", "set branch tracking configuration").may_take("(direct|inherit)"),
        Opt::new(Id::Force, "f", "force", "force checkout (throw away local modifications)"),
        Opt::new(Id::Orphan, "", "orphan", "new unborn branch").takes("new-branch"),
        Opt::new(Id::OverwriteIgnore, "", "overwrite-ignore", "update ignored files (default)"),
        Opt::new(
            Id::IgnoreOtherWorktrees,
            "",
            "ignore-other-worktrees",
            "do not check if another worktree is using this branch",
        ),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn apply(options: &mut Options, event: Event<Id>) -> Result<()> {
    let on = !event.negated;
    match event.id {
        Id::Create => {
            options.new_branch = if on {
                Some(event.value.as_deref().map(|value| value.as_bytes().to_vec()).unwrap_or_default())
            } else {
                None
            };
        }
        Id::ForceCreate => {
            options.new_branch_force = if on {
                Some(event.value.as_deref().map(|value| value.as_bytes().to_vec()).unwrap_or_default())
            } else {
                None
            };
        }
        Id::Guess => {
            options.dwim_new_local_branch = on;
            options.guess_given = true;
        }
        Id::DiscardChanges => options.discard_changes = on,
        Id::Quiet => options.quiet = on,
        Id::RecurseSubmodules => {
            options.recurse_submodules = if !on {
                Some(Some(b"false".to_vec()))
            } else {
                Some(event.value.as_deref().map(|value| value.as_bytes().to_vec()))
            };
        }
        Id::Progress => options.show_progress = if on { 1 } else { 0 },
        Id::Merge => options.merge = if on { 1 } else { 0 },
        Id::Conflict => {
            if !on {
                options.conflict_style = -1;
                options.conflict_style_name = None;
            } else {
                let value = event.value.as_deref().map(|value| value.as_bytes()).unwrap_or_default();
                let Some(style) = ConflictStyle::parse(value) else {
                    let mut text = b"unknown conflict style '".to_vec();
                    text.extend_from_slice(value);
                    text.push(b'\'');
                    return Err(Error::Failed { message: text, status: 129 });
                };
                options.conflict_style = match style {
                    ConflictStyle::Merge => 0,
                    ConflictStyle::Diff3 => 1,
                    ConflictStyle::ZealousDiff3 => 2,
                };
                options.conflict_style_name = Some(style);
                if options.merge == 0 {
                    options.merge = -1;
                }
            }
        }
        Id::Detach => options.force_detach = on,
        Id::Track => {
            options.track = Some(if !on {
                Track::Never
            } else {
                match event.value.as_deref().map(|value| value.as_bytes()) {
                    None | Some(b"direct") => Track::Explicit,
                    Some(b"inherit") => Track::Inherit,
                    Some(_) => {
                        return Err(Error::Failed {
                            message: b"option `--track' expects \"direct\" or \"inherit\"".to_vec(),
                            status: 129,
                        });
                    }
                }
            });
        }
        Id::Force => options.force = on,
        Id::Orphan => {
            options.new_orphan_branch = if on {
                Some(event.value.as_deref().map(|value| value.as_bytes().to_vec()).unwrap_or_default())
            } else {
                None
            };
        }
        Id::OverwriteIgnore => options.overwrite_ignore = on,
        Id::IgnoreOtherWorktrees => options.ignore_other_worktrees = on,
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let mut options = Options::checkout();
    options.accept_pathspec = false;
    options.switch_branch_doing_nothing_is_ok = false;
    options.implicit_detach = false;
    options.can_switch_when_in_progress = false;
    options.orphan_from_empty_tree = true;
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    for event in parsed.events {
        apply(&mut options, event)?;
    }
    let repository = context.repository()?;
    let original_directory = context.directory()?.to_owned();
    let index_path = Index::path(&repository, &context.environment, &original_directory);
    let prefix = context.enter_work_tree(&repository)?.as_bytes().to_vec();
    let directory = context.directory()?.to_owned();
    let workspace = Workspace::open(&repository, &context.environment, &directory)?;
    let mut err = io::stderr().lock();
    {
        let mut session = Session {
            workspace: &workspace,
            repository: &repository,
            environment: &context.environment,
            refs: workspace.refs(),
            odb: workspace.odb(),
            index_path: &index_path,
            original_directory: &original_directory,
            prefix: prefix.clone(),
            out: context.out,
            err: &mut err,
        };
        guard(&mut session, &options, &parsed.arguments)?;
    }
    let result = xgit_core::checkout::run(
        &workspace,
        &index_path,
        &original_directory,
        &prefix,
        options,
        &parsed.arguments,
        context.out,
        &mut err,
    );
    let _ = workspace.write_messages(&mut err);
    let _ = err.flush();
    result
}

fn resolve_committish(workspace: &Workspace<'_>, text: &[u8]) -> Result<Option<Oid>> {
    let text = if text.is_empty() { b"HEAD" as &[u8] } else { text };
    let Some(oid) = workspace.resolve_oid(text)? else { return Ok(None) };
    workspace.peel_to_commit(oid, true)
}

fn resolve_mb(workspace: &Workspace<'_>, name: &[u8]) -> Result<Option<Oid>> {
    if let Some(dots) = name.windows(3).position(|window| window == b"...") {
        let left = resolve_committish(workspace, &name[..dots])?;
        let right = resolve_committish(workspace, &name[dots + 3..])?;
        let (Some(left), Some(right)) = (left, right) else { return Ok(None) };
        let mut bases = workspace.names().merge_bases(&left, &right)?;
        if bases.len() != 1 {
            return Ok(None);
        }
        return Ok(bases.pop());
    }
    workspace.resolve_oid(name)
}

fn guard(session: &mut Session<'_, '_>, options: &Options, arguments: &[OsString]) -> Result<()> {
    let branches = usize::from(options.new_branch.is_some())
        + usize::from(options.new_branch_force.is_some())
        + usize::from(options.new_orphan_branch.is_some());
    if branches > 1 {
        return Err(Error::fatal("options '-c', '-C', and '--orphan' cannot be used together"));
    }
    if options.track.is_some() && options.new_branch.is_none() && options.new_branch_force.is_none() && options.new_orphan_branch.is_none() {
        let Some(first) = arguments.first() else {
            return Err(Error::fatal("--track needs a branch name"));
        };
        let mut rest = first.as_bytes();
        if let Some(tail) = rest.strip_prefix(b"refs/") {
            rest = tail;
        }
        if let Some(tail) = rest.strip_prefix(b"remotes/") {
            rest = tail;
        }
        let Some(slash) = rest.iter().position(|&byte| byte == b'/') else {
            return Err(Error::fatal("missing branch name; try -c"));
        };
        if slash + 1 >= rest.len() {
            return Err(Error::fatal("missing branch name; try -c"));
        }
    }
    if !options.implicit_detach
        && !options.force_detach
        && options.new_branch.is_none()
        && options.new_branch_force.is_none()
        && options.new_orphan_branch.is_none()
        && options.track.is_none()
        && arguments.len() == 1
    {
        let raw = arguments[0].as_bytes();
        let arg = if raw == b"-" { b"@{-1}".as_slice() } else { raw };
        let rev = resolve_mb(session.workspace, arg)?;
        if let Some(oid) = rev {
            let mut name = if arg == b"@" { b"HEAD".to_vec() } else { arg.to_vec() };
            let checked = object_name::branch_ref(Some(session.refs), &name)?;
            let expanded = checked.name.strip_prefix(b"refs/heads/").unwrap_or(&checked.name).to_vec();
            if expanded != name {
                name = expanded;
            }
            let exists = xgit_core::refname::check_refname_format(&checked.name, xgit_core::refname::RefNameOptions::default())
                && matches!(session.refs.resolve(&checked.name)?, Resolution::Found { .. });
            if !exists {
                let commit = session.peel_commit(&oid, true)?;
                if commit.is_some() {
                    let names = session.workspace.names().without_id_warnings();
                    let found = names.dwim_ref(&name)?;
                    let mut text = b"a branch is expected, got ".to_vec();
                    if found.len() == 1 {
                        let refname = found[0].0.as_slice();
                        if let Some(rest) = refname.strip_prefix(b"refs/tags/") {
                            text.extend_from_slice(b"tag '");
                            text.extend_from_slice(rest);
                            text.push(b'\'');
                        } else if let Some(rest) = refname.strip_prefix(b"refs/remotes/") {
                            text.extend_from_slice(b"remote branch '");
                            text.extend_from_slice(rest);
                            text.push(b'\'');
                        } else {
                            text.push(b'\'');
                            text.extend_from_slice(refname);
                            text.push(b'\'');
                        }
                    } else {
                        text.extend_from_slice(b"commit '");
                        text.extend_from_slice(&name);
                        text.push(b'\'');
                    }
                    session.advice(
                        Topic::SuggestDetachingHead,
                        b"If you want to detach HEAD at the commit, try again with the --detach option.",
                    );
                    return Err(Error::Fatal(text));
                }
            }
        }
    }
    if !options.can_switch_when_in_progress {
        let index = Index::empty(session.workspace.hash());
        let mut status = Status::new(
            session.repository,
            session.environment,
            session.odb,
            session.refs,
            &session.prefix,
        )?;
        status.get_state(false, &index)?;
        let state = &status.state;
        if state.merge_in_progress {
            return Err(Error::fatal("cannot switch branch while merging\nConsider \"git merge --quit\" or \"git worktree add\"."));
        }
        if state.am_in_progress {
            return Err(Error::fatal("cannot switch branch in the middle of an am session\nConsider \"git am --quit\" or \"git worktree add\"."));
        }
        if state.rebase_interactive_in_progress || state.rebase_in_progress {
            return Err(Error::fatal("cannot switch branch while rebasing\nConsider \"git rebase --quit\" or \"git worktree add\"."));
        }
        if state.cherry_pick_in_progress {
            return Err(Error::fatal("cannot switch branch while cherry-picking\nConsider \"git cherry-pick --quit\" or \"git worktree add\"."));
        }
        if state.revert_in_progress {
            return Err(Error::fatal("cannot switch branch while reverting\nConsider \"git revert --quit\" or \"git worktree add\"."));
        }
        if state.bisect_in_progress {
            session.warning_line(b"you are switching branch while bisecting");
        }
    }
    Ok(())
}
