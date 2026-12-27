//! `git am`: apply patches from a mailbox. Ported from upstream `builtin/am.c`.

use std::ffi::OsString;
use std::io::{self, IsTerminal as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::am::{self, EmptyAction, Keep, Options, Resume, SignCommit, Signoff};
use xgit_core::mailinfo::QuotedCr;
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::Result;

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Interactive,
    NoVerify,
    Binary,
    Threeway,
    Quiet,
    Signoff,
    Utf8,
    Keep,
    KeepNonPatch,
    MessageId,
    KeepCr,
    Scissors,
    QuotedCr,
    Whitespace,
    IgnoreSpaceChange,
    IgnoreWhitespace,
    Directory,
    Exclude,
    Include,
    Context,
    P,
    PatchFormat,
    Reject,
    Resolvemsg,
    Continue,
    Resolved,
    Skip,
    Abort,
    Quit,
    ShowPatch,
    Retry,
    AllowEmpty,
    CommitterDateIsAuthorDate,
    IgnoreDate,
    RerereAutoupdate,
    GpgSign,
    Empty,
    Rebasing,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git am [--signoff] [--keep] [--[no-]keep-cr] [--[no-]utf8] [--[no-]verify]\n\
         \x20      [--[no-]3way] [--interactive] [--committer-date-is-author-date]\n\
         \x20      [--ignore-date] [--ignore-space-change | --ignore-whitespace]\n\
         \x20      [--whitespace=<action>] [-C<n>] [-p<n>] [--directory=<dir>]\n\
         \x20      [--exclude=<path>] [--include=<path>] [--reject] [-q | --quiet]\n\
         \x20      [--[no-]scissors] [-S[<key-id>]] [--patch-format=<format>]\n\
         \x20      [--quoted-cr=<action>]\n\
         \x20      [--empty=(stop|drop|keep)]\n\
         \x20      [(<mbox> | <Maildir>)...]",
        "git am (--continue | --skip | --abort | --quit | --retry | --show-current-patch[=(diff|raw)] | --allow-empty)",
    ],
    options: &[
        Opt::new(Id::Interactive, "i", "interactive", "run interactively"),
        Opt::new(Id::NoVerify, "n", "no-verify", "bypass pre-applypatch and applypatch-msg hooks"),
        Opt::new(Id::Binary, "b", "binary", "historical option -- no-op").hidden(),
        Opt::new(Id::Threeway, "3", "3way", "allow fall back on 3way merging if needed"),
        Opt::new(Id::Quiet, "q", "quiet", "be quiet"),
        Opt::new(Id::Signoff, "s", "signoff", "add a Signed-off-by trailer to the commit message"),
        Opt::new(Id::Utf8, "u", "utf8", "recode into utf8 (default)"),
        Opt::new(Id::Keep, "k", "keep", "pass -k flag to git-mailinfo"),
        Opt::new(Id::KeepNonPatch, "", "keep-non-patch", "pass -b flag to git-mailinfo"),
        Opt::new(Id::MessageId, "m", "message-id", "pass -m flag to git-mailinfo"),
        Opt::new(Id::KeepCr, "", "keep-cr", "pass --keep-cr flag to git-mailsplit for mbox format"),
        Opt::new(Id::Scissors, "c", "scissors", "strip everything before a scissors line"),
        Opt::new(Id::QuotedCr, "", "quoted-cr", "pass it through git-mailinfo")
            .takes("action")
            .no_negation(),
        Opt::new(Id::Whitespace, "", "whitespace", "pass it through git-apply")
            .takes("action")
            .no_negation(),
        Opt::new(Id::IgnoreSpaceChange, "", "ignore-space-change", "pass it through git-apply"),
        Opt::new(Id::IgnoreWhitespace, "", "ignore-whitespace", "pass it through git-apply"),
        Opt::new(Id::Directory, "", "directory", "pass it through git-apply")
            .takes("root")
            .no_negation(),
        Opt::new(Id::Exclude, "", "exclude", "pass it through git-apply")
            .takes("path")
            .no_negation(),
        Opt::new(Id::Include, "", "include", "pass it through git-apply")
            .takes("path")
            .no_negation(),
        Opt::new(Id::Context, "C", "", "pass it through git-apply").takes("n").no_negation(),
        Opt::new(Id::P, "p", "", "pass it through git-apply").takes("num").no_negation(),
        Opt::new(Id::PatchFormat, "", "patch-format", "format the patch(es) are in").takes("format"),
        Opt::new(Id::Reject, "", "reject", "pass it through git-apply"),
        Opt::new(Id::Resolvemsg, "", "resolvemsg", "override error message when patch failure occurs")
            .takes("message")
            .no_negation(),
        Opt::new(Id::Continue, "", "continue", "continue applying patches after resolving a conflict").mode(),
        Opt::new(Id::Resolved, "r", "resolved", "synonyms for --continue").mode(),
        Opt::new(Id::Skip, "", "skip", "skip the current patch").mode(),
        Opt::new(Id::Abort, "", "abort", "restore the original branch and abort the patching operation").mode(),
        Opt::new(Id::Quit, "", "quit", "abort the patching operation but keep HEAD where it is").mode(),
        Opt::new(Id::ShowPatch, "", "show-current-patch", "show the patch being applied")
            .may_take("(diff|raw)")
            .mode(),
        Opt::new(Id::Retry, "", "retry", "try to apply current patch again").mode(),
        Opt::new(Id::AllowEmpty, "", "allow-empty", "record the empty patch as an empty commit").mode(),
        Opt::new(Id::CommitterDateIsAuthorDate, "", "committer-date-is-author-date", "lie about committer date"),
        Opt::new(Id::IgnoreDate, "", "ignore-date", "use current timestamp for author date"),
        Opt::new(
            Id::RerereAutoupdate,
            "",
            "rerere-autoupdate",
            "update the index with reused conflict resolution if possible",
        ),
        Opt::new(Id::GpgSign, "S", "gpg-sign", "GPG-sign commits").may_take("key-id"),
        Opt::new(Id::Empty, "", "empty", "how to handle empty patches")
            .takes("(stop|drop|keep)")
            .no_negation(),
        Opt::new(Id::Rebasing, "", "rebasing", "(internal use for git-rebase)").hidden(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn only_error(text: String) -> xgit_core::Error {
    xgit_core::Error::Usage { text: format!("error: {text}\n").into_bytes(), requested: false }
}

fn value_of(event: &Event<Id>) -> &[u8] {
    event.value.as_ref().map_or(&[], |value| value.as_bytes())
}

fn fold(options: &mut Options, event: &Event<Id>) -> Result<()> {
    let negated = event.negated;
    match event.id {
        Id::Interactive => options.interactive = !negated,
        Id::NoVerify => options.no_verify = !negated,
        Id::Binary => options.binary = !negated,
        Id::Threeway => options.threeway = Some(!negated),
        Id::Quiet => options.quiet = Some(!negated),
        Id::Signoff => options.signoff = Some(if negated { Signoff::False } else { Signoff::Explicit }),
        Id::Utf8 => options.utf8 = Some(!negated),
        Id::Keep => options.keep = Some(if negated { Keep::False } else { Keep::True }),
        Id::KeepNonPatch => options.keep = Some(if negated { Keep::False } else { Keep::NonPatch }),
        Id::MessageId => options.message_id = Some(!negated),
        Id::KeepCr => options.keep_cr = Some(!negated),
        Id::Scissors => options.scissors = Some(!negated),
        Id::QuotedCr => {
            let value = value_of(event);
            let Some(action) = QuotedCr::parse(value) else {
                return Err(only_error(format!(
                    "bad action '{}' for '--quoted-cr'",
                    String::from_utf8_lossy(value)
                )));
            };
            options.quoted_cr = Some(action);
        }
        Id::Whitespace => {
            let mut token = b"--whitespace=".to_vec();
            token.extend_from_slice(value_of(event));
            options.apply_opts.push(token);
        }
        Id::IgnoreSpaceChange => options.apply_opts.push(
            if negated { b"--no-ignore-space-change".to_vec() } else { b"--ignore-space-change".to_vec() },
        ),
        Id::IgnoreWhitespace => options.apply_opts.push(
            if negated { b"--no-ignore-whitespace".to_vec() } else { b"--ignore-whitespace".to_vec() },
        ),
        Id::Directory => {
            let mut token = b"--directory=".to_vec();
            token.extend_from_slice(value_of(event));
            options.apply_opts.push(token);
        }
        Id::Exclude => {
            let mut token = b"--exclude=".to_vec();
            token.extend_from_slice(value_of(event));
            options.apply_opts.push(token);
        }
        Id::Include => {
            let mut token = b"--include=".to_vec();
            token.extend_from_slice(value_of(event));
            options.apply_opts.push(token);
        }
        Id::Context => {
            let mut token = b"-C".to_vec();
            token.extend_from_slice(value_of(event));
            options.apply_opts.push(token);
        }
        Id::P => {
            let mut token = b"-p".to_vec();
            token.extend_from_slice(value_of(event));
            options.apply_opts.push(token);
        }
        Id::PatchFormat => {
            if negated {
                options.patch_format = xgit_core::am::PatchFormat::Unknown;
            } else {
                options.patch_format = match value_of(event) {
                    b"mbox" => xgit_core::am::PatchFormat::Mbox,
                    b"stgit" => xgit_core::am::PatchFormat::Stgit,
                    b"stgit-series" => xgit_core::am::PatchFormat::StgitSeries,
                    b"hg" => xgit_core::am::PatchFormat::Hg,
                    b"mboxrd" => xgit_core::am::PatchFormat::Mboxrd,
                    other => {
                        return Err(only_error(format!(
                            "invalid value for '--patch-format': '{}'",
                            String::from_utf8_lossy(other)
                        )));
                    }
                };
            }
        }
        Id::Reject => options.apply_opts.push(
            if negated { b"--no-reject".to_vec() } else { b"--reject".to_vec() },
        ),
        Id::Resolvemsg => options.resolvemsg = Some(value_of(event).to_vec()),
        Id::Continue | Id::Resolved => options.resume = Resume::Resolved,
        Id::Skip => options.resume = Resume::Skip,
        Id::Abort => options.resume = Resume::Abort,
        Id::Quit => options.resume = Resume::Quit,
        Id::ShowPatch => {
            let mode = if negated {
                return Err(only_error("option `show-current-patch' takes no negation".to_owned()));
            } else {
                match event.value.as_ref().map(|value| value.as_bytes()) {
                    None | Some(b"raw") => Resume::ShowPatchRaw,
                    Some(b"diff") => Resume::ShowPatchDiff,
                    Some(other) => {
                        return Err(only_error(format!(
                            "invalid value for '--show-current-patch': '{}'",
                            String::from_utf8_lossy(other)
                        )));
                    }
                }
            };
            if matches!(options.resume, Resume::ShowPatchRaw | Resume::ShowPatchDiff)
                && options.resume != mode
            {
                return Err(only_error(
                    "options '--show-current-patch' cannot be used together".to_owned(),
                ));
            }
            options.resume = mode;
        }
        Id::Retry => options.resume = Resume::Apply,
        Id::AllowEmpty => options.resume = Resume::AllowEmpty,
        Id::CommitterDateIsAuthorDate => options.committer_date_is_author_date = !negated,
        Id::IgnoreDate => options.ignore_date = !negated,
        Id::RerereAutoupdate => options.rerere_autoupdate = Some(!negated),
        Id::GpgSign => {
            options.sign_commit = Some(if negated {
                SignCommit::Off
            } else {
                match event.value.as_ref() {
                    Some(value) => SignCommit::Key(value.as_bytes().to_vec()),
                    None => SignCommit::DefaultKey,
                }
            });
        }
        Id::Empty => {
            if negated {
                return Err(only_error("option `empty' takes no negation".to_owned()));
            }
            options.empty = match value_of(event) {
                b"stop" => EmptyAction::Stop,
                b"drop" => EmptyAction::Drop,
                b"keep" => EmptyAction::Keep,
                other => {
                    return Err(only_error(format!(
                        "invalid value for '--empty': '{}'",
                        String::from_utf8_lossy(other)
                    )));
                }
            };
        }
        Id::Rebasing => options.rebasing = !negated,
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options::default();
    for event in &parsed.events {
        fold(&mut options, event)?;
    }
    let repository = context.repository()?;
    let prefix = context.enter_work_tree(&repository)?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let patch_arguments: Vec<Vec<u8>> = parsed
        .arguments
        .iter()
        .map(|argument| argument.as_bytes().to_vec())
        .collect();
    let stdin_is_terminal = io::stdin().is_terminal();
    let mut stdin = io::stdin();
    let mut stderr = io::stderr().lock();
    let status = {
        let Context { environment, out, .. } = context;
        let environment = &*environment;
        let sink: &mut dyn io::Write = &mut **out;
        am::run(am::Run {
            environment,
            repository: &repository,
            odb: &odb,
            directory: &directory,
            prefix: prefix.as_bytes(),
            stdin: &mut stdin,
            stdout: sink,
            stderr: &mut stderr,
            stdin_is_terminal,
            options,
            arguments: patch_arguments,
        })
    };
    status
}
