//! The asking half of fetch-pack: reading an advertisement, choosing refs, negotiating
//! common commits and receiving the pack.
//!
//! Ported from upstream `fetch-pack.c`, the client side of `connect.c`, and the
//! `get_remote_refs` / `process_ack` paths of protocol v2.

use std::cell::OnceCell;
use std::collections::{BinaryHeap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::commit_graph;
use crate::config::Config;
use crate::connect::ProtocolVersion;
use crate::environment::Environment;
use crate::error::message;
use crate::negotiator::{self, Negotiator};
use crate::object::ObjectKind;
use crate::odb::{Odb, Tag};
use crate::oid::{HashKind, Oid};
use crate::pktline::{self, ReadStatus};
use crate::refname::{self, RefNameOptions};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::tree;
use crate::{Error, Result};

use super::link::Transport;
use super::receive;
use super::shallow::ClientShallow;
use crate::shallow::{ShallowInfo, TemporaryShallow, assign_shallow_commits_to_refs};
use super::{Args, Filter, MatchStatus, Ref, Sought};

const ALLOW_TIP_SHA1: u8 = 0x01;
const ALLOW_REACHABLE_SHA1: u8 = 0x02;
const MAX_IN_VAIN: i64 = 256;
const INITIAL_FLUSH: i64 = 16;
const PIPESAFE_FLUSH: i64 = 32;
const LARGE_FLUSH: i64 = 16384;

#[derive(Clone, Debug, Default)]
pub struct Caps {
    v1: Vec<u8>,
    v2: Vec<Vec<u8>>,
    /// The names to send back for the server's `promisor-remote` capability.
    pub promisor_reply: Option<Vec<u8>>,
}

fn feature_tokens(list: &[u8]) -> impl Iterator<Item = &[u8]> {
    list.split(|&byte| byte == b' ' || byte == b'\t' || byte == b'\n').filter(|token| !token.is_empty())
}

/// Upstream `parse_feature_value`.
fn feature_value<'a>(list: &'a [u8], feature: &[u8]) -> Option<&'a [u8]> {
    for token in feature_tokens(list) {
        if token == feature {
            return Some(&[]);
        }
        if let Some(value) = token.strip_prefix(feature).and_then(|rest| rest.strip_prefix(b"=")) {
            return Some(value);
        }
    }
    None
}

impl Caps {
    pub fn from_v2_lines(lines: Vec<Vec<u8>>) -> Self {
        Self { v1: Vec::new(), v2: lines, promisor_reply: None }
    }

    /// Accepts the server's advertised promisor remotes, if it advertised any.
    pub fn accept_promisor_remote(
        &mut self,
        environment: &Environment,
        repository: &Repository,
    ) -> Result<()> {
        if let Some(info) = self.v2_value(b"promisor-remote").map(<[u8]>::to_vec) {
            self.promisor_reply =
                crate::promisor::promisor_remote_reply(environment, repository, &info)?;
        }
        Ok(())
    }

    pub fn supports(&self, feature: &[u8]) -> bool {
        feature_value(&self.v1, feature).is_some()
    }

    pub fn value(&self, feature: &[u8]) -> Option<&[u8]> {
        feature_value(&self.v1, feature)
    }

    pub fn v2_supports(&self, name: &[u8]) -> bool {
        self.v2.iter().any(|line| {
            line.strip_prefix(name)
                .is_some_and(|rest| rest.is_empty() || rest.first() == Some(&b'='))
        })
    }

    pub fn v2_value(&self, name: &[u8]) -> Option<&[u8]> {
        self.v2.iter().find_map(|line| line.strip_prefix(name)?.strip_prefix(b"="))
    }

    pub fn supports_feature(&self, capability: &[u8], feature: &[u8]) -> bool {
        for line in &self.v2 {
            if let Some(rest) = line.strip_prefix(capability) {
                if rest.is_empty() || rest.first() == Some(&b'=') {
                    let value = rest.strip_prefix(b"=").unwrap_or(rest);
                    if feature_value(value, feature).is_some() {
                        return true;
                    }
                }
                break;
            }
        }
        false
    }

    fn supports_hash(&self, hash: HashKind) -> bool {
        match self.value(b"object-format") {
            Some(name) => name == hash.name().as_bytes(),
            None => hash == HashKind::Sha1,
        }
    }
}

/// Adds the client's trace2 session id to a v2 command's capabilities when configured and
/// advertised by the server.
pub(super) fn push_session_id(
    request: &mut Vec<u8>,
    environment: &Environment,
    config: &Config,
    caps: &Caps,
) -> Result<()> {
    if config.flag("transfer.advertisesid")?.unwrap_or(false) && caps.v2_supports(b"session-id") {
        let mut copy = environment.clone();
        let session = crate::trace2::session_id(&mut copy);
        let mut line = b"session-id=".to_vec();
        line.extend_from_slice(&session);
        push_line(request, &line);
    }
    Ok(())
}

fn parse_hex_oid(hash: HashKind, text: &[u8]) -> Option<(Oid, &[u8])> {
    let hex_len = hash.hex_len();
    let (head, rest) = text.split_at_checked(hex_len)?;
    Some((Oid::from_hex(hash, head)?, rest))
}

pub fn discover_version<R: Read>(reader: &mut pktline::Reader<R>) -> Result<(ProtocolVersion, Caps)> {
    let first = reader.peek()?;
    let version = match first {
        ReadStatus::Eof => {
            return Err(Error::fatal(
                "Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.",
            ));
        }
        ReadStatus::Flush | ReadStatus::Delim | ReadStatus::ResponseEnd => ProtocolVersion::V0,
        ReadStatus::Normal(line) => match line.strip_prefix(b"version ") {
            Some(b"1") => ProtocolVersion::V1,
            Some(b"2") => ProtocolVersion::V2,
            Some(b"0") => return Err(Error::fatal("protocol error: server explicitly said version 0")),
            Some(_) => return Err(Error::fatal("server is speaking an unknown protocol")),
            None => ProtocolVersion::V0,
        },
    };
    let mut caps = Caps::default();
    match version {
        ProtocolVersion::V2 => loop {
            match reader.read()? {
                ReadStatus::Normal(line) => caps.v2.push(line),
                ReadStatus::Flush => break,
                _ => return Err(Error::fatal("expected flush after capabilities")),
            }
        },
        ProtocolVersion::V1 => {
            let _ = reader.read()?;
        }
        ProtocolVersion::V0 => {}
    }
    crate::trace2::data_integer("transfer", None, "negotiated-version", i64::from(version.number()));
    Ok((version, caps))
}

fn is_dummy_ref(line: &[u8], hash: HashKind) -> bool {
    let Some((oid, rest)) = parse_hex_oid(hash, line) else { return false };
    if oid.is_null() && rest == b" capabilities^{}" { return true; }
    if rest.first() != Some(&b' ') {
        return false;
    }
    oid.is_null() && &rest[1..] == b"capabilities^{}"
}

pub fn get_remote_heads<R: Read>(
    reader: &mut pktline::Reader<R>,
    caps: &mut Caps,
    refs: &mut Vec<Ref>,
    shallow: &mut Vec<Oid>,
) -> Result<()> {
    let mut first = true;
    loop {
        match reader.read()? {
            ReadStatus::Normal(data) => {
                let mut line = data.as_slice();
                if first {
                    first = false;
                    let mut hash = HashKind::Sha1;
                    if let Some(nul) = line.iter().position(|&byte| byte == 0) {
                        caps.v1 = line[nul + 1..].to_vec();
                        if let Some(name) = feature_value(&caps.v1, b"object-format")
                            && let Some(kind) = HashKind::from_name(name)
                        {
                            hash = kind;
                        }
                        line = &line[..nul];
                    }
                    reader.hash = hash;
                    if is_dummy_ref(line, hash) {
                        continue;
                    }
                }
                let hash = reader.hash;
                if let Some(arg) = line.strip_prefix(b"shallow ") {
                    let Some(head) = arg.get(..hash.hex_len()) else {
                        return Err(Error::fatal(message([
                            &"protocol error: expected shallow sha-1, got '" as _,
                            &arg as _,
                            &"'" as _,
                        ])));
                    };
                    let Some(oid) = Oid::from_hex(hash, head) else {
                        return Err(Error::fatal(message([
                            &"protocol error: expected shallow sha-1, got '" as _,
                            &arg as _,
                            &"'" as _,
                        ])));
                    };
                    if !shallow.contains(&oid) {
                        shallow.push(oid);
                    }
                    continue;
                }
                if let Some((oid, rest)) = parse_hex_oid(hash, line)
                    && rest.first() == Some(&b' ')
                {
                    let name = &rest[1..];
                    if name == b".have" || name == b"capabilities^{}" {
                        if name == b"capabilities^{}" {
                            return Err(Error::fatal("protocol error: unexpected capabilities^{}"));
                        }
                        continue;
                    }
                    refs.push(Ref { name: name.to_vec(), oid, exact_oid: false });
                    continue;
                }
                let shown = match line.iter().position(|&byte| byte == 0) {
                    Some(nul) => &line[..nul],
                    None => line,
                };
                return Err(Error::fatal(message([
                    &"protocol error: unexpected '" as _,
                    &shown as _,
                    &"'" as _,
                ])));
            }
            ReadStatus::Flush => break,
            ReadStatus::Delim | ReadStatus::ResponseEnd => return Err(Error::fatal("invalid packet")),
            ReadStatus::Eof => return Err(Error::fatal("the remote end hung up upon initial contact")),
        }
    }
    Ok(())
}

fn write_flush_to<W: Write>(out: &mut W) -> Result<()> {
    pktline::write_flush(out).map_err(|error| Error::fatal(format!("write error: {}", crate::error::errno_text(&error))))
}

pub(super) fn push_line(buffer: &mut Vec<u8>, line: &[u8]) {
    let mut with_newline = line.to_vec();
    with_newline.push(b'\n');
    let _ = pktline::write(buffer, &with_newline);
}

pub(super) fn push_flush(buffer: &mut Vec<u8>) {
    let _ = pktline::write_flush(buffer);
}

pub(super) fn push_delim(buffer: &mut Vec<u8>) {
    let _ = pktline::write_delim(buffer);
}

pub(super) fn send_request<W: Write>(out: &mut W, buffer: &[u8]) -> Result<()> {
    out.write_all(buffer).map_err(|error| Error::fatal(format!("unable to write to remote: {}", crate::error::errno_text(&error))))
}

fn send_outer_request<W: Write>(out: &mut W, buffer: &[u8]) -> Result<()> {
    for chunk in buffer.chunks(pktline::MAX_DATA - 1) {
        pktline::write(out, chunk).map_err(|error| Error::fatal(error.message()))?;
    }
    pktline::write_flush(out)
        .map_err(|error| Error::fatal(format!("write error: {}", crate::error::errno_text(&error))))?;
    out.flush().map_err(|error| Error::fatal(format!("write error: {}", crate::error::errno_text(&error))))
}

fn split_sections(line: &[u8]) -> Vec<&[u8]> {
    line.split(|&byte| byte == b' ').collect()
}

