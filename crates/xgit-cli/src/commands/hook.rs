//! `git hook`: list and run hooks.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::error::message;
use xgit_core::hooks::{self, Hooks, Place, RunOptions, Source};
use xgit_core::odb::Notices;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Opt, Rules, Syntax};

const RUN_USAGE: &str = "\
git hook run [--allow-unknown-hook-name] [--ignore-missing] [--to-stdin=<path>] [(-j|--jobs) <n>]
<hook-name> [-- <hook-args>]";
const LIST_USAGE: &str = "git hook list [--allow-unknown-hook-name] [-z] [--show-scope] <hook-name>";

static SYNTAX: Syntax<()> = Syntax {
    usage: &[RUN_USAGE, LIST_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunId {
    AllowUnknown,
    IgnoreMissing,
    ToStdin,
    Jobs,
}

static RUN_SYNTAX: Syntax<RunId> = Syntax {
    usage: &[RUN_USAGE],
    options: &[
        Opt::new(
            RunId::AllowUnknown,
            "",
            "allow-unknown-hook-name",
            "allow running a hook with a non-native hook name",
        ),
        Opt::new(RunId::IgnoreMissing, "", "ignore-missing", "silently ignore missing requested <hook-name>"),
        Opt::new(RunId::ToStdin, "", "to-stdin", "file to read into hooks' stdin").takes("path"),
        Opt::new(RunId::Jobs, "j", "jobs", "run up to <n> hooks simultaneously (-1 for CPU count)").takes("n"),
    ],
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListId {
    Nul,
    ShowScope,
    AllowUnknown,
}

static LIST_SYNTAX: Syntax<ListId> = Syntax {
    usage: &[LIST_USAGE],
    options: &[
        Opt::new(ListId::Nul, "z", "", "use NUL as line terminator"),
        Opt::new(ListId::ShowScope, "", "show-scope", "show the config scope that defined each hook"),
        Opt::new(
            ListId::AllowUnknown,
            "",
            "allow-unknown-hook-name",
            "allow running a hook with a non-native hook name",
        ),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    SYNTAX.parse(&context.environment, arguments)?;
    let notices = Notices::default();
    let result = match arguments.split_first() {
        Some((word, rest)) if word == "run" => run_hooks(context, &notices, rest),
        Some((word, rest)) if word == "list" => list(context, &notices, rest),
        Some((word, _)) if word != "--" && word != "--end-of-options" => {
            let word = word.as_os_str();
            Err(SYNTAX.misuse(Some(&message([&"unknown subcommand: `" as _, &word as _, &"'" as _]))))
        }
        _ => Err(SYNTAX.misuse(Some(b"need a subcommand"))),
    };
    let _ = notices.write_to(&mut io::stderr().lock());
    result
}

fn check_known(event: &OsString, allow_unknown: bool) -> Result<()> {
    if allow_unknown || hooks::is_known(event.as_bytes()) {
        return Ok(());
    }
    Err(Error::failed(message([
        &"unknown hook event '" as _,
        &event.as_os_str() as _,
        &"';\nuse --allow-unknown-hook-name to allow non-native hook names" as _,
    ])))
}

fn list(context: &mut Context<'_>, notices: &Notices, words: &[OsString]) -> Result<u8> {
    let parsed = LIST_SYNTAX.parse(&context.environment, words)?;
    let (mut terminator, mut show_scope, mut allow_unknown) = (b'\n', false, false);
    for event in parsed.events {
        match event.id {
            ListId::Nul => terminator = 0,
            ListId::ShowScope => show_scope = !event.negated,
            ListId::AllowUnknown => allow_unknown = !event.negated,
        }
    }
    let [event] = &parsed.arguments[..] else {
        return Err(match LIST_SYNTAX.misuse(None) {
            Error::Usage { text, requested } => {
                let reason = "fatal: you must specify a hook event name to list\n\n";
                Error::Usage { text: message([&reason as _, &text as _]), requested }
            }
            error => error,
        });
    };
    let repository = context.repository_if_any()?;
    check_known(event, allow_unknown)?;
    let hooks = match &repository {
        Some(repository) => {
            let place = Place {
                repository: Some(repository),
                directory: &repository.setup.directory,
                prefix: OsString::new(),
            };
            // Upstream does not read `advice.ignoredHook` here.
            Hooks::load(place, &repository.config, &context.environment, true, notices)?.list(event)?
        }
        None => {
            // Reports mistakes in the files, which the next step passes over.
            context.config()?;
            hooks::list_without_repository(&context.environment, event, notices)?
        }
    };
    if hooks.is_empty() {
        notices.warning(message([&"no hooks found for event '" as _, &event.as_os_str() as _, &"'" as _]));
        return Ok(1);
    }
    let mut out = Vec::new();
    for hook in &hooks {
        let (scope, is_disabled, name) = match &hook.source {
            Source::Configured(hook) => (Some(hook.scope), hook.is_disabled, hook.name.as_slice()),
            Source::Directory(_) => (None, false, b"hook from hookdir".as_slice()),
        };
        if let Some(scope) = scope.filter(|_| show_scope) {
            out.extend_from_slice(scope.name().as_bytes());
            out.push(b'\t');
        }
        if hook.is_event_disabled {
            out.extend_from_slice(b"event-disabled\t");
        } else if is_disabled {
            out.extend_from_slice(b"disabled\t");
        }
        out.extend_from_slice(name);
        out.push(terminator);
    }
    context.write(&out)?;
    Ok(0)
}

fn run_hooks(context: &mut Context<'_>, notices: &Notices, words: &[OsString]) -> Result<u8> {
    let parsed = RUN_SYNTAX.parse(&context.environment, words)?;
    let (mut allow_unknown, mut ignore_missing, mut stdin, mut jobs) = (false, false, None, 0);
    for event in &parsed.events {
        match event.id {
            RunId::AllowUnknown => allow_unknown = !event.negated,
            RunId::IgnoreMissing => ignore_missing = !event.negated,
            RunId::ToStdin => stdin = event.value.as_deref().map(Path::new),
            RunId::Jobs => jobs = options::small_integer("option `jobs'", event.value.as_deref())?,
        }
    }
    if jobs < -1 {
        return Err(Error::fatal(format!(
            "invalid value for -j: {jobs} (use -1 for CPU count or a positive integer)"
        )));
    }
    let (event, arguments) = match &parsed.arguments[..] {
        [event] => (event, &[][..]),
        [event, dashes, arguments @ ..] if dashes == "--" || dashes == "--end-of-options" => (event, arguments),
        _ => return Err(RUN_SYNTAX.misuse(None)),
    };
    let repository = context.repository_if_any()?;
    let outside;
    let config = match &repository {
        Some(repository) => &repository.config,
        None => {
            outside = context.config()?;
            &outside
        }
    };
    let advises = hooks::advises(config)?;
    check_known(event, allow_unknown)?;
    let directory = context.directory()?;
    let place = match &repository {
        Some(repository) => Place {
            repository: Some(repository),
            directory: &repository.setup.directory,
            prefix: repository.prefix(directory).unwrap_or_default(),
        },
        None => Place { repository: None, directory, prefix: OsString::new() },
    };
    let jobs = hooks::jobs_from_number(jobs);
    let options = RunOptions { arguments, stdin, jobs, is_required: !ignore_missing, ..RunOptions::default() };
    let status = Hooks::load(place, config, &context.environment, advises, notices)?.run(event, &options)?;
    Ok(u8::try_from(status).unwrap_or(1))
}
