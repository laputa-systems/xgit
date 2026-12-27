//! `git merge`: join histories or fast-forward.
//!
//! Behavior follows upstream `builtin/merge.c`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use xgit_core::merge_cmd::{self, FastForward, Options, Settings};
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    NoStat,
    Stat,
    Summary,
    CompactSummary,
    Log,
    Squash,
    Commit,
    Edit,
    Cleanup,
    Ff,
    FfOnly,
    RerereAutoupdate,
    VerifySignatures,
    Strategy,
    StrategyOption,
    Message,
    File,
    IntoName,
    Verbose,
    Quiet,
    Abort,
    Quit,
    Continue,
    AllowUnrelated,
    Progress,
    GpgSign,
    Autostash,
    OverwriteIgnore,
    Signoff,
    NoVerify,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git merge [<options>] [<commit>...]", "git merge --abort", "git merge --continue"],
    options: &[
        Opt::new(Id::NoStat, "n", "", "do not show a diffstat at the end of the merge"),
        Opt::new(Id::Stat, "", "stat", "show a diffstat at the end of the merge"),
        Opt::new(Id::Summary, "", "summary", "(synonym to --stat)"),
        Opt::new(Id::CompactSummary, "", "compact-summary", "show a compact-summary at the end of the merge"),
        Opt::new(Id::Log, "", "log", "add (at most <n>) entries from shortlog to merge commit message").may_take("n"),
        Opt::new(Id::Squash, "", "squash", "create a single commit instead of doing a merge"),
        Opt::new(Id::Commit, "", "commit", "perform a commit if the merge succeeds (default)"),
        Opt::new(Id::Edit, "e", "edit", "edit message before committing"),
        Opt::new(Id::Cleanup, "", "cleanup", "how to strip spaces and #comments from message").takes("mode"),
        Opt::new(Id::Ff, "", "ff", "allow fast-forward (default)"),
        Opt::new(Id::FfOnly, "", "ff-only", "abort if fast-forward is not possible").no_negation(),
        Opt::new(Id::RerereAutoupdate, "", "rerere-autoupdate", "update the index with reused conflict resolution if possible"),
        Opt::new(Id::VerifySignatures, "", "verify-signatures", "verify that the named commit has a valid GPG signature"),
        Opt::new(Id::Strategy, "s", "strategy", "merge strategy to use").takes("strategy"),
        Opt::new(Id::StrategyOption, "X", "strategy-option", "option for selected merge strategy").takes("option=value"),
        Opt::new(Id::Message, "m", "message", "merge commit message (for a non-fast-forward merge)").takes("message"),
        Opt::new(Id::File, "F", "file", "read message from file").takes("path").no_negation(),
        Opt::new(Id::IntoName, "", "into-name", "use <name> instead of the real target").takes("name"),
        Opt::new(Id::Verbose, "v", "verbose", "be more verbose"),
        Opt::new(Id::Quiet, "q", "quiet", "be more quiet").no_negation(),
        Opt::new(Id::Abort, "", "abort", "abort the current in-progress merge"),
        Opt::new(Id::Quit, "", "quit", "--abort but leave index and working tree alone"),
        Opt::new(Id::Continue, "", "continue", "continue the current in-progress merge"),
        Opt::new(Id::AllowUnrelated, "", "allow-unrelated-histories", "allow merging unrelated histories"),
        Opt::new(Id::Progress, "", "progress", "force progress reporting"),
        Opt::new(Id::GpgSign, "S", "gpg-sign", "GPG sign commit").may_take("key-id"),
        Opt::new(Id::Autostash, "", "autostash", "create a temporary stash before the operation"),
        Opt::new(Id::OverwriteIgnore, "", "overwrite-ignore", "update ignored files (default)"),
        Opt::new(Id::Signoff, "", "signoff", "add a Signed-off-by trailer"),
        Opt::new(Id::NoVerify, "", "no-verify", "bypass pre-merge-commit and commit-msg hooks"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn prefix_filename(prefix: &[u8], argument: &[u8]) -> Vec<u8> {
    if prefix.is_empty() || argument.first() == Some(&b'/') {
        argument.to_vec()
    } else {
        let mut out = prefix.to_vec();
        out.extend_from_slice(argument);
        out
    }
}

fn fold(options: &mut Options, event: &Event<Id>, prefix: &[u8]) -> Result<()> {
    let value = event.value.as_deref().map(OsStr::as_bytes);
    let on = !event.negated;
    match event.id {
        Id::NoStat => options.show_diffstat = 0,
        Id::Stat | Id::Summary => options.show_diffstat = u8::from(on),
        Id::CompactSummary => {
            if event.negated {
                options.show_diffstat = 0;
            } else {
                options.show_diffstat = 2;
            }
        }
        Id::Log => {
            if event.negated {
                options.shortlog_len = 0;
            } else if let Some(value) = value {
                let value = OsStr::from_bytes(value);
                options.shortlog_len = options::integer("option `log'", value)?;
            } else {
                options.shortlog_len = xgit_core::fmt_merge_msg::DEFAULT_MERGE_LOG_LEN;
            }
        }
        Id::Squash => options.squash = on,
        Id::Commit => options.option_commit = i32::from(on),
        Id::Edit => options.option_edit = i32::from(on),
        Id::Cleanup => {
            options.cleanup_arg = if event.negated { None } else { value.map(<[u8]>::to_vec) };
        }
        Id::Ff => {
            options.fast_forward = if event.negated { FastForward::No } else { FastForward::Allow };
        }
        Id::FfOnly => options.fast_forward = FastForward::Only,
        Id::RerereAutoupdate => options.allow_rerere_auto = Some(on),
        Id::VerifySignatures => options.verify_signatures = on,
        Id::Strategy => {
            if !event.negated
                && let Some(value) = value
            {
                options.strategies.push(value.to_vec());
            }
        }
        Id::StrategyOption => {
            if let Some(value) = value {
                options.xopts.push(value.to_vec());
            }
        }
        Id::Message => {
            if event.negated {
                options.merge_msg.clear();
            } else if let Some(value) = value {
                if !options.merge_msg.is_empty() {
                    options.merge_msg.extend_from_slice(b"\n\n");
                }
                options.merge_msg.extend_from_slice(value);
                options.have_message = true;
            }
        }
        Id::File => {
            let Some(value) = value else { return Ok(()) };
            let path_bytes = prefix_filename(prefix, value);
            let path = Path::new(OsStr::from_bytes(&path_bytes));
            let data = fs::read(path).map_err(|_| {
                let mut text = b"could not read file '".to_vec();
                text.extend_from_slice(value);
                text.push(b'\'');
                Error::Failed { message: text, status: 128 }
            })?;
            if !options.merge_msg.is_empty() {
                options.merge_msg.push(b'\n');
            }
            options.merge_msg.extend_from_slice(&data);
            options.have_message = true;
        }
        Id::IntoName => {
            options.into_name =
                if event.negated { None } else { value.map(<[u8]>::to_vec) };
        }
        Id::Verbose => {
            if event.negated {
                options.verbosity = 0;
            } else {
                options.verbosity += 1;
            }
        }
        Id::Quiet => options.verbosity -= 1,
        Id::Abort => options.abort = on,
        Id::Quit => options.quit = on,
        Id::Continue => options.cont = on,
        Id::AllowUnrelated => options.allow_unrelated = on,
        Id::Progress => options.show_progress = i32::from(on),
        Id::GpgSign => {
            options.sign_commit = if event.negated {
                None
            } else {
                Some(value.map(<[u8]>::to_vec).unwrap_or_default())
            };
        }
        Id::Autostash => options.autostash = on,
        Id::OverwriteIgnore => options.overwrite_ignore = on,
        Id::Signoff => options.signoff = on,
        Id::NoVerify => options.no_verify = on,
    }
    Ok(())
}

fn split_cmdline(line: &[u8]) -> std::result::Result<Vec<Vec<u8>>, &'static str> {
    let mut words = Vec::new();
    let mut at = 0usize;
    while at < line.len() {
        while at < line.len() && (line[at] as char).is_whitespace() {
            at += 1;
        }
        if at >= line.len() {
            break;
        }
        let mut word = Vec::new();
        let mut quote: Option<u8> = None;
        while at < line.len() {
            let byte = line[at];
            if let Some(active) = quote {
                if byte == active {
                    quote = None;
                    at += 1;
                } else if byte == b'\\' && active == b'"' && at + 1 < line.len() {
                    at += 1;
                    word.push(line[at]);
                    at += 1;
                } else {
                    word.push(byte);
                    at += 1;
                }
                continue;
            }
            if byte == b'\'' || byte == b'"' {
                quote = Some(byte);
                at += 1;
            } else if byte == b'\\' {
                if at + 1 >= line.len() {
                    return Err("backslash at end of string");
                }
                at += 1;
                word.push(line[at]);
                at += 1;
            } else if (byte as char).is_whitespace() {
                break;
            } else {
                word.push(byte);
                at += 1;
            }
        }
        if quote.is_some() {
            return Err("unclosed quote");
        }
        words.push(word);
    }
    Ok(words)
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let branch = merge_cmd::current_branch(&refs)?;
    let settings = Settings::load(&repository.config, branch.as_deref())?;
    let prefix = context.follow_setup(&repository)?.as_bytes().to_vec();
    let directory = context.directory()?.to_owned();

    let mut options = Options::default();
    options.apply_settings(&settings);
    if let Some(words) = &settings.branch_mergeoptions {
        let split = split_cmdline(words).map_err(|problem| {
            let mut text = b"Bad branch.".to_vec();
            if let Some(branch) = &branch {
                text.extend_from_slice(branch);
            }
            text.extend_from_slice(b".mergeoptions string: ");
            text.extend_from_slice(problem.as_bytes());
            Error::Fatal(text)
        })?;
        let words: Vec<OsString> =
            split.into_iter().map(OsString::from_vec).collect();
        let branch_parsed = SYNTAX.parse(&context.environment, &words)?;
        for event in &branch_parsed.events {
            fold(&mut options, event, b"")?;
        }
    }
    for event in &parsed.events {
        fold(&mut options, event, &prefix)?;
    }
    options.finalize(&settings, &context.environment)?;

    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    if options.abort {
        if arguments.len() != 1 {
            return Err(SYNTAX.misuse(Some(b"--abort expects no arguments")));
        }
        if !merge_cmd::helpers::merge_head_exists(&repository) {
            return Err(Error::fatal("There is no merge to abort (MERGE_HEAD missing)."));
        }
        let stash = merge_cmd::helpers::take_merge_autostash(
            &repository,
            &context.environment,
            &odb,
            &refs,
        )?;
        let mut err = io::stderr().lock();
        let status = super::reset::run(context, &[OsString::from("--merge")])?;
        if let Some(oid) = stash {
            merge_cmd::helpers::restore_merge_autostash(
                &repository,
                &context.environment,
                &directory,
                &refs,
                &odb,
                oid,
                context.out,
                &mut err,
            )?;
        }
        let _ = odb.notices().write_to(&mut err);
        return Ok(status);
    }
    if options.quit {
        if arguments.len() != 1 {
            return Err(SYNTAX.misuse(Some(b"--quit expects no arguments")));
        }
        let mut err = io::stderr().lock();
        merge_cmd::helpers::quit(
            &repository,
            &context.environment,
            &directory,
            &refs,
            &odb,
            context.out,
            &mut err,
        )?;
        let _ = odb.notices().write_to(&mut err);
        return Ok(0);
    }
    if options.cont {
        if arguments.len() != 1 {
            return Err(SYNTAX.misuse(Some(b"--continue expects no arguments")));
        }
        if !merge_cmd::helpers::merge_head_exists(&repository) {
            return Err(Error::fatal("There is no merge in progress (MERGE_HEAD missing)."));
        }
        let status = super::commit::run(context, &[])?;
        if status == 0 {
            let mut err = io::stderr().lock();
            merge_cmd::helpers::apply_merge_autostash(
                &repository,
                &context.environment,
                &directory,
                &refs,
                &odb,
                context.out,
                &mut err,
            )?;
        }
        return Ok(status);
    }

    let args: Vec<Vec<u8>> = parsed.arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    let mut err = io::stderr().lock();
    let status = merge_cmd::run(
        &repository,
        &context.environment,
        &directory,
        &refs,
        &odb,
        options,
        settings,
        &args,
        context.out,
        &mut err,
    )?;
    let _ = err.flush();
    Ok(status)
}