/// Sets the hash kind from the capabilities negotiated for protocol v2, as `ls-refs` does.
pub fn prepare_v2_hash<R: Read + Write>(reader: &mut pktline::Reader<R>, caps: &Caps) -> Result<()> {
    if let Some(name) = caps.v2_value(b"object-format") {
        let Some(kind) = HashKind::from_name(name) else {
            return Err(Error::fatal(message([
                &"unknown object format '" as _,
                &name as _,
                &"' specified by server" as _,
            ])));
        };
        reader.hash = kind;
    } else {
        reader.hash = HashKind::Sha1;
    }
    Ok(())
}

pub fn get_remote_refs_v2<R: Read + Write>(
    reader: &mut pktline::Reader<R>,
    caps: &Caps,
    prefixes: Option<&[Vec<u8>]>,
    stateless: bool,
    err: &mut dyn Write,
) -> Result<Vec<Ref>> {
    if !caps.v2_supports(b"ls-refs") {
        return Err(Error::fatal("server doesn't support 'ls-refs'"));
    }
    let mut request = Vec::new();
    push_line(&mut request, b"command=ls-refs");
    if caps.v2_supports(b"agent") {
        push_line(&mut request, format!("agent=git/{}", crate::COMPATIBLE_WITH).as_bytes());
    }
    prepare_v2_hash(reader, caps)?;
    if let Some(kind) = caps.v2_value(b"object-format").and_then(HashKind::from_name) {
        push_line(&mut request, format!("object-format={}", kind.name()).as_bytes());
    }
    if let Some(reply) = &caps.promisor_reply {
        let mut line = b"promisor-remote=".to_vec();
        line.extend_from_slice(reply);
        push_line(&mut request, &line);
    }
    push_delim(&mut request);
    push_line(&mut request, b"peel");
    push_line(&mut request, b"symrefs");
    if caps.supports_feature(b"ls-refs", b"unborn") {
        push_line(&mut request, b"unborn");
    }
    for prefix in prefixes.into_iter().flatten() {
        let mut line = b"ref-prefix ".to_vec();
        line.extend_from_slice(prefix);
        push_line(&mut request, &line);
    }
    push_flush(&mut request);
    send_request(reader.input_mut(), &request)?;

    let mut refs = Vec::new();
    loop {
        match reader.read()? {
            ReadStatus::Normal(line) => {
                let sections = split_sections(&line);
                if sections.len() < 2 {
                    return Err(Error::fatal(message([
                        &"invalid ls-refs response: " as _,
                        &line as _,
                    ])));
                }
                if sections[0] == b"unborn" {
                    continue;
                }
                let Some((oid, rest)) = parse_hex_oid(reader.hash, sections[0]) else {
                    return Err(Error::fatal(message([
                        &"invalid ls-refs response: " as _,
                        &line as _,
                    ])));
                };
                if !rest.is_empty() {
                    return Err(Error::fatal(message([
                        &"invalid ls-refs response: " as _,
                        &line as _,
                    ])));
                }
                let name = sections[1];
                let options = RefNameOptions { allow_onelevel: true, refspec_pattern: false };
                if !refname::check_refname_format(name, options) {
                    let _ = err.write_all(
                        &message([
                            &"warning: remote advertised invalid ref name '" as _,
                            &name as _,
                            &"', ignoring\n" as _,
                        ]),
                    );
                    continue;
                }
                refs.push(Ref { name: name.to_vec(), oid, exact_oid: false });
                for argument in &sections[2..] {
                    if let Some(target) = argument.strip_prefix(b"symref-target:")
                        && !refname::check_refname_format(target, RefNameOptions::default())
                    {
                        let _ = err.write_all(&message([
                            &"warning: remote advertised invalid symref-target '" as _,
                            &target as _,
                            &"', ignoring\n" as _,
                        ]));
                    }
                    if let Some(peeled) = argument.strip_prefix(b"peeled:") {
                        let Some((peeled_oid, rest)) = parse_hex_oid(reader.hash, peeled) else {
                            return Err(Error::fatal(message([
                                &"invalid ls-refs response: " as _,
                                &line as _,
                            ])));
                        };
                        if !rest.is_empty() {
                            return Err(Error::fatal(message([
                                &"invalid ls-refs response: " as _,
                                &line as _,
                            ])));
                        }
                        let mut peeled_name = name.to_vec();
                        peeled_name.extend_from_slice(b"^{}");
                        refs.push(Ref { name: peeled_name, oid: peeled_oid, exact_oid: false });
                    }
                }
            }
            ReadStatus::Flush => break,
            _ => return Err(Error::fatal("expected flush after ref listing")),
        }
    }
    if stateless {
        match reader.read()? {
            ReadStatus::ResponseEnd => {}
            _ => return Err(Error::fatal("expected response end packet after ref listing")),
        }
    }
    Ok(refs)
}

/// Upstream `die_in_commit_graph_only`.
fn die_in_commit_graph_only(oid: &Oid) -> Error {
    Error::fatal(format!(
        "You are attempting to fetch {oid}, which is in the commit graph file but not in the object database.\nThis is probably due to repo corruption.\nIf you are attempting to repair this repo corruption by refetching the missing object, use 'git fetch --refetch' with the missing object."
    ))
}

pub struct Client<'a> {
    pub args: &'a Args,
    pub environment: &'a Environment,
    pub config: &'a Config,
    pub repository: &'a Repository,
    pub directory: &'a Path,
    pub url: &'a [u8],
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub err: &'a mut dyn Write,
    pub caps: Caps,
    pub hash: HashKind,
    pub client_hash: HashKind,
    pub shallow: ClientShallow,
    shallow_info: Option<ShallowInfo>,
    temporary_shallow: Option<TemporaryShallow>,
    pub complete: HashSet<Oid>,
    multi_ack: u8,
    no_done: bool,
    use_sideband: usize,
    allow_unadvertised: u8,
    server_supports_filtering: bool,
    agent_supported: bool,
    prefer_ofs_delta: bool,
    deepen_since_ok: bool,
    deepen_not_ok: bool,
    deepen: bool,
    use_thin_pack: bool,
    no_progress: bool,
    include_tag: bool,
    recent_sequence: u64,
    sideband_all: bool,
    gitmodules_found: HashSet<Oid>,
    commit_graph: OnceCell<Option<commit_graph::CommitGraph>>,
}

pub struct FetchResult {
    pub fetched: Vec<Ref>,
    pub lockfiles: Vec<Vec<u8>>,
    pub self_contained: bool,
}

struct FetchInfo {
    haves: usize,
    wants: usize,
    want_refs: usize,
    depth: i64,
    shallows: usize,
    deepen_since: bool,
    deepen_not: usize,
    deepen_relative: bool,
    filter: Option<&'static str>,
}

impl FetchInfo {
    fn emit(&self, repository: Option<crate::trace2::RepositoryId>) {
        let mut object = crate::trace2::json::Object::new();
        object.member("haves", crate::trace2::json::Value::integer(self.haves as i64));
        object.member("wants", crate::trace2::json::Value::integer(self.wants as i64));
        object.member("want-refs", crate::trace2::json::Value::integer(self.want_refs as i64));
        object.member("depth", crate::trace2::json::Value::integer(self.depth));
        object.member("shallows", crate::trace2::json::Value::integer(self.shallows as i64));
        object.member("deepen-since", crate::trace2::json::Value::boolean(self.deepen_since));
        object.member("deepen-not", crate::trace2::json::Value::integer(self.deepen_not as i64));
        object.member("deepen-relative", crate::trace2::json::Value::boolean(self.deepen_relative));
        object.member(
            "filter",
            match self.filter {
                Some(name) => crate::trace2::json::Value::string(name),
                None => crate::trace2::json::Value::null(),
            },
        );
        crate::trace2::data_json("upload-pack", repository, "fetch-info", &object.finish());
    }
}

impl<'a> Client<'a> {
    pub fn new(
        args: &'a Args,
        environment: &'a Environment,
        config: &'a Config,
        repository: &'a Repository,
        directory: &'a Path,
        url: &'a [u8],
        refs: &'a Refs,
        odb: &'a Odb,
        err: &'a mut dyn Write,
        caps: Caps,
        hash: HashKind,
    ) -> Result<Self> {
        let client_hash = repository.format.hash;
        let shallow = ClientShallow::load(repository, client_hash)?;
        Ok(Self {
            args,
            environment,
            config,
            repository,
            directory,
            url,
            refs,
            odb,
            err,
            caps,
            hash,
            client_hash,
            shallow,
            shallow_info: None,
            temporary_shallow: None,
            complete: HashSet::new(),
            multi_ack: 0,
            no_done: false,
            use_sideband: 0,
            allow_unadvertised: 0,
            server_supports_filtering: false,
            agent_supported: false,
            prefer_ofs_delta: true,
            deepen_since_ok: false,
            deepen_not_ok: false,
            deepen: false,
            use_thin_pack: args.use_thin_pack,
            no_progress: args.no_progress,
            include_tag: args.include_tag,
            recent_sequence: 0,
            sideband_all: false,
            gitmodules_found: HashSet::new(),
            commit_graph: OnceCell::new(),
        })
    }

    fn verbose(&mut self, text: &[u8]) {
        if self.args.verbose {
            let _ = self.err.write_all(text);
            let _ = self.err.write_all(b"\n");
        }
    }

    fn warning(&mut self, text: &[u8]) {
        let _ = self.err.write_all(b"warning: ");
        let _ = self.err.write_all(text);
        let _ = self.err.write_all(b"\n");
    }

    fn object_exists(&self, oid: &Oid) -> Result<bool> {
        self.odb.exists(oid).map_err(Error::from)
    }

    fn read_object(&self, oid: &Oid) -> Result<Option<crate::odb::Object>> {
        self.odb.read_without_lazy_fetch(oid).map_err(Error::from)
    }

    fn commit_graph(&self) -> Option<&commit_graph::CommitGraph> {
        self.commit_graph
            .get_or_init(|| {
                let (primary, _) = self.odb.directory();
                let mut object_dirs = vec![primary.to_owned()];
                object_dirs.extend(self.odb.alternates());
                commit_graph::prepare_commit_graph(
                    self.repository,
                    self.environment,
                    self.refs,
                    self.odb.notices(),
                    &object_dirs,
                )
                .ok()
                .flatten()
            })
            .as_ref()
    }

    /// Upstream `lookup_commit_in_graph`: `oid` when the commit graph names it and paranoia
    /// does not find its object missing.
    fn lookup_commit_in_graph(&self, oid: &Oid) -> Result<Option<Oid>> {
        let Some(graph) = self.commit_graph() else { return Ok(None) };
        let Some(pos) = graph.find_position(oid) else { return Ok(None) };
        if self.environment.flag(commit_graph::GIT_COMMIT_GRAPH_PARANOIA, false)?
            && !self.odb.exists(oid).map_err(Error::from)?
        {
            return Ok(None);
        }
        match graph.fill_commit(*oid, pos) {
            Ok(_) => Ok(Some(*oid)),
            Err(commit_graph::FillFailure::ExtraEdgesOutOfBounds) => {
                self.odb.notices().error("commit-graph extra-edges pointer out of bounds");
                Ok(None)
            }
            Err(failure) => Err(failure.into_error()),
        }
    }

