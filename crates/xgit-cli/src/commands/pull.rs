//! `git pull`: fetch from and integrate with another repository or a local branch.
//!
//! Behavior follows upstream `builtin/pull.c`.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use xgit_core::pull::{self, ConfigSettings, Driver, Options, RebaseType};
use xgit_core::fetch::RecurseSubmodules;
use xgit_core::{Error, Result};

use crate::context::{write_error, Context};
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Verbose,
    Quiet,
    Progress,
    RecurseSubmodules,
    Rebase,
    NoDiffstat,
    Stat,
    Summary,
    CompactSummary,
    Log,
    Signoff,
    Squash,
    Commit,
    Edit,
    Cleanup,
    Ff,
    FfOnly,
    Verify,
    VerifySignatures,
    Autostash,
    Strategy,
    StrategyOption,
    GpgSign,
    AllowUnrelated,
    All,
    Append,
    UploadPack,
    Force,
    Tags,
    Prune,
    Jobs,
    DryRun,
    Keep,
    Depth,
    ShallowSince,
    ShallowExclude,
    Deepen,
    Unshallow,
    UpdateShallow,
    Refmap,
    ServerOption,
    Ipv4,
    Ipv6,
    NegotiationRestrict,
    NegotiationTip,
    NegotiationInclude,
    ShowForcedUpdates,
    SetUpstream,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git pull [<options>] [<repository> [<refspec>...]]"],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "be more verbose"),
        Opt::new(Id::Quiet, "q", "quiet", "be more quiet"),
        Opt::new(Id::Progress, "", "progress", "force progress reporting"),
        Opt::new(Id::RecurseSubmodules, "", "recurse-submodules", "control for recursive fetching of submodules")
            .may_take("on-demand"),
        Opt::group(Id::Verbose, "Options related to merging"),
        Opt::new(
            Id::Rebase,
            "r",
            "rebase",
            "incorporate changes by rebasing rather than merging",
        )
        .may_take("(false|true|merges|interactive)"),
        Opt::new(Id::NoDiffstat, "n", "", "do not show a diffstat at the end of the merge").no_negation(),
        Opt::new(Id::Stat, "", "stat", "show a diffstat at the end of the merge"),
        Opt::new(Id::Summary, "", "summary", "(synonym to --stat)").hidden(),
        Opt::new(Id::CompactSummary, "", "compact-summary", "show a compact-summary at the end of the merge"),
        Opt::new(
            Id::Log,
            "",
            "log",
            "add (at most <n>) entries from shortlog to merge commit message",
        )
        .may_take("n"),
        Opt::new(Id::Signoff, "", "signoff", "add a Signed-off-by trailer").may_take("..."),
        Opt::new(Id::Squash, "", "squash", "create a single commit instead of doing a merge"),
        Opt::new(Id::Commit, "", "commit", "perform a commit if the merge succeeds (default)"),
        Opt::new(Id::Edit, "", "edit", "edit message before committing"),
        Opt::new(Id::Cleanup, "", "cleanup", "how to strip spaces and #comments from message").takes("mode"),
        Opt::new(Id::Ff, "", "ff", "allow fast-forward"),
        Opt::new(Id::FfOnly, "", "ff-only", "abort if fast-forward is not possible").no_negation(),
        Opt::new(Id::Verify, "", "verify", "control use of pre-merge-commit and commit-msg hooks"),
        Opt::new(
            Id::VerifySignatures,
            "",
            "verify-signatures",
            "verify that the named commit has a valid GPG signature",
        ),
        Opt::new(Id::Autostash, "", "autostash", "automatically stash/stash pop before and after"),
        Opt::new(Id::Strategy, "s", "strategy", "merge strategy to use").takes("strategy"),
        Opt::new(Id::StrategyOption, "X", "strategy-option", "option for selected merge strategy")
            .takes("option=value"),
        Opt::new(Id::GpgSign, "S", "gpg-sign", "GPG sign commit").may_take("key-id"),
        Opt::new(Id::AllowUnrelated, "", "allow-unrelated-histories", "allow merging unrelated histories"),
        Opt::group(Id::Verbose, "Options related to fetching"),
        Opt::new(Id::All, "", "all", "fetch from all remotes"),
        Opt::new(Id::Append, "a", "append", "append to .git/FETCH_HEAD instead of overwriting"),
        Opt::new(Id::UploadPack, "", "upload-pack", "path to upload pack on remote end").takes("path"),
        Opt::new(Id::Force, "f", "force", "force overwrite of local branch"),
        Opt::new(Id::Tags, "t", "tags", "fetch all tags and associated objects"),
        Opt::new(Id::Prune, "p", "prune", "prune remote-tracking branches no longer on remote"),
        Opt::new(Id::Jobs, "j", "jobs", "number of submodules pulled in parallel").may_take("n"),
        Opt::new(Id::DryRun, "", "dry-run", "dry run"),
        Opt::new(Id::Keep, "k", "keep", "keep downloaded pack"),
        Opt::new(Id::Depth, "", "depth", "deepen history of shallow clone").takes("depth"),
        Opt::new(Id::ShallowSince, "", "shallow-since", "deepen history of shallow repository based on time")
            .takes("time"),
        Opt::new(Id::ShallowExclude, "", "shallow-exclude", "deepen history of shallow clone, excluding ref")
            .takes("ref"),
        Opt::new(Id::Deepen, "", "deepen", "deepen history of shallow clone").takes("n"),
        Opt::new(Id::Unshallow, "", "unshallow", "convert to a complete repository").no_negation(),
        Opt::new(Id::UpdateShallow, "", "update-shallow", "accept refs that update .git/shallow"),
        Opt::new(Id::Refmap, "", "refmap", "specify fetch refmap").takes("refmap").no_negation(),
        Opt::new(Id::ServerOption, "o", "server-option", "option to transmit").takes("server-specific"),
        Opt::new(Id::Ipv4, "4", "ipv4", "use IPv4 addresses only"),
        Opt::new(Id::Ipv6, "6", "ipv6", "use IPv6 addresses only"),
        Opt::new(
            Id::NegotiationRestrict,
            "",
            "negotiation-restrict",
            "report that we have only objects reachable from this object",
        )
        .takes("revision"),
        Opt::new(
            Id::NegotiationTip,
            "",
            "negotiation-tip",
            "alias of --negotiation-restrict",
        )
        .takes("revision"),
        Opt::new(
            Id::NegotiationInclude,
            "",
            "negotiation-include",
            "ensure this ref is always sent as a negotiation have",
        )
        .takes("revision"),
        Opt::new(
            Id::ShowForcedUpdates,
            "",
            "show-forced-updates",
            "check for forced-updates on all updated branches",
        ),
        Opt::new(Id::SetUpstream, "", "set-upstream", "set upstream for git pull/fetch"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn fold(options: &mut Options, events: &[Event<Id>]) -> Result<()> {
    for event in events {
        let negated = event.negated;
        let value = event.value.as_deref().map(OsStr::as_bytes);
        let passthru = |long: &[u8], value: Option<&[u8]>| {
            pull::passthru_long(long, if negated { None } else { value }, negated)
        };
        match event.id {
            Id::Verbose => {
                if negated {
                    options.verbosity = 0;
                } else if options.verbosity >= 0 {
                    options.verbosity += 1;
                } else {
                    options.verbosity = 1;
                }
            }
            Id::Quiet => {
                if negated {
                    options.verbosity = 0;
                } else if options.verbosity <= 0 {
                    options.verbosity -= 1;
                } else {
                    options.verbosity = -1;
                }
            }
            Id::Progress => options.progress = Some(passthru(b"progress", None)),
            Id::RecurseSubmodules => {
                if negated {
                    options.recurse_submodules_cli = RecurseSubmodules::Off;
                } else if let Some(value) = value {
                    options.recurse_submodules_cli = pull::parse_fetch_recurse(value)?;
                } else {
                    options.recurse_submodules_cli = RecurseSubmodules::On;
                }
            }
            Id::Rebase => {
                options.rebase = Some(if let Some(value) = value {
                    pull::parse_opt_rebase_value(value)?
                } else if negated {
                    RebaseType::False
                } else {
                    RebaseType::True
                });
            }
            Id::NoDiffstat => options.diffstat = Some(b"-n".to_vec()),
            Id::Stat => options.diffstat = Some(passthru(b"stat", None)),
            Id::Summary => options.diffstat = Some(passthru(b"summary", None)),
            Id::CompactSummary => options.diffstat = Some(passthru(b"compact-summary", None)),
            Id::Log => options.log = Some(passthru(b"log", value)),
            Id::Signoff => options.signoff = Some(passthru(b"signoff", value)),
            Id::Squash => options.squash = Some(passthru(b"squash", None)),
            Id::Commit => options.commit = Some(passthru(b"commit", None)),
            Id::Edit => options.edit = Some(passthru(b"edit", None)),
            Id::Cleanup => {
                options.cleanup_arg = if negated { None } else { value.map(<[u8]>::to_vec) };
            }
            Id::Ff => options.ff = Some(passthru(b"ff", None)),
            Id::FfOnly => options.ff = Some(b"--ff-only".to_vec()),
            Id::Verify => options.verify = Some(passthru(b"verify", None)),
            Id::VerifySignatures => options.verify_signatures = Some(passthru(b"verify-signatures", None)),
            Id::Autostash => options.autostash = i32::from(!negated),
            Id::Strategy => options.strategies.push(passthru(b"strategy", value)),
            Id::StrategyOption => options.strategy_opts.push(passthru(b"strategy-option", value)),
            Id::GpgSign => options.gpg_sign = Some(passthru(b"gpg-sign", value)),
            Id::AllowUnrelated => options.allow_unrelated = i32::from(!negated),
            Id::All => options.all = Some(passthru(b"all", None)),
            Id::Append => options.append = Some(passthru(b"append", None)),
            Id::UploadPack => options.upload_pack = Some(passthru(b"upload-pack", value)),
            Id::Force => {
                if negated {
                    options.force = 0;
                } else {
                    options.force = options.force.saturating_add(1);
                }
            }
            Id::Tags => options.tags = Some(passthru(b"tags", None)),
            Id::Prune => options.prune = Some(passthru(b"prune", None)),
            Id::Jobs => options.max_children = Some(passthru(b"jobs", value)),
            Id::DryRun => options.dry_run = !negated,
            Id::Keep => options.keep = Some(passthru(b"keep", None)),
            Id::Depth => options.depth = Some(passthru(b"depth", value)),
            Id::ShallowSince => options.opt_fetch.push(passthru(b"shallow-since", value)),
            Id::ShallowExclude => options.opt_fetch.push(passthru(b"shallow-exclude", value)),
            Id::Deepen => options.opt_fetch.push(passthru(b"deepen", value)),
            Id::Unshallow => options.unshallow = Some(b"--unshallow".to_vec()),
            Id::UpdateShallow => options.update_shallow = Some(passthru(b"update-shallow", None)),
            Id::Refmap => {
                if let Some(value) = value {
                    options.refmap = Some(pull::passthru_long(b"refmap", Some(value), false));
                }
            }
            Id::ServerOption => options.opt_fetch.push(passthru(b"server-option", value)),
            Id::Ipv4 => options.ipv4 = Some(passthru(b"ipv4", None)),
            Id::Ipv6 => options.ipv6 = Some(passthru(b"ipv6", None)),
            Id::NegotiationRestrict => {
                options.opt_fetch.push(passthru(b"negotiation-restrict", value));
            }
            Id::NegotiationTip => options.opt_fetch.push(passthru(b"negotiation-tip", value)),
            Id::NegotiationInclude => options.opt_fetch.push(passthru(b"negotiation-include", value)),
            Id::ShowForcedUpdates => options.show_forced_updates = i32::from(!negated),
            Id::SetUpstream => options.set_upstream = Some(passthru(b"set-upstream", None)),
        }
    }
    Ok(())
}

enum Child {
    Fetch,
    Merge,
    Rebase,
    Submodule,
}

struct CliDriver<'a> {
    environment: xgit_core::environment::Environment,
    is_forced_bare: bool,
    out: &'a mut dyn io::Write,
    err: &'a mut dyn io::Write,
}

