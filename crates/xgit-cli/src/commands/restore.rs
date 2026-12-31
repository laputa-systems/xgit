//! `git restore`: restore working tree files.
//!
//! Ported from upstream `builtin/checkout.c`.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::checkout::Options;
use xgit_core::convert::Precompose;
use xgit_core::index::Index;
use xgit_core::reffilter::Workspace;
use xgit_core::xmerge::ConflictStyle;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Source,
    Staged,
    Worktree,
    IgnoreUnmerged,
    Overlay,
    Quiet,
    RecurseSubmodules,
    Progress,
    Merge,
    Conflict,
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
    usage: &["git restore [<options>] [--source=<branch>] <file>..."],
    options: &[
        Opt::new(Id::Source, "s", "source", "which tree-ish to checkout from").takes("<tree-ish>"),
        Opt::new(Id::Staged, "S", "staged", "restore the index"),
        Opt::new(Id::Worktree, "W", "worktree", "restore the working tree (default)"),
        Opt::new(Id::IgnoreUnmerged, "", "ignore-unmerged", "ignore unmerged entries"),
        Opt::new(Id::Overlay, "", "overlay", "use overlay mode"),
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
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn apply(options: &mut Options, event: Event<Id>) -> Result<()> {
    let on = !event.negated;
    match event.id {
        Id::Source => {
            options.from_treeish = if on {
                Some(event.value.as_deref().map(|value| value.as_bytes().to_vec()).unwrap_or_default())
            } else {
                None
            };
        }
        Id::Staged => options.checkout_index = i32::from(on),
        Id::Worktree => options.checkout_worktree = i32::from(on),
        Id::IgnoreUnmerged => options.ignore_unmerged = on,
        Id::Overlay => options.overlay_mode = i32::from(on),
        Id::Quiet => options.quiet = on,
        Id::RecurseSubmodules => {
            options.recurse_submodules = if !on {
                Some(Some(b"false".to_vec()))
            } else {
                Some(event.value.as_deref().map(|value| value.as_bytes().to_vec()))
            };
        }
        Id::Progress => options.show_progress = i32::from(on),
        Id::Merge => options.merge = i32::from(on),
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
    let mut options = Options::checkout();
    options.accept_ref = false;
    options.empty_pathspec_ok = false;
    options.overlay_mode = 0;
    options.checkout_index = -1;
    options.checkout_worktree = -2;
    options.ignore_unmerged_opt = "--ignore-unmerged";
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    for event in parsed.events {
        apply(&mut options, event)?;
    }
    let merge = options.merge == 1 || (options.merge == -1 && options.conflict_style >= 0);
    if options.checkout_index > 0 && (!parsed.arguments.is_empty() || options.pathspec_from_file.is_some()) {
        if options.writeout_stage != 0 {
            return Err(Error::fatal("'--ours' or '--theirs' cannot be used with --staged"));
        }
        if merge {
            return Err(Error::fatal("'--merge' or '--conflict' cannot be used with --staged"));
        }
    }
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let original_directory = context.directory()?.to_owned();
    let index_path = Index::path(&repository, &context.environment, &original_directory);
    let prefix = precompose.os_str(&context.enter_work_tree(&repository)?).as_bytes().to_vec();
    let arguments = precompose.arguments(&parsed.arguments);
    options.pathspec_from_file = options.pathspec_from_file.map(|path| precompose.bytes(&path));
    let directory = context.directory()?.to_owned();
    let workspace = Workspace::open(&repository, &context.environment, &directory)?;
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
