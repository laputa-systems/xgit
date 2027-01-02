//! `git status`: show the working tree status. Ported from upstream `builtin/commit.c`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::convert::Precompose;
use xgit_core::diff::{self, Options as DiffOptions};
use xgit_core::index::{FullIndex, Index, RefreshOptions, Worktree, WritePolicy};
use xgit_core::lockfile::Lock;
use xgit_core::odb::Odb;
use xgit_core::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::refs::Refs;
use xgit_core::wt_status::{Format, Status};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Verbose,
    Short,
    Branch,
    ShowStash,
    AheadBehind,
    Porcelain,
    Long,
    Null,
    UntrackedFiles,
    Ignored,
    IgnoreSubmodules,
    Column,
    NoRenames,
    FindRenames,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git status [<options>] [--] [<pathspec>...]"],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "be verbose"),
        Opt::new(Id::Short, "s", "short", "show status concisely"),
        Opt::new(Id::Branch, "b", "branch", "show branch information"),
        Opt::new(Id::ShowStash, "", "show-stash", "show stash information"),
        Opt::new(Id::AheadBehind, "", "ahead-behind", "compute full ahead/behind values"),
        Opt::new(Id::Porcelain, "", "porcelain", "machine-readable output").may_take("version"),
        Opt::new(Id::Long, "", "long", "show status in long format (default)"),
        Opt::new(Id::Null, "z", "null", "terminate entries with NUL"),
        Opt::new(Id::UntrackedFiles, "u", "untracked-files", "show untracked files, optional modes: all, normal, no. (Default: all)")
            .may_take("mode"),
        Opt::new(Id::Ignored, "", "ignored", "show ignored files, optional modes: traditional, matching, no. (Default: traditional)")
            .may_take("mode"),
        Opt::new(Id::IgnoreSubmodules, "", "ignore-submodules", "ignore changes to submodules, optional when: all, dirty, untracked. (Default: all)")
            .may_take("when"),
        Opt::new(Id::Column, "", "column", "list untracked files in columns").may_take("style"),
        Opt::new(Id::NoRenames, "", "no-renames", "do not detect renames"),
        Opt::new(Id::FindRenames, "M", "find-renames", "detect renames, optionally set similarity index")
            .may_take("n")
            .no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Default)]
struct Cli {
    verbose: Option<usize>,
    branch: Option<bool>,
    show_stash: Option<bool>,
    ahead_behind: Option<bool>,
    format: Option<Format>,
    null: bool,
    untracked_files: Option<Vec<u8>>,
    ignored: Option<Vec<u8>>,
    ignore_submodules: Option<Vec<u8>>,
    no_renames: Option<bool>,
    rename_score: Option<i32>,
    rename_requested: bool,
}

fn parse_score(text: &[u8]) -> Result<i32> {
    let mut options = DiffOptions::new();
    diff::options::parse_long(&mut options, b"find-renames", Some(text), None)?;
    Ok(options.rename_score)
}