    fn deref_commit(&mut self, oid: &Oid, mark_tags: bool) -> Result<Option<Oid>> {
        if let Some(commit) = self.lookup_commit_in_graph(oid)? {
            if mark_tags && !self.odb.exists(oid).map_err(Error::from)? {
                return Err(die_in_commit_graph_only(oid));
            }
            return Ok(Some(commit));
        }
        let mut current = *oid;
        let mut expected: Option<ObjectKind> = None;
        for _ in 0..100 {
            let Some(object) = self.read_object(&current)? else { return Ok(None) };
            if let Some(kind) = expected
                && kind != object.kind
            {
                return Ok(None);
            }
            match object.kind {
                ObjectKind::Tag => {
                    let Some(tag) = Tag::parse(&current, &object.data)? else { return Ok(None) };
                    if mark_tags {
                        self.complete.insert(current);
                    }
                    expected = Some(tag.kind);
                    current = tag.target;
                }
                ObjectKind::Commit => {
                    if self.odb.commit_without_lazy_fetch(&current).map_err(Error::from)?.is_none() {
                        return Ok(None);
                    }
                    return Ok(Some(current));
                }
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    fn mark_complete(&mut self, oid: &Oid, mark_tags: bool, queue: &mut BinaryHeap<Recent>) -> Result<()> {
        let Some(commit) = self.deref_commit(oid, mark_tags)? else { return Ok(()) };
        if self.complete.insert(commit) {
            let date = self.odb.commit_without_lazy_fetch(&commit).map_err(Error::from)?.map_or(0, |headers| headers.date);
            self.recent_sequence += 1;
            queue.push(Recent { date, sequence: self.recent_sequence, oid: commit });
        }
        Ok(())
    }

    fn mark_recent(&mut self, cutoff: i64, queue: &mut BinaryHeap<Recent>) -> Result<()> {
        while let Some(top) = queue.peek().copied() {
            if top.date < cutoff {
                break;
            }
            let item = queue.pop().ok_or_else(|| Error::fatal("empty queue"))?;
            let Some(headers) = self.odb.commit_without_lazy_fetch(&item.oid).map_err(Error::from)? else { continue };
            for parent in headers.parents {
                if self.complete.contains(&parent) {
                    continue;
                }
                let Some(parent_headers) = self.odb.commit_without_lazy_fetch(&parent).map_err(Error::from)? else { continue };
                self.complete.insert(parent);
                self.recent_sequence += 1;
                queue.push(Recent { date: parent_headers.date, sequence: self.recent_sequence, oid: parent });
            }
        }
        Ok(())
    }

    fn mark_complete_and_common_ref(&mut self, negotiator: &mut Negotiator<'_>, refs: &[Ref]) -> Result<()> {
        if self.args.refetch {
            return Ok(());
        }
        let mut cutoff: i64 = 0;
        for r in refs {
            let Some(object) = self.read_object(&r.oid)? else { continue };
            if object.kind != ObjectKind::Commit {
                continue;
            }
            let Ok(headers) = crate::commit_object::Headers::parse(&r.oid, &object.data) else { continue };
            if cutoff == 0 || cutoff < headers.date {
                cutoff = headers.date;
            }
        }
        if !self.deepen {
            let local: Vec<Oid> = self.refs.list(b"refs/")?.into_iter().map(|reference| reference.oid).collect();
            let mut queue = BinaryHeap::new();
            for oid in local {
                self.mark_complete(&oid, true, &mut queue)?;
            }
            for oid in self.alternate_ref_oids()? {
                self.mark_complete(&oid, true, &mut queue)?;
            }
            if cutoff != 0 {
                self.mark_recent(cutoff, &mut queue)?;
            }
        }
        for r in refs {
            if let Some(commit) = self.deref_commit(&r.oid, false)?
                && self.complete.contains(&commit)
            {
                negotiator.known_common(commit);
            }
        }
        Ok(())
    }

    fn is_unmatched_ref(&self, sought: &Sought) -> bool {
        if sought.status != MatchStatus::NotMatched {
            return false;
        }
        let hex_len = self.client_hash.hex_len();
        if sought.name.len() != hex_len {
            return false;
        }
        Oid::from_hex(self.client_hash, &sought.name) == Some(sought.oid)
    }

    fn filter_refs(&mut self, refs: &mut Vec<Ref>, sought: &mut [Sought]) -> Result<()> {
        let strict = (self.allow_unadvertised & (ALLOW_TIP_SHA1 | ALLOW_REACHABLE_SHA1)) == 0;
        let options = RefNameOptions { allow_onelevel: false, refspec_pattern: false };
        let mut newlist: Vec<Ref> = Vec::new();
        let mut unmatched: Vec<Ref> = Vec::new();
        let mut i = 0;
        for reference in refs.drain(..) {
            let mut keep = false;
            if reference.name.starts_with(b"refs/") && !refname::check_refname_format(&reference.name, options) {
                continue;
            }
            while i < sought.len() {
                let cmp = reference.name.as_slice().cmp(sought[i].name.as_slice());
                if cmp.is_lt() {
                    break;
                } else if cmp.is_eq() {
                    keep = true;
                    sought[i].status = MatchStatus::Matched;
                }
                i += 1;
            }
            if !keep
                && self.args.fetch_all
                && (!self.deepen || !reference.name.starts_with(b"refs/tags/"))
            {
                keep = true;
            }
            if keep {
                newlist.push(reference);
            } else {
                unmatched.push(reference);
            }
        }
        let unmatched_sought = sought.iter().any(|entry| self.is_unmatched_ref(entry));
        let mut tips: HashSet<Oid> = HashSet::new();
        if strict && unmatched_sought {
            for reference in &unmatched {
                tips.insert(reference.oid);
            }
            for reference in &newlist {
                tips.insert(reference.oid);
            }
        }
        for entry in sought.iter_mut() {
            if !self.is_unmatched_ref(entry) {
                continue;
            }
            if !strict || tips.contains(&entry.oid) {
                entry.status = MatchStatus::Matched;
                newlist.push(Ref { name: entry.name.clone(), oid: entry.oid, exact_oid: entry.exact_oid });
            } else {
                entry.status = MatchStatus::UnadvertisedNotAllowed;
            }
        }
        *refs = newlist;
        Ok(())
    }

    fn everything_local(&mut self, refs: &[Ref]) -> Result<bool> {
        let mut retval = true;
        for reference in refs {
            let mut text = Vec::new();
            if !self.complete.contains(&reference.oid) {
                retval = false;
                text.extend_from_slice(format!("want {} (", reference.oid).as_bytes());
            } else {
                text.extend_from_slice(format!("already have {} (", reference.oid).as_bytes());
            }
            text.extend_from_slice(&reference.name);
            text.push(b')');
            self.verbose(&text);
        }
        Ok(retval)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Recent {
    date: i64,
    sequence: u64,
    oid: Oid,
}

impl Ord for Recent {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.date
            .cmp(&other.date)
            .then_with(|| other.sequence.cmp(&self.sequence))
            .then_with(|| self.oid.cmp(&other.oid))
    }
}

impl PartialOrd for Recent {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn remove_duplicates_in_refs(sought: &mut Vec<Sought>) {
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    sought.retain(|entry| seen.insert(entry.name.clone()));
}

/// Upstream `write_promisor_file`: one `<oid> <name>` line per sought ref, written beside the
/// pack whose lock file is `lockfile`.
fn write_promisor_file(lockfile: &[u8], sought: &[Sought]) -> Result<()> {
    let Some(base) = lockfile.strip_suffix(b".keep") else {
        return Err(Error::fatal(format!(
            "name of pack lockfile should end with .keep (was '{}')",
            String::from_utf8_lossy(lockfile)
        )));
    };
    let mut name = base.to_vec();
    name.extend_from_slice(b".promisor");
    let path = PathBuf::from(OsString::from_vec(name));
    let mut contents = Vec::new();
    for entry in sought {
        contents.extend_from_slice(entry.oid.to_string().as_bytes());
        contents.push(b' ');
        contents.extend_from_slice(&entry.name);
        contents.push(b'\n');
    }
    let mut lock = crate::lockfile::Lock::acquire(&path, crate::lockfile::LockOptions::default())?;
    lock.write_all(&contents)
        .and_then(|()| lock.commit())
        .map_err(|error| {
            Error::fatal(format!(
                "could not write '{}' promisor file: {}",
                path.display(),
                crate::error::errno_text(&error)
            ))
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ack {
    Nak,
    Single,
    Continue,
    Common,
    Ready,
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

fn get_ack<R: Read>(reader: &mut pktline::Reader<R>, hash: HashKind) -> Result<(Ack, Oid)> {
    match reader.read()? {
        ReadStatus::Normal(line) => {
            if line == b"NAK" {
                return Ok((Ack::Nak, Oid::null(hash)));
            }
            if let Some(arg) = line.strip_prefix(b"ACK ")
                && let Some((oid, rest)) = parse_hex_oid(hash, arg)
            {
                let kind = if rest.is_empty() {
                    Ack::Single
                } else if contains_bytes(rest, b"continue") {
                    Ack::Continue
                } else if contains_bytes(rest, b"common") {
                    Ack::Common
                } else if contains_bytes(rest, b"ready") {
                    Ack::Ready
                } else {
                    Ack::Single
                };
                return Ok((kind, oid));
            }
            Err(Error::fatal(message([
                &"git fetch-pack: expected ACK/NAK, got '" as _,
                &line as _,
                &"'" as _,
            ])))
        }
        _ => Err(Error::fatal("git fetch-pack: expected ACK/NAK, got a flush packet")),
    }
}

fn next_flush(stateless_rpc: bool, count: i64) -> i64 {
    if stateless_rpc {
        if count < LARGE_FLUSH {
            count << 1
        } else {
            count * 11 / 10
        }
    } else if count < PIPESAFE_FLUSH {
        count << 1
    } else {
        count + PIPESAFE_FLUSH
    }
}

impl Client<'_> {
    fn send_negotiation_request<W: Write>(&self, out: &mut W, buffer: &[u8]) -> Result<()> {
        if self.args.stateless_rpc {
            send_outer_request(out, buffer)
        } else {
            send_request(out, buffer)
        }
    }

    fn consume_shallow_list<R: Read>(&self, reader: &mut pktline::Reader<R>) -> Result<()> {
        if !self.args.stateless_rpc || !self.deepen {
            return Ok(());
        }
        loop {
            match reader.read()? {
                ReadStatus::Normal(line) => {
                    if line.starts_with(b"shallow ") || line.starts_with(b"unshallow ") {
                        continue;
                    }
                    return Err(Error::fatal("git fetch-pack: expected shallow list"));
                }
                ReadStatus::Flush => return Ok(()),
                _ => return Err(Error::fatal("git fetch-pack: expected a flush packet after shallow list")),
            }
        }
    }

    fn check_stateless_delimiter<R: Read>(&self, reader: &mut pktline::Reader<R>) -> Result<()> {
        if !self.args.stateless_rpc {
            return Ok(());
        }
        match reader.read()? {
            ReadStatus::ResponseEnd => Ok(()),
            _ => Err(Error::fatal("git fetch-pack: expected response end packet")),
        }
    }

    pub fn fetch<R: Transport>(
        &mut self,
        reader: &mut pktline::Reader<R>,
        version: ProtocolVersion,
        remote_refs: Vec<Ref>,
        sought: &mut Vec<Sought>,
        server_shallow: Vec<Oid>,
    ) -> Result<FetchResult> {
        if !sought.is_empty() {
            remove_duplicates_in_refs(sought);
        }
        if version != ProtocolVersion::V2 && remote_refs.is_empty() {
            write_flush_to(reader.input_mut())?;
            return Err(Error::fatal("no matching remote head"));
        }
        let mut lockfiles = Vec::new();
        let (fetched, self_contained) = if version == ProtocolVersion::V2 {
            let (fetched, self_contained) = self.do_fetch_pack_v2(reader, remote_refs, sought, &mut lockfiles)?;
            (fetched, self_contained)
        } else {
            let (fetched, self_contained) =
                self.do_fetch_pack(reader, remote_refs, sought, &server_shallow, &mut lockfiles)?;
            (fetched, self_contained)
        };
        self.odb.look_for_new_packs().map_err(Error::from)?;
        if !self.args.cloning && self.deepen && !self.check_connected(&fetched)? {
            self.shallow.rollback();
            return Err(Error::failed("remote did not send all necessary objects"));
        }
        self.update_shallow(sought)?;
        Ok(FetchResult { fetched, lockfiles, self_contained })
    }

    fn v0_capabilities(&mut self) -> Result<()> {
        if let Some(agent) = self.caps.value(b"agent").map(<[u8]>::to_vec) {
            self.agent_supported = true;
            if !agent.is_empty() {
                let mut text = b"Server version is ".to_vec();
                text.extend_from_slice(&agent);
                self.verbose(&text);
            }
        }
        if self.caps.supports(b"shallow") {
            self.verbose(b"Server supports shallow");
        } else if self.args.depth > 0 || !self.shallow.is_empty() {
            return Err(Error::fatal("Server does not support shallow clients"));
        }
        if self.args.depth > 0 || self.args.deepen_since.is_some() || !self.args.deepen_not.is_empty() {
            self.deepen = true;
        }
        if self.caps.supports(b"multi_ack_detailed") {
            self.verbose(b"Server supports multi_ack_detailed");
            self.multi_ack = 2;
            if self.caps.supports(b"no-done") {
                self.verbose(b"Server supports no-done");
                if self.args.stateless_rpc {
                    self.no_done = true;
                }
            }
        } else if self.caps.supports(b"multi_ack") {
            self.verbose(b"Server supports multi_ack");
            self.multi_ack = 1;
        }
        if self.caps.supports(b"side-band-64k") {
            self.verbose(b"Server supports side-band-64k");
            self.use_sideband = 2;
        } else if self.caps.supports(b"side-band") {
            self.verbose(b"Server supports side-band");
            self.use_sideband = 1;
        }
        if self.caps.supports(b"allow-tip-sha1-in-want") {
            self.verbose(b"Server supports allow-tip-sha1-in-want");
            self.allow_unadvertised |= ALLOW_TIP_SHA1;
        }
        if self.caps.supports(b"allow-reachable-sha1-in-want") {
            self.verbose(b"Server supports allow-reachable-sha1-in-want");
            self.allow_unadvertised |= ALLOW_REACHABLE_SHA1;
        }
        if self.caps.supports(b"thin-pack") {
            self.verbose(b"Server supports thin-pack");
        } else {
            self.use_thin_pack = false;
        }
        if self.caps.supports(b"no-progress") {
            self.verbose(b"Server supports no-progress");
        } else {
            self.no_progress = false;
        }
        if self.caps.supports(b"include-tag") {
            self.verbose(b"Server supports include-tag");
        } else {
            self.include_tag = false;
        }
        if self.caps.supports(b"ofs-delta") {
            self.verbose(b"Server supports ofs-delta");
        } else {
            self.prefer_ofs_delta = false;
        }
        if self.caps.supports(b"filter") {
            self.server_supports_filtering = true;
            self.verbose(b"Server supports filter");
        } else if self.args.filter != Filter::None {
            self.warning(b"filtering not recognized by server, ignoring");
        }
        if self.caps.supports(b"deepen-since") {
            self.verbose(b"Server supports deepen-since");
            self.deepen_since_ok = true;
        } else if self.args.deepen_since.is_some() {
            return Err(Error::fatal("Server does not support --shallow-since"));
        }
        if self.caps.supports(b"deepen-not") {
            self.verbose(b"Server supports deepen-not");
            self.deepen_not_ok = true;
        } else if !self.args.deepen_not.is_empty() {
            return Err(Error::fatal("Server does not support --shallow-exclude"));
        }
        if self.caps.supports(b"deepen-relative") {
            self.verbose(b"Server supports deepen-relative");
        } else if self.args.deepen_relative {
            return Err(Error::fatal("Server does not support --deepen"));
        }
        if !self.caps.supports_hash(self.client_hash) {
            return Err(Error::fatal("Server does not support this repository's object format"));
        }
        Ok(())
    }

    fn do_fetch_pack<R: Transport>(
        &mut self,
        reader: &mut pktline::Reader<R>,
        mut remote_refs: Vec<Ref>,
        sought: &mut [Sought],
        server_shallow: &[Oid],
        lockfiles: &mut Vec<Vec<u8>>,
    ) -> Result<(Vec<Ref>, bool)> {
        self.v0_capabilities()?;
        self.shallow_info = Some(ShallowInfo::prepare(
            server_shallow.to_vec(),
            self.shallow.roots(),
            self.odb,
        )?);
        let mut negotiator = if self.args.refetch {
            Negotiator::noop()
        } else {
            Negotiator::new(self.odb, negotiator::algorithm(self.config)?)
        };
        for oid in self.shallow.oids().copied().collect::<Vec<_>>() {
            negotiator.register_shallow(oid);
        }
        remote_refs.sort_by(|left, right| left.name.cmp(&right.name));
        sought.sort_by(|left, right| left.name.cmp(&right.name));
        self.mark_complete_and_common_ref(&mut negotiator, &remote_refs)?;
        self.filter_refs(&mut remote_refs, sought)?;
        let mut self_contained = false;
        if !self.args.refetch && self.everything_local(&remote_refs)? {
            write_flush_to(reader.input_mut())?;
        } else {
            let outcome = self.find_common(&mut negotiator, reader, &remote_refs)?;
            if outcome < 0 && !self.args.keep_pack {
                self.warning(b"no common commits");
            }
            if self.args.stateless_rpc {
                write_flush_to(reader.input_mut())?;
            }
            self.setup_shallow_before_pack()?;
            self_contained = self.get_pack(reader, lockfiles, false)?.0;
            self.write_promisor_note(sought, lockfiles)?;
        }
        Ok((remote_refs, self_contained))
    }

    fn send_filter(&mut self, request: &mut Vec<u8>, server_supports_filter: bool) -> Result<()> {
        if let Some(spec) = self.args.filter.spec() {
            if server_supports_filter {
                self.verbose(b"Server supports filter");
                let mut line = b"filter ".to_vec();
                line.extend_from_slice(&spec);
                push_line(request, &line);
                if let Some(id) = crate::trace2::enabled().then(|| crate::trace2::RepositoryId::of(self.repository)) {
                    crate::trace2::data("fetch", Some(id), "filter/effective", &spec);
                }
            } else {
                self.warning(b"filtering not recognized by server, ignoring");
                if let Some(id) = crate::trace2::enabled().then(|| crate::trace2::RepositoryId::of(self.repository)) {
                    crate::trace2::data("fetch", Some(id), "filter/unsupported", &spec);
                }
            }
        } else if let Some(id) = crate::trace2::enabled().then(|| crate::trace2::RepositoryId::of(self.repository)) {
            crate::trace2::data("fetch", Some(id), "filter/none", b"");
        }
        Ok(())
    }

    fn mark_tips(&mut self, negotiator: &mut Negotiator<'_>) -> Result<()> {
        let local: Vec<Oid> = if self.args.negotiation_restrict_tips.is_empty() {
            self.refs.list(b"refs/")?.into_iter().map(|reference| reference.oid).collect()
        } else {
            self.args.negotiation_restrict_tips.clone()
        };
        for oid in local {
            if let Some(commit) = self.deref_commit(&oid, false)? {
                negotiator.add_tip(commit);
            }
        }
        for oid in self.alternate_ref_oids()? {
            if let Some(commit) = self.deref_commit(&oid, false)? {
                negotiator.add_tip(commit);
            }
        }
        Ok(())
    }

    /// The object ids of every ref in each alternate repository, as `odb_for_each_alternate_ref`.
    fn alternate_ref_oids(&mut self) -> Result<Vec<Oid>> {
        use std::os::unix::ffi::OsStrExt as _;
        let mut oids = Vec::new();
        let primary = crate::config::real_path(&self.repository.common_dir).ok();
        for alternate in self.odb.alternates() {
            let bytes = alternate.as_os_str().as_bytes();
            let Some(base) = bytes.strip_suffix(b"/objects") else { continue };
            let repo_dir = Path::new(std::ffi::OsStr::from_bytes(base)).to_path_buf();
            if !repo_dir.join("refs").is_dir() {
                continue;
            }
            if repo_dir.join("shallow").exists() || repo_dir.join("info/grafts").exists() {
                continue;
            }
            if let Some(primary) = &primary
                && crate::config::real_path(&repo_dir).ok().as_ref() == Some(primary)
            {
                continue;
            }
            let mut scoped = crate::environment::Environment::default();
            scoped.set("GIT_DIR", repo_dir.as_os_str());
            scoped.set("GIT_CONFIG_NOSYSTEM", "1");
            let repository = match Repository::discover(&scoped, &repo_dir)? {
                crate::repository::Discovery::Found(repository) => repository,
                crate::repository::Discovery::NotFound(_) => continue,
            };
            let refs = Refs::open(&repository)?;
            oids.extend(refs.list(b"refs/")?.into_iter().map(|reference| reference.oid));
        }
        Ok(oids)
    }

    fn find_common<R: Transport>(
        &mut self,
        negotiator: &mut Negotiator<'_>,
        reader: &mut pktline::Reader<R>,
        refs: &[Ref],
    ) -> Result<i32> {
        let advertise_sid = self.config.flag("transfer.advertisesid")?.unwrap_or(false);
        if self.args.stateless_rpc && self.multi_ack == 1 {
            return Err(Error::fatal("the option '--stateless-rpc' requires 'multi_ack_detailed'"));
        }
        self.mark_tips(negotiator)?;
        let mut request: Vec<u8> = Vec::new();
        let mut fetching = 0usize;
        for reference in refs {
            if !self.args.refetch && self.complete.contains(&reference.oid) {
                continue;
            }
            if fetching == 0 {
                let mut caps: Vec<u8> = Vec::new();
                if self.multi_ack == 2 {
                    caps.extend_from_slice(b" multi_ack_detailed");
                }
                if self.multi_ack == 1 {
                    caps.extend_from_slice(b" multi_ack");
                }
                if self.no_done {
                    caps.extend_from_slice(b" no-done");
                }
                if self.use_sideband == 2 {
                    caps.extend_from_slice(b" side-band-64k");
                } else if self.use_sideband == 1 {
                    caps.extend_from_slice(b" side-band");
                }
                if self.args.deepen_relative {
                    caps.extend_from_slice(b" deepen-relative");
                }
                if self.use_thin_pack {
                    caps.extend_from_slice(b" thin-pack");
                }
                if self.no_progress {
                    caps.extend_from_slice(b" no-progress");
                }
                if self.include_tag {
                    caps.extend_from_slice(b" include-tag");
                }
                if self.prefer_ofs_delta {
                    caps.extend_from_slice(b" ofs-delta");
                }
                if self.deepen_since_ok {
                    caps.extend_from_slice(b" deepen-since");
                }
                if self.deepen_not_ok {
                    caps.extend_from_slice(b" deepen-not");
                }
                if self.agent_supported {
                    caps.extend_from_slice(format!(" agent=git/{}", crate::COMPATIBLE_WITH).as_bytes());
                }
                if advertise_sid && self.caps.supports(b"session-id") {
                    let mut copy = self.environment.clone();
                    let session = crate::trace2::session_id(&mut copy);
                    caps.extend_from_slice(b" session-id=");
                    caps.extend_from_slice(&session);
                }
                if self.args.filter != Filter::None {
                    caps.extend_from_slice(b" filter");
                }
                let mut line = format!("want {}", reference.oid).into_bytes();
                line.extend_from_slice(&caps);
                push_line(&mut request, &line);
            } else {
                push_line(&mut request, format!("want {}", reference.oid).as_bytes());
            }
            fetching += 1;
        }
        if fetching == 0 {
            write_flush_to(reader.input_mut())?;
            return Ok(1);
        }
        for oid in self.shallow.oids().copied().collect::<Vec<_>>() {
            push_line(&mut request, format!("shallow {oid}").as_bytes());
        }
        if self.args.depth > 0 {
            push_line(&mut request, format!("deepen {}", self.args.depth).as_bytes());
        }
        if let Some(since) = self.args.deepen_since.clone() {
            let date = crate::date::approxidate(&since, crate::date::now(self.environment));
            push_line(&mut request, format!("deepen-since {date}").as_bytes());
        }
        for name in self.args.deepen_not.clone() {
            let mut line = b"deepen-not ".to_vec();
            line.extend_from_slice(&name);
            push_line(&mut request, &line);
        }
        let supports_v0 = self.server_supports_filtering;
        self.send_filter(&mut request, supports_v0)?;
        push_flush(&mut request);
        let mut state_len = if self.args.stateless_rpc { request.len() } else { 0 };
        if self.deepen {
            self.send_negotiation_request(reader.input_mut(), &request)?;
            while let ReadStatus::Normal(line) = reader.read()? {
                {
                    {
                        if let Some(arg) = line.strip_prefix(b"shallow ") {
                            let Some((oid, _)) = parse_hex_oid(self.hash, arg) else {
                                return Err(Error::fatal(message([
                                    &"invalid shallow line: " as _,
                                    &line as _,
                                ])));
                            };
                            self.shallow.register(oid);
                            negotiator.register_shallow(oid);
                        } else if let Some(arg) = line.strip_prefix(b"unshallow ") {
                            let Some((oid, _)) = parse_hex_oid(self.hash, arg) else {
                                return Err(Error::fatal(message([
                                    &"invalid unshallow line: " as _,
                                    &line as _,
                                ])));
                            };
                            if !self.object_exists(&oid)? {
                                return Err(Error::fatal(message([
                                    &"object not found: " as _,
                                    &line as _,
                                ])));
                            }
                            if self.read_object(&oid)?.is_none() {
                                return Err(Error::fatal(message([
                                    &"error in object: " as _,
                                    &line as _,
                                ])));
                            }
                            if !self.shallow.unregister(&oid) {
                                return Err(Error::fatal(message([
                                    &"no shallow found: " as _,
                                    &line as _,
                                ])));
                            }
                            negotiator.unregister_shallow(&oid);
                        } else {
                            return Err(Error::fatal(message([
                                &"expected shallow/unshallow, got " as _,
                                &line as _,
                            ])));
                        }
                    }
                }
            }
        } else if !self.args.stateless_rpc {
            send_request(reader.input_mut(), &request)?;
        }
        if !self.args.stateless_rpc {
            request.clear();
        }
        let trace_repo = crate::trace2::enabled().then(|| crate::trace2::RepositoryId::of(self.repository));
        let fetch_pack_region = crate::trace2::Region::new("fetch-pack", "negotiation_v0_v1", trace_repo);
        crate::trace2::region_enter(&fetch_pack_region);
        let mut count: i64 = 0;
        let mut haves: i64 = 0;
        for oid in self.args.negotiation_include_tips.clone() {
            if !self.odb.exists(&oid).map_err(Error::from)? {
                return Err(Error::fatal(format!("the object {oid} does not exist")));
            }
            push_line(&mut request, format!("have {oid}").as_bytes());
            self.verbose(format!("have {oid}").as_bytes());
            negotiator.have_sent(oid);
            count += 1;
        }
        let mut flushes: i64 = 0;
        let mut flush_at: i64 = INITIAL_FLUSH;
        let mut retval: i32 = -1;
        let mut negotiation_round: i64 = 0;
        let mut in_vain: i64 = 0;
        let mut got_continue = false;
        let mut got_ready = false;
        'negotiation: while let Some(oid) = negotiator.next() {
            push_line(&mut request, format!("have {oid}").as_bytes());
            self.verbose(format!("have {oid}").as_bytes());
            in_vain += 1;
            haves += 1;
            count += 1;
            if flush_at <= count {
                negotiation_round += 1;
                let round_message = negotiation_round.to_string();
                let round = crate::trace2::Region {
                    message: Some(round_message.as_bytes()),
                    ..crate::trace2::Region::new("negotiation_v0_v1", "round", trace_repo)
                };
                crate::trace2::region_enter(&round);
                if trace_repo.is_some() {
                    crate::trace2::data_integer("negotiation_v0_v1", trace_repo, "haves_added", haves);
                    crate::trace2::data_integer("negotiation_v0_v1", trace_repo, "in_vain", in_vain);
                }
                haves = 0;
                push_flush(&mut request);
                self.send_negotiation_request(reader.input_mut(), &request)?;
                request.truncate(state_len);
                flushes += 1;
                flush_at = next_flush(self.args.stateless_rpc, count);
                if !self.args.stateless_rpc && count == INITIAL_FLUSH {
                    continue;
                }
                self.consume_shallow_list(reader)?;
                loop {
                    let (ack, ack_oid) = get_ack(reader, self.hash)?;
                    if ack != Ack::Nak {
                        let code = match ack {
                            Ack::Nak => 0,
                            Ack::Single => 1,
                            Ack::Continue => 2,
                            Ack::Common => 3,
                            Ack::Ready => 4,
                        };
                        self.verbose(format!("got ack {code} {ack_oid}").as_bytes());
                    }
                    match ack {
                        Ack::Nak => break,
                        Ack::Single => {
                            crate::trace2::region_leave(&round);
                            flushes = 0;
                            self.multi_ack = 0;
                            retval = 0;
                            break 'negotiation;
                        }
                        Ack::Continue | Ack::Common | Ack::Ready => {
                            if self.odb.commit_without_lazy_fetch(&ack_oid).map_err(Error::from)?.is_none() {
                                return Err(Error::fatal(format!("invalid commit {ack_oid}")));
                            }
                            let was_common = negotiator.ack(ack_oid)?;
                            if self.args.stateless_rpc && ack == Ack::Common && !was_common {
                                push_line(&mut request, format!("have {ack_oid}").as_bytes());
                                state_len = request.len();
                                haves += 1;
                                in_vain = 0;
                            } else if !self.args.stateless_rpc || ack != Ack::Common {
                                in_vain = 0;
                            }
                            retval = 0;
                            got_continue = true;
                            if ack == Ack::Ready {
                                got_ready = true;
                            }
                        }
                    }
                }
                flushes -= 1;
                crate::trace2::region_leave(&round);
                if got_continue && MAX_IN_VAIN < in_vain {
                    self.verbose(b"giving up");
                    break;
                }
                if got_ready {
                    break;
                }
            }
        }
        crate::trace2::region_leave(&fetch_pack_region);
        if let Some(id) = trace_repo {
            crate::trace2::data_integer("negotiation_v0_v1", Some(id), "total_rounds", negotiation_round);
        }
        if !got_ready || !self.no_done {
            push_line(&mut request, b"done");
            self.send_negotiation_request(reader.input_mut(), &request)?;
        }
        self.verbose(b"done");
        if retval != 0 {
            self.multi_ack = 0;
            flushes += 1;
        }
        request.clear();
        if !got_ready || !self.no_done {
            self.consume_shallow_list(reader)?;
        }
        while flushes != 0 || self.multi_ack != 0 {
            let (ack, ack_oid) = get_ack(reader, self.hash)?;
            if ack != Ack::Nak {
                let code = match ack {
                    Ack::Nak => 0,
                    Ack::Single => 1,
                    Ack::Continue => 2,
                    Ack::Common => 3,
                    Ack::Ready => 4,
                };
                self.verbose(format!("got ack {} {ack_oid}", code).as_bytes());
                if ack == Ack::Single {
                    return Ok(0);
                }
                self.multi_ack = 1;
                continue;
            }
            flushes -= 1;
        }
        Ok(if count != 0 { retval } else { 0 })
    }

    /// Upstream the shallow-file setup between negotiation and receiving the pack.
    fn setup_shallow_before_pack(&mut self) -> Result<()> {
        if self.deepen {
            self.shallow.setup_alternate()?;
            return Ok(());
        }
        let Some(info) = &self.shallow_info else { return Ok(()) };
        if info.is_empty() {
            return Ok(());
        }
        if self.args.reject_shallow_remote {
            self.shallow.rollback();
            return Err(Error::fatal("source repository is shallow, reject to clone."));
        }
        let extra = info.shallow.clone();
        self.temporary_shallow = TemporaryShallow::write(self.repository, self.shallow.roots(), &extra)?;
        Ok(())
    }

    /// Upstream `update_shallow`: commits the new boundaries of a deepening fetch, or
    /// decides which refs of a fetch from a shallow remote are accepted.
    fn update_shallow(&mut self, sought: &mut [Sought]) -> Result<()> {
        if self.deepen {
            self.temporary_shallow = None;
            return self.shallow.update();
        }
        let Some(mut info) = self.shallow_info.take() else { return Ok(()) };
        self.temporary_shallow = None;
        if info.shallow.is_empty() {
            return Ok(());
        }
        if self.args.cloning {
            let mut extra: Vec<Oid> = Vec::new();
            for oid in &info.shallow {
                if self.odb.exists(oid).map_err(Error::from)? && !self.shallow.contains(oid) {
                    extra.push(*oid);
                }
            }
            if !extra.is_empty() {
                for oid in extra {
                    self.shallow.register(oid);
                }
                self.shallow.setup_alternate()?;
                self.shallow.update()?;
            }
            return Ok(());
        }
        info.remove_nonexistent_theirs(self.odb)?;
        if info.is_empty() {
            return Ok(());
        }
        let ref_oids: Vec<Oid> = sought.iter().map(|entry| entry.oid).collect();
        if self.args.update_shallow {
            assign_shallow_commits_to_refs(
                &mut info,
                &ref_oids,
                self.odb,
                self.repository,
                self.refs,
                self.environment,
                self.directory,
                None,
            )?;
            if info.is_empty() {
                return Ok(());
            }
            for &index in info.ours.iter().chain(info.theirs.iter()) {
                let oid = info.shallow[index];
                if !self.shallow.contains(&oid) {
                    self.shallow.register(oid);
                }
            }
            self.shallow.setup_alternate()?;
            self.shallow.update()?;
            return Ok(());
        }
        let mut statuses: Vec<u32> = Vec::new();
        assign_shallow_commits_to_refs(
            &mut info,
            &ref_oids,
            self.odb,
            self.repository,
            self.refs,
            self.environment,
            self.directory,
            Some(&mut statuses),
        )?;
        if !info.is_empty() {
            for (index, count) in statuses.iter().enumerate() {
                if *count > 0 && index < sought.len() {
                    sought[index].status = MatchStatus::RejectedShallow;
                }
            }
        }
        Ok(())
    }

    /// Upstream `create_promisor_file`: once the pack of a promisor remote is in place,
    /// the note beside it names the refs that were sought instead of staying empty.
    fn write_promisor_note(&self, sought: &[Sought], lockfiles: &[Vec<u8>]) -> Result<()> {
        if !self.args.from_promisor {
            return Ok(());
        }
        let Some(lockfile) = lockfiles.first() else { return Ok(()) };
        write_promisor_file(lockfile, sought)
    }

    fn get_pack<R: Read + Write>(
        &mut self,
        reader: &mut pktline::Reader<R>,
        lockfiles: &mut Vec<Vec<u8>>,
        uri_mode: bool,
    ) -> Result<(bool, Vec<Oid>)> {
        let shallow_path = self
            .temporary_shallow
            .as_ref()
            .map(|temporary| temporary.path().to_path_buf())
            .or_else(|| self.shallow.alternate_path().map(|path| path.to_path_buf()));
        let args = self.args;
        let environment = self.environment;
        let config = self.config;
        let repository = self.repository;
        let directory = self.directory;
        let odb = self.odb;
        let use_sideband = self.use_sideband;
        let mut intake = receive::Intake {
            environment,
            config,
            repository,
            directory,
            args,
            odb,
            url: self.url,
            err: &mut *self.err,
        };
        receive::receive_pack(&mut intake, reader, use_sideband, shallow_path.as_deref(), lockfiles, uri_mode)
    }

    fn do_fetch_pack_v2<R: Transport>(
        &mut self,
        reader: &mut pktline::Reader<R>,
        mut remote_refs: Vec<Ref>,
        sought: &mut [Sought],
        lockfiles: &mut Vec<Vec<u8>>,
    ) -> Result<(Vec<Ref>, bool)> {
        self.sideband_all = self.caps.supports_feature(b"fetch", b"sideband-all")
            && self.environment.flag("GIT_TEST_SIDEBAND_ALL", true)?;
        if self.sideband_all {
            let display = crate::pktline::sideband::SidebandDisplay::new(
                self.config,
                self.environment,
                Some(self.url),
            )?;
            reader.enter_sideband(display);
        }
        let mut packfile_uris: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        self.allow_unadvertised |= ALLOW_REACHABLE_SHA1;
        self.use_sideband = 2;
        if self.args.depth > 0 || self.args.deepen_since.is_some() || !self.args.deepen_not.is_empty() {
            self.deepen = true;
        }
        let mut negotiator = if self.args.refetch {
            Negotiator::noop()
        } else {
            Negotiator::new(self.odb, negotiator::algorithm(self.config)?)
        };
        for oid in self.shallow.oids().copied().collect::<Vec<_>>() {
            negotiator.register_shallow(oid);
        }
        remote_refs.sort_by(|left, right| left.name.cmp(&right.name));
        sought.sort_by(|left, right| left.name.cmp(&right.name));
        let mut common_order: Vec<Oid> = Vec::new();
        let mut common_set: HashSet<Oid> = HashSet::new();
        let mut in_vain: i64 = 0;
        let mut haves_to_send: i64 = INITIAL_FLUSH;
        let mut seen_ack = false;
        let mut state = 0u8;
        let mut self_contained = false;
        let trace_repo =
            crate::trace2::enabled().then(|| crate::trace2::RepositoryId::of(self.repository));
        let v2_region = crate::trace2::Region::new("fetch-pack", "negotiation_v2", trace_repo);
        let mut negotiation_started = false;
        let mut negotiation_round: i64 = 0;
        let mut pending_fetch_info: Option<FetchInfo> = None;
        loop {
            match state {
                0 => {
                    state = (|| -> Result<u8> {
                        for oid in &self.args.negotiation_include_tips {
                            if !self.odb.exists(oid).map_err(Error::from)? {
                                return Err(Error::fatal(format!("the object {} does not exist", oid)));
                            }
                        }
                        self.mark_complete_and_common_ref(&mut negotiator, &remote_refs)?;
                        self.filter_refs(&mut remote_refs, sought)?;
                        let next = if !self.args.refetch && self.everything_local(&remote_refs)? { 4 } else { 1 };
                        self.mark_tips(&mut negotiator)?;
                        Ok(next)
                    })()?;
                }
                1 => {
                    state = (|| -> Result<u8> {
                        if !negotiation_started {
                            negotiation_started = true;
                            crate::trace2::region_enter(&v2_region);
                        }
                        negotiation_round += 1;
                        let round_message = negotiation_round.to_string();
                        let round = crate::trace2::Region {
                            message: Some(round_message.as_bytes()),
                            ..crate::trace2::Region::new("negotiation_v2", "round", trace_repo)
                        };
                        crate::trace2::region_enter(&round);
                        let (done_sent, fetch_info) = self.send_fetch_request(
                            reader,
                            &mut negotiator,
                            &remote_refs,
                            &common_order,
                            &mut haves_to_send,
                            &mut in_vain,
                            seen_ack,
                        )?;
                        pending_fetch_info = Some(fetch_info);
                        if done_sent {
                            crate::trace2::region_leave(&round);
                            if let Some(info) = pending_fetch_info.take() {
                                info.emit(trace_repo);
                            }
                            Ok(3)
                        } else {
                            Ok(2)
                        }
                    })()?;
                }
                2 => {
                    state = (|| -> Result<u8> {
                        process_section_header(reader, b"acknowledgments", false)?;
                        let mut received_ready = false;
                        while let Some(oid) = process_ack(reader, &mut negotiator, self.hash, &mut received_ready)? {
                            in_vain = 0;
                            seen_ack = true;
                            if common_set.insert(oid) {
                                common_order.push(oid);
                            }
                        }
                        let round_message = negotiation_round.to_string();
                        let round = crate::trace2::Region {
                            message: Some(round_message.as_bytes()),
                            ..crate::trace2::Region::new("negotiation_v2", "round", trace_repo)
                        };
                        crate::trace2::region_leave(&round);
                        if let Some(info) = pending_fetch_info.take() {
                            info.emit(trace_repo);
                        }
                        if received_ready {
                            Ok(3)
                        } else {
                            self.check_stateless_delimiter(reader)?;
                            Ok(1)
                        }
                    })()?;
                }
                3 => {
                    self_contained = (|| -> Result<bool> {
                        if negotiation_started {
                            crate::trace2::region_leave(&v2_region);
                            if let Some(id) = trace_repo {
                                crate::trace2::data_integer(
                                    "negotiation_v2",
                                    Some(id),
                                    "total_rounds",
                                    negotiation_round,
                                );
                            }
                        }
                        if process_section_header(reader, b"shallow-info", true)? {
                            self.receive_shallow_info(reader, &mut negotiator)?;
                        }
                        if process_section_header(reader, b"wanted-refs", true)? {
                            receive_wanted_refs(reader, sought, self.hash)?;
                        }
                        if process_section_header(reader, b"packfile-uris", true)? {
                            reader.redact_uri_path = self.environment.flag("GIT_TRACE_REDACT", true)?;
                            receive_packfile_uris(reader, self.hash, &mut packfile_uris)?;
                            reader.redact_uri_path = false;
                        }
                        process_section_header(reader, b"packfile", false)?;
                        reader.input_mut().half_close();
                        let (self_contained, missing) =
                            self.get_pack(reader, lockfiles, !packfile_uris.is_empty())?;
                        for oid in missing {
                            self.gitmodules_found.insert(oid);
                        }
                        self.write_promisor_note(sought, lockfiles)?;
                        self.check_stateless_delimiter(reader)?;
                        Ok(self_contained)
                    })()?;
                    state = 4;
                }
                _ => break,
            }
        }
        if !packfile_uris.is_empty() {
            let trace_repo = crate::trace2::enabled().then(|| crate::trace2::RepositoryId::of(self.repository));
            let region = crate::trace2::Region::new("fetch-pack", "packfile-uris", trace_repo);
            crate::trace2::region_enter(&region);
            if let Some(id) = trace_repo {
                crate::trace2::data_integer(
                    "fetch-pack",
                    Some(id),
                    "packfile-uris/count",
                    packfile_uris.len() as i64,
                );
            }
            for (expected, uri) in &packfile_uris {
                self.download_pack_uri(expected, uri)?;
            }
            crate::trace2::region_leave(&region);
        }
        if !self.gitmodules_found.is_empty() {
            let oids: Vec<Oid> = self.gitmodules_found.iter().copied().collect();
            receive::finish_missing_modules(
                self.environment,
                self.config,
                self.odb,
                self.hash,
                &oids,
                self.err,
            )?;
        }
        Ok((remote_refs, self_contained))
    }

    fn write_command_and_capabilities(&mut self, request: &mut Vec<u8>, command: &[u8]) -> Result<()> {
        let mut line = b"command=".to_vec();
        line.extend_from_slice(command);
        push_line(request, &line);
        if self.caps.v2_supports(b"agent") {
            push_line(request, format!("agent=git/{}", crate::COMPATIBLE_WITH).as_bytes());
        }
        push_session_id(request, self.environment, self.config, &self.caps)?;
        if let Some(name) = self.caps.v2_value(b"object-format").map(<[u8]>::to_vec) {
            if HashKind::from_name(&name) != Some(self.client_hash) {
                return Err(Error::fatal(message([
                    &"mismatched algorithms: client " as _,
                    &self.client_hash.name() as _,
                    &"; server " as _,
                    &name as _,
                ])));
            }
            push_line(request, format!("object-format={}", self.client_hash.name()).as_bytes());
        } else if self.client_hash != HashKind::Sha1 {
            return Err(Error::fatal(message([
                &"the server does not support algorithm '" as _,
                &self.client_hash.name() as _,
                &"'" as _,
            ])));
        }
        if let Some(reply) = &self.caps.promisor_reply {
            let mut line = b"promisor-remote=".to_vec();
            line.extend_from_slice(reply);
            push_line(request, &line);
        }
        push_delim(request);
        Ok(())
    }

    fn add_shallow_requests(&mut self, request: &mut Vec<u8>) -> Result<()> {
        for oid in self.shallow.oids().copied().collect::<Vec<_>>() {
            push_line(request, format!("shallow {oid}").as_bytes());
        }
        if self.args.depth > 0 {
            push_line(request, format!("deepen {}", self.args.depth).as_bytes());
        }
        if let Some(since) = self.args.deepen_since.clone() {
            let date = crate::date::approxidate(&since, crate::date::now(self.environment));
            push_line(request, format!("deepen-since {date}").as_bytes());
        }
        for name in self.args.deepen_not.clone() {
            let mut line = b"deepen-not ".to_vec();
            line.extend_from_slice(&name);
            push_line(request, &line);
        }
        if self.args.deepen_relative {
            push_line(request, b"deepen-relative");
        }
        Ok(())
    }

    fn add_wants(&mut self, refs: &[Ref], request: &mut Vec<u8>) -> (usize, usize) {
        let use_ref_in_want = self.caps.supports_feature(b"fetch", b"ref-in-want");
        let mut wanted: HashSet<Oid> = HashSet::new();
        let mut want_refs = 0usize;
        for reference in refs {
            if !self.args.refetch && self.complete.contains(&reference.oid) {
                continue;
            }
            if use_ref_in_want && !reference.exact_oid {
                let mut line = b"want-ref ".to_vec();
                line.extend_from_slice(&reference.name);
                push_line(request, &line);
                want_refs += 1;
            } else {
                push_line(request, format!("want {}", reference.oid).as_bytes());
            }
            wanted.insert(reference.oid);
        }
        (wanted.len(), want_refs)
    }

    fn add_haves(
        &mut self,
        negotiator: &mut Negotiator<'_>,
        request: &mut Vec<u8>,
        haves_to_send: &mut i64,
        sent: &mut HashSet<Oid>,
    ) -> i64 {
        for oid in self.args.negotiation_include_tips.clone() {
            push_line(request, format!("have {oid}").as_bytes());
            negotiator.have_sent(oid);
            sent.insert(oid);
        }
        let mut added = 0;
        while let Some(oid) = negotiator.next() {
            push_line(request, format!("have {oid}").as_bytes());
            sent.insert(oid);
            added += 1;
            if added >= *haves_to_send {
                break;
            }
        }
        *haves_to_send = next_flush(true, *haves_to_send);
        added
    }

    fn send_fetch_request<R: Transport>(
        &mut self,
        reader: &mut pktline::Reader<R>,
        negotiator: &mut Negotiator<'_>,
        refs: &[Ref],
        common: &[Oid],
        haves_to_send: &mut i64,
        in_vain: &mut i64,
        seen_ack: bool,
    ) -> Result<(bool, FetchInfo)> {
        let mut request = Vec::new();
        self.write_command_and_capabilities(&mut request, b"fetch")?;
        if self.use_thin_pack {
            push_line(&mut request, b"thin-pack");
        }
        if self.no_progress {
            push_line(&mut request, b"no-progress");
        }
        if self.include_tag {
            push_line(&mut request, b"include-tag");
        }
        if self.prefer_ofs_delta {
            push_line(&mut request, b"ofs-delta");
        }
        if self.sideband_all {
            push_line(&mut request, b"sideband-all");
        }
        let shallows = if self.caps.supports_feature(b"fetch", b"shallow") {
            let count = self.shallow.oids().count();
            self.add_shallow_requests(&mut request)?;
            count
        } else if !self.shallow.is_empty() || self.deepen {
            return Err(Error::fatal("Server does not support shallow requests"));
        } else {
            0
        };
        let supports = self.caps.supports_feature(b"fetch", b"filter");
        self.send_filter(&mut request, supports)?;
        if self.caps.supports_feature(b"fetch", b"packfile-uris")
            && let Some(value) = self.config.string("fetch.uriprotocols")?
        {
            let mut selected: Vec<&[u8]> = Vec::new();
            for protocol in value.split(|&byte| byte == b',') {
                if protocol == b"http" || protocol == b"https" {
                    selected.push(protocol);
                }
            }
            if !selected.is_empty() {
                let mut line = b"packfile-uris ".to_vec();
                for (index, protocol) in selected.iter().enumerate() {
                    if index > 0 {
                        line.push(b',');
                    }
                    line.extend_from_slice(protocol);
                }
                push_line(&mut request, &line);
            }
        }
        let (wants, want_refs) = self.add_wants(refs, &mut request);
        let mut sent_haves: HashSet<Oid> = common.iter().copied().collect();
        for oid in common {
            push_line(&mut request, format!("have {oid}").as_bytes());
        }
        let haves_added = self.add_haves(negotiator, &mut request, haves_to_send, &mut sent_haves);
        *in_vain += haves_added;
        let haves = sent_haves.iter().filter(|oid| self.object_exists(oid).unwrap_or(false)).count();
        if let Some(id) = crate::trace2::enabled().then(|| crate::trace2::RepositoryId::of(self.repository)) {
            crate::trace2::data_integer("negotiation_v2", Some(id), "haves_added", haves_added);
            crate::trace2::data_integer("negotiation_v2", Some(id), "in_vain", *in_vain);
        }
        let done_sent = if haves_added == 0 || (seen_ack && *in_vain >= MAX_IN_VAIN) {
            push_line(&mut request, b"done");
            true
        } else {
            false
        };
        push_flush(&mut request);
        send_request(reader.input_mut(), &request)?;
        let info = FetchInfo {
            haves,
            wants,
            want_refs,
            depth: self.args.depth,
            shallows,
            deepen_since: self.args.deepen_since.is_some(),
            deepen_not: self.args.deepen_not.len(),
            deepen_relative: self.args.deepen_relative,
            filter: self.args.filter.config_name(),
        };
        Ok((done_sent, info))
    }

    fn receive_shallow_info<R: Read>(
        &mut self,
        reader: &mut pktline::Reader<R>,
        negotiator: &mut Negotiator<'_>,
    ) -> Result<()> {
        process_section_header(reader, b"shallow-info", false)?;
        let mut unshallow_received = false;
        let mut collected = Vec::new();
        let status = loop {
            match reader.read()? {
                ReadStatus::Normal(line) => {
                    if let Some(arg) = line.strip_prefix(b"shallow ") {
                        let Some((oid, _)) = parse_hex_oid(self.hash, arg) else {
                            return Err(Error::fatal(message([
                                &"invalid shallow line: " as _,
                                &line as _,
                            ])));
                        };
                        collected.push(oid);
                    } else if let Some(arg) = line.strip_prefix(b"unshallow ") {
                        let Some((oid, _)) = parse_hex_oid(self.hash, arg) else {
                            return Err(Error::fatal(message([
                                &"invalid unshallow line: " as _,
                                &line as _,
                            ])));
                        };
                        if !self.object_exists(&oid)? {
                            return Err(Error::fatal(message([
                                &"object not found: " as _,
                                &line as _,
                            ])));
                        }
                        if self.read_object(&oid)?.is_none() {
                            return Err(Error::fatal(message([
                                &"error in object: " as _,
                                &line as _,
                            ])));
                        }
                        if !self.shallow.unregister(&oid) {
                            return Err(Error::fatal(message([
                                &"no shallow found: " as _,
                                &line as _,
                            ])));
                        }
                        negotiator.unregister_shallow(&oid);
                        unshallow_received = true;
                    } else {
                        return Err(Error::fatal(message([
                            &"expected shallow/unshallow, got " as _,
                            &line as _,
                        ])));
                    }
                }
                other => break other,
            }
        };
        if !matches!(status, ReadStatus::Flush | ReadStatus::Delim) {
            return Err(Error::fatal("error processing shallow info"));
        }
        if self.deepen || unshallow_received {
            for oid in collected {
                self.shallow.register(oid);
                negotiator.register_shallow(oid);
            }
            self.shallow.setup_alternate()?;
            self.deepen = true;
        } else if !collected.is_empty() {
            self.shallow_info =
                Some(ShallowInfo::prepare(collected, self.shallow.roots(), self.odb)?);
            self.setup_shallow_before_pack()?;
        }
        Ok(())
    }

    fn download_pack_uri(&mut self, expected_hex: &[u8], uri: &[u8]) -> Result<()> {
        let Some(scheme) = crate::transport::http_scheme(uri) else {
            return Err(Error::fatal(message([
                &"unable to get pack file '" as _,
                &uri as _,
                &"'" as _,
            ])));
        };
        crate::connect::check_transport_allowed(self.environment, self.config, scheme)?;
        let parsed = crate::http::parse_url(uri)?;
        let repo_id = crate::trace2::enabled().then(|| crate::trace2::RepositoryId::of(self.repository));
        let mut http = crate::http::Client::new(self.environment, self.config, parsed, repo_id)?;
        let mut headers = http.settings.extra_headers.clone();
        if let Some(language) = http.accept_language.clone() {
            headers.push(language);
        }
        headers.push(b"Pragma: no-cache".to_vec());
        let parsed = crate::http::parse_url(uri)?;
        let request = crate::http::Request {
            method: crate::http::Method::Get,
            url: parsed,
            headers,
            body: b"",
            initial: true,
            update_base: false,
            all_capabilities: false,
            probe: false,
            service: None,
            verbosity: 0,
        };
        let prefix = [self.repository.common_dir.join(".fetch-pack-tmp-").as_os_str().as_bytes(), b""].concat();
        let (temp_name, mut file) = crate::tempfile::create(&prefix)
            .map_err(|error| Error::fatal(format!("unable to create temporary file: {}", crate::error::errno_text(&error))))?;
        let temp_path = PathBuf::from(std::ffi::OsStr::from_bytes(&temp_name));
        let downloaded = (|| -> Result<()> {
            let mut written = 0usize;
            {
                let mut sink = |chunk: &[u8]| -> Result<()> {
                    written += chunk.len();
                    file.write_all(chunk)
                        .map_err(|error| Error::fatal(format!("write error: {}", crate::error::errno_text(&error))))
                };
                let response = http.execute(&request, &mut sink)?;
                if !(200..300).contains(&response.status) {
                    return Err(Error::fatal(format!(
                        "unable to get pack file '{}': HTTP {}",
                        String::from_utf8_lossy(uri),
                        response.status
                    )));
                }
                if written == 0 && !response.body.is_empty() {
                    file.write_all(&response.body).map_err(|error| {
                        Error::fatal(format!("write error: {}", crate::error::errno_text(&error)))
                    })?;
                }
            }
            drop(file);
            let input_file = File::open(&temp_path)
                .map_err(|error| Error::io("cannot open", &temp_path, &error))?;
            let (hash_hex, missing) = receive::index_downloaded_pack(
                self.environment,
                self.config,
                self.repository,
                self.directory,
                self.odb,
                self.err,
                self.hash,
                input_file,
                self.args.lock_pack,
            )?;
            if hash_hex.as_slice() != expected_hex {
                return Err(Error::fatal(message([
                    &"fetch-pack: pack downloaded from " as _,
                    &uri as _,
                    &" does not match expected hash " as _,
                    &expected_hex as _,
                ])));
            }
            for oid in missing {
                self.gitmodules_found.insert(oid);
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(&temp_path);
        downloaded
    }

    fn check_connected(&self, fetched: &[Ref]) -> Result<bool> {
        let roots: Vec<Oid> = fetched.iter().map(|reference| reference.oid).collect();
        let has_promisor = self.odb.has_promisor_remote();
        if has_promisor
            && crate::fetch::connectivity::all_in_promisor_packs(self.odb, &roots)?
        {
            return Ok(true);
        }
        let child = crate::fetch::connectivity::trace_check(
            self.repository,
            &crate::fetch::connectivity::Options {
                is_deepening_fetch: true,
                shallow_file: self.shallow.alternate_path().map(<std::path::Path>::to_path_buf),
                ..crate::fetch::connectivity::Options::default()
            },
            has_promisor,
        );
        let outcome = (|| -> Result<bool> {
            let mut stack: Vec<Oid> = roots;
            let mut seen = HashSet::new();
            while let Some(oid) = stack.pop() {
                if !seen.insert(oid) {
                    continue;
                }
                let Some(object) = self.odb.read(&oid).map_err(Error::from)? else { return Ok(false) };
                match object.kind {
                    ObjectKind::Commit => {
                        let Ok(headers) = crate::commit_object::Headers::parse(&oid, &object.data) else {
                            return Ok(false);
                        };
                        stack.push(headers.tree);
                        if !self.shallow.contains(&oid) {
                            stack.extend(headers.parents);
                        }
                    }
                    ObjectKind::Tree => {
                        for entry in tree::entries(&object.data, self.client_hash) {
                            let Ok(entry) = entry else { return Ok(false) };
                            if entry.mode != tree::Mode::GITLINK {
                                stack.push(entry.oid);
                            }
                        }
                    }
                    ObjectKind::Tag => {
                        let Ok(Some(tag)) = Tag::parse(&oid, &object.data) else { return Ok(false) };
                        stack.push(tag.target);
                    }
                    ObjectKind::Blob => {}
                }
            }
            Ok(true)
        })();
        child.exit(None, if matches!(outcome, Ok(true)) { 0 } else { 128 });
        outcome
    }
}

/// Upstream `negotiate_using_fetch`: asks a v2 server which commits it has in common
/// without requesting a pack, appending each acknowledged commit to `acked`.
#[allow(clippy::too_many_arguments)]
pub(super) fn negotiate_only<R: Transport>(
    environment: &Environment,
    config: &Config,
    repository: &Repository,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    reader: &mut pktline::Reader<R>,
    caps: &Caps,
    hash: HashKind,
    restrict_tips: &[Oid],
    include_tips: &[Oid],
    acked: &mut Vec<Oid>,
    err: &mut dyn Write,
) -> Result<()> {
    let mut negotiator = Negotiator::new(odb, negotiator::algorithm(config)?);
    for oid in restrict_tips {
        if let Some(commit) = deref_for_negotiation(odb, oid)? {
            negotiator.add_tip(commit);
        }
    }
    let mut include: Vec<Oid> = Vec::new();
    for oid in include_tips {
        if !odb.exists(oid).map_err(Error::from)? {
            return Err(Error::fatal(format!("the object {oid} does not exist")));
        }
        if !include.contains(oid) {
            include.push(*oid);
        }
    }
    let mut haves_to_send: i64 = INITIAL_FLUSH;
    let mut in_vain: i64 = 0;
    let mut seen_ack = false;
    let mut last_iteration = false;
    let mut negotiation_round: i64 = 0;
    let mut restrict_commits: Vec<Oid> = Vec::new();
    for oid in restrict_tips {
        if let Some(commit) = deref_for_negotiation(odb, oid)? {
            restrict_commits.push(commit);
        }
    }
    let _ = repository;
    let _ = directory;
    let _ = refs;
    let _ = err;
    while !last_iteration {
        negotiation_round += 1;
        let mut request = Vec::new();
        push_line(&mut request, b"command=fetch");
        if caps.v2_supports(b"agent") {
            push_line(&mut request, format!("agent=git/{}", crate::COMPATIBLE_WITH).as_bytes());
        }
        push_session_id(&mut request, environment, config, caps)?;
        if let Some(name) = caps.v2_value(b"object-format") {
            push_line(&mut request, format!("object-format={}", String::from_utf8_lossy(name)).as_bytes());
        }
        push_delim(&mut request);
        push_line(&mut request, b"wait-for-done");
        for oid in &include {
            push_line(&mut request, format!("have {oid}").as_bytes());
            negotiator.have_sent(*oid);
        }
        let mut haves_added = 0;
        while let Some(oid) = negotiator.next() {
            push_line(&mut request, format!("have {oid}").as_bytes());
            haves_added += 1;
            if haves_added >= haves_to_send {
                break;
            }
        }
        haves_to_send = next_flush(true, haves_to_send);
        in_vain += haves_added;
        if haves_added == 0 || (seen_ack && in_vain >= MAX_IN_VAIN) {
            last_iteration = true;
        }
        push_flush(&mut request);
        send_request(reader.input_mut(), &request)?;
        process_section_header(reader, b"acknowledgments", false)?;
        let mut received_ready = false;
        let mut round_acks: Vec<Oid> = Vec::new();
        while let Some(oid) = process_ack(reader, &mut negotiator, hash, &mut received_ready)? {
            in_vain = 0;
            seen_ack = true;
            if !acked.contains(&oid) {
                acked.push(oid);
            }
            round_acks.push(oid);
        }
        if received_ready {
            return Err(Error::fatal("unexpected 'ready' from remote"));
        }
        if reader.input_mut().stateless() {
            match reader.read()? {
                ReadStatus::ResponseEnd => {}
                _ => return Err(Error::fatal("git fetch-pack: expected response end packet")),
            }
        }
        if !restrict_commits.is_empty() && all_from_reachable(odb, &restrict_commits, acked)? {
            last_iteration = true;
        }
    }
    if crate::trace2::enabled() {
        let id = crate::trace2::RepositoryId::of(repository);
        crate::trace2::data_integer("negotiate_using_fetch", Some(id), "total_rounds", negotiation_round);
    }
    Ok(())
}

fn deref_for_negotiation(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
    let mut current = *oid;
    for _ in 0..100 {
        let Some(object) = odb.read(&current).map_err(Error::from)? else { return Ok(None) };
        match object.kind {
            ObjectKind::Tag => {
                let Some(tag) = Tag::parse(&current, &object.data)? else { return Ok(None) };
                current = tag.target;
            }
            ObjectKind::Commit => {
                if odb.commit(&current).map_err(Error::from)?.is_none() {
                    return Ok(None);
                }
                return Ok(Some(current));
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

/// Whether every tip can reach an acknowledged commit. Upstream
/// `can_all_from_reach_with_flag` with the acknowledged commits flagged.
fn all_from_reachable(odb: &Odb, tips: &[Oid], acked: &[Oid]) -> Result<bool> {
    let with_flag: HashSet<Oid> = acked.iter().copied().collect();
    for tip in tips {
        let mut stack = vec![*tip];
        let mut seen: HashSet<Oid> = HashSet::new();
        let mut found = false;
        while let Some(oid) = stack.pop() {
            if with_flag.contains(&oid) {
                found = true;
                break;
            }
            if !seen.insert(oid) {
                continue;
            }
            let Some(headers) = odb.commit(&oid).map_err(Error::from)? else { continue };
            stack.extend(headers.parents);
        }
        if !found {
            return Ok(false);
        }
    }
    Ok(true)
}

fn process_section_header<R: Read>(reader: &mut pktline::Reader<R>, section: &[u8], peek: bool) -> Result<bool> {
    let status = reader.peek()?;
    let matched = matches!(&status, ReadStatus::Normal(line) if line == section);
    if !peek {
        if !matched {
            return Err(match status {
                ReadStatus::Normal(line) => Error::fatal(message([
                    &"expected '" as _,
                    &section as _,
                    &"', received '" as _,
                    &line as _,
                    &"'" as _,
                ])),
                _ => Error::fatal(message([&"expected '" as _, &section as _, &"'" as _])),
            });
        }
        let _ = reader.read()?;
    }
    Ok(matched)
}

fn process_ack<R: Read>(
    reader: &mut pktline::Reader<R>,
    negotiator: &mut Negotiator<'_>,
    hash: HashKind,
    received_ready: &mut bool,
) -> Result<Option<Oid>> {
    loop {
        match reader.read()? {
            ReadStatus::Normal(line) => {
                if line == b"NAK" {
                    continue;
                }
                if line == b"ready" {
                    *received_ready = true;
                    continue;
                }
                if let Some(arg) = line.strip_prefix(b"ACK ")
                    && let Some((oid, _)) = parse_hex_oid(hash, arg)
                {
                    let _ = negotiator.ack(oid)?;
                    return Ok(Some(oid));
                }
                return Err(Error::fatal(message([
                    &"unexpected acknowledgment line: '" as _,
                    &line as _,
                    &"'" as _,
                ])));
            }
            ReadStatus::Flush => {
                if *received_ready {
                    return Err(Error::fatal("expected packfile to be sent after 'ready'"));
                }
                return Ok(None);
            }
            ReadStatus::Delim => {
                if !*received_ready {
                    return Err(Error::fatal("expected no other sections to be sent after no 'ready'"));
                }
                return Ok(None);
            }
            _ => return Err(Error::fatal("error processing acks")),
        }
    }
}

fn receive_packfile_uris<R: Read>(
    reader: &mut pktline::Reader<R>,
    hash: HashKind,
    uris: &mut Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<()> {
    process_section_header(reader, b"packfile-uris", false)?;
    let status = loop {
        match reader.read()? {
            ReadStatus::Normal(line) => {
                let hex_len = hash.hex_len();
                if line.len() < hex_len || line.get(hex_len) != Some(&b' ') {
                    return Err(Error::fatal(message([
                        &"expected '<hash> <uri>', got: " as _,
                        &line as _,
                    ])));
                }
                uris.push((line[..hex_len].to_vec(), line[hex_len + 1..].to_vec()));
            }
            other => break other,
        }
    };
    if !matches!(status, ReadStatus::Delim) {
        return Err(Error::fatal("expected DELIM"));
    }
    Ok(())
}

fn receive_wanted_refs<R: Read>(
    reader: &mut pktline::Reader<R>,
    sought: &mut [Sought],
    hash: HashKind,
) -> Result<()> {
    process_section_header(reader, b"wanted-refs", false)?;
    let status = loop {
        match reader.read()? {
            ReadStatus::Normal(line) => {
                let Some((oid, rest)) = parse_hex_oid(hash, &line) else {
                    return Err(Error::fatal(message([
                        &"expected wanted-ref, got '" as _,
                        &line as _,
                        &"'" as _,
                    ])));
                };
                if rest.first() != Some(&b' ') {
                    return Err(Error::fatal(message([
                        &"expected wanted-ref, got '" as _,
                        &line as _,
                        &"'" as _,
                    ])));
                }
                let name = &rest[1..];
                match sought.binary_search_by(|entry| entry.name.as_slice().cmp(name)) {
                    Ok(at) => sought[at].oid = oid,
                    Err(_) => {
                        return Err(Error::fatal(message([
                            &"unexpected wanted-ref: '" as _,
                            &line as _,
                            &"'" as _,
                        ])));
                    }
                }
            }
            other => break other,
        }
    };
    if !matches!(status, ReadStatus::Delim) {
        return Err(Error::fatal("error processing wanted refs"));
    }
    Ok(())
}
