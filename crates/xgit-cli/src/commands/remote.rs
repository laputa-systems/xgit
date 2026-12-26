//! `git remote`: manage the set of tracked repositories.
//!
//! Behavior follows upstream `builtin/remote.c`.

use std::ffi::OsString;
use std::io::{IsTerminal as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::error::message;
use xgit_core::remote::builtin::{self, AddOptions, Context as RemoteContext};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum TopId {
    Verbose,
}

static TOP: Syntax<TopId> = Syntax {
    usage: &[
        "git remote [-v | --verbose]",
        "git remote add [-t <branch>] [-m <master>] [-f] [--tags | --no-tags] [--mirror=<fetch|push>] <name> <url>",
        "git remote rename [--[no-]progress] <old> <new>",
        "git remote remove <name>",
        "git remote set-head <name> (-a | --auto | -d | --delete | <branch>)",
        "git remote [-v | --verbose] show [-n] <name>...",
        "git remote prune [-n | --dry-run] <name>...",
        "git remote [-v | --verbose] update [-p | --prune] [(<group> | <remote>)...]",
        "git remote set-branches [--add] <name> <branch>...",
        "git remote get-url [--push] [--all] <name>",
        "git remote set-url [--push] <name> <newurl> [<oldurl>]",
        "git remote set-url --add <name> <newurl>",
        "git remote set-url --delete <name> <url>",
    ],
    options: &[Opt::new(
        TopId::Verbose,
        "v",
        "verbose",
        "be verbose; must be placed before a subcommand",
    )],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum AddId {
    Fetch,
    Tags,
    Track,
    Master,
    Mirror,
}

static ADD: Syntax<AddId> = Syntax {
    usage: &["git remote add [<options>] <name> <url>"],
    options: &[
        Opt::new(AddId::Fetch, "f", "fetch", "fetch the remote branches"),
        Opt::new(
            AddId::Tags,
            "",
            "tags",
            "import all tags and associated objects when fetching\nor do not fetch any tag at all (--no-tags)",
        ),
        Opt::new(AddId::Track, "t", "track", "branch(es) to track").takes("branch"),
        Opt::new(AddId::Master, "m", "master", "master branch").takes("branch"),
        Opt::new(
            AddId::Mirror,
            "",
            "mirror",
            "set up remote as a mirror to push to or fetch from",
        )
        .may_take("(push|fetch)"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum RenameId {
    Progress,
}

static RENAME: Syntax<RenameId> = Syntax {
    usage: &["git remote rename [--[no-]progress] <old> <new>"],
    options: &[Opt::new(RenameId::Progress, "", "progress", "force progress reporting")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoveId {}

static REMOVE: Syntax<RemoveId> = Syntax {
    usage: &["git remote remove <name>"],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetHeadId {
    Auto,
    Delete,
}

static SET_HEAD: Syntax<SetHeadId> = Syntax {
    usage: &["git remote set-head <name> (-a | --auto | -d | --delete | <branch>)"],
    options: &[
        Opt::new(SetHeadId::Auto, "a", "auto", "set refs/remotes/<name>/HEAD according to remote"),
        Opt::new(SetHeadId::Delete, "d", "delete", "delete refs/remotes/<name>/HEAD"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShowId {
    NoQuery,
}

static SHOW: Syntax<ShowId> = Syntax {
    usage: &["git remote show [<options>] <name>"],
    options: &[Opt::new(ShowId::NoQuery, "n", "", "do not query remotes")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum PruneId {
    DryRun,
}

static PRUNE: Syntax<PruneId> = Syntax {
    usage: &["git remote prune [<options>] <name>"],
    options: &[Opt::new(PruneId::DryRun, "n", "dry-run", "dry run")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateId {
    Prune,
}

static UPDATE: Syntax<UpdateId> = Syntax {
    usage: &["git remote update [<options>] [<group> | <remote>]..."],
    options: &[Opt::new(UpdateId::Prune, "p", "prune", "prune remotes after fetching")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetBranchesId {
    Add,
}

static SET_BRANCHES: Syntax<SetBranchesId> = Syntax {
    usage: &[
        "git remote set-branches <name> <branch>...",
        "git remote set-branches --add <name> <branch>...",
    ],
    options: &[Opt::new(SetBranchesId::Add, "", "add", "add branch")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum GetUrlId {
    Push,
    All,
}

static GET_URL: Syntax<GetUrlId> = Syntax {
    usage: &["git remote get-url [--push] [--all] <name>"],
    options: &[
        Opt::new(GetUrlId::Push, "", "push", "query push URLs rather than fetch URLs"),
        Opt::new(GetUrlId::All, "", "all", "return all URLs"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetUrlId {
    Push,
    Add,
    Delete,
}

static SET_URL: Syntax<SetUrlId> = Syntax {
    usage: &[
        "git remote set-url [--push] <name> <newurl> [<oldurl>]",
        "git remote set-url --add <name> <newurl>",
        "git remote set-url --delete <name> <url>",
    ],
    options: &[
        Opt::new(SetUrlId::Push, "", "push", "manipulate push URLs"),
        Opt::new(SetUrlId::Add, "", "add", "add URL"),
        Opt::new(SetUrlId::Delete, "", "delete", "delete URLs"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = TOP.parse(&context.environment, arguments)?;
    let mut verbose = false;
    for event in &parsed.events {
        if event.id == TopId::Verbose {
            verbose = !event.negated;
        }
    }
    let Some((first, rest)) = parsed.arguments.split_first() else {
        let repository = context.repository()?;
        let directory = context.directory()?.to_path_buf();
        let hash = repository.format.hash;
        let mut err = std::io::stderr().lock();
        let mut remote_context = RemoteContext {
            environment: &context.environment,
            repository: &repository,
            directory: &directory,
            hash,
            out: &mut *context.out,
            err: &mut err,
        };
        return builtin::show_all(&mut remote_context, verbose);
    };
    match first.as_bytes() {
        b"add" => add_command(context, &rest, verbose),
        b"rename" => rename_command(context, &rest),
        b"rm" | b"remove" => remove_command(context, &rest),
        b"set-head" => set_head_command(context, &rest),
        b"set-branches" => set_branches_command(context, &rest),
        b"get-url" => get_url_command(context, &rest),
        b"set-url" => set_url_command(context, &rest),
        b"show" => show_command(context, &rest, verbose),
        b"prune" => prune_command(context, &rest),
        b"update" => update_command(context, &rest, verbose),
        other => Err(TOP.misuse(Some(&message([
            &"unknown subcommand: `" as _,
            &other as _,
            &"'" as _,
        ])))),
    }
}

fn words(arguments: &[OsString]) -> Vec<Vec<u8>> {
    arguments.iter().map(|word| word.as_bytes().to_vec()).collect()
}

fn add_command(context: &mut Context<'_>, arguments: &[OsString], verbose: bool) -> Result<u8> {
    let parsed = ADD.parse(&context.environment, arguments)?;
    let mut options = AddOptions {
        fetch: false,
        tags: None,
        track: Vec::new(),
        master: None,
        mirror_fetch: false,
        mirror_push: false,
        verbose,
    };
    let mut warning = false;
    for event in &parsed.events {
        match event.id {
            AddId::Fetch => options.fetch = !event.negated,
            AddId::Tags => options.tags = Some(!event.negated),
            AddId::Track => {
                if event.negated {
                    options.track.clear();
                } else if let Some(value) = &event.value {
                    options.track.push(value.as_bytes().to_vec());
                }
            }
            AddId::Master => {
                options.master = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
            AddId::Mirror => {
                if event.negated {
                    options.mirror_fetch = false;
                    options.mirror_push = false;
                } else {
                    match event.value.as_ref().map(|value| value.as_bytes()) {
                        None => {
                            warning = true;
                            options.mirror_fetch = true;
                            options.mirror_push = true;
                        }
                        Some(b"fetch") => {
                            options.mirror_fetch = true;
                            options.mirror_push = false;
                        }
                        Some(b"push") => {
                            options.mirror_fetch = false;
                            options.mirror_push = true;
                        }
                        Some(other) => {
                            let text = message([
                                &"unknown --mirror argument: " as _,
                                &other as _,
                            ]);
                            return Err(Error::Usage { text: [&b"error: "[..], text.as_slice(), b"\n"].concat(), requested: false });
                        }
                    }
                }
            }
        }
    }
    if warning {
        let _ = std::io::stderr().lock().write_all(
            b"warning: --mirror is dangerous and deprecated; please\n\t use --mirror=fetch or --mirror=push instead\n",
        );
    }
    if parsed.arguments.len() != 2 {
        return Err(ADD.misuse(None));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut err = std::io::stderr().lock();
    let name = parsed.arguments[0].as_bytes();
    let url = parsed.arguments[1].as_bytes();
    let mut remote_context = RemoteContext {
        environment: &context.environment,
        repository: &repository,
        directory: &directory,
        hash,
        out: &mut *context.out,
        err: &mut err,
    };
    builtin::add(&mut remote_context, name, url, &options)
}

fn rename_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = RENAME.parse(&context.environment, arguments)?;
    let mut show_progress = std::io::stderr().is_terminal();
    for event in &parsed.events {
        if event.id == RenameId::Progress {
            show_progress = !event.negated;
        }
    }
    if parsed.arguments.len() != 2 {
        return Err(RENAME.misuse(None));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut err = std::io::stderr().lock();
    let old = parsed.arguments[0].as_bytes().to_vec();
    let new = parsed.arguments[1].as_bytes().to_vec();
    let mut remote_context = RemoteContext {
        environment: &context.environment,
        repository: &repository,
        directory: &directory,
        hash,
        out: &mut *context.out,
        err: &mut err,
    };
    builtin::rename(&mut remote_context, &old, &new, show_progress)
}

fn remove_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = REMOVE.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 1 {
        return Err(REMOVE.misuse(None));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut err = std::io::stderr().lock();
    let name = parsed.arguments[0].as_bytes().to_vec();
    let mut remote_context = RemoteContext {
        environment: &context.environment,
        repository: &repository,
        directory: &directory,
        hash,
        out: &mut *context.out,
        err: &mut err,
    };
    builtin::remove(&mut remote_context, &name)
}

fn set_head_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SET_HEAD.parse(&context.environment, arguments)?;
    let (mut auto, mut delete) = (false, false);
    for event in &parsed.events {
        match event.id {
            SetHeadId::Auto => auto = !event.negated,
            SetHeadId::Delete => delete = !event.negated,
        }
    }
    let args = &parsed.arguments;
    if args.is_empty() {
        return Err(SET_HEAD.misuse(None));
    }
    let (branch, kind) = if !auto && !delete && args.len() == 2 {
        (Some(args[1].as_bytes().to_vec()), (false, false))
    } else if auto && !delete && args.len() == 1 {
        (None, (true, false))
    } else if delete && !auto && args.len() == 1 {
        (None, (false, true))
    } else {
        return Err(SET_HEAD.misuse(None));
    };
    auto = kind.0;
    delete = kind.1;
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut err = std::io::stderr().lock();
    let name = args[0].as_bytes().to_vec();
    let mut remote_context = RemoteContext {
        environment: &context.environment,
        repository: &repository,
        directory: &directory,
        hash,
        out: &mut *context.out,
        err: &mut err,
    };
    builtin::set_head(&mut remote_context, &name, branch.as_deref(), auto, delete)
}

fn show_command(context: &mut Context<'_>, arguments: &[OsString], verbose: bool) -> Result<u8> {
    let parsed = SHOW.parse(&context.environment, arguments)?;
    let mut no_query = false;
    for event in &parsed.events {
        if event.id == ShowId::NoQuery {
            no_query = !event.negated;
        }
    }
    let names = words(&parsed.arguments);
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut err = std::io::stderr().lock();
    let mut remote_context = RemoteContext {
        environment: &context.environment,
        repository: &repository,
        directory: &directory,
        hash,
        out: &mut *context.out,
        err: &mut err,
    };
    builtin::show(&mut remote_context, no_query, &names, verbose)
}

fn prune_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = PRUNE.parse(&context.environment, arguments)?;
    let mut dry_run = false;
    for event in &parsed.events {
        if event.id == PruneId::DryRun {
            dry_run = !event.negated;
        }
    }
    if parsed.arguments.is_empty() {
        return Err(PRUNE.misuse(None));
    }
    let names = words(&parsed.arguments);
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut err = std::io::stderr().lock();
    let mut remote_context = RemoteContext {
        environment: &context.environment,
        repository: &repository,
        directory: &directory,
        hash,
        out: &mut *context.out,
        err: &mut err,
    };
    builtin::prune(&mut remote_context, &names, dry_run)
}

fn update_command(context: &mut Context<'_>, arguments: &[OsString], verbose: bool) -> Result<u8> {
    let parsed = UPDATE.parse(&context.environment, arguments)?;
    let mut prune = None;
    for event in &parsed.events {
        if event.id == UpdateId::Prune {
            prune = Some(!event.negated);
        }
    }
    let words = words(&parsed.arguments);
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut err = std::io::stderr().lock();
    let mut remote_context = RemoteContext {
        environment: &context.environment,
        repository: &repository,
        directory: &directory,
        hash,
        out: &mut *context.out,
        err: &mut err,
    };
    builtin::update(&mut remote_context, prune, verbose, &words)
}

fn set_branches_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SET_BRANCHES.parse(&context.environment, arguments)?;
    let mut add_mode = false;
    for event in &parsed.events {
        if event.id == SetBranchesId::Add {
            add_mode = !event.negated;
        }
    }
    if parsed.arguments.is_empty() {
        return Err(SET_BRANCHES.misuse(Some(b"no remote specified")));
    }
    let name = parsed.arguments[0].as_bytes().to_vec();
    let branches = words(&parsed.arguments[1..]);
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut err = std::io::stderr().lock();
    let mut remote_context = RemoteContext {
        environment: &context.environment,
        repository: &repository,
        directory: &directory,
        hash,
        out: &mut *context.out,
        err: &mut err,
    };
    builtin::set_branches(&mut remote_context, &name, &branches, add_mode)
}

fn get_url_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = GET_URL.parse(&context.environment, arguments)?;
    let (mut push_mode, mut all_mode) = (false, false);
    for event in &parsed.events {
        match event.id {
            GetUrlId::Push => push_mode = !event.negated,
            GetUrlId::All => all_mode = !event.negated,
        }
    }
    if parsed.arguments.len() != 1 {
        return Err(GET_URL.misuse(None));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut err = std::io::stderr().lock();
    let name = parsed.arguments[0].as_bytes().to_vec();
    let mut remote_context = RemoteContext {
        environment: &context.environment,
        repository: &repository,
        directory: &directory,
        hash,
        out: &mut *context.out,
        err: &mut err,
    };
    builtin::get_url(&mut remote_context, &name, push_mode, all_mode)
}

fn set_url_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SET_URL.parse(&context.environment, arguments)?;
    let (mut push_mode, mut add_mode, mut delete_mode) = (false, false, false);
    for event in &parsed.events {
        match event.id {
            SetUrlId::Push => push_mode = !event.negated,
            SetUrlId::Add => add_mode = !event.negated,
            SetUrlId::Delete => delete_mode = !event.negated,
        }
    }
    if add_mode && delete_mode {
        return Err(Error::fatal("--add --delete doesn't make sense"));
    }
    let count = parsed.arguments.len();
    if !(2..=3).contains(&count) || ((add_mode || delete_mode) && count != 2) {
        return Err(SET_URL.misuse(None));
    }
    let name = parsed.arguments[0].as_bytes().to_vec();
    let newurl = parsed.arguments[1].as_bytes().to_vec();
    let oldurl = parsed.arguments.get(2).map(|word| word.as_bytes().to_vec());
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut err = std::io::stderr().lock();
    let mut remote_context = RemoteContext {
        environment: &context.environment,
        repository: &repository,
        directory: &directory,
        hash,
        out: &mut *context.out,
        err: &mut err,
    };
    builtin::set_url(
        &mut remote_context,
        &name,
        &newurl,
        oldurl.as_deref(),
        push_mode,
        add_mode,
        delete_mode,
    )
}