fn fold(cli: &mut Cli, event: &Event<Id>, colopts: &mut xgit_core::column::Colopts) -> Result<()> {
    match event.id {
        Id::Verbose => {
            let count = cli.verbose.unwrap_or(0);
            cli.verbose = Some(if event.negated { 0 } else { count + 1 });
        }
        Id::Short => cli.format = Some(if event.negated { Format::None } else { Format::Short }),
        Id::Branch => cli.branch = Some(!event.negated),
        Id::ShowStash => cli.show_stash = Some(!event.negated),
        Id::AheadBehind => cli.ahead_behind = Some(!event.negated),
        Id::Porcelain => {
            if event.negated {
                cli.format = Some(Format::None);
            } else {
                writer(&event.value, &mut cli.format)?;
            }
        }
        Id::Long => {
            if event.negated {
                cli.format = Some(Format::None);
            } else {
                cli.format = Some(Format::Long);
            }
        }
        Id::Null => cli.null = !event.negated,
        Id::UntrackedFiles => {
            if event.negated {
                cli.untracked_files = Some(b"no".to_vec());
            } else {
                cli.untracked_files = Some(
                    event
                        .value
                        .as_deref()
                        .map(|value| value.as_bytes().to_vec())
                        .unwrap_or_else(|| b"all".to_vec()),
                );
            }
        }
        Id::Ignored => {
            if event.negated {
                cli.ignored = Some(b"no".to_vec());
            } else {
                cli.ignored = Some(
                    event
                        .value
                        .as_deref()
                        .map(|value| value.as_bytes().to_vec())
                        .unwrap_or_else(|| b"traditional".to_vec()),
                );
            }
        }
        Id::IgnoreSubmodules => {
            if event.negated {
                cli.ignore_submodules = Some(b"all".to_vec());
            } else {
                cli.ignore_submodules = Some(
                    event
                        .value
                        .as_deref()
                        .map(|value| value.as_bytes().to_vec())
                        .unwrap_or_else(|| b"all".to_vec()),
                );
            }
        }
        Id::Column => {
            let value = event.value.as_deref().map(|value| value.as_bytes());
            colopts.parseopt(value, event.negated)?;
        }
        Id::NoRenames => cli.no_renames = Some(!event.negated),
        Id::FindRenames => {
            cli.rename_requested = true;
            if let Some(value) = &event.value {
                let mut text = value.as_bytes();
                if text.first() == Some(&b'=') {
                    text = &text[1..];
                }
                cli.rename_score = Some(parse_score(text)?);
            }
        }
    }
    Ok(())
}

