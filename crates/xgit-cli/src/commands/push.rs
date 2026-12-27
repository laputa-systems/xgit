//! `git push`: update remote refs along with associated objects. Ported from upstream
//! `builtin/push.c`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::error::message;
use xgit_core::push::{self, Args, CasEvent, Family, RecurseSubmodules};
use xgit_core::send_pack::PushCertificate;
use xgit_core::trace;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

const USAGE: &str = "git push [<options>] [<repository> [<refspec>...]]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Verbose,
    Quiet,
    Repo,
    All,
    Branches,
    Mirror,
    Delete,
    Tags,
    DryRun,
    Porcelain,
    Force,
    ForceWithLease,
    ForceIfIncludes,
    RecurseSubmodules,
    Thin,
    ReceivePack,
    Exec,
    SetUpstream,
    Progress,
    Prune,
    NoVerify,
    FollowTags,
    Signed,
    Atomic,
    PushOption,
    Ipv4,
    Ipv6,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[USAGE],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "be more verbose"),
        Opt::new(Id::Quiet, "q", "quiet", "be more quiet"),
        Opt::new(Id::Repo, "", "repo", "repository").takes("repository"),
        Opt::new(Id::All, "", "all", "push all branches"),
        Opt::new(Id::Branches, "", "branches", "alias of --all"),
        Opt::new(Id::Mirror, "", "mirror", "mirror all refs"),
        Opt::new(Id::Delete, "d", "delete", "delete refs"),
        Opt::new(Id::Tags, "", "tags", "push tags (can't be used with --all or --branches or --mirror)"),
        Opt::new(Id::DryRun, "n", "dry-run", "dry run"),
        Opt::new(Id::Porcelain, "", "porcelain", "machine-readable output"),
        Opt::new(Id::Force, "f", "force", "force updates"),
        Opt::new(Id::ForceWithLease, "", "force-with-lease", "require old value of ref to be at this value")
            .may_take("<refname>:<expect>"),
        Opt::new(Id::ForceIfIncludes, "", "force-if-includes", "require remote updates to be integrated locally"),
        Opt::new(Id::RecurseSubmodules, "", "recurse-submodules", "control recursive pushing of submodules")
            .takes("(check|on-demand|no)"),
        Opt::new(Id::Thin, "", "thin", "use thin pack"),
        Opt::new(Id::ReceivePack, "", "receive-pack", "receive pack program").takes("receive-pack"),
        Opt::new(Id::Exec, "", "exec", "receive pack program").takes("receive-pack"),
        Opt::new(Id::SetUpstream, "u", "set-upstream", "set upstream for git pull/status"),
        Opt::new(Id::Progress, "", "progress", "force progress reporting"),
        Opt::new(Id::Prune, "", "prune", "prune locally removed refs"),
        Opt::new(Id::NoVerify, "", "no-verify", "bypass pre-push hook").no_negation(),
        Opt::new(Id::FollowTags, "", "follow-tags", "push missing but relevant tags"),
        Opt::new(Id::Signed, "", "signed", "GPG sign the push").may_take("(yes|no|if-asked)"),
        Opt::new(Id::Atomic, "", "atomic", "request atomic transaction on remote side"),
        Opt::new(Id::PushOption, "o", "push-option", "option to transmit").takes("server-specific"),
        Opt::new(Id::Ipv4, "4", "ipv4", "use IPv4 addresses only").no_negation(),
        Opt::new(Id::Ipv6, "6", "ipv6", "use IPv6 addresses only").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn parse_signed(event: &Event<Id>) -> Result<PushCertificate> {
    if event.negated {
        return Ok(PushCertificate::Never);
    }
    let Some(value) = event.value.as_ref() else {
        return Ok(PushCertificate::Always);
    };
    let value = value.as_bytes();
    if let Some(truth) = xgit_core::config::parse_bool(value) {
        return Ok(if truth { PushCertificate::Always } else { PushCertificate::Never });
    }
    if value.eq_ignore_ascii_case(b"if-asked") {
        return Ok(PushCertificate::IfAsked);
    }
    Err(Error::fatal(message([&"bad signed argument: " as _, &value as _])))
}

fn fold(events: &[Event<Id>]) -> Result<Args> {
    let mut args = Args::default();
    let mut verbosity = 0i32;
    for event in events {
        let on = !event.negated;
        let value = event.value.as_ref().map(|value| value.as_bytes().to_vec());
        match event.id {
            Id::Verbose => {
                if event.negated {
                    verbosity = 0;
                } else if verbosity >= 0 {
                    verbosity += 1;
                } else {
                    verbosity = 1;
                }
            }
            Id::Quiet => {
                if event.negated {
                    verbosity = 0;
                } else if verbosity <= 0 {
                    verbosity -= 1;
                } else {
                    verbosity = -1;
                }
            }
            Id::Repo => args.repo = if on { value } else { None },
            Id::All | Id::Branches => args.all = on,
            Id::Mirror => args.mirror = on,
            Id::Delete => args.delete = on,
            Id::Tags => args.tags = on,
            Id::DryRun => args.dry_run = on,
            Id::Porcelain => args.porcelain = on,
            Id::Force => args.force = on,
            Id::ForceWithLease => {
                if event.negated {
                    args.force_with_lease.push(CasEvent::Clear);
                } else if let Some(value) = value {
                    args.force_with_lease.push(CasEvent::Entry(value));
                } else {
                    args.force_with_lease.push(CasEvent::AllTracking);
                }
            }
            Id::ForceIfIncludes => args.force_if_includes = Some(on),
            Id::RecurseSubmodules => {
                if event.negated {
                    args.recurse_submodules = Some(RecurseSubmodules::Off);
                } else if let Some(value) = value {
                    if value == b"only-is-on-demand" {
                        args.recurse_only_is_on_demand = true;
                    } else {
                        args.recurse_submodules =
                            Some(push::parse_recurse_submodules("--recurse-submodules", &value)?);
                    }
                }
            }
            Id::Thin => args.thin = on,
            Id::ReceivePack | Id::Exec => {
                if on {
                    args.receivepack = value;
                } else {
                    args.receivepack = None;
                }
            }
            Id::SetUpstream => args.set_upstream = on,
            Id::Progress => args.progress = Some(on),
            Id::Prune => args.prune = on,
            Id::NoVerify => args.no_verify = on,
            Id::FollowTags => args.follow_tags = Some(on),
            Id::Signed => args.push_cert = Some(parse_signed(event)?),
            Id::Atomic => args.atomic = on,
            Id::PushOption => {
                if event.negated {
                    args.push_options.clear();
                } else if let Some(value) = value {
                    args.push_options.push(value);
                }
            }
            Id::Ipv4 => args.family = if on { Some(Family::Ipv4) } else { None },
            Id::Ipv6 => args.family = if on { Some(Family::Ipv6) } else { None },
        }
    }
    args.verbosity = verbosity;
    Ok(args)
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    trace::packet_trace_identity("push");
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let args = fold(&parsed.events)?;
    let positionals: Vec<Vec<u8>> =
        parsed.arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    let mut err = std::io::stderr().lock();
    push::run(
        &context.environment,
        &repository,
        &directory,
        &args,
        &positionals,
        &mut *context.out,
        &mut err,
    )
}
