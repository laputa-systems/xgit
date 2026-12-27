//! The serving half of a fetch, run in process for a local repository.
//!
//! Ported from upstream `upload-pack.c`, `ls-refs.c`, `serve.c` and `shallow.c`, for the parts
//! a fetch-pack client drives. It speaks protocol v0, v1 and v2 and refuses what it does not
//! implement.

use std::collections::{BTreeSet, HashSet};

use crate::config::{Config, split_key};
use crate::connect::ProtocolVersion;
use crate::environment::Environment;
use crate::error::message;
use crate::odb::{Object, Odb};
use crate::oid::{HashKind, Oid};
use crate::refs::{Refs, Resolution, Target};
use crate::repository::Repository;
use crate::{Error, Result};

use super::packgen;
use super::Filter;

const CAPABILITIES: &str = "multi_ack thin-pack side-band side-band-64k ofs-delta shallow deepen-since deepen-not deepen-relative no-progress include-tag multi_ack_detailed";

const ALLOW_TIP_SHA1: u8 = 0x01;
const ALLOW_REACHABLE_SHA1: u8 = 0x02;
const ALLOW_ANY_SHA1: u8 = 0x07;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unborn {
    Advertise,
    Allow,
    Ignore,
}

#[derive(Clone, Debug)]
struct Policy {
    allow_uor: u8,
    allow_filter: bool,
    allow_ref_in_want: bool,
    allow_sideband_all: bool,
    allow_packfile_uris: bool,
    advertise_sid: bool,
    session_id: Option<Vec<u8>>,
    lsrefs_unborn: Unborn,
    pack_objects_hook: Option<Vec<u8>>,
}

impl Policy {
    fn read(config: &Config, protected: &Config, environment: &Environment) -> Result<Self> {
        let mut policy = Policy {
            allow_uor: 0,
            allow_filter: false,
            allow_ref_in_want: false,
            allow_sideband_all: false,
            allow_packfile_uris: false,
            advertise_sid: false,
            session_id: None,
            lsrefs_unborn: Unborn::Advertise,
            pack_objects_hook: None,
        };
        for entry in protected.entries() {
            if entry.key.as_slice() == b"uploadpack.packobjectshook" {
                policy.pack_objects_hook = Some(entry.string()?.to_vec());
            }
        }
        for entry in config.entries() {
            let flag = || entry.flag();
            match entry.key.as_slice() {
                b"uploadpack.allowtipsha1inwant" => {
                    if flag()? {
                        policy.allow_uor |= ALLOW_TIP_SHA1;
                    } else {
                        policy.allow_uor &= !ALLOW_TIP_SHA1;
                    }
                }
                b"uploadpack.allowreachablesha1inwant" => {
                    if flag()? {
                        policy.allow_uor |= ALLOW_REACHABLE_SHA1;
                    } else {
                        policy.allow_uor &= !ALLOW_REACHABLE_SHA1;
                    }
                }
                b"uploadpack.allowanysha1inwant" => {
                    if flag()? {
                        policy.allow_uor |= ALLOW_ANY_SHA1;
                    } else {
                        policy.allow_uor &= !ALLOW_ANY_SHA1;
                    }
                }
                b"uploadpack.allowfilter" => policy.allow_filter = flag()?,
                b"uploadpack.allowrefinwant" => policy.allow_ref_in_want = flag()?,
                b"uploadpack.allowsidebandall" => policy.allow_sideband_all = flag()?,
                b"uploadpack.blobpackfileuri" => policy.allow_packfile_uris = entry.value.is_some(),
                b"transfer.advertisesid" => policy.advertise_sid = flag()?,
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
                _ => {}
            }
        }
        policy.allow_sideband_all |= environment.flag("GIT_TEST_SIDEBAND_ALL", false)?;
        if policy.advertise_sid {
            let mut copy = environment.clone();
            policy.session_id = Some(crate::trace2::session_id(&mut copy));
        }
        Ok(policy)
    }

    fn allow_hidden_refs(&self) -> bool {
        if (self.allow_uor & ALLOW_ANY_SHA1) == ALLOW_ANY_SHA1 {
            return true;
        }
        (self.allow_uor & (ALLOW_TIP_SHA1 | ALLOW_REACHABLE_SHA1)) == 0
    }
}

struct HiddenRules {
    rules: Vec<Vec<u8>>,
}

