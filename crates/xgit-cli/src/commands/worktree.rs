//! `git worktree`: manage multiple working trees.
//!
//! Ported from upstream `builtin/worktree.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::date;
use xgit_core::object_name::ObjectNames;
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::worktree::{AddArgs, AddOptions, ListOptions, PruneOptions};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

const ADD_USAGE: &str = "git worktree add [-f] [--detach] [--checkout] [--lock [--reason <string>]]\n                 [--orphan] [(-b | -B) <new-branch>] <path> [<commit-ish>]";
const LIST_USAGE: &str = "git worktree list [-v | --porcelain [-z]]";
const LOCK_USAGE: &str = "git worktree lock [--reason <string>] <worktree>";
const MOVE_USAGE: &str = "git worktree move <worktree> <new-path>";
const PRUNE_USAGE: &str = "git worktree prune [-n] [-v] [--expire <expire>]";
const REMOVE_USAGE: &str = "git worktree remove [-f] <worktree>";
const REPAIR_USAGE: &str = "git worktree repair [<path>...]";
const UNLOCK_USAGE: &str = "git worktree unlock <worktree>";

const USAGE: &[&str] = &[ADD_USAGE, LIST_USAGE, LOCK_USAGE, MOVE_USAGE, PRUNE_USAGE, REMOVE_USAGE, REPAIR_USAGE, UNLOCK_USAGE];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TopId {}

