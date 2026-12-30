//! Serving fetches: the behavior of `git upload-pack`. Ported from upstream `upload-pack.c`.

pub(crate) mod pack;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::{Config, split_key};
use crate::connect::ProtocolVersion;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::list_objects::FilterOptions;
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::pktline;
use crate::refname::RefNameOptions;
use crate::refs::{Refs, Resolution, Target};
use crate::repository::Repository;
use crate::{Error, Result};

pub(crate) const ALLOW_TIP_SHA1: u8 = 0x01;
pub(crate) const ALLOW_REACHABLE_SHA1: u8 = 0x02;
pub(crate) const ALLOW_ANY_SHA1: u8 = 0x07;
pub(crate) const INFINITE_DEPTH: i64 = 0x7fffffff;

const V0_CAPABILITIES: &str = "multi_ack thin-pack side-band side-band-64k ofs-delta shallow deepen-since deepen-not deepen-relative no-progress include-tag multi_ack_detailed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unborn {
    Advertise,
    Allow,
    Ignore,
}

#[derive(Clone, Debug)]
pub(crate) struct Policy {
    pub allow_uor: u8,
    pub allow_filter: bool,
    pub allow_filter_fallback: bool,
    pub allowed_filters: Vec<(Vec<u8>, bool)>,
    pub tree_filter_max_depth: u64,
    pub allow_ref_in_want: bool,
    pub allow_sideband_all: bool,
    pub allow_packfile_uris: bool,
    pub advertise_sid: bool,
    pub session_id: Option<Vec<u8>>,
    pub lsrefs_unborn: Unborn,
    pub advertise_object_info: bool,
    pub advertise_bundle_uris: bool,
    pub promisor_advertise: bool,
    pub keepalive: i64,
    pub pack_objects_hook: Option<Vec<u8>>,
    pub lazy_fetch_trusted: bool,
    pub user_agent: Vec<u8>,
}

impl Policy {
    pub fn read(config: &Config, protected: &Config, environment: &Environment, git_dir: &Path) -> Result<Self> {
        let mut policy = Policy {
            allow_uor: 0,
            allow_filter: false,
            allow_filter_fallback: true,
            allowed_filters: Vec::new(),
            tree_filter_max_depth: u64::MAX,
            allow_ref_in_want: false,
            allow_sideband_all: false,
            allow_packfile_uris: false,
            advertise_sid: false,
            session_id: None,
            lsrefs_unborn: Unborn::Advertise,
            advertise_object_info: false,
            advertise_bundle_uris: false,
            promisor_advertise: false,
            keepalive: 5,
            pack_objects_hook: None,
            lazy_fetch_trusted: false,
            user_agent: default_user_agent(environment),
        };
        for entry in config.entries() {
            let key = entry.key.as_slice();
            match key {
                b"uploadpack.allowtipsha1inwant" => set_flag(&mut policy.allow_uor, ALLOW_TIP_SHA1, entry.flag()?),
                b"uploadpack.allowreachablesha1inwant" => {
                    set_flag(&mut policy.allow_uor, ALLOW_REACHABLE_SHA1, entry.flag()?)
                }
                b"uploadpack.allowanysha1inwant" => set_flag(&mut policy.allow_uor, ALLOW_ANY_SHA1, entry.flag()?),
                b"uploadpack.allowfilter" => policy.allow_filter = entry.flag()?,
                b"uploadpack.allowrefinwant" => policy.allow_ref_in_want = entry.flag()?,
                b"uploadpack.allowsidebandall" => policy.allow_sideband_all = entry.flag()?,
                b"uploadpack.blobpackfileuri" => {
                    if entry.value.is_some() {
                        policy.allow_packfile_uris = true;
                    }
                }
                b"uploadpack.keepalive" => {
                    let value = entry.small_integer()?;
                    policy.keepalive = if value == 0 { -1 } else { value };
                }
                b"uploadpack.advertisebundleuris" => policy.advertise_bundle_uris = entry.flag()?,
                b"promisor.advertise" => policy.promisor_advertise = entry.flag()?,
                b"transfer.advertisesid" => policy.advertise_sid = entry.flag()?,
                b"transfer.advertiseobjectinfo" => policy.advertise_object_info = entry.flag()?,
                b"lsrefs.unborn" => {
                    let value = entry.string()?;
                    policy.lsrefs_unborn = match value {
                        b"advertise" => Unborn::Advertise,
                        b"allow" => Unborn::Allow,
                        b"ignore" => Unborn::Ignore,
                        other => {
                            return Err(Error::fatal(message([
                                &"invalid value for 'lsrefs.unborn': '" as _,
                                &other as _,
                                &"'" as _,
                            ])));
                        }
                    };
                }
                _ => {
                    if let Some((sub, key)) = split_key(key, "uploadpackfilter") {
                        let allowed = if key == b"allow" {
                            Some(entry.flag()?)
                        } else if sub == Some(b"tree".as_slice()) && key == b"maxdepth" {
                            let value = entry.size()?;
                            if value > i64::MAX as u64 {
                                return Err(Error::fatal(message([
                                    &"bad numeric config value '" as _,
                                    &entry.value.as_deref().unwrap_or_default() as _,
                                    &"'" as _,
                                ])));
                            }
                            policy.tree_filter_max_depth = value;
                            Some(true)
                        } else {
                            None
                        };
                        if let Some(flag) = allowed {
                            match sub {
                                None if key == b"allow" => policy.allow_filter_fallback = flag,
                                Some(name) => {
                                    if let Some(existing) = policy.allowed_filters.iter_mut().find(|(n, _)| n == name) {
                                        existing.1 = flag;
                                    } else {
                                        policy.allowed_filters.push((name.to_vec(), flag));
                                    }
                                }
                                None => {}
                            }
                        }
                    }
                }
            }
        }
        for entry in protected.entries() {
            if entry.key.as_slice() == b"uploadpack.packobjectshook" {
                policy.pack_objects_hook = Some(entry.string()?.to_vec());
            }
        }
        policy.lazy_fetch_trusted = lazy_fetch_trusted(protected, environment, git_dir);
        policy.allow_sideband_all |= environment.flag("GIT_TEST_SIDEBAND_ALL", false)?;
        if policy.advertise_sid {
            let mut copy = environment.clone();
            policy.session_id = Some(crate::trace2::session_id(&mut copy));
        }
        Ok(policy)
    }

    pub fn allow_hidden_refs(&self) -> bool {
        if (self.allow_uor & ALLOW_ANY_SHA1) == ALLOW_ANY_SHA1 {
            return true;
        }
        (self.allow_uor & (ALLOW_TIP_SHA1 | ALLOW_REACHABLE_SHA1)) == 0
    }
}

fn set_flag(bits: &mut u8, flag: u8, on: bool) {
    if on {
        *bits |= flag;
    } else {
        *bits &= !flag;
    }
}

fn redact_user_agent(text: &[u8]) -> Vec<u8> {
    crate::ctype::trim(text)
        .iter()
        .map(|&byte| if (0x21..=0x7e).contains(&byte) { byte } else { b'.' })
        .collect()
}

fn default_user_agent(environment: &Environment) -> Vec<u8> {
    let agent = match environment.get("GIT_USER_AGENT") {
        Some(value) => value.as_bytes().to_vec(),
        None => {
            let mut base = format!("git/{}", crate::COMPATIBLE_WITH).into_bytes();
            base.push(b'-');
            base.extend_from_slice(&redact_user_agent(rustix::system::uname().sysname().to_bytes()));
            base
        }
    };
    redact_user_agent(&agent)
}

/// Whether the protected `uploadpack.lazyFetchTrusted` list names this repository's git
/// directory, after the same path interpolation and real-path normalization upstream uses.
fn lazy_fetch_trusted(protected: &Config, environment: &Environment, git_dir: &Path) -> bool {
    let Ok(target) = crate::config::real_path(git_dir) else { return false };
    let target = target.as_os_str().as_bytes();
    let mut trusted = false;
    for entry in protected.entries() {
        if entry.key.as_slice() != b"uploadpack.lazyfetchtrusted" {
            continue;
        }
        let Some(value) = entry.value.as_deref() else {
            trusted = false;
            continue;
        };
        if value.is_empty() {
            trusted = false;
            continue;
        }
        if value == b"*" {
            trusted = true;
            continue;
        }
        let Ok(Some(allowed)) = crate::config::pathname(environment, value) else {
            continue;
        };
        let allowed = allowed.as_os_str().as_bytes();
        if allowed.first() != Some(&b'/') {
            warn_not_absolute(allowed);
            continue;
        }
        let Ok(normalized) = crate::config::real_path(Path::new(std::ffi::OsStr::from_bytes(allowed))) else {
            continue;
        };
        let normalized = normalized.as_os_str().as_bytes();
        if normalized.last() == Some(&b'*')
            && normalized.get(normalized.len().wrapping_sub(2)) == Some(&b'/')
        {
            if target.starts_with(&normalized[..normalized.len() - 1]) {
                trusted = true;
            }
        } else if target == normalized {
            trusted = true;
        }
    }
    trusted
}