fn writer(value: &Option<OsString>, format: &mut Option<Format>) -> Result<()> {
    match value.as_deref().map(|value| value.as_bytes()) {
        None => *format = Some(Format::Porcelain),
        Some(b"v1") | Some(b"1") => *format = Some(Format::Porcelain),
        Some(b"v2") | Some(b"2") => *format = Some(Format::PorcelainV2),
        Some(other) => {
            return Err(Error::Fatal(xgit_core::error::message([
                &"unsupported porcelain version '" as _,
                &other as _,
                &"'" as _,
            ])));
        }
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let prefix = context.enter_work_tree(&repository)?;
    let prefix_bytes = precompose.bytes(prefix.as_bytes());
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    // Status parses the HEAD commit; upstream `parse_commit` loads the deprecated graft file
    // then, printing its advice.
    if matches!(refs.resolve(b"HEAD")?, xgit_core::refs::Resolution::Found { .. }) {
        xgit_core::revwalk::prepare_commit_graft(&repository, &context.environment, &odb, &directory)?;
    }
    let result = execute(context, &repository, &refs, &odb, &parsed, &prefix_bytes);
    let _ = odb.notices().write_to(&mut std::io::stderr().lock());
    result
}

fn execute(
    context: &mut Context<'_>,
    repository: &xgit_core::repository::Repository,
    refs: &Refs,
    odb: &Odb,
    parsed: &crate::options::Parsed<Id>,
    prefix: &[u8],
) -> Result<u8> {
    let mut status = Status::new(repository, &context.environment, odb, refs, prefix)?;
    let mut cli = Cli::default();
    let mut colopts = status.colopts;
    for event in &parsed.events {
        fold(&mut cli, event, &mut colopts)?;
    }
    status.colopts = colopts;
    status.colopts.finalize(&context.environment, None)?;
    if let Some(verbose) = cli.verbose {
        status.verbose = verbose;
    }
    if let Some(format) = cli.format {
        status.status_format = format;
    }
    if let Some(branch) = cli.branch {
        status.show_branch = branch;
        status.show_branch_explicit = true;
    }
    if let Some(show_stash) = cli.show_stash {
        status.show_stash = show_stash;
    }
    if let Some(ahead) = cli.ahead_behind {
        status.ahead_behind_flags = if ahead {
            xgit_core::wt_status::AheadBehind::Full
        } else {
            xgit_core::wt_status::AheadBehind::Quick
        };
    }
    status.null_termination = cli.null;
    if let Some(value) = &cli.ignore_submodules {
        status.ignore_submodule_arg = Some(value.clone());
    }
    status.handle_untracked_files_arg(cli.untracked_files.as_deref())?;
    status.handle_ignored_arg(cli.ignored.as_deref())?;
    if let Some(value) = cli.ignore_submodules.as_deref() {
        // Validate early, as upstream does before collecting.
        xgit_core::wt_status::validate_ignore_submodules(value)?;
    }
    status.finalize_config();
    if status.show_ignored_mode == xgit_core::wt_status::ShowIgnored::Matching
        && status.show_untracked_files == xgit_core::wt_status::ShowUntracked::No
    {
        return Err(Error::fatal("Unsupported combination of ignored and untracked-files arguments"));
    }
    if let Some(no_renames) = cli.no_renames {
        status.detect_rename = if no_renames { 0 } else { 1 };
    }
    if cli.rename_requested || cli.rename_score.is_some() {
        if status.detect_rename < 1 {
            status.detect_rename = 1;
        }
        if let Some(score) = cli.rename_score {
            status.rename_score = score;
        }
    }
    let globals = Global::from_environment(&context.environment)?;
    let precompose = Precompose::from_config(&repository.config)?;
    let precomposed_arguments: Vec<Vec<u8>> = parsed
        .arguments
        .iter()
        .map(|argument| precompose.bytes(argument.as_bytes()))
        .collect();
    let byte_arguments: Vec<&[u8]> = precomposed_arguments.iter().map(Vec::as_slice).collect();
    let prefix_option = if prefix.is_empty() { None } else { Some(prefix) };
    let work_tree = repository.work_tree.as_deref().map(|path| precompose.path(path));
    let parse_options = ParseOptions {
        flags: ParseFlags { prefer_full: true, ..ParseFlags::default() },
        globals,
        prefix: prefix_option,
        work_tree: work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    status.pathspec = Pathspec::parse_with_attrs(&parse_options, Magic::NONE, &byte_arguments)?;
    if !status.relative_paths || matches!(status.status_format, Format::Porcelain | Format::PorcelainV2) {
        status.prefix = None;
    }
    let index_path = Index::path(repository, &context.environment, context.directory()?);
    let index_before = std::fs::read(&index_path).ok();
    let mut index = Index::read_with_sparsity(
        repository,
        &context.environment,
        odb,
        &index_path,
        FullIndex::NotRequired,
    )?;
    let worktree = Worktree::open(repository, &context.environment, odb)?;
    let refresh = RefreshOptions {
        unmerged: true,
        ..RefreshOptions::default()
    };
    index.refresh(&worktree, refresh)?;
    status.collect(&index, &worktree)?;
    if let Some(extension) = status.untracked_extension.take() {
        index.set_extension(*b"UNTR", extension);
    } else if status.drop_untracked_cache {
        index.remove_untracked_cache();
    }
    if let Some(extension) = status.fsmonitor_extension(&index) {
        index.set_extension(*b"FSMN", extension);
    }
    if context.environment.flag("GIT_OPTIONAL_LOCKS", true)? {
        let settings = worktree.settings();
        let needs_write = index.is_changed() || index.has_racy_entries(settings);
        if needs_write && std::fs::read(&index_path).ok() == index_before {
            let prefix_os = std::ffi::OsStr::from_bytes(prefix);
            match WritePolicy::load(repository, &context.environment, prefix_os, odb.notices()) {
                Ok(policy) => {
                    if let Ok(lock) = Lock::try_acquire(&index_path, policy.lock_options()) {
                        let _ = index.write(lock, &policy, &worktree, odb.notices(), || Error::failed(""));
                    }
                }
                Err(Error::Unsupported(_)) => {}
                Err(error) => return Err(error),
            }
        }
    }
    let mut out = Vec::new();
    status.print(&mut out)?;
    context.write(&out)?;
    Ok(0)
}
