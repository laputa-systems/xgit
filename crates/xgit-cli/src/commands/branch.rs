//! `git branch`: create, list, copy, rename, track and delete branches.
//!
//! Behavior follows upstream `builtin/branch.c`.

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::branch::{
    self, BranchColors, DeleteFlags, ListOptions, Settings, Track,
};
use xgit_core::color::ColorBool;
use xgit_core::column::Colopts;
use xgit_core::error::message;
use xgit_core::oid::Oid;
use xgit_core::reffilter::{
    Filter, Workspace, FILTER_REFS_BRANCHES, FILTER_REFS_REMOTES,
};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Step, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    GroupGeneric,
    Verbose,
    Quiet,
    Track,
    SetUpstream,
    SetUpstreamTo,
    UnsetUpstream,
    Color,
    Remotes,
    Contains,
    NoContains,
    With,
    Without,
    Abbrev,
    GroupActions,
    All,
    Delete,
    DeleteForce,
    Move,
    MoveForce,
    Copy,
    CopyForce,
    OmitEmpty,
    List,
    ShowCurrent,
    CreateReflog,
    EditDescription,
    DeleteMerged,
    DryRun,
    Force,
    Merged,
    NoMerged,
    Forked,
    Column,
    Sort,
    PointsAt,
    IgnoreCase,
    RecurseSubmodules,
    Format,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git branch [<options>] [-r | -a] [--merged] [--no-merged] [(--forked <branch>)...]",
        "git branch [<options>] [-f] [--recurse-submodules] <branch-name> [<start-point>]",
        "git branch [<options>] [-l] [<pattern>...]",
        "git branch [<options>] [-r] (-d | -D) <branch-name>...",
        "git branch [<options>] (-m | -M) [<old-branch>] <new-branch>",
        "git branch [<options>] (-c | -C) [<old-branch>] <new-branch>",
        "git branch [<options>] [-r | -a] [--points-at]",
        "git branch [<options>] [-r | -a] [--format]",
        "git branch [<options>] (--delete-merged <pattern>)... [<branch-pattern>...]",
    ],
    options: &[
        Opt::group(Id::GroupGeneric, "Generic options"),
        Opt::new(Id::Verbose, "v", "verbose", "show hash and subject, give twice for upstream branch"),
        Opt::new(Id::Quiet, "q", "quiet", "suppress informational messages"),
        Opt::new(Id::Track, "t", "track", "set branch tracking configuration")
            .may_take("(direct|inherit)"),
        Opt::new(Id::SetUpstream, "", "set-upstream", "do not use").hidden(),
        Opt::new(Id::SetUpstreamTo, "u", "set-upstream-to", "change the upstream info").takes("upstream"),
        Opt::new(Id::UnsetUpstream, "", "unset-upstream", "unset the upstream info"),
        Opt::new(Id::Color, "", "color", "use colored output").may_take("when"),
        Opt::new(Id::Remotes, "r", "remotes", "act on remote-tracking branches").no_negation(),
        Opt::new(Id::Contains, "", "contains", "print only branches that contain the commit")
            .may_take("commit")
            .no_negation(),
        Opt::new(Id::NoContains, "", "no-contains", "print only branches that don't contain the commit")
            .may_take("commit")
            .no_negation(),
        Opt::new(Id::With, "", "with", "print only branches that contain the commit")
            .may_take("commit")
            .hidden()
            .no_negation(),
        Opt::new(Id::Without, "", "without", "print only branches that don't contain the commit")
            .may_take("commit")
            .hidden()
            .no_negation(),
        Opt::new(Id::Abbrev, "", "abbrev", "use <n> digits to display object names").may_take("n"),
        Opt::group(Id::GroupActions, "Specific git-branch actions:"),
        Opt::new(Id::All, "a", "all", "list both remote-tracking and local branches").no_negation(),
        Opt::new(Id::Delete, "d", "delete", "delete fully merged branch"),
        Opt::new(Id::DeleteForce, "D", "", "delete branch (even if not merged)"),
        Opt::new(Id::Move, "m", "move", "move/rename a branch and its reflog"),
        Opt::new(Id::MoveForce, "M", "", "move/rename a branch, even if target exists"),
        Opt::new(Id::OmitEmpty, "", "omit-empty", "do not output a newline after empty formatted refs"),
        Opt::new(Id::Copy, "c", "copy", "copy a branch and its reflog"),
        Opt::new(Id::CopyForce, "C", "", "copy a branch, even if target exists"),
        Opt::new(Id::List, "l", "list", "list branch names"),
        Opt::new(Id::ShowCurrent, "", "show-current", "show current branch name"),
        Opt::new(Id::CreateReflog, "", "create-reflog", "create the branch's reflog"),
        Opt::new(Id::EditDescription, "", "edit-description", "edit the description for the branch"),
        Opt::new(
            Id::DeleteMerged,
            "",
            "delete-merged",
            "delete merged branches whose upstream matches <pattern> (repeatable)",
        )
        .takes("pattern")
        .no_negation(),
        Opt::new(Id::DryRun, "", "dry-run", "with --delete-merged, only print which branches would be deleted"),
        Opt::new(Id::Force, "f", "force", "force creation, move/rename, deletion"),
        Opt::new(Id::Merged, "", "merged", "print only branches that are merged")
            .may_take("commit")
            .no_negation(),
        Opt::new(Id::NoMerged, "", "no-merged", "print only branches that are not merged")
            .may_take("commit")
            .no_negation(),
        Opt::new(
            Id::Forked,
            "",
            "forked",
            "print only branches whose upstream matches <branch> (repeatable)",
        )
        .takes("branch")
        .no_negation(),
        Opt::new(Id::Column, "", "column", "list branches in columns").may_take("style"),
        Opt::new(Id::Sort, "", "sort", "field name to sort on").takes("key"),
        Opt::new(Id::PointsAt, "", "points-at", "print only branches of the object").takes("object"),
        Opt::new(Id::IgnoreCase, "i", "ignore-case", "sorting and filtering are case insensitive"),
        Opt::new(Id::RecurseSubmodules, "", "recurse-submodules", "recurse through submodules"),
        Opt::new(Id::Format, "", "format", "format to use for the output").takes("format"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn color_event(event: &Event<Id>) -> Result<ColorBool> {
    if let Some(value) = &event.value {
        return ColorBool::from_name(value.as_bytes()).ok_or_else(|| Error::Failed {
            message: message([&"option `color' expects \"always\", \"auto\", or \"never\"" as _]),
            status: 129,
        });
    }
    Ok(if event.negated { ColorBool::Never } else { ColorBool::Always })
}

fn abbrev_value(value: &[u8]) -> Result<i32> {
    let bad = || Error::Failed {
        message: message([&"option `abbrev' expects a numerical value" as _]),
        status: 129,
    };
    if value.is_empty() {
        return Err(bad());
    }
    let text = std::str::from_utf8(value).map_err(|_| bad())?;
    let trimmed = text.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    if trimmed.is_empty() {
        return Err(bad());
    }
    let parsed: i64 = trimmed.parse().map_err(|_| bad())?;
    let mut v = i32::try_from(parsed).map_err(|_| bad())?;
    if v != 0 && v < 4 {
        v = 4;
    }
    Ok(v)
}

enum ObjectUse {
    Commit { label: &'static str, merged: bool },
    PointsAt,
}

fn object_option(workspace: &Workspace<'_>, arg: &[u8], usage: ObjectUse) -> Result<Oid> {
    let hash = workspace.repository.format.hash;
    let parsed = workspace.resolve_oid(arg)?;
    let oid = match parsed {
        Some(oid) => oid,
        None => {
            let hex = arg.len() == hash.hex_len() && arg.iter().all(u8::is_ascii_hexdigit);
            if hex && let Some(oid) = Oid::from_hex(hash, arg) {
                oid
            } else {
                return Err(match usage {
                    ObjectUse::PointsAt => Error::Failed {
                        message: message([&"malformed object name '" as _, &arg as _, &"'" as _]),
                        status: 129,
                    },
                    ObjectUse::Commit { merged: true, .. } => {
                        Error::Fatal(message([&"malformed object name " as _, &arg as _]))
                    }
                    ObjectUse::Commit { merged: false, .. } => Error::Failed {
                        message: message([&"malformed object name " as _, &arg as _]),
                        status: 129,
                    },
                });
            }
        }
    };
    match usage {
        ObjectUse::PointsAt => Ok(oid),
        ObjectUse::Commit { label, merged } => {
            if let Some(commit) = workspace.peel_to_commit(oid, true)? {
                return Ok(commit);
            }
            if merged {
                Err(Error::Failed {
                    message: message([&"option `" as _, &label as _, &"' must point to a commit" as _]),
                    status: 129,
                })
            } else {
                Err(Error::Failed {
                    message: message([&"no such commit " as _, &arg as _]),
                    status: 129,
                })
            }
        }
    }
}

struct State {
    verbose: i32,
    quiet: i32,
    track: Track,
    set_upstream_to: Option<Vec<u8>>,
    unset_upstream: bool,
    color: Option<ColorBool>,
    kind: u32,
    abbrev: Option<i32>,
    filter: Filter,
    delete: u8,
    rename: u8,
    copy: u8,
    omit_empty: bool,
    list: bool,
    show_current: bool,
    reflog: bool,
    edit_description: bool,
    delete_merged: Vec<Vec<u8>>,
    dry_run: bool,
    force: bool,
    column: Colopts,
    column_option: bool,
    sort_options: Vec<Vec<u8>>,
    ignore_case: bool,
    recurse_submodules: bool,
    format: Option<Vec<u8>>,
    arguments: Vec<Vec<u8>>,
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1 && (arguments[0] == "-h" || arguments[0] == "--help-all") {
        SYNTAX.parse(&context.environment, arguments)?;
    }
    let repository = context.repository()?;
    let settings = Settings::load(&repository.config)?;
    let head = branch::resolve_head(&repository, &xgit_core::refs::Refs::open(&repository)?)?;
    let directory = context.directory()?.to_path_buf();
    let workspace = Workspace::open(&repository, &context.environment, &directory)?;
    let column = Colopts::from_config(&repository.config, Some(b"branch"))?;
    let mut sort_options = settings.sort_options.clone();
    if sort_options.is_empty() {
        sort_options.push(b"refname".to_vec());
    }
    let mut state = State {
        verbose: 0,
        quiet: 0,
        track: settings.track,
        set_upstream_to: None,
        unset_upstream: false,
        color: None,
        kind: FILTER_REFS_BRANCHES,
        abbrev: None,
        filter: Filter::new(),
        delete: 0,
        rename: 0,
        copy: 0,
        omit_empty: false,
        list: false,
        show_current: false,
        reflog: false,
        edit_description: false,
        delete_merged: Vec::new(),
        dry_run: false,
        force: false,
        column,
        column_option: false,
        sort_options,
        ignore_case: false,
        recurse_submodules: false,
        format: None,
        arguments: Vec::new(),
    };
    let mut steps = SYNTAX.steps(&context.environment, arguments)?;
    while let Some(step) = steps.step()? {
        match step {
            Step::Argument(word) => state.arguments.push(word.as_bytes().to_vec()),
            Step::Option(event) => {
                let lastarg = |steps: &mut crate::options::Steps<'_, Id>, event: &Event<Id>| -> Vec<u8> {
                    if let Some(value) = &event.value {
                        value.as_bytes().to_vec()
                    } else if steps.rest().is_empty() {
                        b"HEAD".to_vec()
                    } else {
                        steps.take(1)[0].as_bytes().to_vec()
                    }
                };
                match event.id {
                    Id::GroupGeneric | Id::GroupActions => {}
                    Id::Verbose => {
                        if event.negated {
                            state.verbose = 0;
                        } else {
                            state.verbose += 1;
                        }
                    }
                    Id::Quiet => {
                        if event.negated {
                            state.quiet = 0;
                        } else {
                            state.quiet += 1;
                        }
                    }
                    Id::Track => {
                        if event.negated {
                            state.track = Track::Never;
                        } else {
                            let value = event.value.as_deref().map(|v| v.as_bytes());
                            state.track = match value {
                                None | Some(b"direct") => Track::Explicit,
                                Some(b"inherit") => Track::Inherit,
                                Some(_) => {
                                    return Err(Error::Failed {
                                        message: message([
                                            &"option `--track' expects \"direct\" or \"inherit\"" as _,
                                        ]),
                                        status: 129,
                                    });
                                }
                            };
                        }
                    }
                    Id::SetUpstream => {
                        if !event.negated {
                            state.track = Track::Override;
                        }
                    }
                    Id::SetUpstreamTo => {
                        state.set_upstream_to = if event.negated {
                            None
                        } else {
                            event.value.as_ref().map(|v| v.as_bytes().to_vec())
                        };
                    }
                    Id::UnsetUpstream => state.unset_upstream = !event.negated,
                    Id::Color => state.color = Some(color_event(&event)?),
                    Id::Remotes => state.kind = FILTER_REFS_REMOTES,
                    Id::All => state.kind = FILTER_REFS_REMOTES | FILTER_REFS_BRANCHES,
                    Id::Contains | Id::With => {
                        let value = lastarg(&mut steps, &event);
                        let oid = object_option(
                            &workspace,
                            &value,
                            ObjectUse::Commit { label: "contains", merged: false },
                        )?;
                        state.filter.with_commit.push(oid);
                    }
                    Id::NoContains | Id::Without => {
                        let value = lastarg(&mut steps, &event);
                        let label = if event.id == Id::NoContains { "no-contains" } else { "without" };
                        let oid = object_option(
                            &workspace,
                            &value,
                            ObjectUse::Commit { label, merged: false },
                        )?;
                        state.filter.no_commit.push(oid);
                    }
                    Id::Merged | Id::NoMerged => {
                        let value = lastarg(&mut steps, &event);
                        let label = if event.id == Id::Merged { "merged" } else { "no-merged" };
                        let oid = object_option(
                            &workspace,
                            &value,
                            ObjectUse::Commit { label, merged: true },
                        )?;
                        if event.id == Id::Merged {
                            state.filter.reachable_from.push(oid);
                        } else {
                            state.filter.unreachable_from.push(oid);
                        }
                    }
                    Id::Abbrev => {
                        if event.negated {
                            state.abbrev = Some(0);
                        } else {
                            state.abbrev = Some(match &event.value {
                                None => settings.default_abbrev,
                                Some(value) => abbrev_value(value.as_bytes())?,
                            });
                        }
                    }
                    Id::Delete => {
                        if event.negated {
                            state.delete &= !1;
                        } else {
                            state.delete |= 1;
                        }
                    }
                    Id::DeleteForce => state.delete |= 2,
                    Id::Move => {
                        if event.negated {
                            state.rename &= !1;
                        } else {
                            state.rename |= 1;
                        }
                    }
                    Id::MoveForce => state.rename |= 2,
                    Id::Copy => {
                        if event.negated {
                            state.copy &= !1;
                        } else {
                            state.copy |= 1;
                        }
                    }
                    Id::CopyForce => state.copy |= 2,
                    Id::OmitEmpty => state.omit_empty = !event.negated,
                    Id::List => state.list = !event.negated,
                    Id::ShowCurrent => state.show_current = !event.negated,
                    Id::CreateReflog => state.reflog = !event.negated,
                    Id::EditDescription => state.edit_description = !event.negated,
                    Id::DeleteMerged => {
                        if let Some(value) = &event.value {
                            state.delete_merged.push(value.as_bytes().to_vec());
                        }
                    }
                    Id::DryRun => state.dry_run = !event.negated,
                    Id::Force => state.force = !event.negated,
                    Id::Forked => {
                        let arg = event.value.as_deref().map(|v| v.as_bytes()).unwrap_or_default();
                        match branch::forked_pattern(&workspace, arg)? {
                            Some(pattern) => state.filter.forked.push(pattern),
                            None => {
                                return Err(Error::Fatal(message([
                                    &"'" as _,
                                    &arg as _,
                                    &"' is not a valid branch or pattern" as _,
                                ])));
                            }
                        }
                    }
                    Id::Column => {
                        state.column_option = true;
                        state.column.parseopt(
                            event.value.as_ref().map(|v| v.as_bytes()),
                            event.negated,
                        )?;
                    }
                    Id::Sort => {
                        if event.negated {
                            state.sort_options.clear();
                        } else if let Some(value) = &event.value {
                            state.sort_options.push(value.as_bytes().to_vec());
                        }
                    }
                    Id::PointsAt => {
                        if event.negated {
                            state.filter.points_at.clear();
                        } else if let Some(value) = &event.value {
                            let oid = object_option(&workspace, value.as_bytes(), ObjectUse::PointsAt)?;
                            state.filter.points_at.push(oid);
                        }
                    }
                    Id::IgnoreCase => state.ignore_case = !event.negated,
                    Id::RecurseSubmodules => state.recurse_submodules = !event.negated,
                    Id::Format => {
                        state.format = if event.negated {
                            None
                        } else {
                            event.value.as_ref().map(|v| v.as_bytes().to_vec())
                        };
                    }
                }
            }
        }
    }
    let environment = &context.environment;
    let out = &mut *context.out;
    execute(&workspace, environment, out, &settings, &settings_colors(&settings), head, state)
}

fn settings_colors(settings: &Settings) -> BranchColors {
    settings.colors.clone()
}

fn execute(
    workspace: &Workspace<'_>,
    environment: &xgit_core::environment::Environment,
    out: &mut dyn Write,
    settings: &Settings,
    colors: &BranchColors,
    head: branch::Head,
    mut state: State,
) -> Result<u8> {
    let command_action = state.delete != 0
        || state.rename != 0
        || state.copy != 0
        || state.edit_description
        || state.set_upstream_to.is_some()
        || state.show_current
        || state.unset_upstream
        || !state.delete_merged.is_empty();
    if !command_action && state.arguments.is_empty() {
        state.list = true;
    }
    if !state.filter.with_commit.is_empty()
        || !state.filter.no_commit.is_empty()
        || !state.filter.reachable_from.is_empty()
        || !state.filter.unreachable_from.is_empty()
        || !state.filter.points_at.is_empty()
        || !state.filter.forked.is_empty()
    {
        state.list = true;
    }
    let noncreate = usize::from(state.delete != 0)
        + usize::from(state.rename != 0)
        + usize::from(state.copy != 0)
        + usize::from(state.set_upstream_to.is_some())
        + usize::from(state.show_current)
        + usize::from(state.list)
        + usize::from(state.edit_description)
        + usize::from(state.unset_upstream)
        + usize::from(!state.delete_merged.is_empty());
    if noncreate > 1 {
        return Err(SYNTAX.misuse(None));
    }
    if state.dry_run && state.delete_merged.is_empty() {
        return Err(Error::fatal("--dry-run requires --delete-merged"));
    }
    if state.recurse_submodules {
        if !settings.propagate_branches {
            return Err(Error::fatal(
                "branch with --recurse-submodules can only be used if submodule.propagateBranches is enabled",
            ));
        }
        if noncreate > 0 {
            return Err(Error::fatal("--recurse-submodules can only be used to create branches"));
        }
    }
    let recurse = (settings.recurse_submodules || state.recurse_submodules) && settings.propagate_branches;
    let abbrev = state.abbrev.unwrap_or(settings.default_abbrev);
    state.filter.ignore_case = state.ignore_case;
    state.column.finalize(environment, None)?;
    if state.verbose != 0 {
        if state.column_option && state.column.active() {
            return Err(Error::fatal("options '--column' and '--verbose' cannot be used together"));
        }
        state.column.set_raw(0);
    }
    if state.force {
        state.delete *= 2;
        state.rename *= 2;
        state.copy *= 2;
    }
    let mut stderr = io::stderr().lock();
    let result = (|| -> Result<u8> {
        if state.delete != 0 {
            if state.arguments.is_empty() {
                return Err(Error::fatal("branch name required"));
            }
            let flags = DeleteFlags {
                force: state.delete > 1,
                quiet: state.quiet > 0,
                ..DeleteFlags::default()
            };
            return branch::delete_branches(
                workspace,
                &state.arguments,
                state.kind,
                flags,
                out,
                &mut stderr,
            );
        }
        if !state.delete_merged.is_empty() {
            let flags = DeleteFlags {
                quiet: state.quiet > 0,
                dry_run: state.dry_run,
                ..DeleteFlags::default()
            };
            return branch::delete_merged_branches(
                workspace,
                &state.delete_merged,
                &state.arguments,
                flags,
                out,
                &mut stderr,
            );
        }
        if state.show_current {
            return branch::show_current(workspace, out);
        }
        if state.list {
            let options = ListOptions {
                kind: state.kind,
                detached: head.detached,
                verbose: state.verbose,
                abbrev,
                ignore_case: state.ignore_case,
                patterns: state.arguments.clone(),
                format: state.format.clone(),
                sort_options: state.sort_options.clone(),
                omit_empty: state.omit_empty,
                color: state.color.or(settings.color).unwrap_or(settings.color_ui),
                colors: colors.clone(),
                filter: state.filter.clone(),
                column: state.column,
            };
            branch::list(workspace, &options, out)?;
            return Ok(0);
        }
        if state.edit_description {
            let branch_name = if state.arguments.is_empty() {
                if head.detached {
                    return Err(Error::fatal("cannot give description to detached HEAD"));
                }
                head.short.clone()
            } else if state.arguments.len() == 1 {
                branch::branch_short_name(workspace.refs(), &state.arguments[0])?
            } else {
                return Err(Error::fatal("cannot edit description of more than one branch"));
            };
            let full = [b"refs/heads/".as_slice(), &branch_name].concat();
            let exists = matches!(
                workspace.refs().resolve(&full)?,
                xgit_core::refs::Resolution::Found { .. }
            );
            if !exists {
                let checked = branch::checked_out_path(workspace, &full)?.is_some();
                if state.arguments.is_empty() || checked {
                    return Err(Error::Failed {
                        message: message([&"no commit on branch '" as _, &branch_name as _, &"' yet" as _]),
                        status: 1,
                    });
                }
                return Err(Error::Failed {
                    message: message([&"no branch named '" as _, &branch_name as _, &"'" as _]),
                    status: 1,
                });
            }
            let status = branch::edit_branch_description(
                workspace,
                &branch_name,
                out,
                &mut stderr,
            )?;
            return Ok(if status == 0 { 0 } else { 1 });
        }
        if state.copy != 0 || state.rename != 0 {
            let copy = state.copy != 0;
            if state.arguments.is_empty() {
                return Err(Error::fatal("branch name required"));
            }
            if state.arguments.len() == 1 && head.detached {
                return Err(Error::fatal(if copy {
                    "cannot copy the current branch while not on any"
                } else {
                    "cannot rename the current branch while not on any"
                }));
            }
            let force = state.copy > 1 || state.rename > 1;
            if state.arguments.len() == 1 {
                branch::copy_or_rename_branch(
                    workspace,
                    &head.short,
                    &state.arguments[0],
                    copy,
                    force,
                    &mut stderr,
                )?;
            } else if state.arguments.len() == 2 {
                branch::copy_or_rename_branch(
                    workspace,
                    &state.arguments[0],
                    &state.arguments[1],
                    copy,
                    force,
                    &mut stderr,
                )?;
            } else {
                return Err(Error::fatal(if copy {
                    "too many branches for a copy operation"
                } else {
                    "too many arguments for a rename operation"
                }));
            }
            return Ok(0);
        }
        if let Some(new_upstream) = &state.set_upstream_to {
            return branch::set_upstream(
                workspace,
                &state.arguments,
                new_upstream,
                state.quiet > 0,
                settings.auto_rebase,
                out,
                &mut stderr,
            );
        }
        if state.unset_upstream {
            return branch::unset_upstream(workspace, &state.arguments, &mut stderr);
        }
        if noncreate == 0 && !state.arguments.is_empty() && state.arguments.len() <= 2 {
            let branch_name = &state.arguments[0];
            let start_name = if state.arguments.len() == 2 {
                state.arguments[1].clone()
            } else {
                head.short.clone()
            };
            if state.kind != FILTER_REFS_BRANCHES {
                return Err(Error::fatal(
                    "the -a, and -r, options to 'git branch' do not take a branch name.\nDid you mean to use: -a|-r --list <pattern>?",
                ));
            }
            if state.track == Track::Override {
                return Err(Error::fatal(
                    "the '--set-upstream' option is no longer supported. Please use '--track' or '--set-upstream-to' instead",
                ));
            }
            if recurse {
                return branch::create_branches_recursively(
                    workspace,
                    branch_name,
                    &start_name,
                    None,
                    state.force,
                    state.reflog,
                    state.quiet > 0,
                    state.track,
                    settings.auto_rebase,
                    false,
                    out,
                    &mut stderr,
                );
            }
            return branch::create_branch(
                workspace,
                branch_name,
                &start_name,
                state.force,
                state.reflog,
                state.quiet > 0,
                state.track,
                settings.auto_rebase,
                false,
                out,
                &mut stderr,
            );
        }
        Err(SYNTAX.misuse(None))
    })();
    if result.is_ok() {
        let _ = workspace.write_messages(&mut stderr);
    }
    result
}