fn warn_not_absolute(path: &[u8]) {
    if let Some(mut stderr) = crate::system::stderr_file() {
        let mut line = b"warning: uploadpack.lazyfetchtrusted '".to_vec();
        line.extend_from_slice(path);
        line.extend_from_slice(b"' not absolute\n");
        let _ = stderr.write_all(&line);
    }
}

pub(crate) struct HiddenRules {
    rules: Vec<Vec<u8>>,
}

impl HiddenRules {
    pub fn read(config: &Config) -> Result<Self> {
        let mut rules = Vec::new();
        for entry in config.entries() {
            let hide = entry.key.as_slice() == b"transfer.hiderefs"
                || split_key(&entry.key, "uploadpack")
                    .is_some_and(|(sub, key)| sub.is_none() && key == b"hiderefs");
            if !hide {
                continue;
            }
            let value = entry.string()?;
            let mut end = value.len();
            while end > 0 && value[end - 1] == b'/' {
                end -= 1;
            }
            rules.push(value[..end].to_vec());
        }
        Ok(Self { rules })
    }

    pub fn is_hidden(&self, name: &[u8], full: &[u8]) -> bool {
        for rule in self.rules.iter().rev() {
            let (negated, rule) = match rule.strip_prefix(b"!") {
                Some(rest) => (true, rest),
                None => (false, rule.as_slice()),
            };
            let (anchored, rule) = match rule.strip_prefix(b"^") {
                Some(rest) => (true, rest),
                None => (false, rule),
            };
            let subject = if anchored { full } else { name };
            if let Some(rest) = subject.strip_prefix(rule)
                && (rest.is_empty() || rest[0] == b'/')
            {
                return !negated;
            }
        }
        false
    }
}

pub(crate) struct Namespace {
    prefix: Vec<u8>,
}

impl Namespace {
    pub fn read(environment: &Environment) -> Result<Self> {
        let raw = environment.get("GIT_NAMESPACE").map(|value| value.as_bytes()).unwrap_or_default();
        if raw.is_empty() {
            return Ok(Self { prefix: Vec::new() });
        }
        let mut prefix = Vec::new();
        for part in raw.split(|&byte| byte == b'/') {
            if part.is_empty() {
                continue;
            }
            prefix.extend_from_slice(b"refs/namespaces/");
            prefix.extend_from_slice(part);
            prefix.push(b'/');
        }
        if prefix.last() == Some(&b'/') {
            prefix.pop();
        }
        if !crate::refname::check_refname_format(&prefix, RefNameOptions::default()) {
            return Err(Error::fatal(message([
                &"bad git namespace path \"" as _,
                &raw as _,
                &"\"" as _,
            ])));
        }
        prefix.push(b'/');
        Ok(Self { prefix })
    }

    pub fn prefix(&self) -> &[u8] {
        &self.prefix
    }

    pub fn full(&self, name: &[u8]) -> Vec<u8> {
        let mut out = self.prefix.clone();
        out.extend_from_slice(name);
        out
    }

    pub fn strip<'a>(&self, full: &'a [u8]) -> &'a [u8] {
        if self.prefix.is_empty() {
            return full;
        }
        full.strip_prefix(self.prefix.as_slice()).unwrap_or(full)
    }

    pub fn list_prefix(&self) -> Vec<u8> {
        self.full(b"refs/")
    }
}

/// Writes one packet without recording it in the client's packet trace, as upstream
/// `send_sideband` does for sideband data.
pub(crate) fn raw_packet(out: &mut dyn Write, data: &[u8]) -> Result<()> {
    let length = data.len() + 4;
    if length > pktline::MAX_PACKET {
        return Err(Error::fatal(format!("protocol error: bad line length {length}")));
    }
    let header = format!("{length:04x}");
    out.write_all(header.as_bytes())
        .and_then(|()| out.write_all(data))
        .map_err(|error| {
            if error.kind() == io::ErrorKind::BrokenPipe {
                Error::ClosedOutput
            } else {
                Error::fatal(format!("write failure: {}", errno_text(&error)))
            }
        })
}

pub(crate) fn packet(out: &mut dyn Write, data: &[u8]) -> Result<()> {
    let mut handle = out;
    pktline::write(&mut handle, data).map_err(|error| match error {
        pktline::WriteError::Io(io) if io.kind() == io::ErrorKind::BrokenPipe => Error::ClosedOutput,
        other => Error::fatal(other.message()),
    })
}

pub(crate) fn packet_line(out: &mut dyn Write, line: &[u8]) -> Result<()> {
    let mut data = line.to_vec();
    data.push(b'\n');
    packet(out, &data)
}

pub(crate) fn flush(out: &mut dyn Write) -> Result<()> {
    let mut handle = out;
    pktline::write_flush(&mut handle).map_err(|error| {
        if error.kind() == io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!("write failure: {}", errno_text(&error)))
        }
    })
}

pub(crate) fn delim(out: &mut dyn Write) -> Result<()> {
    let mut handle = out;
    pktline::write_delim(&mut handle).map_err(|error| {
        if error.kind() == io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!("write failure: {}", errno_text(&error)))
        }
    })
}

pub(crate) fn flush_output(out: &mut dyn Write) -> Result<()> {
    out.flush().map_err(|error| {
        if error.kind() == io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!("write failure: {}", errno_text(&error)))
        }
    })
}

pub(crate) fn sideband(out: &mut dyn Write, band: u8, data: &[u8], packet_max: usize) -> Result<()> {
    let chunk = packet_max.saturating_sub(5).max(1);
    for part in data.chunks(chunk) {
        let mut line = Vec::with_capacity(part.len() + 1);
        line.push(band);
        line.extend_from_slice(part);
        raw_packet(out, &line)?;
    }
    Ok(())
}

pub(crate) struct PacketWriter<'a> {
    pub out: &'a mut dyn Write,
    pub sideband: bool,
}