static TOP: Syntax<TopId> = Syntax {
    usage: USAGE,
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AddId {
    Force,
    NewBranch,
    NewBranchForce,
    Orphan,
    Detach,
    Checkout,
    Lock,
    Reason,
    Quiet,
    Track,
    GuessRemote,
    RelativePaths,
    Cow,
}

static ADD: Syntax<AddId> = Syntax {
    usage: &[ADD_USAGE],
    options: &[
        Opt::new(AddId::Force, "f", "force", "checkout <branch> even if already checked out in other worktree"),
        Opt::new(AddId::NewBranch, "b", "", "create a new branch").takes("branch"),
        Opt::new(AddId::NewBranchForce, "B", "", "create or reset a branch").takes("branch"),
        Opt::new(AddId::Orphan, "", "orphan", "create unborn branch"),
        Opt::new(AddId::Detach, "d", "detach", "detach HEAD at named commit"),
        Opt::new(AddId::Checkout, "", "checkout", "populate the new working tree"),
        Opt::new(AddId::Lock, "", "lock", "keep the new working tree locked"),
        Opt::new(AddId::Reason, "", "reason", "reason for locking").takes("string"),
        Opt::new(AddId::Quiet, "q", "quiet", "suppress progress reporting"),
        Opt::new(AddId::Track, "", "track", "set up tracking mode (see git-branch(1))")
            .may_take("(direct|inherit)"),
        Opt::new(
            AddId::GuessRemote,
            "",
            "guess-remote",
            "try to match the new branch name with a remote-tracking branch",
        ),
        Opt::new(AddId::RelativePaths, "", "relative-paths", "use relative paths for worktrees"),
        Opt::new(AddId::Cow, "", "cow", "clone the worktree with copy-on-write"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListId {
    Porcelain,
    Verbose,
    Expire,
    Nul,
}

static LIST: Syntax<ListId> = Syntax {
    usage: &[LIST_USAGE],
    options: &[
        Opt::new(ListId::Porcelain, "", "porcelain", "machine-readable output"),
        Opt::new(ListId::Verbose, "v", "verbose", "show extended annotations and reasons, if available"),
        Opt::new(ListId::Expire, "", "expire", "add 'prunable' annotation to missing worktrees older than <time>")
            .takes("expiry-date"),
        Opt::new(ListId::Nul, "z", "", "terminate records with a NUL character").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockId {
    Reason,
}

static LOCK: Syntax<LockId> = Syntax {
    usage: &[LOCK_USAGE],
    options: &[Opt::new(LockId::Reason, "", "reason", "reason for locking").takes("string")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnlockId {}

static UNLOCK: Syntax<UnlockId> = Syntax {
    usage: &[UNLOCK_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PruneId {
    DryRun,
    Verbose,
    Expire,
}

static PRUNE: Syntax<PruneId> = Syntax {
    usage: &[PRUNE_USAGE],
    options: &[
        Opt::new(PruneId::DryRun, "n", "dry-run", "do not remove, show only"),
        Opt::new(PruneId::Verbose, "v", "verbose", "report pruned working trees"),
        Opt::new(PruneId::Expire, "", "expire", "prune missing working trees older than <time>")
            .takes("expiry-date"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MoveId {
    Force,
    RelativePaths,
}

static MOVE: Syntax<MoveId> = Syntax {
    usage: &[MOVE_USAGE],
    options: &[
        Opt::new(MoveId::Force, "f", "force", "force move even if worktree is dirty or locked"),
        Opt::new(MoveId::RelativePaths, "", "relative-paths", "use relative paths for worktrees"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoveId {
    Force,
}

static REMOVE: Syntax<RemoveId> = Syntax {
    usage: &[REMOVE_USAGE],
    options: &[Opt::new(RemoveId::Force, "f", "force", "force removal even if worktree is dirty or locked")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RepairId {
    RelativePaths,
}

static REPAIR: Syntax<RepairId> = Syntax {
    usage: &[REPAIR_USAGE],
    options: &[Opt::new(RepairId::RelativePaths, "", "relative-paths", "use relative paths for worktrees")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = TOP.parse(&context.environment, arguments)?;
    let words = parsed.arguments;
    let Some((subcommand, rest)) = words.split_first() else {
        return Err(TOP.misuse(Some(b"need a subcommand")));
    };
    match subcommand.as_bytes() {
        b"add" => add(context, rest),
        b"list" => list(context, rest),
        b"lock" => lock(context, rest),
        b"move" => move_worktree(context, rest),
        b"prune" => prune(context, rest),
        b"remove" => remove(context, rest),
        b"repair" => repair(context, rest),
        b"unlock" => unlock(context, rest),
        other => {
            let mut text = b"unknown subcommand: `".to_vec();
            text.extend_from_slice(other);
            text.push(b'\'');
            Err(TOP.misuse(Some(&text)))
        }
    }
}

fn expire_arg(context: &Context<'_>, value: &[u8]) -> Result<u64> {
    let now = date::now(&context.environment);
    date::parse_expiry_date(value, now).ok_or_else(|| {
        let mut text = b"malformed expiration date '".to_vec();
        text.extend_from_slice(value);
        text.push(b'\'');
        Error::Fatal(text)
    })
}

fn setup_worktree(context: &mut Context<'_>) -> Result<(xgit_core::repository::Repository, Vec<u8>)> {
    let repository = context.repository()?;
    let prefix = context.follow_setup(&repository)?.as_bytes().to_vec();
    Ok((repository, prefix))
}

fn list(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = LIST.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(LIST.misuse(None));
    }
    let mut porcelain = false;
    let mut verbose = false;
    let mut terminator = b'\n';
    let mut expire = u64::MAX;
    for event in &parsed.events {
        let on = !event.negated;
        match event.id {
            ListId::Porcelain => porcelain = on,
            ListId::Verbose => verbose = on,
            ListId::Expire => {
                if on {
                    let value = event.value.as_deref().unwrap_or_default().as_bytes();
                    expire = expire_arg(context, value)?;
                } else {
                    expire = u64::MAX;
                }
            }
            ListId::Nul => terminator = 0,
        }
    }
    if verbose && porcelain {
        return Err(Error::fatal("options '--verbose' and '--porcelain' cannot be used together"));
    }
    if terminator == 0 && !porcelain {
        return Err(Error::fatal("the option '-z' requires '--porcelain'"));
    }
    let (repository, _) = setup_worktree(context)?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let names = ObjectNames::new(&repository, &context.environment, &directory, &refs, &odb);
    let options = ListOptions { porcelain, verbose, terminator, expire };
    let mut stderr = io::stderr().lock();
    let result = xgit_core::worktree::list(&repository, &refs, &names, &repository.config, &options, context.out);
    let _ = refs.notices().write_to(&mut stderr);
    let _ = odb.notices().write_to(&mut stderr);
    result?;
    Ok(0)
}

fn prune(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = PRUNE.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(PRUNE.misuse(None));
    }
    let mut options = PruneOptions { show_only: false, verbose: false, expire: u64::MAX };
    for event in &parsed.events {
        let on = !event.negated;
        match event.id {
            PruneId::DryRun => options.show_only = on,
            PruneId::Verbose => options.verbose = on,
            PruneId::Expire => {
                if on {
                    let value = event.value.as_deref().unwrap_or_default().as_bytes();
                    options.expire = expire_arg(context, value)?;
                } else {
                    options.expire = u64::MAX;
                }
            }
        }
    }
    let (repository, _) = setup_worktree(context)?;
    let mut stderr = io::stderr().lock();
    xgit_core::worktree::prune(&repository, &options, &mut stderr)?;
    Ok(0)
}

fn lock(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = LOCK.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 1 {
        return Err(LOCK.misuse(None));
    }
    let mut reason: Vec<u8> = Vec::new();
    for event in &parsed.events {
        match event.id {
            LockId::Reason => {
                reason = if event.negated {
                    Vec::new()
                } else {
                    event.value.as_deref().unwrap_or_default().as_bytes().to_vec()
                };
            }
        }
    }
    let (repository, prefix) = setup_worktree(context)?;
    let refs = Refs::open(&repository)?;
    xgit_core::worktree::lock(&repository, &refs, &prefix, parsed.arguments[0].as_bytes(), &reason)?;
    Ok(0)
}

fn unlock(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = UNLOCK.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 1 {
        return Err(UNLOCK.misuse(None));
    }
    let (repository, prefix) = setup_worktree(context)?;
    let refs = Refs::open(&repository)?;
    xgit_core::worktree::unlock(&repository, &refs, &prefix, parsed.arguments[0].as_bytes())?;
    Ok(0)
}

fn add(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed_add = ADD.parse(&context.environment, arguments)?;
    if parsed_add.arguments.is_empty() || parsed_add.arguments.len() > 2 {
        return Err(ADD.misuse(None));
    }
    let (repository, prefix) = setup_worktree(context)?;
    let mut options = AddOptions {
        force: 0,
        detach: false,
        quiet: false,
        checkout: true,
        orphan: false,
        relative_paths: repository.config.flag("worktree.userelativepaths")?.unwrap_or(false),
        keep_locked: None,
    };
    let mut new_branch: Option<Vec<u8>> = None;
    let mut new_branch_force: Option<Vec<u8>> = None;
    let mut lock_flag = false;
    let mut lock_reason: Option<Vec<u8>> = None;
    let mut opt_track: Option<Vec<u8>> = None;
    let mut guess_remote = repository.config.flag("worktree.guessremote")?.unwrap_or(false);
    for event in &parsed_add.events {
        let on = !event.negated;
        let value = || event.value.as_deref().unwrap_or_default().as_bytes().to_vec();
        match event.id {
            AddId::Force => {
                if on {
                    options.force = options.force.saturating_add(1);
                } else {
                    options.force = 0;
                }
            }
            AddId::NewBranch => {
                new_branch = if on { Some(value()) } else { None };
            }
            AddId::NewBranchForce => {
                new_branch_force = if on { Some(value()) } else { None };
            }
            AddId::Orphan => options.orphan = on,
            AddId::Detach => options.detach = on,
            AddId::Checkout => options.checkout = on,
            AddId::Lock => lock_flag = on,
            AddId::Reason => {
                lock_reason = if on { Some(value()) } else { None };
            }
            AddId::Quiet => options.quiet = on,
            AddId::Track => {
                let mut text = if event.negated {
                    b"--no-track".to_vec()
                } else {
                    b"--track".to_vec()
                };
                if let Some(argument) = event.value.as_deref() {
                    text.push(b'=');
                    text.extend_from_slice(argument.as_bytes());
                }
                opt_track = Some(text);
            }
            AddId::GuessRemote => guess_remote = on,
            AddId::RelativePaths => options.relative_paths = on,
            AddId::Cow if on => {
                let _ = xgit_core::cow::clone_worktree(std::path::Path::new(""), std::path::Path::new(""))?;
            }
            AddId::Cow => {}
        }
    }
    let path = parsed_add.arguments[0].as_bytes().to_vec();
    let branch_arg = parsed_add.arguments.get(1).map(|word| word.as_bytes().to_vec());
    let args = AddArgs {
        path,
        branch_arg,
        new_branch,
        new_branch_force,
        opt_track,
        guess_remote,
        lock_flag,
        lock_reason,
        options,
    };
    let directory = context.directory()?.to_owned();
    let workspace = xgit_core::reffilter::Workspace::open(&repository, &context.environment, &directory)?;
    let mut stderr = io::stderr().lock();
    let result = xgit_core::worktree::add(&workspace, &prefix, args, context.out, &mut stderr);
    let _ = workspace.write_messages(&mut stderr);
    result
}

fn move_worktree(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = MOVE.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 2 {
        return Err(MOVE.misuse(None));
    }
    let (repository, prefix) = setup_worktree(context)?;
    let mut force = 0u32;
    let mut relative_paths = repository.config.flag("worktree.userelativepaths")?.unwrap_or(false);
    for event in &parsed.events {
        match event.id {
            MoveId::Force => {
                if event.negated {
                    force = 0;
                } else {
                    force = force.saturating_add(1);
                }
            }
            MoveId::RelativePaths => relative_paths = !event.negated,
        }
    }
    let words: Vec<Vec<u8>> = parsed.arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    let directory = context.directory()?.to_owned();
    let workspace = xgit_core::reffilter::Workspace::open(&repository, &context.environment, &directory)?;
    let mut stderr = io::stderr().lock();
    let result = xgit_core::worktree::move_worktree(&workspace, &prefix, &words, force, relative_paths, &mut stderr);
    let _ = workspace.write_messages(&mut stderr);
    result
}

fn remove(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = REMOVE.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 1 {
        return Err(REMOVE.misuse(None));
    }
    let (repository, prefix) = setup_worktree(context)?;
    let mut force = 0u32;
    for event in &parsed.events {
        if event.negated {
            force = 0;
        } else {
            force = force.saturating_add(1);
        }
    }
    let directory = context.directory()?.to_owned();
    let workspace = xgit_core::reffilter::Workspace::open(&repository, &context.environment, &directory)?;
    let mut stderr = io::stderr().lock();
    let result = xgit_core::worktree::remove_worktree(
        &workspace,
        &prefix,
        parsed.arguments[0].as_bytes(),
        force,
        &mut stderr,
    );
    let _ = workspace.write_messages(&mut stderr);
    result
}

fn repair(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = REPAIR.parse(&context.environment, arguments)?;
    let (repository, _) = setup_worktree(context)?;
    let mut relative_paths = repository.config.flag("worktree.userelativepaths")?.unwrap_or(false);
    for event in &parsed.events {
        match event.id {
            RepairId::RelativePaths => relative_paths = !event.negated,
        }
    }
    let paths: Vec<Vec<u8>> = parsed.arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    let directory = context.directory()?.to_owned();
    let workspace = xgit_core::reffilter::Workspace::open(&repository, &context.environment, &directory)?;
    let mut stderr = io::stderr().lock();
    let result = xgit_core::worktree::repair(&workspace, &paths, relative_paths, &mut stderr);
    let _ = workspace.write_messages(&mut stderr);
    result
}