impl CliDriver<'_> {
    fn report(&mut self, error: &Error) -> Result<()> {
        let write = |sink: &mut dyn io::Write, bytes: &[u8]| -> Result<()> {
            sink.write_all(bytes).map_err(|error| write_error(&error))
        };
        match error {
            Error::Usage { text, requested: true } => write(self.out, text),
            Error::Usage { text, requested: false } => write(self.err, text),
            Error::Status(_) | Error::ClosedOutput => Ok(()),
            Error::Fatal(text) => {
                write(self.err, &[b"fatal: ".as_slice(), &xgit_core::ctype::without_controls(text), b"\n"].concat())
            }
            Error::Failed { message, .. } => write(
                self.err,
                &[b"error: ".as_slice(), &xgit_core::ctype::without_controls(message), b"\n"].concat(),
            ),
            Error::Unsupported(what) => write(
                self.err,
                &[b"xgit: unsupported: ".as_slice(), &xgit_core::ctype::without_controls(what), b"\n"].concat(),
            ),
        }
    }

    fn child(&mut self, command: Child, arguments: &[Vec<u8>]) -> Result<u8> {
        let saved = std::env::current_dir().ok();
        let words: Vec<OsString> =
            arguments.iter().map(|word| OsString::from_vec(word.clone())).collect();
        let result = {
            let mut nested = Context::new(self.environment.clone(), &mut *self.out);
            nested.is_forced_bare = self.is_forced_bare;
            match command {
                Child::Fetch => super::fetch::run(&mut nested, &words),
                Child::Merge => super::merge::run(&mut nested, &words),
                Child::Rebase => super::rebase::run(&mut nested, &words),
                Child::Submodule => super::submodule::run(&mut nested, &words),
            }
        };
        let _ = self.out.flush();
        if let Some(saved) = saved {
            let _ = std::env::set_current_dir(saved);
        }
        match result {
            Ok(status) => Ok(status),
            Err(error @ Error::ClosedOutput) => Err(error),
            Err(error) => {
                self.report(&error)?;
                Ok(error.status())
            }
        }
    }
}

