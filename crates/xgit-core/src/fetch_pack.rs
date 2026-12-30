//! `git fetch-pack`: requesting and receiving a pack from another repository.
//!
//! Ported from upstream `builtin/fetch-pack.c`, `fetch-pack.c`, `connected.c`,
//! `fetch-negotiator.c`, `upload-pack.c` and `connect.c`.

pub mod diag;
mod client;
mod link;
mod object_info;
mod receive;
mod shallow;

use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::config::Config;
use crate::connect::{self, ProtocolVersion};
use crate::environment::Environment;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::pktline;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

pub use object_info::{fetch_object_info, ObjectInfoResults};
pub(crate) use receive::{fetch_fsck_msg_types, fsck_objects as fetch_fsck_objects};

/// Rewrites an upload-pack command that names Git to run this binary when it speaks to a
/// local repository, as upstream runs a custom command through the shell.
pub(crate) fn local_upload_program(program: &[u8], url: &[u8]) -> Result<Vec<u8>> {
    if program == b"git-upload-pack" {
        return Ok(program.to_vec());
    }
    let local = connect::parse_connect_url(url)
        .is_ok_and(|parsed| matches!(parsed.scheme, crate::url::UrlScheme::Local | crate::url::UrlScheme::File));
    if !local {
        return Ok(program.to_vec());
    }
    let trimmed = program.iter().position(|byte| !byte.is_ascii_whitespace()).unwrap_or(program.len());
    let rest = &program[trimmed..];
    let end = rest.iter().position(|byte| byte.is_ascii_whitespace()).unwrap_or(rest.len());
    let word = &rest[..end];
    let base = word.rsplit(|&byte| byte == b'/').next().unwrap_or(word);
    let subcommand: Option<&[u8]> = match base {
        b"git" => None,
        b"git-upload-pack" => Some(b" upload-pack"),
        _ => return Ok(program.to_vec()),
    };
    let exe = crate::run_command::git_executable()
        .map_err(|error| Error::fatal(format!("cannot locate xgit: {error}")))?;
    let mut command = b"exec ".to_vec();
    crate::quote::shell_if_needed(exe.as_os_str().as_encoded_bytes(), &mut command);
    if let Some(subcommand) = subcommand {
        command.extend_from_slice(subcommand);
    }
    command.extend_from_slice(&rest[end..]);
    Ok(command)
}

/// Records a git plumbing command that runs in this process as the child upstream starts:
/// the `trace: run_command:` line when `GIT_TRACE` names a destination, and the trace2 child
/// events of `git <arguments>`. Returns the child to report how it ended.
pub(crate) fn trace_git_child(arguments: &[Vec<u8>]) -> crate::trace2::Child {
    static TRACE: crate::trace::TraceKey = crate::trace::TraceKey::new("GIT_TRACE");
    if TRACE.want() {
        let mut line = b"trace: run_command: git".to_vec();
        for argument in arguments {
            line.push(b' ');
            quote_pretty(argument, &mut line);
        }
        TRACE.printf(&line);
    }
    let words: Vec<std::ffi::OsString> = arguments
        .iter()
        .map(|argument| std::ffi::OsStr::from_bytes(argument).to_os_string())
        .collect();
    crate::trace2::child_start(&crate::trace2::ChildCommand {
        class: None,
        hook: None,
        directory: None,
        git: true,
        shell: false,
        arguments: &words,
    })
}

/// Reports the `git fetch` subprocess upstream spawns for a lazy fetch, with the arguments
/// it carries, since this implementation fetches in-process.
fn trace_promisor_fetch(args: &Args, dest: &[u8]) -> crate::trace2::Child {
    let dest = args.promisor_remote_name.as_deref().unwrap_or(dest);
    let mut arguments: Vec<Vec<u8>> = vec![
        b"-c".to_vec(),
        b"fetch.negotiationAlgorithm=noop".to_vec(),
        b"fetch".to_vec(),
        dest.to_vec(),
        b"--no-tags".to_vec(),
        b"--no-write-fetch-head".to_vec(),
        b"--recurse-submodules=no".to_vec(),
        b"--filter=blob:none".to_vec(),
        b"--stdin".to_vec(),
    ];
    if args.quiet {
        arguments.push(b"--quiet".to_vec());
    }
    trace_git_child(&arguments)
}

