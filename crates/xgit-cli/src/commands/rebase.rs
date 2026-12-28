//! `git rebase`: reapply commits on top of another base tip.
//!
//! Behavior follows upstream `builtin/rebase.c` and `rebase-interactive.c`.

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::odb::{Notices, Odb};
use xgit_core::refs::Refs;
use xgit_core::rebase::{self, Action, Options};
use xgit_core::sequencer::Strategies;
use xgit_core::{Error, Result};

use super::show;
use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Onto,
    KeepBase,
    NoVerify,
    Quiet,
    Verbose,
    NoStat,
    Trailer,
    Signoff,
    CommitterDateIsAuthorDate,
    ResetAuthorDate,
    IgnoreDate,
    PassC,
    IgnoreWhitespace,
    Whitespace,
    ForceRebase,
    NoFf,
    Continue,
    Skip,
    Abort,
    Quit,
    EditTodo,
    ShowCurrentPatch,
    Apply,
    Merge,
    Interactive,
    PreserveMerges,
    RerereAutoupdate,
    Empty,
    KeepEmpty,
    Autosquash,
    UpdateRefs,
    GpgSign,
    Autostash,
    Exec,
    AllowEmptyMessage,
    RebaseMerges,
    ForkPoint,
    Strategy,
    StrategyOption,
    Root,
    RescheduleFailedExec,
    ReapplyCherryPicks,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git rebase [-i] [options] [--exec <cmd>] [--onto <newbase> | --keep-base] [<upstream> [<branch>]]",
        "git rebase [-i] [options] [--exec <cmd>] [--onto <newbase>] --root [<branch>]",
        "git rebase --continue | --abort | --skip | --edit-todo",
    ],
    options: &[
        Opt::new(Id::Onto, "", "onto", "rebase onto given branch instead of upstream").takes("revision"),
        Opt::new(Id::KeepBase, "", "keep-base", "use the merge-base of upstream and branch as the current base"),
        Opt::new(Id::NoVerify, "", "no-verify", "allow pre-rebase hook to run"),
        Opt::new(Id::Quiet, "q", "quiet", "be quiet. implies --no-stat"),
        Opt::new(Id::Verbose, "v", "verbose", "display a diffstat of what changed upstream"),
        Opt::new(Id::NoStat, "n", "no-stat", "do not show diffstat of what changed upstream"),
        Opt::new(Id::Trailer, "", "trailer", "add custom trailer(s)").takes("trailer"),
        Opt::new(Id::Signoff, "", "signoff", "add a Signed-off-by trailer to each commit"),
        Opt::new(
            Id::CommitterDateIsAuthorDate,
            "",
            "committer-date-is-author-date",
            "make committer date match author date",
        ),
        Opt::new(
            Id::ResetAuthorDate,
            "",
            "reset-author-date",
            "ignore author date and use current date",
        ),
        Opt::new(Id::IgnoreDate, "", "ignore-date", "synonym of --reset-author-date").hidden(),
        Opt::new(Id::PassC, "C", "", "passed to 'git apply'").takes("n"),
        Opt::new(Id::IgnoreWhitespace, "", "ignore-whitespace", "ignore changes in whitespace"),
        Opt::new(Id::Whitespace, "", "whitespace", "passed to 'git apply'").takes("action"),
        Opt::new(Id::ForceRebase, "f", "force-rebase", "cherry-pick all commits, even if unchanged"),
        Opt::new(Id::NoFf, "", "no-ff", "cherry-pick all commits, even if unchanged"),
        Opt::new(Id::Continue, "", "continue", "continue").mode(),
        Opt::new(Id::Skip, "", "skip", "skip current patch and continue").mode(),
        Opt::new(Id::Abort, "", "abort", "abort and check out the original branch").mode(),
        Opt::new(Id::Quit, "", "quit", "abort but keep HEAD where it is").mode(),
        Opt::new(Id::EditTodo, "", "edit-todo", "edit the todo list during an interactive rebase").mode(),
        Opt::new(Id::ShowCurrentPatch, "", "show-current-patch", "show the patch file being applied or merged").mode(),
        Opt::new(Id::Apply, "", "apply", "use apply strategies to rebase").no_negation(),
        Opt::new(Id::Merge, "m", "merge", "use merging strategies to rebase").no_negation(),
        Opt::new(Id::Interactive, "i", "interactive", "let the user edit the list of commits to rebase").no_negation(),
        Opt::new(Id::PreserveMerges, "p", "preserve-merges", "(REMOVED) was: try to recreate merges instead of ignoring them").hidden(),
        Opt::new(
            Id::RerereAutoupdate,
            "",
            "rerere-autoupdate",
            "update the index with reused conflict resolution if possible",
        ),
        Opt::new(Id::Empty, "", "empty", "how to handle commits that become empty").takes("(drop|keep|stop)").no_negation(),
        Opt::new(Id::KeepEmpty, "k", "keep-empty", "keep commits which start empty").hidden(),
        Opt::new(Id::Autosquash, "", "autosquash", "move commits that begin with squash!/fixup! under -i"),
        Opt::new(
            Id::UpdateRefs,
            "",
            "update-refs",
            "update branches that point to commits that are being rebased",
        ),
        Opt::new(Id::GpgSign, "S", "gpg-sign", "GPG-sign commits").may_take("key-id"),
        Opt::new(Id::Autostash, "", "autostash", "create a temporary stash before the operation"),
        Opt::new(Id::Exec, "x", "exec", "add exec lines after each commit of the editable list").takes("exec"),
        Opt::new(
            Id::AllowEmptyMessage,
            "",
            "allow-empty-message",
            "allow rebasing commits with empty messages",
        )
        .hidden(),
        Opt::new(Id::RebaseMerges, "r", "rebase-merges", "try to rebase merges instead of skipping them").may_take("mode"),
        Opt::new(Id::ForkPoint, "", "fork-point", "use 'merge-base --fork-point' to refine upstream"),
        Opt::new(Id::Strategy, "s", "strategy", "use the given merge strategy").takes("strategy"),
        Opt::new(Id::StrategyOption, "X", "strategy-option", "pass the argument through to the merge strategy").takes("option"),
        Opt::new(Id::Root, "", "root", "rebase all reachable commits up to the root(s)"),
        Opt::new(
            Id::RescheduleFailedExec,
            "",
            "reschedule-failed-exec",
            "automatically re-schedule any `exec` that fails",
        ),
        Opt::new(
            Id::ReapplyCherryPicks,
            "",
            "reapply-cherry-picks",
            "apply all changes, even those already present upstream",
        ),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn invalid(text: String) -> Error {
    Error::Usage { text: format!("error: {text}\n").into_bytes(), requested: false }
}

fn fold(
    event: &Event<Id>,
    options: &mut Options,
    notices: &Notices,
    gpg_sign: &mut bool,
) -> Result<()> {
    let on = !event.negated;
    match event.id {
        Id::Onto => {
            options.onto_name = if on {
                event.value.as_ref().map(|value| value.as_bytes().to_vec())
            } else {
                None
            };
        }
        Id::KeepBase => options.keep_base = on,
        Id::NoVerify => options.ok_to_skip_pre_rebase = on,
        Id::Quiet => {
            if on {
                options.flags &= !(rebase::NO_QUIET
                    | rebase::VERBOSE
                    | rebase::DIFFSTAT);
            } else {
                options.flags |= rebase::NO_QUIET
                    | rebase::VERBOSE
                    | rebase::DIFFSTAT;
            }
        }
        Id::Verbose => {
            if on {
                options.flags |= rebase::NO_QUIET
                    | rebase::VERBOSE
                    | rebase::DIFFSTAT;
            } else {
                options.flags &= !(rebase::NO_QUIET
                    | rebase::VERBOSE
                    | rebase::DIFFSTAT);
            }
        }
        Id::NoStat => {
            if on {
                options.flags &= !rebase::DIFFSTAT;
            } else {
                options.flags |= rebase::DIFFSTAT;
            }
        }
        Id::Trailer => {
            if let Some(value) = &event.value {
                options.trailer_args.push(value.as_bytes().to_vec());
            }
        }
        Id::Signoff => options.signoff = on,
        Id::CommitterDateIsAuthorDate => options.committer_date_is_author_date = on,
        Id::ResetAuthorDate | Id::IgnoreDate => options.ignore_date = on,
        Id::PassC => {
            if let Some(value) = &event.value {
                let mut word = b"-C".to_vec();
                if value.as_bytes().iter().all(u8::is_ascii_digit) {
                    word.extend_from_slice(value.as_bytes());
                } else {
                    return Err(invalid("switch `C' expects a numerical value".to_owned()));
                }
                options.git_am_opts.push(word);
            } else if on {
                options.git_am_opts.push(b"-C".to_vec());
            }
        }
        Id::IgnoreWhitespace => options.ignore_whitespace = on,
        Id::Whitespace => {
            if let Some(value) = &event.value {
                let mut word = b"--whitespace=".to_vec();
                word.extend_from_slice(value.as_bytes());
                options.git_am_opts.push(word);
            }
        }
        Id::ForceRebase => {
            if on {
                options.flags |= rebase::FORCE;
            } else {
                options.flags &= !rebase::FORCE;
            }
        }
        Id::NoFf => {
            if !event.negated {
                options.flags |= rebase::FORCE;
            } else {
                options.flags &= !rebase::FORCE;
            }
        }
        Id::Continue => options.action = if on { Action::Continue } else { Action::None },
        Id::Skip => options.action = if on { Action::Skip } else { Action::None },
        Id::Abort => options.action = if on { Action::Abort } else { Action::None },
        Id::Quit => options.action = if on { Action::Quit } else { Action::None },
        Id::EditTodo => options.action = if on { Action::EditTodo } else { Action::None },
        Id::ShowCurrentPatch => options.action = if on { Action::ShowCurrentPatch } else { Action::None },
        Id::Apply => options.set_apply()?,
        Id::Merge => options.set_merge()?,
        Id::Interactive => options.set_interactive()?,
        Id::PreserveMerges => options.preserve_merges = on,
        Id::RerereAutoupdate => {
            options.allow_rerere_autoupdate = if on { 1 } else { -1 };
        }
        Id::Empty => {
            let Some(value) = &event.value else {
                return Err(invalid("invalid value for '--empty': ''".to_owned()));
            };
            options.empty = Options::parse_empty_value(value.as_bytes(), notices)?;
        }
        Id::KeepEmpty => {
            let option = if on { "--keep-empty" } else { "--no-keep-empty" };
            options.imply_merge(option)?;
            options.keep_empty = on;
        }
        Id::Autosquash => options.autosquash = i32::from(on),
        Id::UpdateRefs => options.update_refs = i32::from(on),
        Id::GpgSign => {
            if !on {
                options.gpg_sign_opt = None;
                *gpg_sign = false;
            } else {
                let mut word = b"-S".to_vec();
                if let Some(value) = &event.value {
                    word.extend_from_slice(value.as_bytes());
                }
                options.gpg_sign_opt = Some(word);
                *gpg_sign = true;
            }
        }
        Id::Autostash => options.autostash = on,
        Id::Exec => {
            if let Some(value) = &event.value {
                options.exec.push(value.as_bytes().to_vec());
            }
        }
        Id::AllowEmptyMessage => options.allow_empty_message = on,
        Id::RebaseMerges => {
            if !on {
                options.rebase_merges = 0;
                options.rebase_cousins = 0;
            } else {
                options.rebase_merges = 1;
                options.rebase_cousins = 0;
                if let Some(value) = &event.value {
                    if value.as_bytes().is_empty() {
                        // Upstream warns about the deprecated empty argument.
                        options.parse_rebase_merges_value(b"no-rebase-cousins")?;
                    } else {
                        options.parse_rebase_merges_value(value.as_bytes())?;
                    }
                }
            }
        }
        Id::ForkPoint => {
            if on {
                options.fork_point = 1;
            } else {
                options.fork_point = 0;
            }
        }
        Id::Strategy => {
            if on {
                options.strategy = event.value.as_ref().map(|value| value.as_bytes().to_vec());
            } else {
                options.strategy = None;
            }
        }
        Id::StrategyOption => {
            if on
                && let Some(value) = &event.value
            {
                options.strategy_opts.push(value.as_bytes().to_vec());
            }
        }
        Id::Root => options.root = on,
        Id::RescheduleFailedExec => options.reschedule_failed_exec = i32::from(on),
        Id::ReapplyCherryPicks => options.reapply_cherry_picks = i32::from(on),
    }
    Ok(())
}

struct CliStrategies {
    environment: xgit_core::environment::Environment,
    is_forced_bare: bool,
}

struct StrategyShell<'a, 'w> {
    environment: &'a xgit_core::environment::Environment,
    is_forced_bare: bool,
    out: &'w mut dyn Write,
    err: &'w mut dyn Write,
}

fn report_to(err: &mut dyn Write, error: &Error) {
    let (prefix, text): (&[u8], &[u8]) = match error {
        Error::Usage { text, .. } => {
            let _ = err.write_all(text);
            return;
        }
        Error::Status(_) | Error::ClosedOutput => return,
        Error::Fatal(text) => (b"fatal: ", text),
        Error::Failed { message, .. } => (b"error: ", message),
        Error::Unsupported(what) => (b"xgit: unsupported: ", what),
    };
    let line = [prefix, &xgit_core::ctype::without_controls(text), b"\n"].concat();
    let _ = err.write_all(&line);
}

impl StrategyShell<'_, '_> {
    fn words(arguments: &[&[u8]]) -> Vec<OsString> {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        arguments.iter().map(|argument| OsString::from(OsStr::from_bytes(argument))).collect()
    }

    fn run_status(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8> {
        let words = Self::words(arguments);
        let mut inner = Context::new(self.environment.clone(), &mut *self.out);
        inner.is_forced_bare = self.is_forced_bare;
        let result = match command {
            "diff-index" => super::diff_index::run(&mut inner, &words),
            "update-index" => super::update_index::run(&mut inner, &words),
            "read-tree" => super::read_tree::run(&mut inner, &words),
            "merge-index" => super::merge_index::run(&mut inner, &words),
            "write-tree" => super::write_tree::run(&mut inner, &words),
            other => return Err(Error::unsupported(format!("strategy command {other}"))),
        };
        let _ = inner.out.flush();
        match result {
            Ok(status) => Ok(status),
            Err(error @ Error::ClosedOutput) => Err(error),
            Err(error) => {
                report_to(self.err, &error);
                Ok(error.status())
            }
        }
    }
}

impl xgit_core::merge_strategies::Shell for StrategyShell<'_, '_> {
    fn git(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8> {
        self.run_status(command, arguments)
    }

    fn capture(&mut self, command: &str, arguments: &[&[u8]]) -> Result<Vec<u8>> {
        let words = Self::words(arguments);
        let mut output = Vec::new();
        let mut inner = Context::new(self.environment.clone(), &mut output);
        inner.is_forced_bare = self.is_forced_bare;
        let result = match command {
            "diff-index" => super::diff_index::run(&mut inner, &words),
            "write-tree" => super::write_tree::run(&mut inner, &words),
            other => return Err(Error::unsupported(format!("strategy command {other}"))),
        };
        let _ = inner.out.flush();
        match result {
            Ok(_) => Ok(output),
            Err(error @ Error::ClosedOutput) => Err(error),
            Err(error) if command == "write-tree" => {
                if let Error::Status(_) = error {
                    return Err(Error::Status(1));
                }
                report_to(self.err, &error);
                Ok(output)
            }
            Err(error) => {
                report_to(self.err, &error);
                Ok(output)
            }
        }
    }

    fn echo(&mut self, line: &[u8]) -> Result<()> {
        self.out.write_all(line).map_err(|error| crate::context::write_error(&error))?;
        self.out.write_all(b"\n").map_err(|error| crate::context::write_error(&error))?;
        self.out.flush().map_err(|error| crate::context::write_error(&error))
    }

    fn error(&mut self, line: &[u8]) -> Result<()> {
        self.err.write_all(line).map_err(|error| crate::context::write_error(&error))?;
        self.err.write_all(b"\n").map_err(|error| crate::context::write_error(&error))
    }
}

impl Strategies for CliStrategies {
    fn run(
        &mut self,
        strategy: &[u8],
        arguments: &[Vec<u8>],
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> Result<u8> {
        if strategy == b"resolve" {
            let words: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
            let mut shell = StrategyShell {
                environment: &self.environment,
                is_forced_bare: self.is_forced_bare,
                out,
                err,
            };
            return xgit_core::merge_strategies::resolve(&words, &mut shell);
        }
        if strategy == b"octopus" {
            let words: Vec<OsString> = arguments
                .iter()
                .map(|argument| OsString::from(std::ffi::OsStr::from_bytes(argument)))
                .collect();
            let mut inner = Context::new(self.environment.clone(), out);
            inner.is_forced_bare = self.is_forced_bare;
            let _ = &mut *err;
            let status = super::merge_octopus::run(&mut inner, &words)?;
            let _ = inner.out.flush();
            return Ok(status);
        }
        if strategy == b"recursive" || strategy == b"ort" {
            return Err(Error::unsupported(format!(
                "merge strategy '{}'",
                String::from_utf8_lossy(strategy)
            )));
        }
        let mut program = b"git-merge-".to_vec();
        program.extend_from_slice(strategy);
        let mut words: Vec<OsString> = vec![OsString::from(
            std::ffi::OsStr::from_bytes(&program),
        )];
        for argument in arguments {
            words.push(OsString::from(std::ffi::OsStr::from_bytes(argument)));
        }
        let process = xgit_core::run_command::ChildProcess {
            class: Some("merge"),
            ..xgit_core::run_command::ChildProcess::new(&self.environment, words)
        };
        let notices = xgit_core::odb::Notices::default();
        let status = process.run(&notices);
        let mut buffer = Vec::new();
        let _ = notices.write_to(&mut buffer);
        if !buffer.is_empty() {
            let _ = err.write_all(&buffer);
        }
        if status < 0 {
            let mut text = b"cannot run git-merge-".to_vec();
            text.extend_from_slice(strategy);
            return Err(Error::Fatal(text));
        }
        Ok(status as u8)
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    if let Some(warning) = xgit_core::config::auto_comment_char_warning(
        &repository.config,
        &context.environment,
    ) {
        let _ = io::stderr().lock().write_all(&warning);
        context.environment.set(
            xgit_core::config::AUTO_COMMENT_CHAR_WARNING_ENV,
            "true",
        );
    }
    let notices = Notices::default();
    let mut options = Options::load_config(&repository.config, &notices)?;
    let mut gpg_sign = options.gpg_sign_opt.is_some();
    for event in &parsed.events {
        fold(event, &mut options, &notices, &mut gpg_sign)?;
    }
    let _ = gpg_sign;
    if options.action != Action::None
        && (parsed.events.len() > 1 || !parsed.arguments.is_empty())
    {
        return Err(SYNTAX.misuse(None));
    }
    if parsed.arguments.len() > 2 {
        return Err(SYNTAX.misuse(None));
    }
    if options.action == Action::ShowCurrentPatch {
        let merge = repository.git_dir.join("rebase-merge");
        let apply = repository.git_dir.join("rebase-apply");
        if !merge.is_dir() && !apply.is_dir() {
            return Err(Error::fatal("no rebase in progress"));
        }
        let applied = apply.is_dir() || merge.join("apply-backend").exists();
        let revision: OsString = if applied {
            let oid = std::fs::read_to_string(repository.git_dir.join("REBASE_HEAD"))
                .or_else(|_| std::fs::read_to_string(apply.join("stopped-sha")))
                .unwrap_or_else(|_| "REBASE_HEAD".to_owned());
            OsString::from(oid.trim())
        } else {
            OsString::from("REBASE_HEAD")
        };
        let trace = context.environment.get("GIT_TRACE").is_some_and(|value| {
            let text = value.to_string_lossy();
            !text.is_empty() && text != "0" && !text.eq_ignore_ascii_case("false")
        });
        if trace {
            let mut line = b"trace: built-in: git show ".to_vec();
            line.extend_from_slice(revision.as_bytes());
            line.extend_from_slice(b" --\n");
            let _ = io::stderr().lock().write_all(&line);
        }
        let words = [revision, OsString::from("--")];
        return show::run(context, &words);
    }
    context.enter_work_tree(&repository)?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let args: Vec<Vec<u8>> = parsed
        .arguments
        .iter()
        .map(|word| word.as_os_str().as_bytes().to_vec())
        .collect();
    let mut strategies = CliStrategies {
        environment: context.environment.clone(),
        is_forced_bare: context.is_forced_bare,
    };
    let mut err = io::stderr().lock();
    let result = {
        let out = &mut *context.out;
        rebase::run(
            &repository,
            &context.environment,
            &odb,
            &refs,
            &directory,
            &mut options,
            &args,
            &mut strategies,
            out,
            &mut err,
        )
    };
    drop(err);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result
}
