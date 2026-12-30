//! `git checkout`: switch branches and restore paths.
//!
//! Ported from upstream `builtin/checkout.c`.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use xgit_core::branch::Track;
use xgit_core::checkout::Options;
use xgit_core::convert::Precompose;
use xgit_core::index::Index;
use xgit_core::reffilter::Workspace;
use xgit_core::repository::Repository;
use xgit_core::xmerge::ConflictStyle;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    NewBranch,
    NewBranchForce,
    NewBranchLog,
    Guess,
    Overlay,
    AutoAdvance,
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
    Ours,
    Theirs,
    Patch,
    Unified,
    InterHunkContext,
    IgnoreSkipWorktree,
    PathspecFromFile,
    PathspecFileNul,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git checkout [<options>] <branch>",
        "git checkout [<options>] [<branch>] -- <file>...",
    ],
    options: &[
        Opt::new(Id::NewBranch, "b", "", "create and checkout a new branch").takes("branch"),
        Opt::new(Id::NewBranchForce, "B", "", "create/reset and checkout a branch").takes("branch"),
        Opt::new(Id::NewBranchLog, "l", "", "create reflog for new branch"),
        Opt::new(Id::Guess, "", "guess", "second guess 'git checkout <no-such-branch>' (default)"),
        Opt::new(Id::Overlay, "", "overlay", "use overlay mode (default)"),
        Opt::new(
            Id::AutoAdvance,
            "",
            "auto-advance",
            "auto advance to the next file when selecting hunks interactively",
        ),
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
        Opt::new(Id::Ours, "2", "ours", "checkout our version for unmerged files").no_negation(),
        Opt::new(Id::Theirs, "3", "theirs", "checkout their version for unmerged files").no_negation(),
        Opt::new(Id::Patch, "p", "patch", "select hunks interactively"),
        Opt::new(Id::Unified, "U", "unified", "generate diffs with <n> lines context")
            .takes("n")
            .no_negation(),
        Opt::new(
            Id::InterHunkContext,
            "",
            "inter-hunk-context",
            "show context between diff hunks up to the specified number of lines",
        )
        .takes("n")
        .no_negation(),
        Opt::new(
            Id::IgnoreSkipWorktree,
            "",
            "ignore-skip-worktree-bits",
            "do not limit pathspecs to sparse entries only",
        ),
        Opt::new(Id::PathspecFromFile, "", "pathspec-from-file", "read pathspec from file").takes("file"),
        Opt::new(
            Id::PathspecFileNul,
            "",
            "pathspec-file-nul",
            "with --pathspec-from-file, pathspec elements are separated with NUL character",
        ),
    ],
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: false },
};

fn apply(options: &mut Options, event: Event<Id>) -> Result<()> {
    let on = !event.negated;
    match event.id {
        Id::NewBranch => {
            options.new_branch = if on {
                Some(event.value.as_deref().map(|value| value.as_bytes().to_vec()).unwrap_or_default())
            } else {
                None
            };
        }
        Id::NewBranchForce => {
            options.new_branch_force = if on {
                Some(event.value.as_deref().map(|value| value.as_bytes().to_vec()).unwrap_or_default())
            } else {
                None
            };
        }
        Id::NewBranchLog => options.new_branch_log = on,
        Id::Guess => {
            options.dwim_new_local_branch = on;
            options.guess_given = true;
        }
        Id::Overlay => options.overlay_mode = if on { 1 } else { 0 },
        Id::AutoAdvance => options.auto_advance = on,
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
        Id::Ours => options.writeout_stage = 2,
        Id::Theirs => options.writeout_stage = 3,
        Id::Patch => options.patch_mode = on,
        Id::Unified => {
            options.patch_context = crate::options::small_integer("option `unified'", event.value.as_deref())?;
        }
        Id::InterHunkContext => {
            options.patch_interhunk_context =
                crate::options::small_integer("option `inter-hunk-context'", event.value.as_deref())?;
        }
        Id::IgnoreSkipWorktree => options.ignore_skipworktree = on,
        Id::PathspecFromFile => {
            options.pathspec_from_file = if on {
                Some(event.value.as_deref().map(|value| value.as_bytes().to_vec()).unwrap_or_default())
            } else {
                None
            };
        }
        Id::PathspecFileNul => options.pathspec_file_nul = on,
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let invocation = prepare_invocation(context, arguments)?;
    execute_invocation(context, invocation)
}

struct Invocation {
    options: Options,
    arguments: Vec<OsString>,
    repository: Repository,
    index_path: PathBuf,
    original_directory: PathBuf,
    prefix: Vec<u8>,
    directory: PathBuf,
}

fn prepare_invocation(context: &mut Context<'_>, arguments: &[OsString]) -> Result<Box<Invocation>> {
    let mut options = Options::checkout();
    if arguments.len() == 2 && arguments[0] == "-b" {
        options.switch_branch_doing_nothing_is_ok = false;
        options.only_merge_on_switching_branches = true;
    }
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    for event in parsed.events {
        apply(&mut options, event)?;
    }
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let original_directory = context.directory()?.to_owned();
    let index_path = Index::path(&repository, &context.environment, &original_directory);
    let prefix = precompose.os_str(&context.enter_work_tree(&repository)?).as_bytes().to_vec();
    let arguments = precompose.arguments(&parsed.arguments);
    options.pathspec_from_file = options.pathspec_from_file.map(|path| precompose.bytes(&path));
    let directory = context.directory()?.to_owned();
    Ok(Box::new(Invocation {
        options,
        arguments,
        repository,
        index_path,
        original_directory,
        prefix,
        directory,
    }))
}

fn execute_invocation(context: &mut Context<'_>, invocation: Box<Invocation>) -> Result<u8> {
    let Invocation { options, arguments, repository, index_path, original_directory, prefix, directory } =
        *invocation;
    let workspace = open_workspace(&repository, &context.environment, &directory)?;
    let mut err = io::stderr().lock();
    let result = xgit_core::checkout::run(
        &workspace,
        &index_path,
        &original_directory,
        &prefix,
        options,
        &arguments,
        context.out,
        &mut err,
    );
    let _ = workspace.write_messages(&mut err);
    let _ = err.flush();
    result
}

fn open_workspace<'a>(
    repository: &'a Repository,
    environment: &'a xgit_core::environment::Environment,
    directory: &'a Path,
) -> Result<Box<Workspace<'a>>> {
    Ok(Box::new(Workspace::open(repository, environment, directory)?))
}