/// Ends the traced lazy fetch with its exit status, or 128 when the fetch failed.
struct TracedPromisorFetch(Option<crate::trace2::Child>);

impl TracedPromisorFetch {
    fn finish(&mut self, code: i32) {
        if let Some(child) = self.0.take() {
            child.exit(None, code);
        }
    }
}

impl Drop for TracedPromisorFetch {
    fn drop(&mut self) {
        self.finish(128);
    }
}

/// Upstream `sq_quote_buf_pretty`: quotes a word only when it has bytes outside letters,
/// digits and `+,-./:=@_^`; the empty word becomes `''`.
fn quote_pretty(word: &[u8], out: &mut Vec<u8>) {
    const OK: &[u8] = b"+,-./:=@_^";
    if word.is_empty() {
        out.extend_from_slice(b"''");
        return;
    }
    let plain = word.iter().all(|&byte| byte.is_ascii_alphanumeric() || OK.contains(&byte));
    if plain {
        out.extend_from_slice(word);
    } else {
        crate::quote::shell(word, out);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchStatus {
    NotMatched,
    Matched,
    UnadvertisedNotAllowed,
    RejectedShallow,
}

#[derive(Clone, Debug)]
pub struct Sought {
    pub name: Vec<u8>,
    pub oid: Oid,
    pub status: MatchStatus,
    /// A refspec named this object by id rather than by advertised ref name.
    pub exact_oid: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ref {
    pub name: Vec<u8>,
    pub oid: Oid,
    /// A refspec named this object by id rather than by advertised ref name.
    pub exact_oid: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    None,
    BlobNone,
    BlobLimit(u64),
    /// `--filter=auto`, resolved from accepted promisor remotes before fetching.
    Auto,
    /// Any other parsed filter, such as a tree depth, a sparse pattern or a combination.
    Spec(crate::list_objects::FilterOptions),
}

impl Filter {
    pub(crate) fn from_options(options: Option<crate::list_objects::FilterOptions>) -> Self {
        match options {
            None => Self::None,
            Some(crate::list_objects::FilterOptions::BlobNone) => Self::BlobNone,
            Some(crate::list_objects::FilterOptions::BlobLimit(limit)) => Self::BlobLimit(limit),
            Some(other) => Self::Spec(other),
        }
    }

    /// Parses one `--filter` specification.
    ///
    /// # Errors
    ///
    /// Fails with the message upstream prints for an invalid filter specification.
    pub fn parse(spec: &[u8]) -> Result<Self> {
        let mut parsed = None;
        crate::list_filter::parse_filter(&mut parsed, spec)?;
        Ok(Self::from_options(parsed))
    }

    /// As [`Filter::parse`], accepting `auto` where the command allows it.
    pub fn parse_allow_auto(spec: &[u8]) -> Result<Self> {
        if spec == b"auto" {
            return Ok(Self::Auto);
        }
        Self::parse(spec)
    }

    /// Parses every `--filter` specification in order, combining repeated ones as upstream
    /// does.
    ///
    /// # Errors
    ///
    /// Fails with the message upstream prints for an invalid filter specification.
    pub fn parse_all(specs: &[Vec<u8>]) -> Result<Self> {
        let mut parsed = None;
        for spec in specs {
            crate::list_filter::parse_filter(&mut parsed, spec)?;
        }
        Ok(Self::from_options(parsed))
    }

    /// As [`Filter::parse_all`], accepting `auto` where the command allows it.
    pub fn parse_all_allow_auto(specs: &[Vec<u8>]) -> Result<Self> {
        if specs.iter().any(|spec| spec.as_slice() == b"auto") {
            if specs.len() > 1 {
                return Err(Error::fatal("an 'auto' filter is incompatible with any other filter"));
            }
            return Ok(Self::Auto);
        }
        Self::parse_all(specs)
    }

    /// Resolves `--filter=auto` from the filters of accepted promisor remotes. Upstream
    /// `do_fetch_pack_v2`.
    pub fn resolve_auto(&mut self, repository: &Repository) -> Result<()> {
        if !matches!(self, Self::Auto) {
            return Ok(());
        }
        let constructed = crate::promisor::promisor_remote_construct_filter(repository)?;
        *self = Self::from_options(constructed);
        Ok(())
    }

    pub fn spec(&self) -> Option<Vec<u8>> {
        match self {
            Self::None => None,
            Self::BlobNone => Some(b"blob:none".to_vec()),
            Self::BlobLimit(limit) => Some(format!("blob:limit={limit}").into_bytes()),
            Self::Auto => Some(b"auto".to_vec()),
            Self::Spec(options) => Some(crate::list_filter::expand_filter(options)),
        }
    }

    pub fn config_name(&self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::BlobNone => Some("blob:none"),
            Self::BlobLimit(_) => Some("blob:limit"),
            Self::Auto => Some("auto"),
            Self::Spec(options) => Some(crate::list_filter::config_name(options)),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Args {
    pub uploadpack: Vec<u8>,
    pub family: connect::Family,
    pub quiet: bool,
    pub lock_pack: bool,
    pub keep_pack: bool,
    pub use_thin_pack: bool,
    pub include_tag: bool,
    pub fetch_all: bool,
    pub stdin_refs: bool,
    pub diag_url: bool,
    pub verbose: bool,
    pub depth: i64,
    pub deepen_since: Option<Vec<u8>>,
    pub deepen_not: Vec<Vec<u8>>,
    pub deepen_relative: bool,
    pub no_progress: bool,
    pub stateless_rpc: bool,
    pub pack_lockfiles: bool,
    pub check_self_contained_and_connected: bool,
    pub cloning: bool,
    pub update_shallow: bool,
    pub from_promisor: bool,
    /// Ref prefixes `fetch` asked the server for; `None` lists every ref as `fetch-pack` does.
    pub ref_prefixes: Option<Vec<Vec<u8>>>,
    pub refetch: bool,
    pub reject_shallow_remote: bool,
    pub negotiation_restrict_tips: Vec<Oid>,
    pub negotiation_include_tips: Vec<Oid>,
    pub filter: Filter,
    /// The promisor remote name a lazy fetch represents, for its trace line.
    pub promisor_remote_name: Option<Vec<u8>>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            uploadpack: b"git-upload-pack".to_vec(),
            family: connect::Family::Auto,
            quiet: false,
            lock_pack: false,
            keep_pack: false,
            use_thin_pack: false,
            include_tag: false,
            fetch_all: false,
            stdin_refs: false,
            diag_url: false,
            verbose: false,
            depth: 0,
            deepen_since: None,
            deepen_not: Vec::new(),
            deepen_relative: false,
            no_progress: false,
            stateless_rpc: false,
            pack_lockfiles: false,
            check_self_contained_and_connected: false,
            cloning: false,
            update_shallow: false,
            from_promisor: false,
            ref_prefixes: None,
            refetch: false,
            reject_shallow_remote: false,
            negotiation_restrict_tips: Vec::new(),
            negotiation_include_tips: Vec::new(),
            filter: Filter::None,
            promisor_remote_name: None,
        }
    }
}

/// Upstream `git fetch --negotiate-only`: asks the remote which commits it shares with the
/// given tips and prints one id per acknowledged commit.
#[allow(clippy::too_many_arguments)]
pub fn negotiate_only(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    url: &[u8],
    program: &[u8],
    restrict_tips: &[Oid],
    include_tips: &[Oid],
    out: &mut dyn FnMut(&[u8]) -> Result<()>,
    err: &mut dyn Write,
) -> Result<u8> {
    let config = &repository.config;
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let version_requested = connect::client_protocol_version(environment, config)?;
    let mut link = link::Link::connect(environment, config, repository, url, program, version_requested, 0)?;
    let mut acked: Vec<Oid> = Vec::new();
    let outcome = (|| -> Result<u8> {
        let mut reader = pktline::Reader::new(&mut link, HashKind::Sha1);
        reader.die_on_err = true;
        let (version, caps) = client::discover_version(&mut reader)?;
        if version != ProtocolVersion::V2 {
            let _ = err.write_all(b"warning: --negotiate-only requires protocol v2\n");
            return Ok(1);
        }
        if !caps.supports_feature(b"fetch", b"wait-for-done") {
            let _ = err.write_all(b"warning: server does not support wait-for-done\n");
            return Ok(1);
        }
        let hash = reader.hash;
        let region = crate::trace2::Region::new("fetch-pack", "negotiate_using_fetch", None);
        crate::trace2::region_enter(&region);
        let result = client::negotiate_only(
            environment,
            config,
            repository,
            directory,
            &refs,
            &odb,
            &mut reader,
            &caps,
            hash,
            restrict_tips,
            include_tips,
            &mut acked,
            err,
        );
        crate::trace2::region_leave(&region);
        result?;
        let mut lines = Vec::new();
        for oid in &acked {
            lines.extend_from_slice(format!("{oid}\n").as_bytes());
        }
        out(&lines)?;
        Ok(0)
    })();
    let status = match outcome {
        Ok(status) => status,
        Err(error) => {
            return Err(link.take_error().unwrap_or(error));
        }
    };
    if link.finish() != 0 && status == 0 {
        return Ok(1);
    }
    Ok(status)
}

pub fn add_sought_entry(sought: &mut Vec<Sought>, hash: HashKind, name: &[u8]) {
    let mut entry_name = name.to_vec();
    let mut oid = Oid::null(hash);
    let hex_len = hash.hex_len();
    if let Some(head) = name.get(..hex_len)
        && let Some(parsed) = Oid::from_hex(hash, head)
    {
        let rest = &name[hex_len..];
        if rest.first() == Some(&b' ') {
            entry_name = rest[1..].to_vec();
            oid = parsed;
        } else if rest.is_empty() {
            oid = parsed;
        }
    }
    sought.push(Sought { name: entry_name, oid, status: MatchStatus::NotMatched, exact_oid: false });
}

pub fn parse_sought_lines(sought: &mut Vec<Sought>, hash: HashKind, input: &[u8]) {
    let mut at = 0;
    while at < input.len() {
        let end = input[at..].iter().position(|&byte| byte == b'\n').map_or(input.len(), |offset| at + offset);
        add_sought_entry(sought, hash, &input[at..end]);
        at = end + 1;
    }
}

fn report_unmatched_refs(sought: &[Sought], err: &mut dyn Write) -> u8 {
    let mut ret = 0u8;
    for entry in sought {
        match entry.status {
            MatchStatus::Matched | MatchStatus::RejectedShallow => continue,
            MatchStatus::NotMatched => {
                let _ = err.write_all(b"error: no such remote ref ");
                let _ = err.write_all(&entry.name);
                let _ = err.write_all(b"\n");
                ret = 1;
            }
            MatchStatus::UnadvertisedNotAllowed => {
                let _ = err.write_all(b"error: Server does not allow request for unadvertised object ");
                let _ = err.write_all(&entry.name);
                let _ = err.write_all(b"\n");
                ret = 1;
            }
        }
    }
    ret
}

pub fn run(
    args: &Args,
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    dest: &[u8],
    mut sought: Vec<Sought>,
    out: &mut dyn FnMut(&[u8]) -> Result<()>,
    err: &mut dyn Write,
) -> Result<u8> {
    if args.diag_url {
        let text = diag::diag_url(environment, &repository.config, dest)?;
        out(&text)?;
        return Ok(0);
    }
    run_sought(args, environment, repository, directory, dest, &mut sought, out, err)
}

/// As [`run`], leaving the match and shallow-rejection status of every sought entry in
/// `sought` for the caller.
#[allow(clippy::too_many_arguments)]
pub fn run_sought(
    args: &Args,
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    dest: &[u8],
    sought: &mut Vec<Sought>,
    out: &mut dyn FnMut(&[u8]) -> Result<()>,
    err: &mut dyn Write,
) -> Result<u8> {
    let lazy = args.from_promisor && environment.get(crate::promisor::LAZY_FETCH_DEPTH).is_some();
    let mut traced = TracedPromisorFetch(lazy.then(|| trace_promisor_fetch(args, dest)));
    let config: &Config = &repository.config;
    let mut held_session = crate::transport::take_http_session(dest);
    if let Some(session) = &held_session {
        if session.dumb {
            if args.depth > 0 || args.deepen_since.is_some() {
                return Err(Error::fatal("dumb http transport does not support shallow capabilities"));
            }
            let targets: Vec<Oid> = sought
                .iter()
                .filter(|entry| !entry.oid.is_null())
                .map(|entry| entry.oid)
                .collect();
            let verbosity = if args.verbose {
                3
            } else if args.quiet {
                0
            } else {
                1
            };
            crate::http::dumb_fetch(
                environment,
                config,
                repository,
                directory,
                dest,
                verbosity,
                !args.no_progress,
                &targets,
            )?;
            for entry in sought.iter_mut() {
                if entry.status == MatchStatus::NotMatched {
                    entry.status = MatchStatus::Matched;
                }
            }
            traced.finish(0);
            return Ok(0);
        }
    }
    let (refs, odb) = (|| -> Result<_> {
        let refs = Box::new(Refs::open(repository)?);
        let odb = Box::new(Odb::open(repository, environment, directory, &refs)?);
        Ok((refs, odb))
    })()?;
    let mut session = (|| -> Result<Box<FetchSession>> {
        let version_requested = connect::client_protocol_version(environment, config)?;
        let mut effective_args = args.clone();
        let mut resume = None;
        let link = if args.stateless_rpc {
            link::Link::stdio()
        } else if let Some(session) = held_session.take() {
            effective_args.stateless_rpc = true;
            let (link, handoff) = link::Link::resume_http(session)?;
            resume = handoff;
            link
        } else if crate::transport::is_http_url(dest) {
            effective_args.stateless_rpc = true;
            link::Link::connect(environment, config, repository, dest, &args.uploadpack, version_requested, args.family.flags())?
        } else {
            link::Link::connect(environment, config, repository, dest, &args.uploadpack, version_requested, args.family.flags())?
        };
        Ok(Box::new(FetchSession { effective_args, resume, link: Some(link) }))
    })()?;
    // The stateless-rpc helper exchange runs in upstream's spawned `git fetch-pack` child.
    let _packet_identity = matches!(session.link.as_ref(), Some(link::Link::Http(_)))
        .then(|| crate::trace::packet_trace_identity_guard("fetch-pack"));
    let outcome = {
        let FetchSession { effective_args, resume, link } = &mut *session;
        let link = link.as_mut().ok_or_else(|| Error::fatal("fetch link missing"))?;
        let mut reader = pktline::Reader::new(link, HashKind::Sha1);
        reader.die_on_err = true;
        let mut args = effective_args.clone();
        let outcome = (|| -> Result<client::FetchResult> {
            let (version, caps, remote_refs, server_shallow) = (|| -> Result<_> {
                if let Some(handoff) = resume.take() {
                    reader.hash = handoff.advertisement.hash;
                    let mut caps = client::Caps::from_v2_lines(handoff.caps_lines);
                    caps.accept_promisor_remote(environment, repository)?;
                    let refs = handoff
                        .advertisement
                        .refs
                        .iter()
                        .map(|reference| Ref { name: reference.name.clone(), oid: reference.oid, exact_oid: false })
                        .collect();
                    Ok((ProtocolVersion::V2, caps, refs, Vec::new()))
                } else {
                    let (version, mut caps) = client::discover_version(&mut reader)?;
                    if version == ProtocolVersion::V2 {
                        caps.accept_promisor_remote(environment, repository)?;
                    }
                    let (remote_refs, server_shallow) = match version {
                        ProtocolVersion::V2 => {
                            let refs = match &args.ref_prefixes {
                                Some(prefixes) if prefixes.is_empty() => {
                                    client::prepare_v2_hash(&mut reader, &caps)?;
                                    Vec::new()
                                }
                                Some(prefixes) => client::get_remote_refs_v2(
                                    &mut reader,
                                    &caps,
                                    Some(prefixes),
                                    args.stateless_rpc,
                                    &mut *err,
                                )?,
                                None => client::get_remote_refs_v2(
                                    &mut reader,
                                    &caps,
                                    None,
                                    args.stateless_rpc,
                                    &mut *err,
                                )?,
                            };
                            (refs, Vec::new())
                        }
                        _ => {
                            let mut refs = Vec::new();
                            let mut shallow = Vec::new();
                            client::get_remote_heads(&mut reader, &mut caps, &mut refs, &mut shallow)?;
                            (refs, shallow)
                        }
                    };
                    Ok((version, caps, remote_refs, server_shallow))
                }
            })()?;
            args.filter.resolve_auto(repository)?;
            let args_ref: &Args = &args;
            let hash = reader.hash;
            let mut client = client::Client::new(
                args_ref,
                environment,
                config,
                repository,
                directory,
                dest,
                &refs,
                &odb,
                err,
                caps,
                hash,
            )?;
            client.fetch(&mut reader, version, remote_refs, sought, server_shallow)
        })();
        if outcome.is_ok() {
            effective_args.filter = args.filter;
        }
        outcome
    };
    let link = session.link.take().ok_or_else(|| Error::fatal("fetch link missing"))?;
    let result = finish_sought(link, &session.effective_args, outcome, sought, out, err);
    let code = match &result {
        Ok(code) => i32::from(*code),
        Err(_) => 128,
    };
    traced.finish(code);
    result
}

struct FetchSession {
    effective_args: Args,
    resume: Option<link::HttpResume>,
    link: Option<link::Link>,
}

#[allow(clippy::too_many_arguments)]
fn finish_sought(
    link: link::Link,
    args: &Args,
    outcome: Result<client::FetchResult>,
    sought: &mut Vec<Sought>,
    out: &mut dyn FnMut(&[u8]) -> Result<()>,
    err: &mut dyn Write,
) -> Result<u8> {
    let mut link = link;
    let result = match outcome {
        Ok(result) => result,
        Err(error) => {
            return Err(link.take_error().unwrap_or(error));
        }
    };
    let mut ret = u8::from(result.fetched.is_empty());
    if !result.lockfiles.is_empty() {
        let mut line = b"lock ".to_vec();
        line.extend_from_slice(&result.lockfiles[0]);
        line.push(b'\n');
        out(&line)?;
        for extra in &result.lockfiles[1..] {
            let _ = err.write_all(b"warning: Lockfile created but not reported: ");
            let _ = err.write_all(extra);
            let _ = err.write_all(b"\n");
        }
    }
    if args.check_self_contained_and_connected && result.self_contained {
        out(b"connectivity-ok\n")?;
    }
    if link.finish() != 0 {
        return Ok(1);
    }
    ret |= report_unmatched_refs(sought, err);
    for reference in &result.fetched {
        let mut line = format!("{} ", reference.oid).into_bytes();
        line.extend_from_slice(&reference.name);
        line.push(b'\n');
        out(&line)?;
    }
    Ok(ret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_specs_parse_and_expand() {
        assert_eq!(Filter::parse(b"blob:none").unwrap(), Filter::BlobNone);
        assert_eq!(Filter::parse(b"blob:limit=5").unwrap(), Filter::BlobLimit(5));
        assert_eq!(Filter::parse(b"tree:1").unwrap().spec().unwrap(), b"tree:1");
        assert_eq!(Filter::parse(b"tree:1").unwrap().config_name(), Some("tree"));
        let combined = Filter::parse_all(&[b"blob:none".to_vec(), b"tree:1".to_vec()]).unwrap();
        assert_eq!(combined.spec().unwrap(), b"combine:blob:none+tree:1");
        assert_eq!(combined.config_name(), Some("combine"));
    }

    #[test]
    fn sought_entries_split_oid_and_ref() {
        let hash = HashKind::Sha1;
        let oid = "0123456789abcdef0123456789abcdef01234567";
        let mut sought = Vec::new();
        add_sought_entry(&mut sought, hash, format!("{oid} refs/heads/main").as_bytes());
        assert_eq!(sought[0].name, b"refs/heads/main");
        assert_eq!(sought[0].oid.to_string(), oid);
        add_sought_entry(&mut sought, hash, oid.as_bytes());
        assert_eq!(sought[1].name, oid.as_bytes());
        assert_eq!(sought[1].oid.to_string(), oid);
        add_sought_entry(&mut sought, hash, b"0123456789abcdef0123456789abcdef0123456x");
        assert!(sought[2].oid.is_null());
        add_sought_entry(&mut sought, hash, b"refs/heads/main");
        assert!(sought[3].oid.is_null());
    }
}