impl HiddenRules {
    fn read(config: &Config) -> Result<Self> {
        let mut rules = Vec::new();
        for entry in config.entries() {
            let hide = entry.key == b"transfer.hiderefs"
                || split_key(&entry.key, "uploadpack").is_some_and(|(sub, key)| sub.is_none() && key == b"hiderefs");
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

    fn is_hidden(&self, name: &[u8], name_full: &[u8]) -> bool {
        for rule in self.rules.iter().rev() {
            let (negated, rule) = match rule.strip_prefix(b"!") {
                Some(rest) => (true, rest),
                None => (false, rule.as_slice()),
            };
            let (full, rule) = match rule.strip_prefix(b"^") {
                Some(rest) => (true, rest),
                None => (false, rule),
            };
            let subject = if full { name_full } else { name };
            if subject.starts_with(rule) && (subject.len() == rule.len() || subject[rule.len()] == b'/') {
                return !negated;
            }
        }
        false
    }
}

struct Service {
    repository: Repository,
    environment: Environment,
    hash: HashKind,
    odb: Odb,
    refs: Refs,
    policy: Policy,
    hidden: HiddenRules,
}

#[derive(Clone, Debug)]
struct RefEntry {
    name: Vec<u8>,
    oid: Oid,
}

impl Service {
    fn open(repository: Repository, environment: Environment) -> Result<Self> {
        let hash = repository.format.hash;
        let refs = Refs::open(&repository)?;
        let odb = Odb::open(&repository, &environment, &repository.git_dir, &refs)?;
        let protected = Config::load_protected(&environment)?;
        let policy = Policy::read(&repository.config, &protected, &environment)?;
        let hidden = HiddenRules::read(&repository.config)?;
        Ok(Self { repository, environment, hash, odb, refs, policy, hidden })
    }

    fn head_target(&self) -> Result<Option<Vec<u8>>> {
        match self.refs.read(b"HEAD")? {
            Some(Target::Symbolic(name)) => Ok(Some(name)),
            _ => Ok(None),
        }
    }

    fn head_oid(&self) -> Result<Option<Oid>> {
        match self.refs.resolve(b"HEAD")? {
            Resolution::Found { oid, .. } if !oid.is_null() => Ok(Some(oid)),
            _ => Ok(None),
        }
    }

    fn refs(&self) -> Result<Vec<RefEntry>> {
        let mut refs = Vec::new();
        for reference in self.refs.list(b"refs/")? {
            refs.push(RefEntry { name: reference.name, oid: reference.oid });
        }
        Ok(refs)
    }

    fn peeled(&self, oid: &Oid) -> Result<Option<Oid>> {
        let Some(info) = self.odb.info(oid)? else { return Ok(None) };
        if info.kind != crate::object::ObjectKind::Tag {
            return Ok(None);
        }
        Ok(self.odb.peel_tags(oid)?.map(|(target, _)| target))
    }

    fn exists(&self, oid: &Oid) -> Result<bool> {
        self.odb.exists(oid).map_err(Error::from)
    }

    fn read(&self, oid: &Oid) -> Result<Option<Object>> {
        self.odb.read(oid).map_err(Error::from)
    }

    fn shallow_file(&self) -> Result<BTreeSet<Oid>> {
        let path = self.repository.common_dir.join("shallow");
        let text = match std::fs::read(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
            Err(error) => return Err(Error::io("unable to read", &path, &error)),
        };
        let mut ends = BTreeSet::new();
        for line in text.split(|&byte| byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let id = line
                .get(..self.hash.hex_len())
                .and_then(|hex| Oid::from_hex(self.hash, hex));
            match id {
                Some(oid) => {
                    ends.insert(oid);
                }
                None => return Err(Error::fatal(message([&"bad shallow line: " as _, &line as _]))),
            }
        }
        Ok(ends)
    }
}

fn packet(out: &mut Vec<u8>, data: &[u8]) {
    if data.len() > crate::pktline::MAX_DATA {
        return;
    }
    let length = format!("{:04x}", data.len() + 4);
    out.extend_from_slice(length.as_bytes());
    out.extend_from_slice(data);
}

fn advertisement_lines(policy: &Policy, hash: HashKind) -> Vec<Vec<u8>> {
    let mut lines = vec![b"version 2".to_vec(), format!("agent=git/{}", crate::COMPATIBLE_WITH).into_bytes()];
    if policy.lsrefs_unborn == Unborn::Advertise {
        lines.push(b"ls-refs=unborn".to_vec());
    } else {
        lines.push(b"ls-refs".to_vec());
    }
    let mut fetch = b"shallow wait-for-done".to_vec();
    if policy.allow_filter {
        fetch.extend_from_slice(b" filter");
    }
    if policy.allow_ref_in_want {
        fetch.extend_from_slice(b" ref-in-want");
    }
    if policy.allow_sideband_all {
        fetch.extend_from_slice(b" sideband-all");
    }
    if policy.allow_packfile_uris {
        fetch.extend_from_slice(b" packfile-uris");
    }
    let mut line = b"fetch=".to_vec();
    line.extend_from_slice(&fetch);
    lines.push(line);
    lines.push(b"server-option".to_vec());
    lines.push(format!("object-format={}", hash.name()).into_bytes());
    if let Some(session) = &policy.session_id {
        let mut line = b"session-id=".to_vec();
        line.extend_from_slice(session);
        lines.push(line);
    }
    lines
}

pub(crate) fn v2_advertisement_lines(
    config: &Config,
    environment: &Environment,
    hash: HashKind,
) -> Result<Vec<Vec<u8>>> {
    let protected = Config::load_protected(environment)?;
    Ok(advertisement_lines(&Policy::read(config, &protected, environment)?, hash))
}

fn packet_line(out: &mut Vec<u8>, line: &[u8]) {
    let mut with_newline = line.to_vec();
    with_newline.push(b'\n');
    packet(out, &with_newline);
}

fn flush(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0000");
}

fn delim(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0001");
}

#[derive(Clone, Debug)]
enum ClientPacket {
    Line(Vec<u8>),
    Flush,
    Delim,
    ResponseEnd,
}

struct InputBuffer {
    bytes: Vec<u8>,
    position: usize,
    closed: bool,
}

impl InputBuffer {
    fn new() -> Self {
        Self { bytes: Vec::new(), position: 0, closed: false }
    }

    fn feed(&mut self, data: &[u8]) {
        if self.position > 0 && self.position == self.bytes.len() {
            self.bytes.clear();
            self.position = 0;
        }
        self.bytes.extend_from_slice(data);
    }

    fn next_packet(&mut self) -> Result<Option<ClientPacket>> {
        let remaining = &self.bytes[self.position..];
        if remaining.len() < 4 {
            return Ok(None);
        }
        let digits = &remaining[..4];
        let hex = |byte: u8| char::from(byte).to_digit(16);
        let length = digits
            .iter()
            .try_fold(0usize, |value, &byte| Some(value * 16 + hex(byte)? as usize));
        let Some(length) = length else {
            return Err(Error::fatal(message([
                &"protocol error: bad line length character: " as _,
                &digits as _,
            ])));
        };
        match length {
            0..=2 => {
                self.position += 4;
                Ok(Some(match length {
                    0 => ClientPacket::Flush,
                    1 => ClientPacket::Delim,
                    _ => ClientPacket::ResponseEnd,
                }))
            }
            3 => Err(Error::fatal("protocol error: bad line length 3")),
            length if length > crate::pktline::MAX_PACKET => Err(Error::fatal(format!("protocol error: bad line length {length}"))),
            length => {
                if remaining.len() < length {
                    return Ok(None);
                }
                let mut data = remaining[4..length].to_vec();
                if data.last() == Some(&b'\n') {
                    data.pop();
                }
                self.position += length;
                Ok(Some(ClientPacket::Line(data)))
            }
        }
    }

}

pub struct LocalServer {
    inner: Inner,
    input: InputBuffer,
    output: Vec<u8>,
    out_position: usize,
    finished: bool,
}

enum Inner {
    V0(Box<V0>),
    V2(Box<V2>),
}

impl LocalServer {
    pub fn new(repository: Repository, environment: Environment, version: ProtocolVersion) -> Result<Self> {
        let service = Service::open(repository, environment)?;
        let mut output = Vec::new();
        let inner = match version {
            ProtocolVersion::V2 => {
                let server = V2::new(service)?;
                server.advertise(&mut output);
                Inner::V2(Box::new(server))
            }
            ProtocolVersion::V0 | ProtocolVersion::V1 => {
                if version == ProtocolVersion::V1 {
                    packet_line(&mut output, b"version 1");
                }
                let mut server = V0::new(service)?;
                server.advertise(&mut output)?;
                Inner::V0(Box::new(server))
            }
        };
        Ok(Self { inner, input: InputBuffer::new(), output, out_position: 0, finished: false })
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.input.feed(bytes);
    }

    pub fn close_input(&mut self) {
        self.input.closed = true;
    }

    pub fn has_output(&self) -> bool {
        self.out_position < self.output.len()
    }

    pub fn take_output(&mut self, buffer: &mut [u8]) -> usize {
        let end = (self.out_position + buffer.len()).min(self.output.len());
        let count = end - self.out_position;
        buffer[..count].copy_from_slice(&self.output[self.out_position..end]);
        self.out_position = end;
        if self.out_position == self.output.len() {
            self.output.clear();
            self.out_position = 0;
        }
        count
    }

    pub fn is_finished(&self) -> bool {
        self.finished && !self.has_output()
    }

    /// Processes buffered client packets. Returns whether anything changed.
    pub fn pump(&mut self) -> Result<bool> {
        if self.finished {
            return Ok(false);
        }
        let mut progressed = false;
        loop {
            let packet = self.input.next_packet()?;
            let eof = packet.is_none() && self.input.closed && self.input.position == self.input.bytes.len();
            let request = match packet {
                Some(packet) => Some(packet),
                None if eof => None,
                None => return Ok(progressed),
            };
            let handled = match (&mut self.inner, request) {
                (Inner::V0(server), Some(packet)) => server.handle(server_packet(packet), &mut self.output)?,
                (Inner::V0(server), None) => server.eof(&mut self.output)?,
                (Inner::V2(server), Some(packet)) => server.handle(server_packet(packet), &mut self.output)?,
                (Inner::V2(server), None) => server.eof(&mut self.output)?,
            };
            progressed = true;
            if handled {
                self.finished = true;
                return Ok(true);
            }
        }
    }
}

pub(crate) enum Packet {
    Line(Vec<u8>),
    Flush,
    Delim,
    ResponseEnd,
}

fn server_packet(packet: ClientPacket) -> Packet {
    match packet {
        ClientPacket::Line(line) => Packet::Line(line),
        ClientPacket::Flush => Packet::Flush,
        ClientPacket::Delim => Packet::Delim,
        ClientPacket::ResponseEnd => Packet::ResponseEnd,
    }
}

fn feature_tokens(list: &[u8]) -> impl Iterator<Item = &[u8]> {
    list.split(|&byte| byte == b' ' || byte == b'\t' || byte == b'\n').filter(|token| !token.is_empty())
}

fn has_feature(list: &[u8], feature: &[u8]) -> bool {
    feature_tokens(list).any(|token| {
        token == feature
            || token
                .strip_prefix(feature)
                .is_some_and(|rest| rest.first() == Some(&b'='))
    })
}

fn parse_hex_oid(hash: HashKind, text: &[u8]) -> Option<(Oid, &[u8])> {
    let hex_len = hash.hex_len();
    let (head, rest) = text.split_at_checked(hex_len)?;
    Some((Oid::from_hex(hash, head)?, rest))
}

fn send_err(out: &mut Vec<u8>, text: &[u8]) -> Result<()> {
    let mut line = b"ERR ".to_vec();
    line.extend_from_slice(text);
    packet_line(out, &line);
    Ok(())
}

const INFINITE_DEPTH: i64 = 0x7fff_ffff;

fn peel_to_commit(service: &Service, oid: &Oid) -> Result<Option<Oid>> {
    let Some((target, object)) = service.odb.peel_tags(oid)? else { return Ok(None) };
    if object.kind != crate::object::ObjectKind::Commit {
        return Ok(None);
    }
    Ok(Some(target))
}

fn commit_parents(service: &Service, oid: &Oid) -> Result<Option<(Vec<Oid>, i64)>> {
    let Some(commit) = service.odb.commit(oid)? else { return Ok(None) };
    Ok(Some((commit.parents, commit.date)))
}

struct ShallowResult {
    borders: Vec<Oid>,
    interior: HashSet<Oid>,
}

fn shallow_depth(
    service: &Service,
    heads: &[Oid],
    depth: i64,
    server_shallow: &BTreeSet<Oid>,
) -> Result<ShallowResult> {
    let mut borders = Vec::new();
    let mut border_set = HashSet::new();
    let mut interior = HashSet::new();
    let mut best: std::collections::HashMap<Oid, i64> = std::collections::HashMap::new();
    let mut stack: Vec<Oid> = Vec::new();
    for head in heads {
        let Some(commit) = peel_to_commit(service, head)? else { continue };
        if best.insert(commit, 0).is_none() {
            stack.push(commit);
        }
    }
    while let Some(commit) = stack.pop() {
        let steps = best[&commit];
        if depth != INFINITE_DEPTH && steps + 1 >= depth {
            if border_set.insert(commit) {
                borders.push(commit);
            }
            continue;
        }
        if server_shallow.contains(&commit) {
            if border_set.insert(commit) {
                borders.push(commit);
            }
            continue;
        }
        interior.insert(commit);
        let Some((parents, _)) = commit_parents(service, &commit)? else { continue };
        for parent in parents {
            let next = steps + 1;
            match best.get(&parent).copied() {
                Some(existing) if existing <= next => {}
                _ => {
                    best.insert(parent, next);
                    stack.push(parent);
                }
            }
        }
    }
    Ok(ShallowResult { borders, interior })
}

fn reachability(service: &Service, starts: &[Oid]) -> Result<HashSet<Oid>> {
    let mut seen = HashSet::new();
    let mut stack: Vec<Oid> = Vec::new();
    for start in starts {
        if let Some(commit) = peel_to_commit(service, start)? {
            stack.push(commit);
        }
    }
    while let Some(commit) = stack.pop() {
        if !seen.insert(commit) {
            continue;
        }
        if let Some((parents, _)) = commit_parents(service, &commit)? {
            stack.extend(parents);
        }
    }
    Ok(seen)
}

fn want_can_reach_have(
    service: &Service,
    want: &Oid,
    have_flags: &HashSet<Oid>,
    oldest_have: i64,
    result_cache: &mut HashSet<Oid>,
) -> Result<bool> {
    let Some(start) = peel_to_commit(service, want)? else { return Ok(true) };
    if result_cache.contains(&start) {
        return Ok(true);
    }
    let mut stack = vec![start];
    let mut seen = HashSet::new();
    let mut reached = false;
    while let Some(commit) = stack.pop() {
        if have_flags.contains(&commit) || result_cache.contains(&commit) {
            reached = true;
            break;
        }
        if !seen.insert(commit) {
            continue;
        }
        let Some((parents, _)) = commit_parents(service, &commit)? else { continue };
        for parent in parents {
            if have_flags.contains(&parent) {
                reached = true;
                break;
            }
            if let Some((_, date)) = commit_parents(service, &parent)?
                && date < oldest_have
            {
                continue;
            }
            stack.push(parent);
        }
        if reached {
            break;
        }
    }
    if reached {
        result_cache.insert(start);
    }
    Ok(reached)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum V0Stage {
    Needs,
    Haves,
}

pub struct V0 {
    service: Service,
    stage: V0Stage,
    shallow_file: BTreeSet<Oid>,
    own_refs: HashSet<Oid>,
    hidden_refs: HashSet<Oid>,
    has_non_tip: bool,
    client_shallows: Vec<Oid>,
    depth: i64,
    deepen_relative: bool,
    deepen_since: Option<i64>,
    deepen_not: Vec<Oid>,
    filter: Filter,
    multi_ack: u8,
    no_done: bool,
    use_sideband: usize,
    use_thin_pack: bool,
    use_ofs_delta: bool,
    no_progress: bool,
    use_include_tag: bool,
    filter_capability_requested: bool,
    wants: Vec<Oid>,
    wanted: HashSet<Oid>,
    haves: Vec<Oid>,
    they_have: HashSet<Oid>,
    oldest_have: i64,
    got_common: bool,
    got_other: bool,
    sent_ready: bool,
    last_have: Option<Oid>,
    sent_shallows: HashSet<Oid>,
    extra_haves: Vec<Oid>,
}

impl V0 {
    fn new(service: Service) -> Result<Self> {
        let shallow_file = service.shallow_file()?;
        Ok(Self {
            service,
            stage: V0Stage::Needs,
            shallow_file,
            own_refs: HashSet::new(),
            hidden_refs: HashSet::new(),
            has_non_tip: false,
            client_shallows: Vec::new(),
            depth: 0,
            deepen_relative: false,
            deepen_since: None,
            deepen_not: Vec::new(),
            filter: Filter::None,
            multi_ack: 0,
            no_done: false,
            use_sideband: 0,
            use_thin_pack: false,
            use_ofs_delta: false,
            no_progress: false,
            use_include_tag: false,
            filter_capability_requested: false,
            wants: Vec::new(),
            wanted: HashSet::new(),
            haves: Vec::new(),
            they_have: HashSet::new(),
            oldest_have: 0,
            got_common: false,
            got_other: false,
            sent_ready: false,
            last_have: None,
            sent_shallows: HashSet::new(),
            extra_haves: Vec::new(),
        })
    }

    fn allow_hidden(&self) -> bool {
        self.service.policy.allow_hidden_refs()
    }

    fn is_our_ref(&self, oid: &Oid) -> bool {
        if self.allow_hidden() {
            self.own_refs.contains(oid)
        } else {
            self.own_refs.contains(oid) || self.hidden_refs.contains(oid)
        }
    }

    fn capabilities(&self) -> Vec<u8> {
        let policy = &self.service.policy;
        let mut caps = CAPABILITIES.as_bytes().to_vec();
        if policy.allow_uor & ALLOW_TIP_SHA1 != 0 {
            caps.extend_from_slice(b" allow-tip-sha1-in-want");
        }
        if policy.allow_uor & ALLOW_REACHABLE_SHA1 != 0 {
            caps.extend_from_slice(b" allow-reachable-sha1-in-want");
        }
        if self.no_done {
            caps.extend_from_slice(b" no-done");
        }
        let symref = self.symref_target().unwrap_or(None);
        if let Some(target) = symref {
            caps.extend_from_slice(b" symref=HEAD:");
            caps.extend_from_slice(&target);
        }
        if policy.allow_filter {
            caps.extend_from_slice(b" filter");
        }
        if let Some(session) = &policy.session_id {
            caps.extend_from_slice(b" session-id=");
            caps.extend_from_slice(session);
        }
        caps.extend_from_slice(format!(" object-format={} agent=git/{}", self.service.hash.name(), crate::COMPATIBLE_WITH).as_bytes());
        caps
    }

    fn symref_target(&self) -> Result<Option<Vec<u8>>> {
        let Some(target) = self.service.head_target()? else { return Ok(None) };
        let options = crate::refname::RefNameOptions { allow_onelevel: true, refspec_pattern: false };
        if !crate::refname::check_refname_format(b"HEAD", options)
            || !crate::refname::check_refname_format(&target, options)
        {
            return Ok(None);
        }
        Ok(Some(target))
    }

    fn advertise(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let mut visible = Vec::new();
        if let Some(oid) = self.service.head_oid()? {
            visible.push(RefEntry { name: b"HEAD".to_vec(), oid });
        }
        for reference in self.service.refs()? {
            visible.push(reference);
        }
        let mut sent = false;
        for reference in &visible {
            let hidden = self.service.hidden.is_hidden(&reference.name, &reference.name);
            if hidden {
                if !self.allow_hidden() {
                    self.hidden_refs.insert(reference.oid);
                }
                continue;
            }
            self.own_refs.insert(reference.oid);
            let mut line = reference.oid.to_string().into_bytes();
            line.push(b' ');
            line.extend_from_slice(&reference.name);
            if !sent {
                line.push(0);
                line.extend_from_slice(&self.capabilities());
                sent = true;
            }
            line.push(b'\n');
            packet(out, &line);
            if let Some(peeled) = self.service.peeled(&reference.oid)? {
                let mut peeled_line = format!("{peeled} ").into_bytes();
                peeled_line.extend_from_slice(&reference.name);
                peeled_line.extend_from_slice(b"^{}\n");
                packet(out, &peeled_line);
            }
        }
        if !sent {
            let mut line = Oid::null(self.service.hash).to_string().into_bytes();
            line.extend_from_slice(b" capabilities^{}\0");
            line.extend_from_slice(&self.capabilities());
            line.push(b'\n');
            packet(out, &line);
        }
        for oid in &self.shallow_file {
            let line = format!("shallow {oid}\n");
            packet(out, line.as_bytes());
        }
        flush(out);
        Ok(())
    }

    fn check_non_tip(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        if self.is_our_ref_error_ok() {
            return Ok(false);
        }
        let bad = self
            .wants
            .iter()
            .copied()
            .find(|oid| !self.is_our_ref(oid))
            .unwrap_or_else(|| self.wants[0]);
        let text = format!("upload-pack: not our ref {bad}");
        send_err(out, text.as_bytes())?;
        Ok(true)
    }

    fn is_our_ref_error_ok(&self) -> bool {
        if self.wants.iter().all(|oid| self.is_our_ref(oid)) {
            return true;
        }
        if self.service.policy.allow_uor & ALLOW_REACHABLE_SHA1 == 0 {
            return false;
        }
        let mut starts: Vec<Oid> = self.own_refs.iter().copied().collect();
        starts.extend(self.hidden_refs.iter().copied());
        let Ok(reachable) = reachability(&self.service, &starts) else { return false };
        for oid in &self.wants {
            if self.is_our_ref(oid) {
                continue;
            }
            let Ok(Some(commit)) = peel_to_commit(&self.service, oid) else { return false };
            if !reachable.contains(&commit) {
                return false;
            }
        }
        true
    }

    fn deepen(&mut self, out: &mut Vec<u8>, depth: i64) -> Result<()> {
        if depth == INFINITE_DEPTH && self.shallow_file.is_empty() {
            let interior: HashSet<Oid> = self.client_shallows.iter().copied().collect();
            self.send_unshallow(out, &interior)?;
            return Ok(());
        }
        let depth = if self.deepen_relative {
            match current_shallow_depth(&self.service, &self.wants, &self.client_shallows, &self.shallow_file)? {
                Some(current) => depth.saturating_add(current),
                None => {
                    let interior = HashSet::new();
                    self.send_unshallow(out, &interior)?;
                    return Ok(());
                }
            }
        } else {
            depth
        };
        let result = shallow_depth(&self.service, &self.wants, depth, &self.shallow_file)?;
        let client_shallows: HashSet<Oid> = self.client_shallows.iter().copied().collect();
        for oid in &result.borders {
            if client_shallows.contains(oid) || result.interior.contains(oid) {
                continue;
            }
            self.sent_shallows.insert(*oid);
            let line = format!("shallow {oid}");
            packet_line(out, line.as_bytes());
        }
        self.send_unshallow(out, &result.interior)?;
        Ok(())
    }

    fn deepen_by_rev_list(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let (borders, included) = shallow_by_rev_list(
            &self.service,
            &self.wants,
            self.deepen_since,
            &self.deepen_not,
            &self.shallow_file,
        )?;
        let client_shallows: HashSet<Oid> = self.client_shallows.iter().copied().collect();
        for oid in &borders {
            if client_shallows.contains(oid) {
                continue;
            }
            self.sent_shallows.insert(*oid);
            let line = format!("shallow {oid}");
            packet_line(out, line.as_bytes());
        }
        self.send_unshallow(out, &included)?;
        Ok(())
    }

    fn send_unshallow(&mut self, out: &mut Vec<u8>, interior: &HashSet<Oid>) -> Result<()> {
        for oid in self.client_shallows.clone() {
            if !interior.contains(&oid) {
                continue;
            }
            let line = format!("unshallow {oid}");
            packet_line(out, line.as_bytes());
            if let Some((parents, _)) = commit_parents(&self.service, &oid)? {
                for parent in parents {
                    if self.wanted.insert(parent) {
                        self.wants.push(parent);
                    }
                }
            }
            self.extra_haves.push(oid);
        }
        Ok(())
    }

    fn send_shallow_list(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        if self.depth > 0 && (self.deepen_since.is_some() || !self.deepen_not.is_empty()) {
            return Err(Error::fatal(
                "git upload-pack: deepen and deepen-since (or deepen-not) cannot be used together",
            ));
        }
        if self.depth > 0 {
            self.deepen(out, self.depth)?;
            return Ok(true);
        }
        if self.deepen_since.is_some() || !self.deepen_not.is_empty() {
            self.deepen_by_rev_list(out)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn handle_needs(&mut self, packet: Packet, out: &mut Vec<u8>) -> Result<bool> {
        match packet {
            Packet::Line(line) => {
                self.needs_line(&line, out)?;
                Ok(false)
            }
            Packet::Flush => {
                if self.has_non_tip && self.check_non_tip(out)? {
                    return Ok(true);
                }
                if self.depth > 0 || self.deepen_since.is_some() || !self.deepen_not.is_empty() {
                    self.send_shallow_list(out)?;
                    flush(out);
                }
                self.stage = V0Stage::Haves;
                Ok(false)
            }
            Packet::Delim | Packet::ResponseEnd => Err(Error::fatal("invalid packet")),
        }
    }

    fn needs_line(&mut self, line: &[u8], out: &mut Vec<u8>) -> Result<bool> {
        if let Some(arg) = line.strip_prefix(b"shallow ") {
            let hex_len = self.service.hash.hex_len();
            let Some(head) = arg.get(..hex_len) else {
                return Err(Error::fatal(message([&"invalid shallow line: " as _, &line as _])));
            };
            let Some(oid) = Oid::from_hex(self.service.hash, head) else {
                return Err(Error::fatal(message([&"invalid shallow line: " as _, &line as _])));
            };
            if let Some(object) = self.service.read(&oid)? {
                if object.kind != crate::object::ObjectKind::Commit {
                    return Err(Error::fatal(message([
                        &"invalid shallow object " as _,
                        &oid.to_string() as _,
                    ])));
                }
                if !self.client_shallows.contains(&oid) {
                    self.client_shallows.push(oid);
                }
            }
            return Ok(false);
        }
        if let Some(arg) = line.strip_prefix(b"deepen ") {
            let depth = parse_depth(arg).filter(|depth| *depth > 0).ok_or_else(|| {
                Error::fatal(message([&"Invalid deepen: " as _, &line as _]))
            })?;
            self.depth = depth;
            return Ok(false);
        }
        if line.starts_with(b"deepen-since ") {
            self.deepen_since = Some(parse_deepen_since(line)?);
            return Ok(false);
        }
        if line.starts_with(b"deepen-not ") {
            let oid = parse_deepen_not(&self.service, line)?;
            if !self.deepen_not.contains(&oid) {
                self.deepen_not.push(oid);
            }
            return Ok(false);
        }
        if let Some(arg) = line.strip_prefix(b"filter ") {
            if !self.filter_capability_requested {
                return Err(Error::fatal("git upload-pack: filtering capability not negotiated"));
            }
            if self.filter != Filter::None {
                return Err(Error::fatal("multiple filter-specs cannot be combined"));
            }
            self.filter = Filter::parse(arg)?;
            return Ok(false);
        }
        let Some(arg) = line.strip_prefix(b"want ") else {
            return Err(Error::fatal(message([
                &"git upload-pack: protocol error, expected to get object ID, not '" as _,
                &line as _,
                &"'" as _,
            ])));
        };
        let Some((oid, features)) = parse_hex_oid(self.service.hash, arg) else {
            return Err(Error::fatal(message([
                &"git upload-pack: protocol error, expected to get object ID, not '" as _,
                &line as _,
                &"'" as _,
            ])));
        };
        if has_feature(features, b"deepen-relative") {
            self.deepen_relative = true;
        }
        if has_feature(features, b"multi_ack_detailed") {
            self.multi_ack = 2;
        } else if has_feature(features, b"multi_ack") {
            self.multi_ack = 1;
        }
        if has_feature(features, b"no-done") {
            self.no_done = true;
        }
        if has_feature(features, b"thin-pack") {
            self.use_thin_pack = true;
        }
        if has_feature(features, b"ofs-delta") {
            self.use_ofs_delta = true;
        }
        if has_feature(features, b"side-band-64k") {
            self.use_sideband = 65520;
        } else if has_feature(features, b"side-band") {
            self.use_sideband = 1000;
        }
        if has_feature(features, b"no-progress") {
            self.no_progress = true;
        }
        if has_feature(features, b"include-tag") {
            self.use_include_tag = true;
        }
        if self.service.policy.allow_filter && has_feature(features, b"filter") {
            self.filter_capability_requested = true;
        }
        if self.service.read(&oid)?.is_none() {
            let text = format!("upload-pack: not our ref {oid}");
            send_err(out, text.as_bytes())?;
            return Ok(true);
        }
        if self.wanted.insert(oid) {
            if (self.service.policy.allow_uor & ALLOW_ANY_SHA1) != ALLOW_ANY_SHA1 && !self.is_our_ref(&oid) {
                self.has_non_tip = true;
            }
            self.wants.push(oid);
        }
        Ok(false)
    }

    fn process_have(&mut self, hex: &[u8], out: &mut Vec<u8>) -> Result<()> {
        let hex_len = self.service.hash.hex_len();
        let oid = hex
            .get(..hex_len)
            .and_then(|head| Oid::from_hex(self.service.hash, head))
            .ok_or_else(|| {
                Error::fatal(message([
                    &"git upload-pack: expected SHA1 object, got '" as _,
                    &hex as _,
                    &"'" as _,
                ]))
            })?;
        if !self.service.exists(&oid)? {
            self.got_other = true;
            if self.multi_ack != 0 && self.ok_to_give_up()? {
                let text = if self.multi_ack == 2 {
                    format!("ACK {oid} ready")
                } else {
                    format!("ACK {oid} continue")
                };
                packet_line(out, text.as_bytes());
            }
            return Ok(());
        }
        if let Some(object) = self.service.read(&oid)?
            && object.kind == crate::object::ObjectKind::Commit
            && let Some((parents, date)) = commit_parents(&self.service, &oid)?
        {
            if self.oldest_have == 0 || date < self.oldest_have {
                self.oldest_have = date;
            }
            for parent in parents {
                self.they_have.insert(parent);
            }
        }
        if self.they_have.insert(oid) {
            self.haves.push(oid);
        }
        self.got_common = true;
        self.last_have = Some(oid);
        if self.multi_ack == 2 {
            packet_line(out, format!("ACK {oid} common").as_bytes());
        } else if self.multi_ack == 1 {
            packet_line(out, format!("ACK {oid} continue").as_bytes());
        } else if self.haves.len() == 1 {
            packet_line(out, format!("ACK {oid}").as_bytes());
        }
        Ok(())
    }

    fn ok_to_give_up(&self) -> Result<bool> {
        if self.haves.is_empty() {
            return Ok(false);
        }
        let mut cache = HashSet::new();
        for want in &self.wants {
            if !want_can_reach_have(&self.service, want, &self.they_have, self.oldest_have, &mut cache)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn haves_flush(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        if self.multi_ack == 2
            && self.got_common
            && !self.got_other
            && self.ok_to_give_up()?
            && let Some(last) = self.last_have
        {
            self.sent_ready = true;
            packet_line(out, format!("ACK {last} ready").as_bytes());
        }
        if self.haves.is_empty() || self.multi_ack != 0 {
            packet_line(out, b"NAK");
        }
        if self.no_done && self.sent_ready && let Some(last) = self.last_have {
            packet_line(out, format!("ACK {last}").as_bytes());
            self.send_pack(out)?;
            return Ok(true);
        }
        self.got_common = false;
        self.got_other = false;
        Ok(false)
    }

    fn done(&mut self, out: &mut Vec<u8>) -> Result<()> {
        if !self.haves.is_empty() {
            if self.multi_ack != 0 && let Some(last) = self.last_have {
                packet_line(out, format!("ACK {last}").as_bytes());
            }
        } else {
            packet_line(out, b"NAK");
        }
        self.send_pack(out)
    }

    fn cuts(&self) -> HashSet<Oid> {
        let mut cuts: HashSet<Oid> = self.shallow_file.iter().copied().collect();
        cuts.extend(self.sent_shallows.iter().copied());
        cuts.extend(self.client_shallows.iter().copied());
        cuts
    }

    fn tag_candidates(&self) -> Result<Vec<(Oid, Oid)>> {
        let mut tags = Vec::new();
        for reference in self.service.refs()? {
            if !reference.name.starts_with(b"refs/tags/") {
                continue;
            }
            if let Some(peeled) = self.service.peeled(&reference.oid)? {
                tags.push((reference.oid, peeled));
            }
        }
        Ok(tags)
    }

    fn send_pack(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let cuts = self.cuts();
        let mut haves = self.haves.clone();
        haves.extend(self.extra_haves.iter().copied());
        let tags = if self.use_include_tag { self.tag_candidates()? } else { Vec::new() };
        let pack = packgen::build_pack(
            &self.service.odb,
            self.service.hash,
            &self.wants,
            &haves,
            &cuts,
            &self.filter,
            self.use_include_tag,
            &tags,
        )?;
        if !self.no_progress && self.use_sideband > 0 && pack.len() >= 12 {
            let objects = u32::from_be_bytes([pack[8], pack[9], pack[10], pack[11]]);
            write_progress(out, self.use_sideband, objects);
        }
        write_pack(out, &pack, self.use_sideband);
        Ok(())
    }

    pub fn handle(&mut self, packet: Packet, out: &mut Vec<u8>) -> Result<bool> {
        match self.stage {
            V0Stage::Needs => self.handle_needs(packet, out),
            V0Stage::Haves => match packet {
                Packet::Line(line) => {
                    if let Some(hex) = line.strip_prefix(b"have ") {
                        self.process_have(hex, out)?;
                        Ok(false)
                    } else if line == b"done" {
                        self.done(out)?;
                        Ok(true)
                    } else {
                        Err(Error::fatal(message([
                            &"git upload-pack: expected SHA1 list, got '" as _,
                            &line as _,
                            &"'" as _,
                        ])))
                    }
                }
                Packet::Flush => self.haves_flush(out),
                Packet::Delim | Packet::ResponseEnd => Err(Error::fatal("invalid packet")),
            },
        }
    }

    pub fn eof(&mut self, _out: &mut Vec<u8>) -> Result<bool> {
        Ok(true)
    }
}

fn parse_depth(text: &[u8]) -> Option<i64> {
    let text = text.strip_prefix(b"+").unwrap_or(text);
    let digits = text.strip_prefix(b"0x").or_else(|| text.strip_prefix(b"0X"));
    if let Some(digits) = digits {
        return i64::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok();
    }
    std::str::from_utf8(text).ok()?.parse::<i64>().ok()
}

fn parse_deepen_since(line: &[u8]) -> Result<i64> {
    let Some(arg) = line.strip_prefix(b"deepen-since ") else {
        return Err(Error::fatal(message([&"Invalid deepen-since: " as _, &line as _])));
    };
    let text = std::str::from_utf8(arg).ok().filter(|text| !text.is_empty());
    let value = text.and_then(|text| text.parse::<i64>().ok());
    match value {
        Some(value) if value != -1 => Ok(value),
        _ => Err(Error::fatal(message([&"Invalid deepen-since: " as _, &line as _]))),
    }
}

fn parse_deepen_not(service: &Service, line: &[u8]) -> Result<Oid> {
    let Some(arg) = line.strip_prefix(b"deepen-not ") else {
        return Err(Error::fatal(message([&"git upload-pack: deepen-not is not a ref: " as _, &line as _])));
    };
    let mut found: Vec<Oid> = Vec::new();
    for candidate in crate::refs::candidates(arg) {
        if let Resolution::Found { oid, .. } = service.refs.resolve(&candidate)?
            && !oid.is_null()
            && !found.contains(&oid)
        {
            found.push(oid);
        }
    }
    if found.len() > 1 {
        return Err(Error::fatal(message([&"git upload-pack: ambiguous deepen-not: " as _, &line as _])));
    }
    match found.first() {
        Some(oid) => Ok(*oid),
        None => Err(Error::fatal(message([
            &"git upload-pack: deepen-not is not a ref: " as _,
            &line as _,
        ]))),
    }
}

/// The commits a rev-list-based deepening keeps: reachable from `wants`, not older than
/// `since`, not reachable from `exclude`. Returns the border commits, those with a parent
/// outside the kept set, as upstream `get_shallow_commits_by_rev_list`.
fn shallow_by_rev_list(
    service: &Service,
    wants: &[Oid],
    since: Option<i64>,
    exclude: &[Oid],
    server_shallow: &BTreeSet<Oid>,
) -> Result<(Vec<Oid>, HashSet<Oid>)> {
    let mut excluded: HashSet<Oid> = HashSet::new();
    let mut stack: Vec<Oid> = Vec::new();
    for oid in exclude {
        if let Some(commit) = peel_to_commit(service, oid)? {
            stack.push(commit);
        }
    }
    while let Some(oid) = stack.pop() {
        if !excluded.insert(oid) {
            continue;
        }
        if server_shallow.contains(&oid) {
            continue;
        }
        if let Some((parents, _)) = commit_parents(service, &oid)? {
            stack.extend(parents);
        }
    }
    let mut included: HashSet<Oid> = HashSet::new();
    let mut stack: Vec<Oid> = Vec::new();
    for oid in wants {
        if let Some(commit) = peel_to_commit(service, oid)? {
            stack.push(commit);
        }
    }
    while let Some(oid) = stack.pop() {
        if included.contains(&oid) || excluded.contains(&oid) {
            continue;
        }
        let Some((parents, date)) = commit_parents(service, &oid)? else { continue };
        if let Some(since) = since
            && date < since
        {
            continue;
        }
        included.insert(oid);
        if server_shallow.contains(&oid) {
            continue;
        }
        stack.extend(parents);
    }
    if included.is_empty() {
        return Err(Error::fatal("no commits selected for shallow requests"));
    }
    let mut borders: Vec<Oid> = Vec::new();
    for oid in &included {
        let parents = if server_shallow.contains(oid) {
            Vec::new()
        } else {
            commit_parents(service, oid)?.map_or_else(Vec::new, |(parents, _)| parents)
        };
        if parents.iter().any(|parent| !included.contains(parent)) {
            borders.push(*oid);
        }
    }
    borders.sort();
    Ok((borders, included))
}

/// The shallow depth at which the client's shallow points first cut the history of `heads`,
/// in commits from a head, or `None` when no head reaches one. Upstream `get_shallows_depth`.
fn current_shallow_depth(
    service: &Service,
    heads: &[Oid],
    client_shallows: &[Oid],
    server_shallow: &BTreeSet<Oid>,
) -> Result<Option<i64>> {
    let client_set: HashSet<Oid> = client_shallows.iter().copied().collect();
    let mut best: std::collections::HashMap<Oid, i64> = std::collections::HashMap::new();
    let mut stack: Vec<Oid> = Vec::new();
    for head in heads {
        let Some(commit) = peel_to_commit(service, head)? else { continue };
        if best.insert(commit, 1).is_none() {
            stack.push(commit);
        }
    }
    let mut found: Option<i64> = None;
    while let Some(commit) = stack.pop() {
        let depth = best[&commit];
        if client_set.contains(&commit) && found.is_none_or(|current| depth < current) {
            found = Some(depth);
        }
        if server_shallow.contains(&commit) {
            continue;
        }
        let Some((parents, _)) = commit_parents(service, &commit)? else { continue };
        for parent in parents {
            let next = depth + 1;
            match best.get(&parent).copied() {
                Some(existing) if existing <= next => {}
                _ => {
                    best.insert(parent, next);
                    stack.push(parent);
                }
            }
        }
    }
    Ok(found)
}

fn write_progress(out: &mut Vec<u8>, sideband: usize, objects: u32) {
    if sideband == 0 {
        return;
    }
    let text = format!(
        "Enumerating objects: {objects}, done.\nCounting objects: 100% ({objects}/{objects}), done.\nTotal {objects} (delta 0), reused 0 (delta 0), pack-reused 0\n"
    );
    for line in text.split_inclusive('\n') {
        let mut data = Vec::with_capacity(line.len() + 6);
        data.push(2);
        data.extend_from_slice(line.as_bytes());
        packet(out, &data);
    }
}

fn write_pack(out: &mut Vec<u8>, pack: &[u8], sideband: usize) {
    if sideband == 0 {
        out.extend_from_slice(pack);
        return;
    }
    let chunk = sideband.saturating_sub(5).max(1);
    for part in pack.chunks(chunk) {
        let mut data = Vec::with_capacity(part.len() + 1);
        data.push(1);
        data.extend_from_slice(part);
        packet(out, &data);
    }
    flush(out);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum V2Command {
    LsRefs,
    Fetch,
}

impl V2Command {
    fn name(self) -> &'static [u8] {
        match self {
            Self::LsRefs => b"ls-refs",
            Self::Fetch => b"fetch",
        }
    }
}

enum V2Phase {
    Keys,
    Args,
}

struct FetchQuery {
    wants: Vec<Oid>,
    wanted_refs: Vec<(Vec<u8>, Oid)>,
    haves: Vec<Oid>,
    they_have: HashSet<Oid>,
    oldest_have: i64,
    client_shallows: Vec<Oid>,
    depth: i64,
    deepen_relative: bool,
    deepen_since: Option<i64>,
    deepen_not: Vec<Oid>,
    filter: Filter,
    include_tag: bool,
    thin_pack: bool,
    ofs_delta: bool,
    no_progress: bool,
    done: bool,
    wait_for_done: bool,
    seen_haves: bool,
}

fn parse_fetch_args(service: &Service, args: &[Vec<u8>], out: &mut Vec<u8>) -> Result<Option<FetchQuery>> {
        let mut wants: Vec<Oid> = Vec::new();
        let mut wanted: HashSet<Oid> = HashSet::new();
        let mut wanted_refs: Vec<(Vec<u8>, Oid)> = Vec::new();
        let mut haves: Vec<Oid> = Vec::new();
        let mut they_have: HashSet<Oid> = HashSet::new();
        let mut oldest_have: i64 = 0;
        let mut client_shallows: Vec<Oid> = Vec::new();
        let mut depth: i64 = 0;
        let mut deepen_relative = false;
        let mut deepen_since: Option<i64> = None;
        let mut deepen_not: Vec<Oid> = Vec::new();
        let mut filter = Filter::None;
        let mut include_tag = false;
        let mut thin_pack = false;
        let mut ofs_delta = false;
        let mut no_progress = false;
        let mut done = false;
        let mut wait_for_done = false;
        let mut seen_haves = false;

        for arg in args {
            let line = arg.as_slice();
            if let Some(rest) = line.strip_prefix(b"want ") {
                let Some((oid, _)) = parse_hex_oid(service.hash, rest) else {
                    return Err(Error::fatal(message([
                        &"git upload-pack: protocol error, expected to get oid, not '" as _,
                        &line as _,
                        &"'" as _,
                    ])));
                };
                if service.read(&oid)?.is_none() {
                    let text = format!("upload-pack: not our ref {oid}");
                    send_err(out, text.as_bytes())?;
                    return Ok(None);
                }
                if wanted.insert(oid) {
                    wants.push(oid);
                }
                continue;
            }
            if let Some(name) = line.strip_prefix(b"want-ref ") {
                if !service.policy.allow_ref_in_want {
                    return Err(Error::fatal(message([
                        &"unexpected line: '" as _,
                        &line as _,
                        &"'" as _,
                    ])));
                }
                if service.hidden.is_hidden(name, name) {
                    let text = format!("unknown ref {}", String::from_utf8_lossy(name));
                    send_err(out, text.as_bytes())?;
                    return Ok(None);
                }
                let Resolution::Found { oid, .. } = service.refs.resolve(name)? else {
                    let text = format!("unknown ref {}", String::from_utf8_lossy(name));
                    send_err(out, text.as_bytes())?;
                    return Ok(None);
                };
                if wanted_refs.iter().any(|(existing, _)| existing == name) {
                    let text = format!("duplicate want-ref {}", String::from_utf8_lossy(name));
                    send_err(out, text.as_bytes())?;
                    return Ok(None);
                }
                if service.read(&oid)?.is_none() {
                    let text = format!("upload-pack: not our ref {oid}");
                    send_err(out, text.as_bytes())?;
                    return Ok(None);
                }
                wanted_refs.push((name.to_vec(), oid));
                if wanted.insert(oid) {
                    wants.push(oid);
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix(b"have ") {
                let Some((oid, _)) = parse_hex_oid(service.hash, rest) else {
                    return Err(Error::fatal(message([
                        &"git upload-pack: expected SHA1 object, got '" as _,
                        &rest as _,
                        &"'" as _,
                    ])));
                };
                seen_haves = true;
                if service.exists(&oid)? {
                    if let Some(object) = service.read(&oid)?
                        && object.kind == crate::object::ObjectKind::Commit
                        && let Some((parents, date)) = commit_parents(&service, &oid)?
                    {
                        if oldest_have == 0 || date < oldest_have {
                            oldest_have = date;
                        }
                        for parent in parents {
                            they_have.insert(parent);
                        }
                    }
                    if they_have.insert(oid) {
                        haves.push(oid);
                    }
                }
                continue;
            }
            match line {
                b"thin-pack" => thin_pack = true,
                b"ofs-delta" => ofs_delta = true,
                b"no-progress" => no_progress = true,
                b"include-tag" => include_tag = true,
                b"done" => done = true,
                b"wait-for-done" => wait_for_done = true,
                b"deepen-relative" => deepen_relative = true,
                _ => {
                    if let Some(rest) = line.strip_prefix(b"shallow ") {
                        let Some((oid, _)) = parse_hex_oid(service.hash, rest) else {
                            return Err(Error::fatal(message([
                                &"invalid shallow line: " as _,
                                &line as _,
                            ])));
                        };
                        if let Some(object) = service.read(&oid)? {
                            if object.kind != crate::object::ObjectKind::Commit {
                                return Err(Error::fatal(message([
                                    &"invalid shallow object " as _,
                                    &oid.to_string() as _,
                                ])));
                            }
                            if !client_shallows.contains(&oid) {
                                client_shallows.push(oid);
                            }
                        }
                    } else if let Some(rest) = line.strip_prefix(b"deepen ") {
                        depth = parse_depth(rest).filter(|depth| *depth > 0).ok_or_else(|| {
                            Error::fatal(message([&"Invalid deepen: " as _, &line as _]))
                        })?;
                    } else if line.starts_with(b"deepen-since ") {
                        deepen_since = Some(parse_deepen_since(line)?);
                    } else if line.starts_with(b"deepen-not ") {
                        let oid = parse_deepen_not(&service, line)?;
                        if !deepen_not.contains(&oid) {
                            deepen_not.push(oid);
                        }
                    } else if let Some(rest) = line.strip_prefix(b"filter ") {
                        if !service.policy.allow_filter {
                            return Err(Error::fatal(message([
                                &"unexpected line: '" as _,
                                &line as _,
                                &"'" as _,
                            ])));
                        }
                        if filter != Filter::None {
                            return Err(Error::fatal("multiple filter-specs cannot be combined"));
                        }
                        filter = Filter::parse(rest)?;
                    } else {
                        return Err(Error::fatal(message([
                            &"unexpected line: '" as _,
                            &line as _,
                            &"'" as _,
                        ])));
                    }
                }
            }
        }
    Ok(Some(FetchQuery {
        wants,
        wanted_refs,
        haves,
        they_have,
        oldest_have,
        client_shallows,
        depth,
        deepen_relative,
        deepen_since,
        deepen_not,
        filter,
        include_tag,
        thin_pack,
        ofs_delta,
        no_progress,
        done,
        wait_for_done,
        seen_haves,
    }))
}

pub struct V2 {
    service: Service,
    phase: V2Phase,
    command: Option<V2Command>,
    args: Vec<Vec<u8>>,
    shallow_file: BTreeSet<Oid>,
    registered_shallows: BTreeSet<Oid>,
    client_hash: Option<HashKind>,
    thin_pack: bool,
    ofs_delta: bool,
}

impl V2 {
    fn new(service: Service) -> Result<Self> {
        if service.policy.allow_sideband_all {
            return Err(Error::unsupported("uploadpack.allowSidebandAll"));
        }
        if service.policy.allow_packfile_uris {
            return Err(Error::unsupported("uploadpack.blobPackfileUri"));
        }
        let shallow_file = service.shallow_file()?;
        Ok(Self {
            service,
            phase: V2Phase::Keys,
            command: None,
            args: Vec::new(),
            shallow_file,
            registered_shallows: BTreeSet::new(),
            client_hash: None,
            thin_pack: false,
            ofs_delta: false,
        })
    }

    fn advertise(&self, out: &mut Vec<u8>) {
        for line in &advertisement_lines(&self.service.policy, self.service.hash) {
            packet_line(out, line);
        }
        flush(out);
    }

    fn finish_request(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        let Some(command) = self.command.take() else {
            return Err(Error::fatal("no command requested"));
        };
        let args = std::mem::take(&mut self.args);
        let client_hash = self.client_hash.take().unwrap_or(HashKind::Sha1);
        if client_hash != self.service.hash {
            return Err(Error::fatal(format!(
                "mismatched object format: server {}; client {}",
                self.service.hash.name(),
                client_hash.name()
            )));
        }
        self.phase = V2Phase::Keys;
        match command {
            V2Command::LsRefs => {
                self.ls_refs(&args, out)?;
                Ok(false)
            }
            V2Command::Fetch => self.fetch_command(&args, out),
        }
    }

    fn handle(&mut self, packet: Packet, out: &mut Vec<u8>) -> Result<bool> {
        match self.phase {
            V2Phase::Keys => match packet {
                Packet::Line(line) => {
                    if let Some(rest) = line.strip_prefix(b"command=") {
                        let command = match rest {
                            b"ls-refs" => V2Command::LsRefs,
                            b"fetch" => V2Command::Fetch,
                            other => {
                                return Err(Error::fatal(message([
                                    &"invalid command '" as _,
                                    &other as _,
                                    &"'" as _,
                                ])));
                            }
                        };
                        if let Some(previous) = self.command {
                            return Err(Error::fatal(message([
                                &"command '" as _,
                                &rest as _,
                                &"' requested after already requesting command '" as _,
                                &previous.name() as _,
                                &"'" as _,
                            ])));
                        }
                        self.command = Some(command);
                    } else if let Some(value) = line.strip_prefix(b"object-format=") {
                        let Some(kind) = HashKind::from_name(value) else {
                            return Err(Error::fatal(message([
                                &"unknown object format '" as _,
                                &value as _,
                                &"'" as _,
                            ])));
                        };
                        self.client_hash = Some(kind);
                    } else if line.starts_with(b"agent=")
                        || line.starts_with(b"server-option=")
                        || line.starts_with(b"session-id=")
                        || line.starts_with(b"promisor-remote=")
                    {
                    } else {
                        return Err(Error::fatal(message([
                            &"unknown capability '" as _,
                            &line as _,
                            &"'" as _,
                        ])));
                    }
                    Ok(false)
                }
                Packet::Delim => {
                    self.phase = V2Phase::Args;
                    Ok(false)
                }
                Packet::Flush => self.finish_request(out),
                Packet::ResponseEnd => Err(Error::fatal("unexpected response end packet")),
            },
            V2Phase::Args => match packet {
                Packet::Line(line) => {
                    self.args.push(line);
                    Ok(false)
                }
                Packet::Flush => self.finish_request(out),
                Packet::Delim | Packet::ResponseEnd => {
                    let name = self.command.map_or(&b""[..], V2Command::name);
                    Err(Error::fatal(message([
                        &"expected flush after " as _,
                        &name as _,
                        &" arguments" as _,
                    ])))
                }
            },
        }
    }

    pub fn eof(&mut self, _out: &mut Vec<u8>) -> Result<bool> {
        match self.phase {
            V2Phase::Keys if self.command.is_none() => Ok(true),
            V2Phase::Keys => Ok(true),
            V2Phase::Args => {
                let name = self.command.map_or(&b""[..], V2Command::name);
                Err(Error::fatal(message([
                    &"expected flush after " as _,
                    &name as _,
                    &" arguments" as _,
                ])))
            }
        }
    }

    fn ls_refs(&self, args: &[Vec<u8>], out: &mut Vec<u8>) -> Result<()> {
        let mut peel = false;
        let mut symrefs = false;
        let mut unborn = false;
        let mut prefixes: Vec<Vec<u8>> = Vec::new();
        for arg in args {
            match arg.as_slice() {
                b"peel" => peel = true,
                b"symrefs" => symrefs = true,
                b"unborn" => {
                    unborn = matches!(self.service.policy.lsrefs_unborn, Unborn::Advertise | Unborn::Allow);
                }
                other => {
                    if let Some(prefix) = other.strip_prefix(b"ref-prefix ") {
                        if prefixes.len() < 65536 {
                            prefixes.push(prefix.to_vec());
                        }
                    } else {
                        return Err(Error::fatal(message([
                            &"unexpected line: '" as _,
                            &other as _,
                            &"'" as _,
                        ])));
                    }
                }
            }
        }
        if prefixes.len() >= 65536 {
            prefixes.clear();
        }
        let matches = |name: &[u8]| prefixes.is_empty() || prefixes.iter().any(|prefix| name.starts_with(prefix));
        let hidden = |name: &[u8]| self.service.hidden.is_hidden(name, name);

        if !hidden(b"HEAD") && matches(b"HEAD") {
            let target = self.service.head_target()?;
            match self.service.head_oid()? {
                Some(oid) => {
                    let mut line = format!("{oid} HEAD").into_bytes();
                    if symrefs && let Some(target) = &target {
                        line.extend_from_slice(b" symref-target:");
                        line.extend_from_slice(target);
                    }
                    if peel && let Some(peeled) = self.service.peeled(&oid)? {
                        line.extend_from_slice(format!(" peeled:{peeled}").as_bytes());
                    }
                    line.push(b'\n');
                    packet(out, &line);
                }
                None => {
                    if unborn
                        && symrefs
                        && let Some(target) = &target
                    {
                        let mut line = b"unborn HEAD symref-target:".to_vec();
                        line.extend_from_slice(target);
                        line.push(b'\n');
                        packet(out, &line);
                    }
                }
            }
        }
        for reference in self.service.refs.list(b"refs/")? {
            if hidden(&reference.name) || !matches(&reference.name) {
                continue;
            }
            let mut line = format!("{} ", reference.oid).into_bytes();
            line.extend_from_slice(&reference.name);
            if symrefs && reference.is_symbolic {
                let target = match self.service.refs.resolve(&reference.name)? {
                    Resolution::Found { name, .. } => name,
                    _ => reference.name.clone(),
                };
                line.extend_from_slice(b" symref-target:");
                line.extend_from_slice(&target);
            }
            if peel && let Some(peeled) = self.service.peeled(&reference.oid)? {
                line.extend_from_slice(format!(" peeled:{peeled}").as_bytes());
            }
            line.push(b'\n');
            packet(out, &line);
        }
        flush(out);
        Ok(())
    }

    fn fetch_command(&mut self, args: &[Vec<u8>], out: &mut Vec<u8>) -> Result<bool> {
        let Some(query) = parse_fetch_args(&self.service, args, out)? else {
            return Ok(true);
        };
        let FetchQuery {
            wants,
            wanted_refs,
            haves,
            mut they_have,
            oldest_have,
            client_shallows,
            depth,
            deepen_relative,
            deepen_since,
            deepen_not,
            filter,
            include_tag,
            thin_pack,
            ofs_delta,
            no_progress,
            done,
            wait_for_done,
            seen_haves,
        } = query;
        self.thin_pack = thin_pack;
        self.ofs_delta = ofs_delta;
        if wants.is_empty() && !wait_for_done {
            return Ok(false);
        }
        let mut extra_haves: Vec<Oid> = Vec::new();
        let mut sent_shallows: HashSet<Oid> = HashSet::new();
        if seen_haves && !done {
            packet_line(out, b"acknowledgments");
            if haves.is_empty() {
                packet_line(out, b"NAK");
            }
            for oid in &haves {
                packet_line(out, format!("ACK {oid}").as_bytes());
            }
            let ready = !wait_for_done && v2_ok_to_give_up(&self.service, &wants, &haves, &they_have, oldest_have)?;
            if ready {
                packet_line(out, b"ready");
                delim(out);
            } else {
                flush(out);
                return Ok(false);
            }
        }
        self.send_pack_sections(
            out,
            &wants,
            &wanted_refs,
            &haves,
            &mut they_have,
            oldest_have,
            &client_shallows,
            depth,
            deepen_since,
            &deepen_not,
            deepen_relative,
            no_progress,
            &mut extra_haves,
            &mut sent_shallows,
            &filter,
            include_tag,
        )?;
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    fn send_shallow_sections(
        &mut self,
        out: &mut Vec<u8>,
        wants: &[Oid],
        client_shallows: &[Oid],
        depth: i64,
        deepen_since: Option<i64>,
        deepen_not: &[Oid],
        deepen_relative: bool,
        extra_haves: &mut Vec<Oid>,
        sent_shallows: &mut HashSet<Oid>,
    ) -> Result<(Vec<Oid>, BTreeSet<Oid>)> {
        let mut pack_wants = wants.to_vec();
        let mut pack_wanted: HashSet<Oid> = wants.iter().copied().collect();
        let mut server_shallow: BTreeSet<Oid> = self.shallow_file.clone();
        server_shallow.extend(self.registered_shallows.iter().copied());
        let deepen_rev_list = deepen_since.is_some() || !deepen_not.is_empty();
        if depth > 0 && deepen_rev_list {
            return Err(Error::fatal(
                "git upload-pack: deepen and deepen-since (or deepen-not) cannot be used together",
            ));
        }
        let needs_shallow_section =
            depth > 0 || deepen_rev_list || !client_shallows.is_empty() || !server_shallow.is_empty();
        if needs_shallow_section {
            packet_line(out, b"shallow-info");
            if depth > 0 {
                let depth = if deepen_relative {
                    match current_shallow_depth(&self.service, wants, client_shallows, &server_shallow)? {
                        Some(current) => depth.saturating_add(current),
                        None => 0,
                    }
                } else {
                    depth
                };
                let result = if depth == 0 {
                    ShallowResult { borders: Vec::new(), interior: HashSet::new() }
                } else {
                    shallow_depth(&self.service, wants, depth, &server_shallow)?
                };
                let client_set: HashSet<Oid> = client_shallows.iter().copied().collect();
                for oid in &result.borders {
                    if client_set.contains(oid) || result.interior.contains(oid) {
                        continue;
                    }
                    sent_shallows.insert(*oid);
                    packet_line(out, format!("shallow {oid}").as_bytes());
                }
                self.registered_shallows.extend(sent_shallows.iter().copied());
                for oid in client_shallows {
                    if !result.interior.contains(oid) {
                        continue;
                    }
                    packet_line(out, format!("unshallow {oid}").as_bytes());
                    if let Some((parents, _)) = commit_parents(&self.service, oid)? {
                        for parent in parents {
                            if pack_wanted.insert(parent) {
                                pack_wants.push(parent);
                            }
                        }
                    }
                    extra_haves.push(*oid);
                }
                self.registered_shallows.extend(client_shallows.iter().copied());
            } else if deepen_rev_list {
                let (borders, included) = shallow_by_rev_list(
                    &self.service,
                    wants,
                    deepen_since,
                    deepen_not,
                    &server_shallow,
                )?;
                let client_set: HashSet<Oid> = client_shallows.iter().copied().collect();
                for oid in &borders {
                    if client_set.contains(oid) {
                        continue;
                    }
                    sent_shallows.insert(*oid);
                    packet_line(out, format!("shallow {oid}").as_bytes());
                }
                self.registered_shallows.extend(sent_shallows.iter().copied());
                for oid in client_shallows {
                    if !included.contains(oid) {
                        continue;
                    }
                    packet_line(out, format!("unshallow {oid}").as_bytes());
                    if let Some((parents, _)) = commit_parents(&self.service, oid)? {
                        for parent in parents {
                            if pack_wanted.insert(parent) {
                                pack_wants.push(parent);
                            }
                        }
                    }
                    extra_haves.push(*oid);
                }
                self.registered_shallows.extend(client_shallows.iter().copied());
            } else {
                self.registered_shallows.extend(client_shallows.iter().copied());
                if !server_shallow.is_empty() {
                    let result = shallow_depth(&self.service, wants, INFINITE_DEPTH, &server_shallow)?;
                    let client_set: HashSet<Oid> = client_shallows.iter().copied().collect();
                    for oid in &result.borders {
                        if client_set.contains(oid) || result.interior.contains(oid) {
                            continue;
                        }
                        sent_shallows.insert(*oid);
                        packet_line(out, format!("shallow {oid}").as_bytes());
                    }
                    for oid in client_shallows {
                        if !result.interior.contains(oid) {
                            continue;
                        }
                        packet_line(out, format!("unshallow {oid}").as_bytes());
                        if let Some((parents, _)) = commit_parents(&self.service, oid)? {
                            for parent in parents {
                                if pack_wanted.insert(parent) {
                                    pack_wants.push(parent);
                                }
                            }
                        }
                        extra_haves.push(*oid);
                    }
                }
            }
            delim(out);
        }
        Ok((pack_wants, server_shallow))
    }

    fn send_pack_sections(
        &mut self,
        out: &mut Vec<u8>,
        wants: &[Oid],
        wanted_refs: &[(Vec<u8>, Oid)],
        haves: &[Oid],
        _they_have: &mut HashSet<Oid>,
        _oldest_have: i64,
        client_shallows: &[Oid],
        depth: i64,
        deepen_since: Option<i64>,
        deepen_not: &[Oid],
        deepen_relative: bool,
        no_progress: bool,
        extra_haves: &mut Vec<Oid>,
        sent_shallows: &mut HashSet<Oid>,
        filter: &Filter,
        include_tag: bool,
    ) -> Result<()> {
        let (pack_wants, server_shallow) = self.send_shallow_sections(
            out,
            wants,
            client_shallows,
            depth,
            deepen_since,
            deepen_not,
            deepen_relative,
            extra_haves,
            sent_shallows,
        )?;
        if !wanted_refs.is_empty() {
            packet_line(out, b"wanted-refs");
            for (name, oid) in wanted_refs {
                let mut line = format!("{oid} ").into_bytes();
                line.extend_from_slice(name);
                line.push(b'\n');
                packet(out, &line);
            }
            delim(out);
        }
        packet_line(out, b"packfile");
        let mut cuts: HashSet<Oid> = server_shallow.iter().copied().collect();
        cuts.extend(self.registered_shallows.iter().copied());
        cuts.extend(client_shallows.iter().copied());
        let mut pack_haves = haves.to_vec();
        pack_haves.extend(extra_haves.iter().copied());
        let tags = if include_tag { self.tag_candidates()? } else { Vec::new() };
        if let Some(hook) = self.service.policy.pack_objects_hook.clone() {
            let filter_spec = filter.spec();
            let boundary = self.shallow_file.clone();
            let spec = crate::upload_pack::pack::HookSpec {
                environment: &self.service.environment,
                git_dir: &self.service.repository.git_dir,
                hook: &hook,
                shallow: !cuts.is_empty(),
                shallow_boundary: &boundary,
                thin: self.thin_pack,
                ofs_delta: self.ofs_delta,
                include_tag,
                no_progress,
                filter_spec: filter_spec.as_deref(),
                uri_protocols: &[],
                wants,
                haves,
                extra_edges: extra_haves.as_slice(),
            };
            crate::upload_pack::pack::create_hook_pack_spec(&spec, 65520, out)?;
            return Ok(());
        }
        let pack = packgen::build_pack(
            &self.service.odb,
            self.service.hash,
            &pack_wants,
            &pack_haves,
            &cuts,
            filter,
            include_tag,
            &tags,
        )?;
        if !no_progress && pack.len() >= 12 {
            let objects = u32::from_be_bytes([pack[8], pack[9], pack[10], pack[11]]);
            write_progress(out, 65520, objects);
        }
        write_pack(out, &pack, 65520);
        Ok(())
    }
}

impl V2 {
    fn tag_candidates(&self) -> Result<Vec<(Oid, Oid)>> {
        let mut tags = Vec::new();
        for reference in self.service.refs()? {
            if !reference.name.starts_with(b"refs/tags/") {
                continue;
            }
            if let Some(peeled) = self.service.peeled(&reference.oid)? {
                tags.push((reference.oid, peeled));
            }
        }
        Ok(tags)
    }
}

fn v2_ok_to_give_up(
    service: &Service,
    wants: &[Oid],
    haves: &[Oid],
    they_have: &HashSet<Oid>,
    oldest_have: i64,
) -> Result<bool> {
    if haves.is_empty() {
        return Ok(false);
    }
    let mut cache = HashSet::new();
    for want in wants {
        if !want_can_reach_have(service, want, they_have, oldest_have, &mut cache)? {
            return Ok(false);
        }
    }
    Ok(true)
}