impl Driver for CliDriver<'_> {
    fn fetch(&mut self, arguments: &[Vec<u8>]) -> Result<u8> {
        self.child(Child::Fetch, arguments)
    }

    fn merge(&mut self, arguments: &[Vec<u8>]) -> Result<u8> {
        self.child(Child::Merge, arguments)
    }

    fn rebase(&mut self, arguments: &[Vec<u8>]) -> Result<u8> {
        self.child(Child::Rebase, arguments)
    }

    fn submodule(&mut self, arguments: &[Vec<u8>]) -> Result<u8> {
        self.child(Child::Submodule, arguments)
    }

    fn stdout(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes).map_err(|error| write_error(&error))
    }

    fn stderr(&mut self, bytes: &[u8]) -> Result<()> {
        self.err.write_all(bytes).map_err(|error| write_error(&error))
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    // Upstream demotes the setup requirement for a lone help word, so `git pull -h` works
    // outside a repository.
    if matches!(arguments, [word] if matches!(word.as_bytes(), b"-h" | b"--help-all"))
        && let Err(error) = SYNTAX.parse(&context.environment, arguments)
    {
        return Err(error);
    }
    let repository = context.repository()?;
    if context.environment.get("GIT_REFLOG_ACTION").is_none() {
        let mut action = b"pull".to_vec();
        for argument in arguments {
            action.push(b' ');
            action.extend_from_slice(argument.as_bytes());
        }
        context.environment.set("GIT_REFLOG_ACTION", OsString::from_vec(action));
    }
    let settings: ConfigSettings = pull::read_config(&repository.config)?;
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options::default();
    fold(&mut options, &parsed.events)?;
    let positional: Vec<Vec<u8>> =
        parsed.arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    context.enter_work_tree(&repository)?;
    let directory = context.directory()?.to_owned();
    let environment = context.environment.clone();
    let mut err = io::stderr().lock();
    let mut driver = CliDriver {
        environment: environment.clone(),
        is_forced_bare: context.is_forced_bare,
        out: &mut *context.out,
        err: &mut err,
    };
    pull::run(
        &repository,
        &environment,
        &directory,
        options,
        &settings,
        &positional,
        &mut driver,
    )
}