impl PacketWriter<'_> {
    pub fn write(&mut self, line: &[u8]) -> Result<()> {
        if self.sideband {
            let mut data = Vec::with_capacity(line.len() + 1);
            data.push(1);
            data.extend_from_slice(line);
            raw_packet(self.out, &data)
        } else {
            packet(self.out, line)
        }
    }

    pub fn write_line(&mut self, line: &[u8]) -> Result<()> {
        let mut data = line.to_vec();
        data.push(b'\n');
        self.write(&data)
    }

    pub fn error(&mut self, text: &[u8]) -> Result<()> {
        let mut data = if self.sideband { vec![3] } else { b"ERR ".to_vec() };
        data.extend_from_slice(text);
        if self.sideband {
            raw_packet(self.out, &data)
        } else {
            packet(self.out, &data)
        }
    }

    pub fn flush(&mut self) -> Result<()> {
        flush(self.out)
    }

    pub fn delim(&mut self) -> Result<()> {
        delim(self.out)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RefEntry {
    pub name: Vec<u8>,
    pub full_name: Vec<u8>,
    pub oid: Oid,
    pub is_symbolic: bool,
}

pub(crate) struct Service {
    pub repository: Repository,
    pub environment: Environment,
    pub directory: PathBuf,
    pub hash: HashKind,
    pub odb: Odb,
    pub refs: Refs,
    pub policy: Policy,
    pub hidden: HiddenRules,
    pub namespace: Namespace,
    pub repo_shallow_active: bool,
    pub repo_shallows: BTreeSet<Oid>,
    /// The `promisor-remote` capability value, when the server advertises one.
    pub promisor_info: Option<Vec<u8>>,
}

impl Service {
    pub fn open(repository: Repository, environment: Environment, directory: &Path) -> Result<Self> {
        let protected = Config::load_protected(&environment)?;
        let policy = Policy::read(&repository.config, &protected, &environment, &repository.git_dir)?;
        let hidden = HiddenRules::read(&repository.config)?;
        let namespace = Namespace::read(&environment)?;
        let hash = repository.format.hash;
        let refs = Refs::open(&repository)?;
        let lazy_ok = match environment.get("GIT_NO_LAZY_FETCH") {
            Some(value) => {
                let text = value.as_bytes();
                text == b"0" || text.eq_ignore_ascii_case(b"false") || text.eq_ignore_ascii_case(b"no")
            }
            None => policy.lazy_fetch_trusted,
        };
        let mut service_environment = environment;
        if !lazy_ok {
            service_environment.set("GIT_NO_LAZY_FETCH", "1");
        }
        let odb = Odb::open(&repository, &service_environment, directory, &refs)?.without_replacements();
        let promisor_info = if policy.promisor_advertise {
            crate::promisor::promisor_remote_info(&repository)?
        } else {
            None
        };
        let (repo_shallow_active, repo_shallows) =
            crate::shallow::repository_shallows(&repository, &service_environment, directory, hash)?;
        Ok(Self {
            repository,
            environment: service_environment,
            directory: directory.to_owned(),
            hash,
            odb,
            refs,
            policy,
            hidden,
            namespace,
            repo_shallow_active,
            repo_shallows,
            promisor_info,
        })
    }

    pub fn head_target(&self) -> Result<Option<Vec<u8>>> {
        let full = self.namespace.full(b"HEAD");
        match self.refs.read(&full)? {
            Some(Target::Symbolic(name)) => {
                if self.namespace.prefix().is_empty() {
                    return Ok(Some(name));
                }
                let prefix = self.namespace.prefix();
                let stripped = name.get(..).and_then(|full| full.strip_prefix(prefix)).map(<[u8]>::to_vec);
                Ok(stripped)
            }
            _ => Ok(None),
        }
    }

    pub fn head_oid(&self) -> Result<Option<Oid>> {
        let full = self.namespace.full(b"HEAD");
        match self.refs.resolve(&full)? {
            Resolution::Found { oid, .. } if !oid.is_null() => Ok(Some(oid)),
            _ => Ok(None),
        }
    }

    pub fn refs_list(&self) -> Result<Vec<RefEntry>> {
        let prefix = self.namespace.list_prefix();
        let ref_paranoia = self.environment.flag("GIT_REF_PARANOIA", true)?;
        let mut refs = Vec::new();
        for reference in self.refs.list_advertised(&prefix, ref_paranoia)? {
            let name = self.namespace.strip(&reference.name).to_vec();
            refs.push(RefEntry {
                name,
                full_name: reference.name,
                oid: reference.oid,
                is_symbolic: reference.is_symbolic,
            });
        }
        Ok(refs)
    }

    pub fn peeled(&self, oid: &Oid) -> Result<Option<Oid>> {
        let Some(info) = self.odb.info(oid).map_err(Error::from)? else { return Ok(None) };
        if info.kind != ObjectKind::Tag {
            return Ok(None);
        }
        Ok(self.odb.peel_tags(oid).map_err(Error::from)?.map(|(target, _)| target))
    }

    pub fn object_kind(&self, oid: &Oid) -> Result<Option<ObjectKind>> {
        match self.odb.info(oid) {
            Ok(Some(info)) => Ok(Some(info.kind)),
            Ok(None) => Ok(None),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    pub fn resolve_namespaced(&self, reference: &[u8]) -> Result<Option<Oid>> {
        let full = self.namespace.full(reference);
        match self.refs.resolve(&full)? {
            Resolution::Found { oid, .. } if !oid.is_null() => Ok(Some(oid)),
            _ => Ok(None),
        }
    }

    pub fn is_hidden_ref(&self, name: &[u8], full: &[u8]) -> bool {
        self.hidden.is_hidden(name, full)
    }

}

pub(crate) fn server_protocol_version(environment: &Environment) -> ProtocolVersion {
    let mut version = ProtocolVersion::V0;
    if let Some(value) = environment.get("GIT_PROTOCOL") {
        for item in value.as_bytes().split(|&byte| byte == b':') {
            if let Some(rest) = item.strip_prefix(b"version=") {
                let parsed = match rest {
                    b"0" => ProtocolVersion::V0,
                    b"1" => ProtocolVersion::V1,
                    b"2" => ProtocolVersion::V2,
                    _ => continue,
                };
                if parsed > version {
                    version = parsed;
                }
            }
        }
    }
    crate::trace2::data_integer("transfer", None, "negotiated-version", i64::from(version.number()));
    version
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MultiAck {
    None,
    Multi,
    Detailed,
}

pub(crate) struct UploadData {
    pub want_obj: Vec<Oid>,
    pub wanted: HashSet<Oid>,
    pub have_obj: Vec<Oid>,
    pub they_have: HashSet<Oid>,
    pub wanted_refs: Vec<(Vec<u8>, Oid)>,
    pub client_shallows: Vec<Oid>,
    pub client_shallow_flag: HashSet<Oid>,
    pub not_shallow: HashSet<Oid>,
    pub registered_shallows: BTreeSet<Oid>,
    pub depth: i64,
    pub deepen_since: Option<u64>,
    pub deepen_not: Vec<Oid>,
    pub deepen_rev_list: bool,
    pub deepen_relative: bool,
    pub oldest_have: i64,
    pub multi_ack: MultiAck,
    pub no_done: bool,
    pub stateless_rpc: bool,
    pub use_sideband: usize,
    pub use_thin_pack: bool,
    pub use_ofs_delta: bool,
    pub no_progress: bool,
    pub use_include_tag: bool,
    pub filter: Option<FilterOptions>,
    pub filter_capability_requested: bool,
    pub done: bool,
    pub wait_for_done: bool,
    pub seen_haves: bool,
    pub sent_ready: bool,
    pub our_refs: HashSet<Oid>,
    pub hidden_refs: HashSet<Oid>,
    pub sent_capabilities: bool,
    pub sent_shallows: HashSet<Oid>,
    pub extra_edge: Vec<Oid>,
    pub shallow_nr: usize,
    pub uri_protocols: Vec<Vec<u8>>,
}

impl UploadData {
    pub fn new(service: &Service) -> Self {
        Self {
            want_obj: Vec::new(),
            wanted: HashSet::new(),
            have_obj: Vec::new(),
            they_have: HashSet::new(),
            wanted_refs: Vec::new(),
            client_shallows: Vec::new(),
            client_shallow_flag: HashSet::new(),
            not_shallow: HashSet::new(),
            registered_shallows: service.repo_shallows.clone(),
            depth: 0,
            deepen_since: None,
            deepen_not: Vec::new(),
            deepen_rev_list: false,
            deepen_relative: false,
            oldest_have: 0,
            multi_ack: MultiAck::None,
            no_done: false,
            stateless_rpc: false,
            use_sideband: 0,
            use_thin_pack: false,
            use_ofs_delta: false,
            no_progress: false,
            use_include_tag: false,
            filter: None,
            filter_capability_requested: false,
            done: false,
            wait_for_done: false,
            seen_haves: false,
            sent_ready: false,
            our_refs: HashSet::new(),
            hidden_refs: HashSet::new(),
            sent_capabilities: false,
            sent_shallows: HashSet::new(),
            extra_edge: Vec::new(),
            shallow_nr: 0,
            uri_protocols: Vec::new(),
        }
    }

    pub(crate) fn is_our_ref(&self, service: &Service, oid: &Oid) -> bool {
        self.our_refs.contains(oid)
            || (!service.policy.allow_hidden_refs() && self.hidden_refs.contains(oid))
    }

    pub(crate) fn mark_our_ref(&mut self, service: &Service, name: &[u8], full: &[u8], oid: &Oid) -> bool {
        if service.is_hidden_ref(name, full) {
            self.hidden_refs.insert(*oid);
            true
        } else {
            self.our_refs.insert(*oid);
            false
        }
    }

    pub(crate) fn register_shallow(&mut self, oid: Oid) {
        self.registered_shallows.insert(oid);
    }

    pub(crate) fn unregister_shallow(&mut self, oid: &Oid) {
        self.registered_shallows.remove(oid);
    }
}

pub(crate) fn parse_oid_and_rest(hash: HashKind, text: &[u8]) -> Option<(Oid, &[u8])> {
    let (hex, rest) = text.split_at_checked(hash.hex_len())?;
    Some((Oid::from_hex(hash, hex)?, rest))
}

fn feature_value<'a>(list: &'a [u8], feature: &[u8]) -> Option<(&'a [u8], Option<&'a [u8]>)> {
    let len = feature.len();
    let mut at = 0usize;
    while at < list.len() {
        if let Some(found) = list[at..].windows(len).position(|window| window == feature) {
            let position = at + found;
            let before_ok = position == 0 || list[position - 1].is_ascii_whitespace();
            if before_ok {
                let after = position + len;
                match list.get(after) {
                    None => return Some((&list[position..after], None)),
                    Some(byte) if byte.is_ascii_whitespace() => return Some((&list[position..after], None)),
                    Some(b'=') => {
                        let value_start = after + 1;
                        let end = list[value_start..]
                            .iter()
                            .position(|byte| byte.is_ascii_whitespace())
                            .map_or(list.len(), |offset| value_start + offset);
                        return Some((&list[position..after], Some(&list[value_start..end])));
                    }
                    _ => {}
                }
            }
            at = position + 1;
        } else {
            break;
        }
    }
    None
}

fn has_feature(list: &[u8], feature: &[u8]) -> bool {
    feature_value(list, feature).is_some()
}

fn parse_deepen_number(text: &[u8]) -> Option<i64> {
    let (value, rest) = crate::number::strtoul(text, crate::number::Radix::Detect);
    if !rest.is_empty() || rest.len() == text.len() || value > i64::MAX as u64 {
        return None;
    }
    Some(value as i64)
}

fn parse_deepen_since(text: &[u8]) -> Option<u64> {
    let (value, rest) = crate::number::strtoul(text, crate::number::Radix::Detect);
    if !rest.is_empty() || rest.len() == text.len() || value == u64::MAX {
        return None;
    }
    Some(value)
}

pub(crate) fn filter_config_name(filter: &FilterOptions) -> &'static str {
    crate::list_filter::config_name(filter)
}

fn filter_allowed(policy: &Policy, name: &[u8]) -> bool {
    policy
        .allowed_filters
        .iter()
        .find(|(candidate, _)| candidate.as_slice() == name)
        .map_or(policy.allow_filter_fallback, |(_, allowed)| *allowed)
}

pub(crate) fn check_filter(policy: &Policy, filter: &FilterOptions) -> Option<Vec<u8>> {
    let name = filter_config_name(filter);
    if !filter_allowed(policy, name.as_bytes()) {
        return Some(format!("filter '{name}' not supported").into_bytes());
    }
    match filter {
        FilterOptions::TreeDepth(depth) => {
            if *depth > policy.tree_filter_max_depth {
                return Some(
                    format!(
                        "tree filter allows max depth {}, but got {depth}",
                        policy.tree_filter_max_depth
                    )
                    .into_bytes(),
                );
            }
            None
        }
        FilterOptions::Combine(parts) => parts.iter().find_map(|part| check_filter(policy, part)),
        _ => None,
    }
}

pub(crate) fn parse_filter_option(existing: &mut Option<FilterOptions>, raw: &[u8]) -> Result<()> {
    if existing.is_some() {
        return Err(Error::fatal("multiple filter-specs cannot be combined"));
    }
    crate::list_filter::parse_filter(existing, raw)
}

fn commit_headers(service: &Service, oid: &Oid) -> Result<crate::commit_object::Headers> {
    let object = match service.odb.read(oid) {
        Ok(Some(object)) if object.kind == ObjectKind::Commit => object,
        Ok(_) | Err(ReadError::Corrupt(_)) => {
            return Err(Error::Fatal(format!("unable to parse commit {oid}").into_bytes()));
        }
        Err(ReadError::Failed(error)) => return Err(error),
    };
    crate::commit_object::Headers::parse(oid, &object.data)
}

fn raw_parents(service: &Service, oid: &Oid) -> Result<Vec<Oid>> {
    Ok(commit_headers(service, oid)?.parents)
}

fn peel_to_commit(service: &Service, oid: &Oid) -> Result<Option<Oid>> {
    let Some((target, object)) = service.odb.peel_tags(oid).map_err(Error::from)? else { return Ok(None) };
    Ok((object.kind == ObjectKind::Commit).then_some(target))
}

impl UploadData {
    pub(crate) fn send_shallow(&mut self, writer: &mut PacketWriter<'_>, borders: &[Oid]) -> Result<()> {
        for oid in borders {
            if self.client_shallow_flag.contains(oid) || self.not_shallow.contains(oid) {
                continue;
            }
            writer.write(format!("shallow {oid}").as_bytes())?;
            self.register_shallow(*oid);
            self.sent_shallows.insert(*oid);
            self.shallow_nr += 1;
        }
        Ok(())
    }

    pub(crate) fn send_unshallow(&mut self, writer: &mut PacketWriter<'_>, service: &Service) -> Result<()> {
        let client = self.client_shallows.clone();
        for oid in client {
            if self.not_shallow.contains(&oid) {
                writer.write(format!("unshallow {oid}").as_bytes())?;
                self.client_shallow_flag.remove(&oid);
                self.unregister_shallow(&oid);
                for parent in raw_parents(service, &oid)? {
                    if self.wanted.insert(parent) {
                        self.want_obj.push(parent);
                    }
                }
                self.extra_edge.push(oid);
            }
            self.register_shallow(oid);
        }
        Ok(())
    }

    pub(crate) fn deepen(&mut self, writer: &mut PacketWriter<'_>, service: &Service, depth: i64) -> Result<()> {
        if depth == INFINITE_DEPTH && !service.repo_shallow_active {
            for oid in &self.client_shallows {
                self.not_shallow.insert(*oid);
            }
        } else {
            let walk = crate::shallow::shallow_commits(
                &service.odb,
                &self.registered_shallows,
                service.repo_shallow_active,
                &self.want_obj,
                &self.client_shallows,
                self.deepen_relative,
                depth,
            )?;
            for oid in &walk.interior {
                self.not_shallow.insert(*oid);
            }
            self.send_shallow(writer, &walk.borders)?;
        }
        self.send_unshallow(writer, service)
    }

    fn deepen_by_rev_list(&mut self, writer: &mut PacketWriter<'_>, service: &Service) -> Result<()> {
        struct Commits {
            found: Vec<Oid>,
        }
        impl crate::list_objects::TraversalSink for Commits {
            fn show_commit(&mut self, commit: &crate::revwalk::RevCommit) -> Result<()> {
                self.found.push(commit.oid);
                Ok(())
            }
            fn show_object(&mut self, _oid: Oid, _kind: ObjectKind, _path: &[u8]) -> Result<()> {
                Ok(())
            }
            fn show_edge(&mut self, _oid: Oid) -> Result<()> {
                Ok(())
            }
            fn trace_skip_tree(&mut self, _path: &[u8]) -> Result<()> {
                Ok(())
            }
        }
        let mut revision = crate::revwalk::Revision::new(
            &service.odb,
            &service.repository,
            &service.environment,
            &service.directory,
            &service.refs,
            &service.repository.config,
        );
        {
            let options = revision.options_mut();
            options.tree_objects = false;
            options.blob_objects = false;
            if let Some(since) = self.deepen_since {
                options.max_age = i64::try_from(since).unwrap_or(i64::MAX);
            }
        }
        for oid in &self.want_obj {
            let hex = oid.to_string();
            if !revision.add_revision_arg(hex.as_bytes(), 0)? {
                return Err(Error::fatal(format!("bad revision '{hex}'")));
            }
        }
        for oid in &self.deepen_not {
            let hex = oid.to_string();
            if !revision.add_revision_arg(hex.as_bytes(), crate::revwalk::UNINTERESTING)? {
                return Err(Error::fatal(format!("bad revision '{hex}'")));
            }
        }
        revision.prepare().map_err(|_| Error::fatal("revision walk setup failed"))?;
        let mut sink = Commits { found: Vec::new() };
        crate::list_objects::traverse_commit_list_filtered(&mut revision, &mut sink, false)?;
        if sink.found.is_empty() {
            return Err(Error::fatal("no commits selected for shallow requests"));
        }
        let all: HashSet<Oid> = sink.found.iter().copied().collect();
        for oid in &sink.found {
            self.not_shallow.insert(*oid);
        }
        let mut borders = Vec::new();
        for oid in &sink.found {
            let parents = if self.registered_shallows.contains(oid) {
                Vec::new()
            } else {
                raw_parents(service, oid)?
            };
            if parents.iter().any(|parent| !all.contains(parent)) {
                borders.push(*oid);
                self.not_shallow.remove(oid);
            }
        }
        self.send_shallow(writer, &borders)?;
        self.send_unshallow(writer, service)
    }

    pub(crate) fn send_shallow_list(&mut self, writer: &mut PacketWriter<'_>, service: &Service) -> Result<bool> {
        if self.depth > 0 && self.deepen_rev_list {
            return Err(Error::fatal(
                "git upload-pack: deepen and deepen-since (or deepen-not) cannot be used together",
            ));
        }
        let mut sent = false;
        if self.depth > 0 {
            self.deepen(writer, service, self.depth)?;
            sent = true;
        } else if self.deepen_rev_list {
            self.deepen_by_rev_list(writer, service)?;
            sent = true;
        } else {
            for oid in self.client_shallows.clone() {
                self.register_shallow(oid);
            }
        }
        self.shallow_nr += self.client_shallows.len();
        Ok(sent)
    }

    fn want_reaches_have(&mut self, service: &Service, want: &Oid, cache: &mut HashSet<Oid>) -> Result<bool> {
        let Some(base) = peel_to_commit(service, want)? else { return Ok(true) };
        if cache.contains(&base) {
            return Ok(true);
        }
        let mut dates: HashMap<Oid, i64> = HashMap::new();
        let mut seen: HashSet<Oid> = HashSet::new();
        let mut stack = vec![base];
        while let Some(oid) = stack.pop() {
            if !seen.insert(oid) {
                continue;
            }
            if self.they_have.contains(&oid) {
                cache.insert(base);
                return Ok(true);
            }
            let date = match dates.get(&oid) {
                Some(date) => *date,
                None => {
                    let headers = match commit_headers(service, &oid) {
                        Ok(headers) => headers,
                        Err(_) => return Ok(false),
                    };
                    dates.insert(oid, headers.date);
                    headers.date
                }
            };
            if self.oldest_have != 0 && date < self.oldest_have {
                continue;
            }
            let headers = commit_headers(service, &oid)?;
            for parent in headers.parents {
                if self.they_have.contains(&parent) {
                    cache.insert(base);
                    return Ok(true);
                }
                if !seen.contains(&parent) {
                    stack.push(parent);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn ok_to_give_up(&mut self, service: &Service) -> Result<bool> {
        if self.have_obj.is_empty() {
            return Ok(false);
        }
        let mut cache = HashSet::new();
        for want in self.want_obj.clone() {
            if !self.want_reaches_have(service, &want, &mut cache)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn got_oid(&mut self, service: &Service, oid: Oid) -> Result<bool> {
        let exists = service.odb.exists(&oid).map_err(Error::from)?;
        if !exists {
            return Ok(false);
        }
        if let Some(kind) = service.object_kind(&oid)? {
            if kind == ObjectKind::Commit {
                let headers = commit_headers(service, &oid)?;
                if self.oldest_have == 0 || headers.date < self.oldest_have {
                    self.oldest_have = headers.date;
                }
                for parent in headers.parents {
                    self.they_have.insert(parent);
                }
            }
        }
        if self.they_have.insert(oid) {
            self.have_obj.push(oid);
        }
        Ok(true)
    }
}

fn v0_capability_text(
    policy: &Policy,
    hash: HashKind,
    head_target: Option<&[u8]>,
    no_done: bool,
) -> Vec<u8> {
    let mut caps = V0_CAPABILITIES.as_bytes().to_vec();
    if policy.allow_uor & ALLOW_TIP_SHA1 != 0 {
        caps.extend_from_slice(b" allow-tip-sha1-in-want");
    }
    if policy.allow_uor & ALLOW_REACHABLE_SHA1 != 0 {
        caps.extend_from_slice(b" allow-reachable-sha1-in-want");
    }
    if no_done {
        caps.extend_from_slice(b" no-done");
    }
    if let Some(target) = head_target {
        let check = RefNameOptions { allow_onelevel: true, refspec_pattern: false };
        if crate::refname::check_refname_format(b"HEAD", check)
            && crate::refname::check_refname_format(target, check)
        {
            caps.extend_from_slice(b" symref=HEAD:");
            caps.extend_from_slice(target);
        }
    }
    if policy.allow_filter {
        caps.extend_from_slice(b" filter");
    }
    if let Some(session) = &policy.session_id {
        caps.extend_from_slice(b" session-id=");
        caps.extend_from_slice(session);
    }
    caps.extend_from_slice(b" object-format=");
    caps.extend_from_slice(hash.name().as_bytes());
    caps.extend_from_slice(b" agent=");
    caps.extend_from_slice(&policy.user_agent);
    caps
}

fn v0_capabilities(service: &Service, data: &UploadData) -> Vec<u8> {
    let head_target = match service.head_oid() {
        Ok(Some(_)) => service.head_target().ok().flatten(),
        _ => None,
    };
    v0_capability_text(&service.policy, service.hash, head_target.as_deref(), data.no_done)
}

/// The v0 ref advertisement lines a protocol v1 server sends after its version line.
pub(crate) fn v1_advertisement_lines(
    repository: &Repository,
    environment: &Environment,
    refs: &[(Vec<u8>, Oid)],
    head_symref: Option<&[u8]>,
) -> Result<Vec<Vec<u8>>> {
    let protected = Config::load_protected(environment)?;
    let policy = Policy::read(&repository.config, &protected, environment, &repository.git_dir)?;
    let hash = repository.format.hash;
    let caps = v0_capability_text(&policy, hash, head_symref, false);
    let mut lines = Vec::new();
    let mut sent_caps = false;
    for (name, oid) in refs {
        let mut line = oid.to_string().into_bytes();
        line.push(b' ');
        line.extend_from_slice(name);
        if !sent_caps {
            line.push(0);
            line.extend_from_slice(&caps);
            sent_caps = true;
        }
        lines.push(line);
    }
    if !sent_caps {
        let mut line = Oid::null(hash).to_string().into_bytes();
        line.extend_from_slice(b" capabilities^{}\0");
        line.extend_from_slice(&caps);
        lines.push(line);
    }
    let (active, shallows) =
        crate::shallow::repository_shallows(repository, environment, &repository.git_dir, hash)?;
    if active {
        for oid in shallows {
            lines.push(format!("shallow {oid}").into_bytes());
        }
    }
    Ok(lines)
}

fn write_v0_ref(
    service: &Service,
    data: &mut UploadData,
    out: &mut dyn Write,
    name: &[u8],
    full_name: &[u8],
    oid: Oid,
    caps: &[u8],
) -> Result<()> {
    if data.mark_our_ref(service, name, full_name, &oid) {
        return Ok(());
    }
    let mut line = oid.to_string().into_bytes();
    line.push(b' ');
    line.extend_from_slice(name);
    if !data.sent_capabilities {
        line.push(0);
        line.extend_from_slice(caps);
        data.sent_capabilities = true;
    }
    line.push(b'\n');
    packet(out, &line)?;
    if !oid.is_null()
        && let Some(peeled) = service.peeled(&oid)?
    {
        let mut peeled_line = peeled.to_string().into_bytes();
        peeled_line.push(b' ');
        peeled_line.extend_from_slice(name);
        peeled_line.extend_from_slice(b"^{}\n");
        packet(out, &peeled_line)?;
    }
    Ok(())
}

fn advertise_v0(service: &Service, data: &mut UploadData, out: &mut dyn Write) -> Result<()> {
    let caps = v0_capabilities(service, data);
    if let Some(oid) = service.head_oid()? {
        let full = service.namespace.full(b"HEAD");
        write_v0_ref(service, data, out, b"HEAD", &full, oid, &caps)?;
    }
    for reference in service.refs_list()? {
        write_v0_ref(service, data, out, &reference.name, &reference.full_name, reference.oid, &caps)?;
    }
    if !data.sent_capabilities {
        let null = Oid::null(service.hash);
        let mut line = null.to_string().into_bytes();
        line.extend_from_slice(b" capabilities^{}\0");
        line.extend_from_slice(&caps);
        line.push(b'\n');
        packet(out, &line)?;
        data.sent_capabilities = true;
    }
    if service.repo_shallow_active {
        for oid in &service.repo_shallows {
            packet_line(out, format!("shallow {oid}").as_bytes())?;
        }
    }
    flush(out)
}

fn mark_refs_for_check(service: &Service, data: &mut UploadData) -> Result<()> {
    if let Some(oid) = service.head_oid()? {
        let full = service.namespace.full(b"HEAD");
        data.mark_our_ref(service, b"HEAD", &full, &oid);
    }
    for reference in service.refs_list()? {
        data.mark_our_ref(service, &reference.name, &reference.full_name, &reference.oid);
    }
    Ok(())
}

fn check_non_tip(service: &Service, data: &mut UploadData, out: &mut dyn Write) -> Result<()> {
    let mut unreachable = !data.stateless_rpc && (service.policy.allow_uor & ALLOW_REACHABLE_SHA1) == 0;
    if !unreachable {
        let candidates: Vec<Oid> = data
            .want_obj
            .iter()
            .copied()
            .filter(|oid| !data.is_our_ref(service, oid))
            .collect();
        if candidates.is_empty() {
            return Ok(());
        }
        let mut starts: Vec<Oid> = data.our_refs.iter().copied().collect();
        if !service.policy.allow_hidden_refs() {
            starts.extend(data.hidden_refs.iter().copied());
        }
        let mut tips = Vec::new();
        for start in starts {
            if let Some(commit) = peel_to_commit(service, &start)? {
                tips.push(commit);
            }
        }
        let mut walk = crate::revwalk::Walk::new(
            &service.odb,
            &service.repository,
            &service.environment,
            &service.directory,
        );
        'candidates: for candidate in &candidates {
            let Some(commit) = peel_to_commit(service, candidate)? else {
                unreachable = true;
                break;
            };
            for tip in &tips {
                if walk.is_ancestor(commit, *tip).unwrap_or(false) {
                    continue 'candidates;
                }
            }
            unreachable = true;
            break;
        }
    }
    if !unreachable {
        return Ok(());
    }
    let bad = data
        .want_obj
        .iter()
        .copied()
        .find(|oid| !data.is_our_ref(service, oid))
        .unwrap_or_else(|| Oid::null(service.hash));
    let text = format!("upload-pack: not our ref {bad}");
    if let Some(mut stderr) = crate::system::stderr_file() {
        let _ = writeln!(stderr, "error: git upload-pack: not our ref {bad}");
    }
    let mut writer = PacketWriter { out, sideband: false };
    writer.error(text.as_bytes())?;
    Err(Error::Status(128))
}

pub(crate) fn process_shallow_line(service: &Service, data: &mut UploadData, arg: &[u8], line: &[u8]) -> Result<bool> {
    let Some(oid) = Oid::from_hex(service.hash, arg) else {
        return Err(Error::fatal(message([&"invalid shallow line: " as _, &line as _])));
    };
    let kind = service.object_kind(&oid)?;
    if kind.is_none() {
        return Ok(true);
    }
    if kind != Some(ObjectKind::Commit) {
        return Err(Error::fatal(message([&"invalid shallow object " as _, &oid.to_string() as _])));
    }
    if data.client_shallow_flag.insert(oid) {
        data.client_shallows.push(oid);
    }
    Ok(true)
}

pub(crate) fn process_deepen_line(data: &mut UploadData, arg: &[u8], line: &[u8]) -> Result<bool> {
    let Some(depth) = parse_deepen_number(arg).filter(|depth| *depth > 0) else {
        return Err(Error::fatal(message([&"Invalid deepen: " as _, &line as _])));
    };
    data.depth = depth;
    Ok(true)
}

pub(crate) fn process_deepen_since_line(data: &mut UploadData, arg: &[u8], line: &[u8]) -> Result<bool> {
    let Some(since) = parse_deepen_since(arg) else {
        return Err(Error::fatal(message([&"Invalid deepen-since: " as _, &line as _])));
    };
    data.deepen_since = Some(since);
    data.deepen_rev_list = true;
    Ok(true)
}

pub(crate) fn process_deepen_not_line(service: &Service, data: &mut UploadData, arg: &[u8], line: &[u8]) -> Result<bool> {
    let (count, found) = expand_ref_count(service, arg)?;
    if count > 1 {
        return Err(Error::fatal(message([&"git upload-pack: ambiguous deepen-not: " as _, &line as _])));
    }
    if count < 1 {
        return Err(Error::fatal(message([&"git upload-pack: deepen-not is not a ref: " as _, &line as _])));
    }
    let Some(oid) = found else { return Err(Error::fatal("deepen-not resolution failed")) };
    if !data.deepen_not.contains(&oid) {
        data.deepen_not.push(oid);
    }
    data.deepen_rev_list = true;
    Ok(true)
}

fn expand_ref_count(service: &Service, name: &[u8]) -> Result<(usize, Option<Oid>)> {
    let prefixes: [&[u8]; 6] = [
        b"",
        b"refs/",
        b"refs/tags/",
        b"refs/heads/",
        b"refs/remotes/",
        b"refs/remotes/",
    ];
    let mut count = 0usize;
    let mut first = None;
    for (index, prefix) in prefixes.iter().enumerate() {
        let mut candidate = prefix.to_vec();
        candidate.extend_from_slice(name);
        if index == 5 {
            candidate.extend_from_slice(b"/HEAD");
        }
        if service.resolve_namespaced(&candidate)?.is_some() {
            count += 1;
            if first.is_none() {
                first = service.resolve_namespaced(&candidate)?;
            }
            if service.repository.config.flag("core.warnambiguousrefs")? == Some(false) {
                break;
            }
        }
    }
    Ok((count, first))
}

fn send_err_and_die<T>(writer: &mut PacketWriter<'_>, text: Vec<u8>) -> Result<T> {
    writer.error(&text)?;
    Err(Error::fatal(text))
}

fn read_status<R: Read>(reader: &mut pktline::Reader<R>, gentle: bool) -> Result<pktline::ReadStatus> {
    match reader.read()? {
        pktline::ReadStatus::Eof if !gentle => Err(Error::fatal("the remote end hung up unexpectedly")),
        status => Ok(status),
    }
}

fn peek_status<R: Read>(reader: &mut pktline::Reader<R>, gentle: bool) -> Result<pktline::ReadStatus> {
    match reader.peek()? {
        pktline::ReadStatus::Eof if !gentle => Err(Error::fatal("the remote end hung up unexpectedly")),
        status => Ok(status),
    }
}

fn receive_needs<R: Read>(
    service: &Service,
    data: &mut UploadData,
    reader: &mut pktline::Reader<R>,
    out: &mut dyn Write,
) -> Result<()> {
    let mut has_non_tip = false;
    loop {
        let status = read_status(reader, false)?;
        let pktline::ReadStatus::Normal(line) = status else { break };
        if let Some(arg) = line.strip_prefix(b"shallow ") {
            process_shallow_line(service, data, arg, &line)?;
            continue;
        }
        if let Some(arg) = line.strip_prefix(b"deepen ") {
            process_deepen_line(data, arg, &line)?;
            continue;
        }
        if let Some(arg) = line.strip_prefix(b"deepen-since ") {
            process_deepen_since_line(data, arg, &line)?;
            continue;
        }
        if let Some(arg) = line.strip_prefix(b"deepen-not ") {
            process_deepen_not_line(service, data, arg, &line)?;
            continue;
        }
        if let Some(arg) = line.strip_prefix(b"filter ") {
            if !data.filter_capability_requested {
                return Err(Error::fatal("git upload-pack: filtering capability not negotiated"));
            }
            parse_filter_option(&mut data.filter, arg)?;
            if let Some(filter) = data.filter.as_ref()
                && let Some(text) = check_filter(&service.policy, filter)
            {
                let mut writer = PacketWriter { out, sideband: false };
                return send_err_and_die(&mut writer, text);
            }
            continue;
        }
        let Some(arg) = line.strip_prefix(b"want ") else {
            return Err(Error::fatal(message([
                &"git upload-pack: protocol error, expected to get object ID, not '" as _,
                &line as _,
                &"'" as _,
            ])));
        };
        let Some((oid, features)) = parse_oid_and_rest(service.hash, arg) else {
            return Err(Error::fatal(message([
                &"git upload-pack: protocol error, expected to get object ID, not '" as _,
                &line as _,
                &"'" as _,
            ])));
        };
        if has_feature(features, b"deepen-relative") {
            data.deepen_relative = true;
        }
        if has_feature(features, b"multi_ack_detailed") {
            data.multi_ack = MultiAck::Detailed;
        } else if has_feature(features, b"multi_ack") {
            data.multi_ack = MultiAck::Multi;
        }
        if has_feature(features, b"no-done") {
            data.no_done = true;
        }
        if has_feature(features, b"thin-pack") {
            data.use_thin_pack = true;
        }
        if has_feature(features, b"ofs-delta") {
            data.use_ofs_delta = true;
        }
        if has_feature(features, b"side-band-64k") {
            data.use_sideband = pktline::MAX_PACKET;
        } else if has_feature(features, b"side-band") {
            data.use_sideband = 1000;
        }
        if has_feature(features, b"no-progress") {
            data.no_progress = true;
        }
        if has_feature(features, b"include-tag") {
            data.use_include_tag = true;
        }
        if service.policy.allow_filter && has_feature(features, b"filter") {
            data.filter_capability_requested = true;
        }
        if let Some((_, Some(session))) = feature_value(features, b"session-id") {
            crate::trace2::data("transfer", None, "client-sid", session);
        }
        if service.odb.exists(&oid).map_err(Error::from)? == false {
            let text = format!("upload-pack: not our ref {oid}");
            let mut writer = PacketWriter { out, sideband: false };
            writer.error(text.as_bytes())?;
            return Err(Error::fatal(format!("git upload-pack: not our ref {oid}")));
        }
        if data.wanted.insert(oid) {
            if (service.policy.allow_uor & ALLOW_ANY_SHA1) != ALLOW_ANY_SHA1
                && !data.is_our_ref(service, &oid)
            {
                has_non_tip = true;
            }
            data.want_obj.push(oid);
        }
    }
    if has_non_tip {
        check_non_tip(service, data, out)?;
    }
    if data.depth == 0 && !data.deepen_rev_list && data.client_shallows.is_empty() {
        return Ok(());
    }
    let mut writer = PacketWriter { out, sideband: false };
    if data.send_shallow_list(&mut writer, service)? {
        flush(out)?;
    }
    Ok(())
}

enum NegotiationEnd {
    SendPack,
    Exit,
}

fn get_common_commits<R: Read>(
    service: &Service,
    data: &mut UploadData,
    reader: &mut pktline::Reader<R>,
    out: &mut dyn Write,
) -> Result<NegotiationEnd> {
    let mut got_common = false;
    let mut got_other = false;
    loop {
        let status = read_status(reader, false)?;
        let pktline::ReadStatus::Normal(line) = status else {
            if data.multi_ack == MultiAck::Detailed
                && got_common
                && !got_other
                && data.ok_to_give_up(service)?
            {
                data.sent_ready = true;
                if let Some(last) = data.have_obj.last() {
                    packet_line(out, format!("ACK {last} ready").as_bytes())?;
                }
            }
            if data.have_obj.is_empty() || data.multi_ack != MultiAck::None {
                packet_line(out, b"NAK")?;
            }
            flush_output(out)?;
            if data.no_done && data.sent_ready {
                if let Some(last) = data.have_obj.last() {
                    packet_line(out, format!("ACK {last}").as_bytes())?;
                }
                return Ok(NegotiationEnd::SendPack);
            }
            if data.stateless_rpc {
                return Ok(NegotiationEnd::Exit);
            }
            got_common = false;
            got_other = false;
            continue;
        };
        if let Some(hex) = line.strip_prefix(b"have ") {
            let Some(oid) = Oid::from_hex(service.hash, hex) else {
                return Err(Error::fatal(message([
                    &"git upload-pack: expected SHA1 object, got '" as _,
                    &hex as _,
                    &"'" as _,
                ])));
            };
            if !data.got_oid(service, oid)? {
                got_other = true;
                if data.multi_ack != MultiAck::None && data.ok_to_give_up(service)? {
                    let text = match data.multi_ack {
                        MultiAck::Detailed => {
                            data.sent_ready = true;
                            format!("ACK {oid} ready")
                        }
                        _ => format!("ACK {oid} continue"),
                    };
                    packet_line(out, text.as_bytes())?;
                }
            } else {
                got_common = true;
                let text = match data.multi_ack {
                    MultiAck::Detailed => Some(format!("ACK {oid} common")),
                    MultiAck::Multi => Some(format!("ACK {oid} continue")),
                    MultiAck::None if data.have_obj.len() == 1 => Some(format!("ACK {oid}")),
                    MultiAck::None => None,
                };
                if let Some(text) = text {
                    packet_line(out, text.as_bytes())?;
                }
            }
            continue;
        }
        if line == b"done" {
            if !data.have_obj.is_empty() {
                if data.multi_ack != MultiAck::None
                    && let Some(last) = data.have_obj.last()
                {
                    packet_line(out, format!("ACK {last}").as_bytes())?;
                }
                return Ok(NegotiationEnd::SendPack);
            }
            packet_line(out, b"NAK")?;
            return Ok(NegotiationEnd::SendPack);
        }
        return Err(Error::fatal(message([
            &"git upload-pack: expected SHA1 list, got '" as _,
            &line as _,
            &"'" as _,
        ])));
    }
}

fn serve_v0(service: &Service, input: &mut dyn Read, out: &mut dyn Write, options: &Options) -> Result<()> {
    let mut data = UploadData::new(service);
    data.stateless_rpc = options.stateless_rpc;
    if options.advertise_refs || !options.stateless_rpc {
        if options.advertise_refs {
            data.no_done = true;
        }
        advertise_v0(service, &mut data, out)?;
        flush_output(out)?;
    } else {
        mark_refs_for_check(service, &mut data)?;
    }
    if options.advertise_refs {
        return Ok(());
    }
    let mut reader = pktline::Reader::new(input, service.hash);
    reader.die_on_err = true;
    receive_needs(service, &mut data, &mut reader, out)?;
    flush_output(out)?;
    if !data.want_obj.is_empty()
        && peek_status(&mut reader, data.stateless_rpc)? != pktline::ReadStatus::Eof
    {
        match get_common_commits(service, &mut data, &mut reader, out)? {
            NegotiationEnd::SendPack => {
                pack::create_pack_file(service, &data, out)?;
                flush_output(out)?;
            }
            NegotiationEnd::Exit => {}
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub stateless_rpc: bool,
    pub advertise_refs: bool,
    pub strict: bool,
    pub timeout: u64,
}

pub fn run(
    repository: Repository,
    environment: &Environment,
    directory: &Path,
    input: &mut dyn Read,
    out: &mut dyn Write,
    options: &Options,
) -> Result<()> {
    let version = server_protocol_version(environment);
    if options.timeout != 0 {
        return Err(Error::unsupported("--timeout"));
    }
    let service = Service::open(repository, environment.clone(), directory)?;
    match version {
        ProtocolVersion::V2 => {
            if options.advertise_refs {
                crate::serve::advertise_capabilities(&service, out)?;
                flush_output(out)?;
            } else {
                crate::serve::serve_loop(&service, options.stateless_rpc, input, out)?;
            }
        }
        ProtocolVersion::V1 | ProtocolVersion::V0 => {
            if version == ProtocolVersion::V1 && (options.advertise_refs || !options.stateless_rpc) {
                packet_line(out, b"version 1")?;
            }
            serve_v0(&service, input, out, options)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Fixture {
        root: PathBuf,
        environment: Environment,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("xgit-upload-pack-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("objects")).unwrap();
            fs::create_dir_all(root.join("refs")).unwrap();
            fs::write(root.join("config"), "[core]\n\trepositoryformatversion = 0\n\tbare = true\n").unwrap();
            fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            let root = fs::canonicalize(&root).unwrap();
            let mut environment = Environment::default();
            environment.set("GIT_CONFIG_NOSYSTEM", "1");
            environment.set("GIT_CONFIG_GLOBAL", root.join("gitconfig"));
            environment.set("HOME", root.as_os_str());
            environment.set("XDG_CONFIG_HOME", root.join("xdg"));
            Self { root, environment }
        }

        fn write_ref(&self, name: &str, oid: &str) {
            let path = self.root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, format!("{oid}\n")).unwrap();
        }

        fn service(&self) -> Service {
            let repository =
                crate::connect::open_local_repository(&self.environment, self.root.as_os_str().as_bytes()).unwrap();
            Service::open(repository, self.environment.clone(), &self.root).unwrap()
        }

        fn serve(&self, protocol: Option<&str>, input: &[u8], options: &Options) -> (Result<()>, Vec<u8>) {
            let mut environment = self.environment.clone();
            if let Some(protocol) = protocol {
                environment.set("GIT_PROTOCOL", protocol);
            }
            let repository =
                crate::connect::open_local_repository(&environment, self.root.as_os_str().as_bytes()).unwrap();
            let mut reader = input;
            let mut out = Vec::new();
            let result = run(repository, &environment, &self.root, &mut reader, &mut out, options);
            (result, out)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_flush_only_request_is_not_an_error() {
        let fixture = Fixture::new("flush");
        let (result, out) = fixture.serve(None, b"0000", &Options::default());
        assert_eq!(result, Ok(()));
        assert!(out.ends_with(b"0000"));
        let (result, _) = fixture.serve(None, b"", &Options::default());
        assert_eq!(result, Err(Error::fatal("the remote end hung up unexpectedly")));
    }

    #[test]
    fn v2_ls_refs_without_a_delimiter_reads_an_empty_argument_list() {
        let fixture = Fixture::new("ls-refs");
        let options = Options { stateless_rpc: true, ..Options::default() };
        let (result, out) = fixture.serve(Some("version=2"), b"0014command=ls-refs\n0000", &options);
        assert_eq!(result, Ok(()));
        assert_eq!(out, b"0000");
        let (result, _) = fixture.serve(Some("version=2"), b"0012command=bogus\n0000", &options);
        assert_eq!(result, Err(Error::fatal("invalid command 'bogus'")));
    }

    #[test]
    fn v0_advertises_symref_only_for_a_resolved_head() {
        let fixture = Fixture::new("symref");
        fixture.write_ref("refs/heads/main", "0123456789abcdef0123456789abcdef01234567");
        let (result, out) = fixture.serve(None, b"0000", &Options::default());
        assert_eq!(result, Ok(()));
        let symref = b" symref=HEAD:refs/heads/main";
        assert!(out.windows(symref.len()).any(|window| window == symref));

        let unborn = Fixture::new("symref-unborn");
        let (result, out) = unborn.serve(None, b"0000", &Options::default());
        assert_eq!(result, Ok(()));
        assert!(!out.windows(symref.len()).any(|window| window == symref));
    }

    #[test]
    fn pack_objects_hook_replaces_the_pack_and_forwards_progress() {
        use std::os::unix::fs::PermissionsExt as _;

        let fixture = Fixture::new("hook");
        fs::write(fixture.root.join("gitconfig"), "[uploadpack]\n\tpackObjectsHook = ./hook\n").unwrap();
        let script = "#!/bin/sh\necho hook running >&2\necho \"$*\" >hook.args\ncat >hook.stdin\nprintf PACKDATA\n";
        let hook = fixture.root.join("hook");
        fs::write(&hook, script).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let service = fixture.service();
        assert_eq!(service.policy.pack_objects_hook.as_deref(), Some(b"./hook".as_slice()));

        let oid = |hex: &str| Oid::from_hex(HashKind::Sha1, hex.as_bytes()).unwrap();
        let want = oid("1111111111111111111111111111111111111111");
        let have = oid("2222222222222222222222222222222222222222");
        let edge = oid("3333333333333333333333333333333333333333");
        let mut data = UploadData::new(&service);
        data.want_obj.push(want);
        data.have_obj.push(have);
        data.extra_edge.push(edge);
        data.use_sideband = pktline::MAX_PACKET;
        data.use_thin_pack = true;
        data.use_ofs_delta = true;
        data.use_include_tag = true;
        data.filter = Some(FilterOptions::BlobNone);

        let mut out = Vec::new();
        pack::create_pack_file(&service, &data, &mut out).unwrap();

        let args = fs::read_to_string(fixture.root.join("hook.args")).unwrap();
        assert_eq!(
            args.trim_end(),
            "git pack-objects --revs --stdout --thin --delta-base-offset --include-tag --progress --filter=blob:none"
        );
        let stdin = fs::read_to_string(fixture.root.join("hook.stdin")).unwrap();
        assert_eq!(stdin, format!("{want}\n--not\n{have}\n{edge}\n\n"));
        assert_eq!(out, b"0012\x02hook running\n000d\x01PACKDATA0000");
    }

    #[test]
    fn pack_objects_hook_is_read_only_from_protected_config() {
        let fixture = Fixture::new("hook-protected");
        let mut config = fs::read_to_string(fixture.root.join("config")).unwrap();
        config.push_str("[uploadpack]\n\tpackObjectsHook = ./local-hook\n");
        fs::write(fixture.root.join("config"), config).unwrap();
        assert!(fixture.service().policy.pack_objects_hook.is_none());

        fs::write(fixture.root.join("gitconfig"), "[uploadpack]\n\tpackObjectsHook = ./global-hook\n").unwrap();
        assert_eq!(
            fixture.service().policy.pack_objects_hook.as_deref(),
            Some(b"./global-hook".as_slice())
        );
    }

    #[test]
    fn shallow_lines_in_negotiation_carry_no_newline() {
        let fixture = Fixture::new("shallow-line");
        let service = fixture.service();
        let writer = crate::loose::Writer::open(&service.odb, &service.repository.config, &service.environment).unwrap();
        let tree = writer.write(ObjectKind::Tree, b"", || Error::fatal("write")).unwrap();
        let text = format!("tree {tree}\nauthor A <a@x> 1 +0000\ncommitter C <c@x> 1 +0000\n\nm\n");
        let oid = writer.write(ObjectKind::Commit, text.as_bytes(), || Error::fatal("write")).unwrap();
        let mut data = UploadData::new(&service);
        let mut out = Vec::new();
        let mut writer = PacketWriter { out: &mut out, sideband: false };
        data.send_shallow(&mut writer, &[oid]).unwrap();
        assert_eq!(out, format!("0034shallow {oid}").as_bytes());
        out.clear();
        data.client_shallows.push(oid);
        data.not_shallow.insert(oid);
        let mut writer = PacketWriter { out: &mut out, sideband: false };
        data.send_unshallow(&mut writer, &service).unwrap();
        assert_eq!(out, format!("0036unshallow {oid}").as_bytes());
    }

    #[test]
    fn v0_negotiation_flushes_each_round_before_waiting_for_more() {
        use std::cell::RefCell;
        use std::rc::Rc;

        struct Sink(Rc<RefCell<Vec<u8>>>);

        impl io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        struct Input {
            bytes: Vec<u8>,
            position: usize,
            boundary: usize,
            written: Rc<RefCell<Vec<u8>>>,
        }

        impl Read for Input {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if self.position >= self.boundary && buffer.len() > 0 {
                    assert!(
                        !self.written.borrow().is_empty(),
                        "round response was still buffered when the next round was read"
                    );
                }
                let count = (self.bytes.len() - self.position).min(buffer.len());
                buffer[..count].copy_from_slice(&self.bytes[self.position..self.position + count]);
                self.position += count;
                Ok(count)
            }
        }

        let fixture = Fixture::new("negotiation-flush");
        let service = fixture.service();
        let mut wire = Vec::new();
        pktline::write(&mut wire, b"have 1111111111111111111111111111111111111111\n").unwrap();
        pktline::write_flush(&mut wire).unwrap();
        let boundary = wire.len();
        pktline::write(&mut wire, b"done\n").unwrap();

        let written = Rc::new(RefCell::new(Vec::new()));
        let input = Input { bytes: wire, position: 0, boundary, written: written.clone() };
        let mut reader = pktline::Reader::new(input, service.hash);
        let mut out = io::BufWriter::new(Sink(written.clone()));
        let mut data = UploadData::new(&service);
        data.multi_ack = MultiAck::Detailed;
        let end = get_common_commits(&service, &mut data, &mut reader, &mut out).unwrap();
        assert!(matches!(end, NegotiationEnd::SendPack));
        out.flush().unwrap();
        assert_eq!(written.borrow().as_slice(), b"0008NAK\n0008NAK\n");
    }

    #[test]
    fn user_agent_has_the_platform_suffix_unless_overridden() {
        let info = rustix::system::uname();
        let sysname = std::str::from_utf8(info.sysname().to_bytes()).unwrap();
        let expected = format!("git/{}-{sysname}", crate::COMPATIBLE_WITH);
        assert_eq!(default_user_agent(&Environment::default()), expected.as_bytes());

        let mut environment = Environment::default();
        environment.set("GIT_USER_AGENT", "  foo bar\t");
        assert_eq!(default_user_agent(&environment), b"foo.bar");
        environment.set("GIT_USER_AGENT", "");
        assert_eq!(default_user_agent(&environment), b"");
    }
}
