//! `git fetch`: download objects and refs from another repository.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::fetch::{self, Args, Family, RecurseSubmodules, TagSetting};
use xgit_core::trace;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax, integer};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Verbose,
    Quiet,
    All,
    SetUpstream,
    Append,
    Atomic,
    UploadPack,
    Force,
    Multiple,
    Tags,
    NoTags,
    Jobs,
    Prefetch,
    Prune,
    PruneTags,
    RecurseSubmodules,
    DryRun,
    Porcelain,
    WriteFetchHead,
    Keep,
    UpdateHeadOk,
    Progress,
    Depth,
    ShallowSince,
    ShallowExclude,
    Deepen,
    Unshallow,
    Refetch,
    SubmodulePrefix,
    RecurseSubmodulesDefault,
    UpdateShallow,
    Refmap,
    ServerOption,
    Ipv4,
    Ipv6,
    NegotiationRestrict,
    NegotiationTip,
    NegotiationInclude,
    NegotiateOnly,
    Filter,
    AutoMaintenance,
    AutoGc,
    ShowForcedUpdates,
    WriteCommitGraph,
    Stdin,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git fetch [<options>] [<repository> [<refspec>...]]",
        "git fetch [<options>] <group>",
        "git fetch --multiple [<options>] [(<repository>|<group>)...]",
        "git fetch --all [<options>]",
    ],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "be more verbose"),
        Opt::new(Id::Quiet, "q", "quiet", "be more quiet"),
        Opt::new(Id::All, "", "all", "fetch from all remotes"),
        Opt::new(Id::SetUpstream, "", "set-upstream", "set upstream for git pull/fetch"),
        Opt::new(Id::Append, "a", "append", "append to .git/FETCH_HEAD instead of overwriting"),
        Opt::new(Id::Atomic, "", "atomic", "use atomic transaction to update references"),
        Opt::new(Id::UploadPack, "", "upload-pack", "path to upload pack on remote end").takes("path"),
        Opt::new(Id::Force, "f", "force", "force overwrite of local reference"),
        Opt::new(Id::Multiple, "m", "multiple", "fetch from multiple remotes"),
        Opt::new(Id::Tags, "t", "tags", "fetch all tags and associated objects"),
        Opt::new(Id::NoTags, "n", "", "do not fetch all tags (--no-tags)"),
        Opt::new(Id::Jobs, "j", "jobs", "number of submodules fetched in parallel").takes("n"),
        Opt::new(Id::Prefetch, "", "prefetch", "modify the refspec to place all refs within refs/prefetch/"),
        Opt::new(Id::Prune, "p", "prune", "prune remote-tracking branches no longer on remote"),
        Opt::new(Id::PruneTags, "P", "prune-tags", "prune local tags no longer on remote and clobber changed tags"),
        Opt::new(Id::RecurseSubmodules, "", "recurse-submodules", "control recursive fetching of submodules")
            .may_take("on-demand"),
        Opt::new(Id::DryRun, "", "dry-run", "dry run"),
        Opt::new(Id::Porcelain, "", "porcelain", "machine-readable output"),
        Opt::new(Id::WriteFetchHead, "", "write-fetch-head", "write fetched references to the FETCH_HEAD file"),
        Opt::new(Id::Keep, "k", "keep", "keep downloaded pack"),
        Opt::new(Id::UpdateHeadOk, "u", "update-head-ok", "allow updating of HEAD ref"),
        Opt::new(Id::Progress, "", "progress", "force progress reporting"),
        Opt::new(Id::Depth, "", "depth", "deepen history of shallow clone").takes("depth"),
        Opt::new(Id::ShallowSince, "", "shallow-since", "deepen history of shallow repository based on time")
            .takes("time"),
        Opt::new(Id::ShallowExclude, "", "shallow-exclude", "deepen history of shallow clone, excluding ref")
            .takes("ref"),
        Opt::new(Id::Deepen, "", "deepen", "deepen history of shallow clone").takes("n"),
        Opt::new(Id::Unshallow, "", "unshallow", "convert to a complete repository").no_negation(),
        Opt::new(Id::Refetch, "", "refetch", "re-fetch without negotiating common commits").no_negation(),
        Opt::new(Id::SubmodulePrefix, "", "submodule-prefix", "prepend this to submodule path output")
            .takes("dir")
            .hidden(),
        Opt::new(Id::RecurseSubmodulesDefault, "", "recurse-submodules-default", "default for recursive fetching of submodules (lower priority than config files)")
            .takes("on-demand")
            .hidden(),
        Opt::new(Id::UpdateShallow, "", "update-shallow", "accept refs that update .git/shallow"),
        Opt::new(Id::Refmap, "", "refmap", "specify fetch refmap").takes("refmap").no_negation(),
        Opt::new(Id::ServerOption, "o", "server-option", "option to transmit").takes("server-specific"),
        Opt::new(Id::Ipv4, "4", "ipv4", "use IPv4 addresses only").no_negation(),
        Opt::new(Id::Ipv6, "6", "ipv6", "use IPv6 addresses only").no_negation(),
        Opt::new(Id::NegotiationRestrict, "", "negotiation-restrict", "report that we have only objects reachable from this object")
            .takes("revision"),
        Opt::new(Id::NegotiationTip, "", "negotiation-tip", "report that we have only objects reachable from this object")
            .takes("revision"),
        Opt::new(Id::NegotiationInclude, "", "negotiation-include", "ensure this ref is always sent as a negotiation have")
            .takes("revision"),
        Opt::new(Id::NegotiateOnly, "", "negotiate-only", "do not fetch a packfile; instead, print ancestors of negotiation tips"),
        Opt::new(Id::Filter, "", "filter", "object filtering").takes("filter-spec"),
        Opt::new(Id::AutoMaintenance, "", "auto-maintenance", "run 'maintenance --auto' after fetching"),
        Opt::new(Id::AutoGc, "", "auto-gc", "run 'maintenance --auto' after fetching"),
        Opt::new(Id::ShowForcedUpdates, "", "show-forced-updates", "check for forced-updates on all updated branches"),
        Opt::new(Id::WriteCommitGraph, "", "write-commit-graph", "write the commit-graph after fetching"),
        Opt::new(Id::Stdin, "", "stdin", "accept refspecs from stdin"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn parse_recurse(value: &[u8]) -> Result<RecurseSubmodules> {
    RecurseSubmodules::parse("--recurse-submodules", value)
}

fn fold(args: &mut Args, events: &[Event<Id>]) -> Result<()> {
    for event in events {
        let set = !event.negated;
        let bytes = || event.value.as_ref().map(|value| value.as_bytes().to_vec());
        match event.id {
            Id::Verbose => {
                if event.negated {
                    args.verbosity = 0;
                } else if args.verbosity >= 0 {
                    args.verbosity += 1;
                } else {
                    args.verbosity = 1;
                }
            }
            Id::Quiet => {
                if event.negated {
                    args.verbosity = 0;
                } else if args.verbosity <= 0 {
                    args.verbosity -= 1;
                } else {
                    args.verbosity = -1;
                }
            }
            Id::All => args.all = Some(set),
            Id::SetUpstream => args.set_upstream = set,
            Id::Append => args.append = set,
            Id::Atomic => args.atomic = set,
            Id::UploadPack => args.upload_pack = if set { bytes() } else { None },
            Id::Force => args.force = set,
            Id::Multiple => args.multiple = set,
            Id::Tags => args.tags = if set { TagSetting::Set } else { TagSetting::Unset },
            Id::NoTags => args.tags = TagSetting::Unset,
            Id::Jobs => {
                let value = event.value.as_ref().ok_or_else(|| Error::fatal("BUG: missing jobs value"))?;
                args.max_jobs = Some(integer("--jobs", value)?);
            }
            Id::Prefetch => args.prefetch = set,
            Id::Prune => args.prune = Some(set),
            Id::PruneTags => args.prune_tags = Some(set),
            Id::RecurseSubmodules => {
                if event.negated {
                    args.recurse_submodules = RecurseSubmodules::Off;
                } else {
                    args.recurse_submodules = match bytes() {
                        Some(value) => parse_recurse(&value)?,
                        None => RecurseSubmodules::On,
                    };
                }
            }
            Id::RecurseSubmodulesDefault => {
                let value = bytes().ok_or_else(|| Error::fatal("BUG: missing recurse default"))?;
                args.recurse_submodules_default = parse_recurse(&value)?;
            }
            Id::DryRun => args.dry_run = set,
            Id::Porcelain => args.porcelain = set,
            Id::WriteFetchHead => args.write_fetch_head = set,
            Id::Keep => args.keep = set,
            Id::UpdateHeadOk => args.update_head_ok = set,
            Id::Progress => args.progress = Some(set),
            Id::Depth => args.depth = if set { bytes() } else { None },
            Id::ShallowSince => args.deepen_since = if set { bytes() } else { None },
            Id::ShallowExclude => {
                if !set {
                    args.deepen_not.clear();
                } else if let Some(value) = bytes() {
                    args.deepen_not.push(value);
                }
            }
            Id::Deepen => {
                let value = event.value.as_ref().ok_or_else(|| Error::fatal("BUG: missing deepen value"))?;
                args.deepen = Some(integer("--deepen", value)?);
            }
            Id::Unshallow => args.unshallow = set,
            Id::Refetch => args.refetch = set,
            Id::SubmodulePrefix => args.submodule_prefix = bytes().unwrap_or_default(),
            Id::UpdateShallow => args.update_shallow = set,
            Id::Refmap => {
                if let Some(value) = bytes() {
                    args.refmap.push(value);
                }
            }
            Id::ServerOption => {
                if !set {
                    args.server_options.clear();
                } else if let Some(value) = bytes() {
                    args.server_options.push(value);
                }
            }
            Id::Ipv4 => args.family = Family::Ipv4,
            Id::Ipv6 => args.family = Family::Ipv6,
            Id::NegotiationRestrict | Id::NegotiationTip => {
                if !set {
                    args.negotiation_restrict.clear();
                } else if let Some(value) = bytes() {
                    args.negotiation_restrict.push(value);
                }
            }
            Id::NegotiationInclude => {
                if !set {
                    args.negotiation_include.clear();
                } else if let Some(value) = bytes() {
                    args.negotiation_include.push(value);
                }
            }
            Id::NegotiateOnly => args.negotiate_only = set,
            Id::Filter => {
                if event.negated {
                    args.filter.clear();
                    args.no_filter = true;
                } else {
                    args.no_filter = false;
                    if let Some(spec) = bytes() {
                        args.filter.push(spec);
                    }
                }
            }
            Id::AutoMaintenance | Id::AutoGc => args.enable_auto_gc = set,
            Id::ShowForcedUpdates => args.show_forced_updates = Some(set),
            Id::WriteCommitGraph => args.write_commit_graph = Some(set),
            Id::Stdin => args.stdin_refspecs = set,
        }
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    trace::packet_trace_identity("fetch");
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let mut args = Args::default();
    fold(&mut args, &parsed.events)?;
    let mut err = std::io::stderr().lock();
    fetch::run(
        &context.environment,
        &repository,
        &directory,
        &args,
        arguments,
        &parsed.arguments,
        &mut *context.out,
        &mut err,
    )
}
