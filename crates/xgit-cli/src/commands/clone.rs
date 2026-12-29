//! `git clone`: clone a repository into a new directory.
//!
//! Ported from upstream `builtin/clone.c`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::clone::{self, Options};
use xgit_core::trace;
use xgit_core::Result;

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Verbose,
    Quiet,
    Progress,
    RejectShallow,
    NoCheckout,
    Bare,
    Mirror,
    Local,
    NoHardlinks,
    Shared,
    RecurseSubmodules,
    Jobs,
    Template,
    Reference,
    ReferenceIfAble,
    Dissociate,
    Origin,
    Branch,
    Revision,
    UploadPack,
    Depth,
    ShallowSince,
    ShallowExclude,
    SingleBranch,
    Tags,
    ShallowSubmodules,
    SeparateGitDir,
    RefStorageFormat,
    ObjectStorageFormat,
    RefFormat,
    Config,
    ServerOption,
    Ipv4,
    Ipv6,
    Filter,
    AlsoFilterSubmodules,
    RemoteSubmodules,
    Sparse,
    BundleUri,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git clone [<options>] [--] <repo> [<dir>]"],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "be more verbose"),
        Opt::new(Id::Quiet, "q", "quiet", "be more quiet"),
        Opt::new(Id::Progress, "", "progress", "force progress reporting"),
        Opt::new(Id::RejectShallow, "", "reject-shallow", "don't clone shallow repository"),
        Opt::new(Id::NoCheckout, "n", "no-checkout", "don't create a checkout"),
        Opt::new(Id::Bare, "", "bare", "create a bare repository"),
        Opt::new(Id::Bare, "", "naked", "create a bare repository").hidden(),
        Opt::new(Id::Mirror, "", "mirror", "create a mirror repository (implies --bare)"),
        Opt::new(Id::Local, "l", "local", "to clone from a local repository"),
        Opt::new(Id::NoHardlinks, "", "no-hardlinks", "don't use local hardlinks, always copy"),
        Opt::new(Id::Shared, "s", "shared", "setup as shared repository"),
        Opt::new(Id::RecurseSubmodules, "", "recurse-submodules", "initialize submodules in the clone")
            .may_take("pathspec"),
        Opt::new(Id::RecurseSubmodules, "", "recursive", "initialize submodules in the clone")
            .may_take("pathspec"),
        Opt::new(Id::Jobs, "j", "jobs", "number of submodules cloned in parallel").takes("n"),
        Opt::new(Id::Template, "", "template", "directory from which templates will be used")
            .takes("template-directory"),
        Opt::new(Id::Reference, "", "reference", "reference repository").takes("repo"),
        Opt::new(Id::ReferenceIfAble, "", "reference-if-able", "reference repository").takes("repo"),
        Opt::new(Id::Dissociate, "", "dissociate", "use --reference only while cloning"),
        Opt::new(Id::Origin, "o", "origin", "use <name> instead of 'origin' to track upstream").takes("name"),
        Opt::new(Id::Branch, "b", "branch", "checkout <branch> instead of the remote's HEAD").takes("branch"),
        Opt::new(Id::Revision, "", "revision", "clone single revision <rev> and check out").takes("rev"),
        Opt::new(Id::UploadPack, "u", "upload-pack", "path to git-upload-pack on the remote").takes("path"),
        Opt::new(Id::Depth, "", "depth", "create a shallow clone of that depth").takes("depth"),
        Opt::new(Id::ShallowSince, "", "shallow-since", "create a shallow clone since a specific time")
            .takes("time"),
        Opt::new(Id::ShallowExclude, "", "shallow-exclude", "deepen history of shallow clone, excluding ref")
            .takes("ref"),
        Opt::new(Id::SingleBranch, "", "single-branch", "clone only one branch, HEAD or --branch"),
        Opt::new(Id::Tags, "", "tags", "clone tags, and make later fetches not to follow them"),
        Opt::new(Id::ShallowSubmodules, "", "shallow-submodules", "any cloned submodules will be shallow"),
        Opt::new(Id::SeparateGitDir, "", "separate-git-dir", "separate git dir from working tree")
            .takes("gitdir"),
        Opt::new(Id::RefStorageFormat, "", "ref-storage-format", "specify the reference storage format to use")
            .takes("format"),
        Opt::new(Id::ObjectStorageFormat, "", "object-storage-format", "specify the object storage format to use")
            .takes("format"),
        Opt::new(Id::RefFormat, "", "ref-format", "specify the reference storage format to use")
            .takes("format")
            .hidden(),
        Opt::new(Id::Config, "c", "config", "set config inside the new repository").takes("key=value"),
        Opt::new(Id::ServerOption, "", "server-option", "option to transmit").takes("server-specific"),
        Opt::new(Id::Ipv4, "4", "ipv4", "use IPv4 addresses only").no_negation(),
        Opt::new(Id::Ipv6, "6", "ipv6", "use IPv6 addresses only").no_negation(),
        Opt::new(Id::Filter, "", "filter", "object filtering").takes("args"),
        Opt::new(Id::AlsoFilterSubmodules, "", "also-filter-submodules", "apply partial clone filters to submodules"),
        Opt::new(
            Id::RemoteSubmodules,
            "",
            "remote-submodules",
            "any cloned submodules will use their remote-tracking branch",
        ),
        Opt::new(Id::Sparse, "", "sparse", "initialize sparse-checkout file to include only files at root"),
        Opt::new(
            Id::BundleUri,
            "",
            "bundle-uri",
            "a URI for downloading bundles before fetching from origin remote",
        )
        .takes("uri"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn fold(options: &mut Options, events: &[Event<Id>]) -> Result<()> {
    for event in events {
        let set = !event.negated;
        let value = || event.value.as_deref().map(|value| value.as_bytes().to_vec());
        match event.id {
            Id::Verbose => {
                if event.negated {
                    options.verbosity = 0;
                } else if options.verbosity >= 0 {
                    options.verbosity += 1;
                } else {
                    options.verbosity = 1;
                }
            }
            Id::Quiet => {
                if event.negated {
                    options.verbosity = 0;
                } else if options.verbosity <= 0 {
                    options.verbosity -= 1;
                } else {
                    options.verbosity = -1;
                }
            }
            Id::Progress => options.progress = Some(set),
            Id::RejectShallow => options.reject_shallow = Some(set),
            Id::NoCheckout => options.no_checkout = set,
            Id::Bare => options.bare = set,
            Id::Mirror => options.mirror = set,
            Id::Local => options.local = Some(set),
            Id::NoHardlinks => options.no_hardlinks = set,
            Id::Shared => options.shared = set,
            Id::RecurseSubmodules => {
                if !set {
                    options.recurse_submodules.clear();
                } else if let Some(value) = value() {
                    options.recurse_submodules.push(value);
                } else {
                    options.recurse_submodules.push(b".".to_vec());
                }
            }
            Id::Jobs => {
                let number = crate::options::integer("option `jobs'", event.value.as_deref().unwrap_or_default())?;
                options.max_jobs = Some(number);
            }
            Id::Template => options.template = if set { event.value.clone() } else { None },
            Id::Reference => match value() {
                Some(value) if set => options.references.push(value),
                _ => options.references.clear(),
            },
            Id::ReferenceIfAble => match value() {
                Some(value) if set => options.reference_if_able.push(value),
                _ => options.reference_if_able.clear(),
            },
            Id::Dissociate => options.dissociate = set,
            Id::Origin => options.origin = if set { value() } else { None },
            Id::Branch => options.branch = if set { value() } else { None },
            Id::Revision => options.revision = if set { value() } else { None },
            Id::UploadPack => options.upload_pack = if set { value().unwrap_or_else(|| b"git-upload-pack".to_vec()) } else { b"git-upload-pack".to_vec() },
            Id::Depth => options.depth = if set { value() } else { None },
            Id::ShallowSince => options.shallow_since = if set { value() } else { None },
            Id::ShallowExclude => match value() {
                Some(value) if set => options.shallow_exclude.push(value),
                _ => options.shallow_exclude.clear(),
            },
            Id::SingleBranch => options.single_branch = Some(set),
            Id::Tags => options.tags = set,
            Id::ShallowSubmodules => options.shallow_submodules = set,
            Id::SeparateGitDir => options.separate_git_dir = if set { event.value.clone() } else { None },
            Id::RefStorageFormat | Id::RefFormat => options.ref_storage_format = if set { event.value.clone() } else { None },
            Id::ObjectStorageFormat => options.object_storage_format = if set { event.value.clone() } else { None },
            Id::Config => match value() {
                Some(value) if set => options.configs.push(value),
                _ => options.configs.clear(),
            },
            Id::ServerOption => match value() {
                Some(value) if set => options.server_options.push(value),
                _ => options.server_options.clear(),
            },
            Id::Ipv4 => options.family = xgit_core::fetch::Family::Ipv4,
            Id::Ipv6 => options.family = xgit_core::fetch::Family::Ipv6,
            Id::Filter => {
                if !set {
                    options.filter = None;
                    options.no_filter = true;
                } else if let Some(spec) = value() {
                    if spec == b"auto" {
                        if options.filter.as_deref().is_some_and(|existing| existing != b"auto") {
                            return Err(xgit_core::Error::fatal(
                                "an 'auto' filter is incompatible with any other filter",
                            ));
                        }
                        options.filter = Some(b"auto".to_vec());
                        options.no_filter = false;
                    } else {
                        if options.filter.as_deref() == Some(b"auto".as_slice()) {
                            return Err(xgit_core::Error::fatal(
                                "an 'auto' filter is incompatible with any other filter",
                            ));
                        }
                        let mut parsed = None;
                        if let Some(existing) = &options.filter {
                            xgit_core::list_filter::parse_filter(&mut parsed, existing)?;
                        }
                        xgit_core::list_filter::parse_filter(&mut parsed, &spec)?;
                        options.filter = parsed.as_ref().map(xgit_core::list_filter::expand_filter);
                        options.no_filter = false;
                    }
                }
            }
            Id::AlsoFilterSubmodules => options.also_filter_submodules = Some(set),
            Id::RemoteSubmodules => options.remote_submodules = set,
            Id::Sparse => options.sparse = set,
            Id::BundleUri => options.bundle_uri = if set { event.value.clone() } else { None },
        }
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    trace::packet_trace_identity("clone");
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    if parsed.arguments.len() > 2 {
        return Err(SYNTAX.misuse(Some(b"Too many arguments.")));
    }
    if parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(Some(b"You must specify a repository to clone.")));
    }
    let mut options = Options::default();
    fold(&mut options, &parsed.events)?;
    let directory = context.directory()?.to_path_buf();
    let mut err = std::io::stderr();
    clone::run(
        &context.environment,
        &directory,
        options,
        &parsed.arguments,
        &mut *context.out,
        &mut err,
    )
}
