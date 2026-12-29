//! `git send-pack`: pushing refs and objects to another repository.
//!
//! Ported from upstream `send-pack.c`, `builtin/send-pack.c`, `remote.c` (push ref
//! matching and status rules) and `transport.c` (push status output).

mod status;
mod wire;

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{Read as _, Write};
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;

use crate::advice::{Advice, Topic};
use crate::config::Config;
use crate::connect::{self, Connection, ProtocolVersion};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::object::ObjectKind;
use crate::object_name::{self, ObjectNames};
use crate::odb::{Notices, Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::refs::{Refs, Resolution, Target};
use crate::refname::{RefNameOptions, check_refname_format};
use crate::refspec::{self, Refspec, RefspecItem};
use crate::repository::Repository;
use crate::revwalk::Walk;
use crate::run_command::{ChildProcess, Stream as ChildStream};
use crate::transport::helper::{PushCert as HelperPushCert, PushOptions as HelperPushOptions};
use crate::transport::{Remote, RemoteHelper, StdioStream};
use crate::{Error, Result};

enum SendStream {
    Tunnel(crate::connect::Tunnel),
    Helper(RemoteHelper),
    Stdio(StdioStream),
}

impl SendStream {
    fn half_close(&mut self) {
        match self {
            Self::Tunnel(tunnel) => tunnel.close_write(),
            Self::Helper(helper) => helper.close_write(),
            Self::Stdio(_) => {}
        }
    }

    fn finish(self) -> i32 {
        match self {
            Self::Tunnel(tunnel) => tunnel.finish(),
            Self::Helper(helper) => helper.finish(),
            Self::Stdio(_) => 0,
        }
    }
}

impl std::io::Read for SendStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tunnel(tunnel) => tunnel.read(buffer),
            Self::Helper(helper) => helper.read(buffer),
            Self::Stdio(stdio) => stdio.read(buffer),
        }
    }
}

impl std::io::Write for SendStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tunnel(tunnel) => tunnel.write(bytes),
            Self::Helper(helper) => helper.write(bytes),
            Self::Stdio(stdio) => stdio.write(bytes),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tunnel(tunnel) => tunnel.flush(),
            Self::Helper(helper) => helper.flush(),
            Self::Stdio(stdio) => stdio.flush(),
        }
    }
}

impl wire::WireStream for SendStream {
    fn half_close(&mut self) {
        SendStream::half_close(self);
    }
}

pub use status::{
    print_helper_status, print_push_status, push_had_errors, refs_pushed, reject_reasons, transport_anonymize_url,
    StatusColors,
    REJECT_ALREADY_EXISTS, REJECT_FETCH_FIRST, REJECT_NEEDS_FORCE, REJECT_NON_FF_HEAD, REJECT_NON_FF_OTHER,
    REJECT_REF_NEEDS_UPDATE,
};

/// Upstream `SEND_PACK_PUSH_CERT_*`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PushCertificate {
    #[default]
    Never,
    IfAsked,
    Always,
}

/// Upstream `struct send_pack_args`.
#[derive(Clone, Debug)]
pub struct Args {
    pub url: Vec<u8>,
    pub receivepack: Vec<u8>,
    pub send_all: bool,
    pub verbose: bool,
    pub quiet: bool,
    pub dry_run: bool,
    pub send_mirror: bool,
    pub force_update: bool,
    pub push_cert: PushCertificate,
    pub progress: bool,
    pub use_thin_pack: bool,
    pub atomic: bool,
    pub stateless_rpc: bool,
    pub push_options: Vec<Vec<u8>>,
    pub use_ofs_delta: bool,
    pub disable_bitmaps: bool,
    pub recurse_submodules: crate::push::RecurseSubmodules,
    pub remote_configured: bool,
    pub negotiation_include: Vec<Vec<u8>>,
    pub negotiation_restrict: Vec<Vec<u8>>,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            url: Vec::new(),
            receivepack: b"git-receive-pack".to_vec(),
            send_all: false,
            verbose: false,
            quiet: false,
            dry_run: false,
            send_mirror: false,
            force_update: false,
            push_cert: PushCertificate::Never,
            progress: false,
            use_thin_pack: false,
            atomic: false,
            stateless_rpc: false,
            push_options: Vec::new(),
            use_ofs_delta: false,
            disable_bitmaps: false,
            recurse_submodules: crate::push::RecurseSubmodules::Default,
            remote_configured: false,
            negotiation_include: Vec::new(),
            negotiation_restrict: Vec::new(),
        }
    }
}

/// Upstream `enum ref_status`, with the same numeric values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RefStatus {
    #[default]
    None = 0,
    Ok = 1,
    RejectNonFastforward = 2,
    RejectAlreadyExists = 3,
    RejectNoDelete = 4,
    RejectFetchFirst = 5,
    RejectNeedsForce = 6,
    RejectStale = 7,
    RejectShallow = 8,
    RejectRemoteUpdated = 9,
    UpToDate = 10,
    RemoteReject = 11,
    ExpectingReport = 12,
    AtomicPushFailed = 13,
}

/// One entry of upstream `struct ref_push_report`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PushReport {
    pub ref_name: Option<Vec<u8>>,
    pub old_oid: Option<Oid>,
    pub new_oid: Option<Oid>,
    pub forced_update: bool,
}

/// Upstream `struct ref`, for the refs a push matches and updates.
#[derive(Clone, Debug)]
pub struct Ref {
    pub name: Vec<u8>,
    pub old_oid: Oid,
    pub new_oid: Oid,
    pub old_oid_expect: Oid,
    pub force: bool,
    pub forced_update: bool,
    pub expect_old_sha1: bool,
    pub deletion: bool,
    pub check_reachable: bool,
    pub unreachable: bool,
    pub status: RefStatus,
    pub remote_status: Option<Vec<u8>>,
    pub report: Vec<PushReport>,
    pub peer_ref: Option<Box<Ref>>,
    /// The remote-tracking ref that `--force-with-lease` read the expected value from.
    pub tracking_ref: Option<Vec<u8>>,
}

/// One `--force-with-lease=<refname>[:<expect>]` or bare `--force-with-lease`.
#[derive(Clone, Debug)]
pub struct CasEntry {
    pub refname: Vec<u8>,
    pub use_tracking: bool,
    /// `None` is the null object id, as in `<refname>:`.
    pub expect: Option<Oid>,
}

/// Upstream `struct push_cas_option`.
#[derive(Clone, Debug, Default)]
pub struct CasOption {
    pub use_tracking_for_rest: bool,
    pub use_force_if_includes: bool,
    pub entries: Vec<CasEntry>,
}

impl CasOption {
    pub fn is_empty(&self) -> bool {
        !self.use_tracking_for_rest && self.entries.is_empty()
    }
}

impl Ref {
    pub fn fresh(hash: HashKind, name: Vec<u8>) -> Self {
        Self {
            name,
            old_oid: Oid::null(hash),
            new_oid: Oid::null(hash),
            old_oid_expect: Oid::null(hash),
            force: false,
            forced_update: false,
            expect_old_sha1: false,
            deletion: false,
            check_reachable: false,
            unreachable: false,
            status: RefStatus::None,
            remote_status: None,
            report: Vec::new(),
            peer_ref: None,
            tracking_ref: None,
        }
    }

    pub fn with_old(hash: HashKind, name: Vec<u8>, old_oid: Oid) -> Self {
        Self { old_oid, ..Self::fresh(hash, name) }
    }
}

/// Upstream `REF_NORMAL` filtering: only well-formed `refs/...` names.
pub fn check_ref_normal(name: &[u8]) -> bool {
    let Some(rest) = name.strip_prefix(b"refs/") else { return false };
    check_refname_format(rest, RefNameOptions { allow_onelevel: true, refspec_pattern: false })
}

pub(crate) fn put(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| Error::fatal(format!("write failure: {}", errno_text(&error))))
}

pub(crate) fn error_line(err: &mut dyn Write, text: &[u8]) -> Result<()> {
    let mut line = b"error: ".to_vec();
    line.extend_from_slice(text);
    line.push(b'\n');
    put(err, &line)
}

pub(crate) fn warning_line(err: &mut dyn Write, text: &[u8]) -> Result<()> {
    let mut line = b"warning: ".to_vec();
    line.extend_from_slice(text);
    line.push(b'\n');
    put(err, &line)
}

fn object_exists(odb: &Odb, oid: &Oid) -> Result<bool> {
    match odb.exists(oid) {
        Ok(exists) => Ok(exists),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

fn commit_oid(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
    match odb.peel_tags(oid) {
        Ok(Some((peeled, object))) if object.kind == ObjectKind::Commit => Ok(Some(peeled)),
        Ok(_) => Ok(None),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

/// Upstream `get_local_heads`.
pub fn get_local_heads(refs: &Refs) -> Result<Vec<Ref>> {
    let mut heads = Vec::new();
    for reference in refs.list(b"refs/")? {
        if !check_refname_format(&reference.name[5..], RefNameOptions::default()) {
            continue;
        }
        let mut head = Ref::fresh(reference.oid.kind(), reference.name);
        head.new_oid = reference.oid;
        heads.push(head);
    }
    Ok(heads)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MatchFlags {
    pub all: bool,
    pub mirror: bool,
    pub prune: bool,
    pub follow_tags: bool,
}

fn add_refspec_match(
    pattern: &[u8],
    refname: &[u8],
    index: usize,
    strong: &mut Option<usize>,
    strong_count: &mut usize,
    weak: &mut Option<usize>,
    weak_count: &mut usize,
) {
    let patlen = pattern.len();
    let namelen = refname.len();
    let weak_match = namelen != patlen
        && !(namelen >= 5 && patlen == namelen - 5)
        && !refname.starts_with(b"refs/heads/")
        && !refname.starts_with(b"refs/tags/");
    if weak_match {
        *weak = Some(index);
        *weak_count += 1;
    } else {
        *strong = Some(index);
        *strong_count += 1;
    }
}

/// Upstream `count_refspec_match` against a list of refs.
pub fn count_refspec_match(pattern: &[u8], refs: &[Ref]) -> (usize, Option<usize>) {
    let mut strong = None;
    let mut strong_count = 0usize;
    let mut weak = None;
    let mut weak_count = 0usize;
    for expanded in crate::refs::candidates(pattern) {
        if let Some(index) = refs.iter().position(|reference| reference.name == expanded) {
            add_refspec_match(
                pattern,
                &refs[index].name,
                index,
                &mut strong,
                &mut strong_count,
                &mut weak,
                &mut weak_count,
            );
        }
    }
    if strong_count > 0 { (strong_count, strong) } else { (weak_count, weak) }
}

fn match_explicit_lhs(
    local: &[Ref],
    src: &[u8],
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    err: &mut dyn Write,
) -> Result<Option<(Ref, bool)>> {
    let (count, matched) = count_refspec_match(src, local);
    match count {
        1 => return Ok(Some((local[matched.unwrap_or(0)].clone(), false))),
        0 => {}
        _ => {
            error_line(err, &message([&"src refspec " as _, &src as _, &" matches more than one" as _]))?;
            return Ok(None);
        }
    }
    if src.is_empty() {
        let hash = odb.hash();
        let mut deletion = Ref::fresh(hash, b"(delete)".to_vec());
        deletion.new_oid = Oid::null(hash);
        return Ok(Some((deletion, true)));
    }
    let names = ObjectNames::new(repository, environment, directory, refs, odb).without_id_warnings();
    match names.resolve(src, &object_name::Options::default())? {
        object_name::Answer::Found(named) => {
            let mut matched = Ref::fresh(odb.hash(), src.to_vec());
            matched.new_oid = named.oid;
            Ok(Some((matched, true)))
        }
        _ => {
            error_line(err, &message([&"src refspec " as _, &src as _, &" does not match any" as _]))?;
            Ok(None)
        }
    }
}

/// Upstream `check_push_refs`: rejects explicit refspecs whose source cannot be matched before
/// any transport is opened.
#[allow(clippy::too_many_arguments)]
pub fn check_push_refs(
    local: &[Ref],
    rs: &Refspec,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    err: &mut dyn Write,
) -> Result<bool> {
    let mut ok = true;
    for item in rs.items() {
        if item.pattern || item.matching || item.negative {
            continue;
        }
        let src = item.src.as_deref().unwrap_or_default();
        if match_explicit_lhs(local, src, repository, environment, directory, refs, odb, err)?.is_none() {
            ok = false;
        }
    }
    Ok(ok)
}

fn guess_ref(dst: &[u8], matched_src: &Ref, refs: &Refs) -> Result<Option<Vec<u8>>> {
    let Resolution::Found { name, .. } = refs.resolve(&matched_src.name)? else { return Ok(None) };
    let prefix: &[u8] = if name.starts_with(b"refs/heads/") {
        b"refs/heads/"
    } else if name.starts_with(b"refs/tags/") {
        b"refs/tags/"
    } else {
        return Ok(None);
    };
    Ok(Some([prefix, dst].concat()))
}

fn show_unqualified_error(
    dst_value: &[u8],
    matched_src: &Ref,
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    err: &mut dyn Write,
) -> Result<()> {
    let mut line = b"The destination you provided is not a full refname (i.e.,\nstarting with \"refs/\"). We tried to guess what you meant by:\n\n- Looking for a ref that matches '".to_vec();
    line.extend_from_slice(dst_value);
    line.extend_from_slice(b"' on the remote side.\n- Checking if the <src> being pushed ('");
    line.extend_from_slice(&matched_src.name);
    line.extend_from_slice(b"')\n  is a ref in \"refs/{heads,tags}/\". If so we add a corresponding\n  refs/{heads,tags}/ prefix on the remote side.\n\nNeither worked, so we gave up. You must fully qualify the ref.");
    error_line(err, &line)?;
    let advice = Advice::load(environment, &repository.config)?;
    if !advice.is_enabled(Topic::PushUnqualifiedRefName) {
        return Ok(());
    }
    let kind = match odb.info(&matched_src.new_oid) {
        Ok(info) => info.map(|info| info.kind),
        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => return Err(error),
    };
    let hint = match kind {
        Some(ObjectKind::Commit) => message([
            &"The <src> part of the refspec is a commit object.\nDid you mean to create a new branch by pushing to\n'" as _,
            &matched_src.name as _,
            &":refs/heads/" as _,
            &dst_value as _,
            &"'?" as _,
        ]),
        Some(ObjectKind::Tag) => message([
            &"The <src> part of the refspec is a tag object.\nDid you mean to create a new tag by pushing to\n'" as _,
            &matched_src.name as _,
            &":refs/tags/" as _,
            &dst_value as _,
            &"'?" as _,
        ]),
        Some(ObjectKind::Tree) => message([
            &"The <src> part of the refspec is a tree object.\nDid you mean to tag a new tree by pushing to\n'" as _,
            &matched_src.name as _,
            &":refs/tags/" as _,
            &dst_value as _,
            &"'?" as _,
        ]),
        Some(ObjectKind::Blob) => message([
            &"The <src> part of the refspec is a blob object.\nDid you mean to tag a new blob by pushing to\n'" as _,
            &matched_src.name as _,
            &":refs/tags/" as _,
            &dst_value as _,
            &"'?" as _,
        ]),
        _ => message([
            &"The <src> part of the refspec ('" as _,
            &matched_src.name as _,
            &"') is an object ID that doesn't exist." as _,
        ]),
    };
    let notices = Notices::default();
    advice.advise(&hint, &notices);
    notices.write_to(err).map_err(|error| Error::fatal(format!("write failure: {}", errno_text(&error))))
}

#[allow(clippy::too_many_arguments)]
fn match_explicit(
    item: &RefspecItem,
    local: &[Ref],
    remote: &mut Vec<Ref>,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    err: &mut dyn Write,
) -> Result<bool> {
    if item.pattern || item.matching || item.negative {
        return Ok(true);
    }
    let src = item.src.as_deref().unwrap_or_default();
    let Some((matched_src, allocated_src)) =
        match_explicit_lhs(local, src, repository, environment, directory, refs, odb, err)?
    else {
        return Ok(false);
    };
    let dst_value = match &item.dst {
        Some(dst) => dst.clone(),
        None => match refs.resolve(&matched_src.name)? {
            Resolution::Found { name, .. } => {
                let symbolic = matches!(refs.read(&matched_src.name)?, Some(Target::Symbolic(_)));
                if symbolic && !name.starts_with(b"refs/heads/") {
                    return Err(Error::Fatal(message([
                        &matched_src.name as _,
                        &" cannot be resolved to branch" as _,
                    ])));
                }
                name
            }
            _ => {
                return Err(Error::Fatal(message([
                    &matched_src.name as _,
                    &" cannot be resolved to branch" as _,
                ])));
            }
        },
    };
    let (count, matched_dst) = count_refspec_match(&dst_value, remote);
    let dst_index = match count {
        1 => matched_dst.unwrap_or(0),
        0 => {
            let new_name = if dst_value.starts_with(b"refs/") {
                dst_value.clone()
            } else if matched_src.new_oid.is_null() {
                error_line(
                    err,
                    &message([
                        &"unable to delete '" as _,
                        &dst_value as _,
                        &"': remote ref does not exist" as _,
                    ]),
                )?;
                return Ok(false);
            } else if let Some(guessed) = guess_ref(&dst_value, &matched_src, refs)? {
                guessed
            } else {
                show_unqualified_error(&dst_value, &matched_src, environment, repository, odb, err)?;
                return Ok(false);
            };
            let mut linked = Ref::fresh(odb.hash(), new_name);
            linked.new_oid = matched_src.new_oid;
            remote.push(linked);
            remote.len() - 1
        }
        _ => {
            error_line(err, &message([&"dst refspec " as _, &dst_value as _, &" matches more than one" as _]))?;
            return Ok(false);
        }
    };
    if remote[dst_index].peer_ref.is_some() {
        error_line(
            err,
            &message([
                &"dst ref " as _,
                &remote[dst_index].name as _,
                &" receives from more than one src" as _,
            ]),
        )?;
        return Ok(false);
    }
    let mut peer = matched_src;
    if allocated_src {
        peer.force = false;
    }
    remote[dst_index].peer_ref = Some(Box::new(peer));
    remote[dst_index].force = item.force;
    Ok(true)
}

fn get_ref_match(
    rs: &Refspec,
    reference: &Ref,
    send_mirror: bool,
) -> Result<Option<(Vec<u8>, RefspecItem)>> {
    let mut matching_index = None;
    let mut matched_name = None;
    for (index, item) in rs.items().iter().enumerate() {
        if item.negative {
            continue;
        }
        if item.matching {
            if matching_index.is_none() || item.force {
                matching_index = Some(index);
            }
            continue;
        }
        if item.pattern {
            let src = item.src.as_deref().unwrap_or_default();
            let dst_side = item.dst.as_deref().unwrap_or(src);
            if let Some(expanded) =
                refspec::match_refname_with_pattern(src, &reference.name, Some(dst_side))?
            {
                matching_index = Some(index);
                matched_name = Some(expanded);
                break;
            }
        }
    }
    let Some(index) = matching_index else { return Ok(None) };
    let pattern = &rs.items()[index];
    let name = if pattern.matching {
        if !send_mirror && !reference.name.starts_with(b"refs/heads/") {
            return Ok(None);
        }
        reference.name.clone()
    } else {
        match matched_name {
            Some(name) => name,
            None => return Ok(None),
        }
    };
    Ok(Some((name, pattern.clone())))
}

/// Upstream `get_ref_match` in the `FROM_DST` direction: the local name a remote ref maps to.
fn get_ref_match_from_dst(rs: &Refspec, reference: &Ref, send_mirror: bool) -> Result<Option<Vec<u8>>> {
    let mut matching: Option<&RefspecItem> = None;
    for item in rs.items() {
        if item.negative {
            continue;
        }
        if item.matching {
            if matching.is_none() || item.force {
                matching = Some(item);
            }
            continue;
        }
        if item.pattern {
            let dst_side = item.dst.as_deref().unwrap_or_else(|| item.src.as_deref().unwrap_or_default());
            if refspec::match_refname_with_pattern(
                dst_side,
                &reference.name,
                Some(item.src.as_deref().unwrap_or_default()),
            )?
            .is_some()
            {
                matching = Some(item);
                break;
            }
        }
    }
    let Some(item) = matching else { return Ok(None) };
    if item.matching {
        if !send_mirror && !reference.name.starts_with(b"refs/heads/") {
            return Ok(None);
        }
        return Ok(Some(reference.name.clone()));
    }
    let dst_side = item.dst.as_deref().unwrap_or_else(|| item.src.as_deref().unwrap_or_default());
    Ok(refspec::match_refname_with_pattern(dst_side, &reference.name, Some(item.src.as_deref().unwrap_or_default()))?)
}

/// Upstream `add_missing_tags`: annotated tags that a pushed tip reaches and the remote lacks.
fn add_missing_tags(
    local: &[Ref],
    remote: &mut Vec<Ref>,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
) -> Result<()> {
    let mut dst_tags: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
    let mut sent_tips: Vec<Oid> = Vec::new();
    let add_tip = |oid: &Oid, tips: &mut Vec<Oid>| -> Result<()> {
        if oid.is_null() {
            return Ok(());
        }
        if let Some(commit) = commit_oid(odb, oid)?
            && !tips.contains(&commit)
        {
            tips.push(commit);
        }
        Ok(())
    };
    for reference in remote.iter() {
        if let Some(peer) = &reference.peer_ref {
            if !peer.new_oid.is_null() {
                add_tip(&peer.new_oid, &mut sent_tips)?;
            } else {
                add_tip(&reference.old_oid, &mut sent_tips)?;
            }
        } else {
            add_tip(&reference.old_oid, &mut sent_tips)?;
        }
        if reference.name.starts_with(b"refs/tags/") {
            dst_tags.insert(reference.name.clone());
        }
    }
    let mut missing: Vec<(Ref, Oid)> = Vec::new();
    for reference in local {
        if !reference.name.starts_with(b"refs/tags/") || dst_tags.contains(&reference.name) {
            continue;
        }
        let object = odb.read(&reference.new_oid).map_err(Error::from)?;
        if !object.is_some_and(|object| object.kind == ObjectKind::Tag) {
            continue;
        }
        if let Some(commit) = commit_oid(odb, &reference.new_oid)? {
            missing.push((reference.clone(), commit));
        }
    }
    if sent_tips.is_empty() {
        return Ok(());
    }
    let mut walk = Walk::new(odb, repository, environment, directory);
    let mut added = Vec::new();
    for (tag, commit) in missing {
        let mut reachable = false;
        for tip in &sent_tips {
            if walk.is_ancestor(commit, *tip)? {
                reachable = true;
                break;
            }
        }
        if reachable {
            let mut linked = Ref::fresh(odb.hash(), tag.name.clone());
            linked.new_oid = tag.new_oid;
            linked.peer_ref = Some(Box::new(tag));
            added.push(linked);
        }
    }
    remote.extend(added);
    Ok(())
}

/// Upstream `match_push_refs`.
#[allow(clippy::too_many_arguments)]
pub fn match_push_refs(
    local: &[Ref],
    remote: &mut Vec<Ref>,
    rs: &mut Refspec,
    flags: MatchFlags,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    err: &mut dyn Write,
) -> Result<bool> {
    if rs.is_empty() {
        rs.append(b":")?;
    }
    let items = rs.items().to_vec();
    let mut errs = false;
    for item in &items {
        if !item.pattern && !item.matching && !item.negative
            && !match_explicit(item, local, remote, repository, environment, directory, refs, odb, err)?
        {
            errs = true;
        }
    }
    let mut index: HashMap<Vec<u8>, usize> =
        remote.iter().enumerate().map(|(at, reference)| (reference.name.clone(), at)).collect();
    for reference in local {
        let Some((dst_name, pattern)) = get_ref_match(rs, reference, flags.mirror)? else {
            continue;
        };
        let dst_index = match index.get(&dst_name) {
            Some(&at) => {
                if remote[at].peer_ref.is_some() {
                    continue;
                }
                at
            }
            None => {
                if pattern.matching && !(flags.all || flags.mirror) {
                    continue;
                }
                let mut linked = Ref::fresh(odb.hash(), dst_name.clone());
                linked.new_oid = reference.new_oid;
                remote.push(linked);
                let at = remote.len() - 1;
                index.insert(dst_name, at);
                at
            }
        };
        remote[dst_index].peer_ref = Some(Box::new(reference.clone()));
        remote[dst_index].force = pattern.force;
    }
    if flags.follow_tags {
        add_missing_tags(local, remote, repository, environment, directory, odb)?;
    }
    if flags.prune {
        let mut deletions = Vec::new();
        for (index, reference) in remote.iter().enumerate() {
            if reference.peer_ref.is_some() {
                continue;
            }
            if let Some(src_name) = get_ref_match_from_dst(rs, reference, flags.mirror)?
                && !local.iter().any(|candidate| candidate.name == src_name)
            {
                deletions.push(index);
            }
        }
        for index in deletions {
            let mut deletion = Ref::fresh(odb.hash(), b"(delete)".to_vec());
            deletion.new_oid = Oid::null(odb.hash());
            remote[index].peer_ref = Some(Box::new(deletion));
        }
    }
    remote.retain(|reference| !refspec::refname_matches_negative_refspec_item(&reference.name, rs));
    Ok(!errs)
}

/// Upstream `set_ref_status_for_push`.
#[allow(clippy::too_many_arguments)]
pub fn set_ref_status_for_push(
    remote: &mut [Ref],
    send_mirror: bool,
    force_update: bool,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
) -> Result<()> {
    let mut walk = Walk::new(odb, repository, environment, directory);
    for reference in remote {
        let mut force_ref_update = reference.force || force_update;
        if let Some(peer) = &reference.peer_ref {
            reference.new_oid = peer.new_oid;
        } else if !send_mirror {
            continue;
        }
        reference.deletion = reference.new_oid.is_null();
        if !reference.deletion && reference.old_oid == reference.new_oid {
            reference.status = RefStatus::UpToDate;
            continue;
        }
        let mut reject_reason = RefStatus::None;
        if reference.expect_old_sha1 {
            if reference.old_oid != reference.old_oid_expect {
                reject_reason = RefStatus::RejectStale;
            } else if reference.check_reachable && reference.unreachable {
                reject_reason = RefStatus::RejectRemoteUpdated;
            } else {
                force_ref_update = true;
            }
        }
        if reject_reason == RefStatus::None && !reference.deletion && !reference.old_oid.is_null() {
            if reference.name.starts_with(b"refs/tags/") {
                reject_reason = RefStatus::RejectAlreadyExists;
            } else if !object_exists(odb, &reference.old_oid)? {
                reject_reason = RefStatus::RejectFetchFirst;
            } else {
                let old_commit = commit_oid(odb, &reference.old_oid)?;
                let new_commit = commit_oid(odb, &reference.new_oid)?;
                match (old_commit, new_commit) {
                    (Some(old), Some(new)) => {
                        if !walk.is_ancestor(old, new)? {
                            reject_reason = RefStatus::RejectNonFastforward;
                        }
                    }
                    _ => reject_reason = RefStatus::RejectNeedsForce,
                }
            }
        }
        if !force_ref_update {
            reference.status = reject_reason;
        } else if reject_reason != RefStatus::None {
            reference.forced_update = true;
        }
    }
    Ok(())
}

fn remote_tracking(
    remote: Option<&Remote>,
    refname: &[u8],
    refs: &Refs,
) -> Result<Option<(Oid, Vec<u8>)>> {
    let Some(remote) = remote else { return Ok(None) };
    let Some(dst) = remote.fetch.apply(refname)? else { return Ok(None) };
    match refs.resolve(&dst)? {
        Resolution::Found { oid, .. } => Ok(Some((oid, dst))),
        _ => Ok(None),
    }
}

fn apply_cas_tracking(
    cas: &CasOption,
    remote: Option<&Remote>,
    reference: &mut Ref,
    refs: &Refs,
    hash: HashKind,
) -> Result<()> {
    reference.expect_old_sha1 = true;
    match remote_tracking(remote, &reference.name, refs)? {
        Some((oid, tracking)) => {
            reference.old_oid_expect = oid;
            reference.tracking_ref = Some(tracking);
            reference.check_reachable = cas.use_force_if_includes;
        }
        None => {
            reference.old_oid_expect = Oid::null(hash);
            reference.tracking_ref = None;
        }
    }
    Ok(())
}

fn apply_one_cas(
    remote_refs: &mut [Ref],
    remote: Option<&Remote>,
    cas: &CasOption,
    entry: &CasEntry,
    refs: &Refs,
    hash: HashKind,
) -> Result<()> {
    for name in crate::refs::candidates(&entry.refname) {
        let Some(reference) = remote_refs.iter_mut().find(|reference| reference.name == name) else {
            continue;
        };
        if reference.expect_old_sha1 {
            continue;
        }
        if entry.use_tracking {
            apply_cas_tracking(cas, remote, reference, refs, hash)?;
        } else {
            reference.expect_old_sha1 = true;
            reference.old_oid_expect = entry.expect.unwrap_or_else(|| Oid::null(hash));
        }
    }
    Ok(())
}

fn local_ref_for(remote_name: &[u8]) -> Option<Vec<u8>> {
    if remote_name.is_empty() {
        return None;
    }
    if remote_name.starts_with(b"refs/") {
        return Some(remote_name.to_vec());
    }
    if remote_name.starts_with(b"heads/") || remote_name.starts_with(b"tags/") || remote_name.starts_with(b"remotes/") {
        return Some([b"refs/" as &[u8], remote_name].concat());
    }
    Some([b"refs/heads/" as &[u8], remote_name].concat())
}

fn is_reachable_in_reflog(
    local: &[u8],
    remote: &Ref,
    refs: &Refs,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
) -> Result<bool> {
    let Some(remote_commit) = commit_oid(odb, &remote.old_oid)? else { return Ok(false) };
    let remote_date = match &remote.tracking_ref {
        Some(name) => refs
            .reflog(name)?
            .and_then(|log| log.entries.last().map(|entry| entry.time))
            .unwrap_or(0),
        None => 0,
    };
    let Some(log) = refs.reflog(local)? else { return Ok(false) };
    let mut local_commits = Vec::new();
    for entry in log.entries.iter().rev() {
        if entry.new == remote_commit {
            return Ok(true);
        }
        if let Some(commit) = commit_oid(odb, &entry.new)? {
            local_commits.push(commit);
        }
        if entry.time < remote_date {
            break;
        }
    }
    if local_commits.is_empty() {
        return Ok(false);
    }
    let mut walk = Walk::new(odb, repository, environment, directory);
    for commit in local_commits {
        if walk.is_ancestor(remote_commit, commit)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn check_if_includes_upstream(
    reference: &mut Ref,
    refs: &Refs,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
) -> Result<()> {
    let Some(local) = local_ref_for(&reference.name) else { return Ok(()) };
    if !is_reachable_in_reflog(&local, reference, refs, repository, environment, directory, odb)? {
        reference.unreachable = true;
    }
    Ok(())
}

/// Upstream `apply_push_cas`.
pub fn apply_push_cas(
    cas: &CasOption,
    remote: Option<&Remote>,
    remote_refs: &mut [Ref],
    refs: &Refs,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
) -> Result<()> {
    let hash = odb.hash();
    for entry in &cas.entries {
        apply_one_cas(remote_refs, remote, cas, entry, refs, hash)?;
    }
    if cas.use_tracking_for_rest {
        for reference in remote_refs.iter_mut() {
            if reference.expect_old_sha1 {
                continue;
            }
            apply_cas_tracking(cas, remote, reference, refs, hash)?;
        }
    }
    for reference in remote_refs.iter_mut() {
        if reference.check_reachable {
            check_if_includes_upstream(reference, refs, repository, environment, directory, odb)?;
        }
    }
    Ok(())
}

/// What one exchange over a transport did, before the push command reports it.
#[derive(Debug)]
pub struct ExchangeResult {
    pub refs: Vec<Ref>,
    /// Upstream `send_pack()` return: 0 all refs fine, 1 a rejected ref, negative a send failure.
    pub exchange_status: i32,
    /// The exit status of the transport child that carried the exchange.
    pub finish_status: i32,
    pub matched: bool,
    pub hook_failed: bool,
    /// The remote advertised no refs and there was nothing to send.
    pub empty_remote: bool,
}

/// Connects, advertises, matches refs, applies compare-and-swap and status rules, calls
/// `before_send`, and sends the pack. Reporting and local updates belong to the caller.
#[allow(clippy::too_many_arguments)]
pub fn exchange_refs(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    destination: &[u8],
    refspec: &mut Refspec,
    args: &Args,
    remote: Option<&Remote>,
    match_flags: MatchFlags,
    cas: Option<&CasOption>,
    before_send: Option<&mut dyn FnMut(&[Ref]) -> Result<bool>>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<ExchangeResult> {
    if let Some(remote) = remote
        && !remote_has_url(remote, destination)
    {
        return Err(Error::Fatal(message([
            &"Destination " as _,
            &destination as _,
            &" is not a uri for " as _,
            &remote.name as _,
        ])));
    }
    if let Some(helper_name) = crate::transport::helper_for_url(
        destination,
        remote.and_then(|remote| remote.foreign_vcs.as_deref()),
    ) {
        let ext_scheme = helper_name.as_slice() == b"ext" && crate::transport::helper_scheme(destination).is_some();
        if !ext_scheme {
            return exchange_refs_via_helper(
                repository,
                environment,
                directory,
                destination,
                refspec,
                args,
                remote,
                match_flags,
                cas,
                before_send,
                out,
                err,
            );
        }
    }
    let config: &Config = &repository.config;
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let mut effective_args = args.clone();
    let mut stream = if args.stateless_rpc {
        SendStream::Stdio(StdioStream)
    } else if let Some(scheme) = crate::transport::http_scheme(destination) {
        connect::check_transport_allowed(environment, config, scheme)?;
        let mut helper = RemoteHelper::spawn(environment, Some(repository), destination)?;
        helper.set_option("progress", if args.progress { b"true" } else { b"false" })?;
        let helper_verbosity: &[u8] = if args.quiet {
            b"0"
        } else if args.verbose {
            b"2"
        } else {
            b"1"
        };
        helper.set_option("verbosity", helper_verbosity)?;
        helper.write_line(b"stateless-rpc git-receive-pack")?;
        effective_args.stateless_rpc = true;
        SendStream::Helper(helper)
    } else if let Some((helper, command)) = crate::transport::helper_scheme(destination) {
        if helper != b"ext" {
            return Err(Error::unsupported(message([
                &"remote helper '" as _,
                &helper as _,
                &"'" as _,
            ])));
        }
        connect::check_transport_allowed(environment, config, "ext")?;
        if args.receivepack != b"git-receive-pack" {
            return Err(Error::unsupported(message([
                &"a receive-pack program with the ext transport: " as _,
                &args.receivepack as _,
            ])));
        }
        SendStream::Tunnel(crate::transport::spawn_ext(environment, command, b"git-receive-pack")?)
    } else {
        let program = receive_program(&args.receivepack, destination)?;
        let connection =
            connect::connect(environment, config, destination, &program, ProtocolVersion::V0, 0)?;
        match connection {
            Connection::Tunnel(tunnel) => SendStream::Tunnel(tunnel),
            Connection::Local(_) => {
                return Err(Error::unsupported("local upload-pack used as receive-pack"));
            }
        }
    };
    let advertised = match wire::advertisement(&mut stream, repository.format.hash) {
        Ok(advertised) => advertised,
        Err(error) => {
            stream.half_close();
            let _ = stream.finish();
            return Err(error);
        }
    };
    if effective_args.push_cert != PushCertificate::Never {
        if !wire::server_supports(&advertised.capabilities, b"push-cert") {
            match effective_args.push_cert {
                PushCertificate::Always => {
                    stream.half_close();
                    let _ = stream.finish();
                    return Err(Error::fatal("the receiving end does not support --signed push"));
                }
                PushCertificate::IfAsked => {
                    warning_line(
                        err,
                        b"not sending a push certificate since the receiving end does not support --signed push",
                    )?;
                    effective_args.push_cert = PushCertificate::Never;
                }
                PushCertificate::Never => {}
            }
        } else {
            stream.half_close();
            let _ = stream.finish();
            return Err(Error::unsupported("signed pushes"));
        }
    }
    let args = &effective_args;
    let mut remote_refs = advertised.refs.clone();
    match apply_push_rules(
        repository,
        environment,
        directory,
        &refs,
        &odb,
        remote,
        refspec,
        args,
        match_flags,
        cas,
        before_send,
        out,
        err,
        &mut remote_refs,
    )? {
        PushRules::Unmatched => {
            stream.half_close();
            let finish_status = stream.finish();
            return Ok(ExchangeResult {
                refs: remote_refs,
                exchange_status: -1,
                finish_status,
                matched: false,
                hook_failed: false,
                empty_remote: false,
            });
        }
        PushRules::HookFailed => {
            stream.half_close();
            let finish_status = stream.finish();
            return Ok(ExchangeResult {
                refs: remote_refs,
                exchange_status: -1,
                finish_status,
                matched: true,
                hook_failed: true,
                empty_remote: false,
            });
        }
        PushRules::Ready { only_submodules: true } => {
            stream.half_close();
            let _ = stream.finish();
            return Ok(ExchangeResult {
                refs: remote_refs,
                exchange_status: 0,
                finish_status: 0,
                matched: true,
                hook_failed: false,
                empty_remote: false,
            });
        }
        PushRules::Ready { only_submodules: false } => {}
    }
    let shallow_oids =
        shallow_entries(repository, environment, directory, repository.format.hash)?;
    let commons = if config.flag("push.negotiate")?.unwrap_or(false) {
        get_commons_through_negotiation(
            environment,
            repository,
            destination,
            &remote_refs,
            &args.negotiation_include,
            &args.negotiation_restrict,
            err,
        )?
    } else {
        Vec::new()
    };
    let mut extra_have = advertised.extra_have.clone();
    extra_have.extend(commons);
    let empty_remote = remote_refs.is_empty();
    let exchanged = if empty_remote {
        Ok(0)
    } else {
        wire::exchange(
            &mut stream,
            repository,
            environment,
            directory,
            &odb,
            args,
            &mut remote_refs,
            &extra_have,
            &shallow_oids,
            &advertised.capabilities,
            err,
        )
    };
    let exchange_status = match exchanged {
        Ok(ret) => ret,
        Err(error) => {
            stream.half_close();
            let _ = stream.finish();
            return Err(error);
        }
    };
    stream.half_close();
    let finish_status = stream.finish();
    Ok(ExchangeResult {
        refs: remote_refs,
        exchange_status,
        finish_status,
        matched: true,
        hook_failed: false,
        empty_remote,
    })
}

enum PushRules {
    Unmatched,
    HookFailed,
    Ready { only_submodules: bool },
}

/// The part of a push shared by every transport: match the refs, apply compare-and-swap and
/// fast-forward rules, run the pre-push hook and recurse into submodules. Upstream
/// `transport_push`.
#[allow(clippy::too_many_arguments)]
fn apply_push_rules(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    remote: Option<&Remote>,
    refspec: &mut Refspec,
    args: &Args,
    mut match_flags: MatchFlags,
    cas: Option<&CasOption>,
    before_send: Option<&mut dyn FnMut(&[Ref]) -> Result<bool>>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    remote_refs: &mut Vec<Ref>,
) -> Result<PushRules> {
    let local_refs = get_local_heads(refs)?;
    match_flags.all |= args.send_all;
    match_flags.mirror |= args.send_mirror;
    let matched = match_push_refs(
        &local_refs,
        remote_refs,
        refspec,
        match_flags,
        repository,
        environment,
        directory,
        refs,
        odb,
        err,
    )?;
    if !matched {
        return Ok(PushRules::Unmatched);
    }
    if let Some(cas) = cas
        && !cas.is_empty()
    {
        apply_push_cas(cas, remote, remote_refs, refs, repository, environment, directory, odb)?;
    }
    set_ref_status_for_push(
        remote_refs,
        args.send_mirror,
        args.force_update,
        repository,
        environment,
        directory,
        odb,
    )?;
    if let Some(before_send) = before_send
        && !before_send(remote_refs.as_slice())?
    {
        return Ok(PushRules::HookFailed);
    }
    let mut only_submodules = false;
    if repository.work_tree.is_some()
        && matches!(
            args.recurse_submodules,
            crate::push::RecurseSubmodules::Check
                | crate::push::RecurseSubmodules::OnDemand
                | crate::push::RecurseSubmodules::Only
        )
    {
        let commits: Vec<Oid> = remote_refs
            .iter()
            .filter(|reference| !reference.new_oid.is_null())
            .map(|reference| reference.new_oid)
            .collect();
        let remote_name: &[u8] = remote.map_or(&[][..], |remote| remote.name.as_slice());
        let refspecs = refspec_raws(refspec);
        if matches!(
            args.recurse_submodules,
            crate::push::RecurseSubmodules::OnDemand | crate::push::RecurseSubmodules::Only
        ) {
            let options = crate::submodule::PushUnpushedOptions {
                environment,
                repository,
                directory,
                refs,
                odb,
                commits: &commits,
                remote_name,
                remote_configured: args.remote_configured,
                refspecs: &refspecs,
                push_options: &args.push_options,
                dry_run: args.dry_run,
            };
            if !crate::submodule::push_unpushed_submodules(&options, out, err)? {
                return Err(Error::fatal("failed to push all needed submodules"));
            }
        }
        if matches!(args.recurse_submodules, crate::push::RecurseSubmodules::Check)
            || (matches!(
                args.recurse_submodules,
                crate::push::RecurseSubmodules::OnDemand | crate::push::RecurseSubmodules::Only
            ) && !args.dry_run)
        {
            let needs = crate::submodule::find_unpushed_submodules(
                environment,
                repository,
                directory,
                refs,
                odb,
                &commits,
                remote_name,
            )?;
            if !needs.is_empty() {
                crate::submodule::write_unpushed_submodules_error(&needs, err)?;
                return Err(Error::fatal("Aborting."));
            }
        }
        only_submodules = args.recurse_submodules == crate::push::RecurseSubmodules::Only;
    }
    Ok(PushRules::Ready { only_submodules })
}

/// A push carried by a generic remote helper, as upstream `transport-helper.c`'s `push_refs`.
#[allow(clippy::too_many_arguments)]
fn exchange_refs_via_helper(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    destination: &[u8],
    refspec: &mut Refspec,
    args: &Args,
    remote: Option<&Remote>,
    match_flags: MatchFlags,
    cas: Option<&CasOption>,
    before_send: Option<&mut dyn FnMut(&[Ref]) -> Result<bool>>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<ExchangeResult> {
    let config: &Config = &repository.config;
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let hash = repository.format.hash;
    let mut transport_remote = match remote {
        Some(remote) => remote.clone(),
        None => Remote {
            name: destination.to_vec(),
            url: vec![destination.to_vec()],
            pushurl: Vec::new(),
            uploadpack: None,
            server_options: Vec::new(),
            fetch: Refspec::new_fetch(hash),
            push: Refspec::new_push(hash),
            foreign_vcs: None,
        },
    };
    transport_remote.url = vec![destination.to_vec()];
    transport_remote.pushurl = Vec::new();
    if transport_remote.name.is_empty() {
        transport_remote.name = destination.to_vec();
    }
    let mut transport = crate::transport::Transport::get(environment, config, &transport_remote, None, None)?;
    if !transport.is_helper() {
        return Err(Error::fatal("BUG: the remote helper transport was not chosen"));
    }
    transport.set_git_dir(repository.git_dir.clone());
    let verbosity = if args.quiet {
        -1
    } else if args.verbose {
        1
    } else {
        0
    };
    transport.set_verbosity(verbosity, args.progress);
    let advertisement = transport.helper_refs_for_push()?;
    let mut remote_refs: Vec<Ref> = advertisement
        .refs
        .iter()
        .map(|reference| Ref::with_old(advertisement.hash, reference.name.clone(), reference.oid))
        .collect();
    let rules = apply_push_rules(
        repository,
        environment,
        directory,
        &refs,
        &odb,
        remote,
        refspec,
        args,
        match_flags,
        cas,
        before_send,
        out,
        err,
        &mut remote_refs,
    )?;
    let only_submodules = match rules {
        PushRules::Unmatched => {
            let _ = transport.disconnect();
            return Ok(ExchangeResult {
                refs: remote_refs,
                exchange_status: -1,
                finish_status: 0,
                matched: false,
                hook_failed: false,
                empty_remote: false,
            });
        }
        PushRules::HookFailed => {
            let _ = transport.disconnect();
            return Ok(ExchangeResult {
                refs: remote_refs,
                exchange_status: -1,
                finish_status: 0,
                matched: true,
                hook_failed: true,
                empty_remote: false,
            });
        }
        PushRules::Ready { only_submodules } => only_submodules,
    };
    if only_submodules {
        let _ = transport.disconnect();
        return Ok(ExchangeResult {
            refs: remote_refs,
            exchange_status: 0,
            finish_status: 0,
            matched: true,
            hook_failed: false,
            empty_remote: false,
        });
    }
    let empty_remote = remote_refs.is_empty();
    let push_cert = match args.push_cert {
        PushCertificate::Never => None,
        PushCertificate::Always => Some(HelperPushCert::Always),
        PushCertificate::IfAsked => Some(HelperPushCert::IfAsked),
    };
    let helper_options = HelperPushOptions {
        force_all: args.force_update,
        mirror: args.send_mirror,
        atomic: args.atomic,
        dry_run: args.dry_run,
        push_cert,
        push_options: args.push_options.clone(),
    };
    let status = if empty_remote {
        0
    } else {
        transport.helper_push_refs(
            repository,
            environment,
            directory,
            &mut remote_refs,
            &helper_options,
        )?
    };
    let exchange_status = if status == 0 { 0 } else { -1 };
    let finish_status = transport.disconnect() as i32;
    Ok(ExchangeResult {
        refs: remote_refs,
        exchange_status,
        finish_status: if status == 0 { finish_status } else { 0 },
        matched: true,
        hook_failed: false,
        empty_remote,
    })
}

/// Upstream `check_to_send_update`.
pub(super) fn check_to_send_update(reference: &Ref, args: &Args) -> i32 {
    if reference.peer_ref.is_none() && !args.send_mirror {
        return -1;
    }
    match reference.status {
        RefStatus::RejectNonFastforward
        | RefStatus::RejectAlreadyExists
        | RefStatus::RejectFetchFirst
        | RefStatus::RejectNeedsForce
        | RefStatus::RejectStale
        | RefStatus::RejectRemoteUpdated
        | RefStatus::RejectNoDelete => -2,
        RefStatus::UpToDate => -3,
        RefStatus::ExpectingReport | RefStatus::Ok | RefStatus::None => 0,
        _ => 0,
    }
}

pub(crate) fn reject_atomic_push(remote: &mut [Ref], mirror_mode: bool) {
    for reference in remote {
        if reference.peer_ref.is_none() && !mirror_mode {
            continue;
        }
        match reference.status {
            RefStatus::None | RefStatus::Ok | RefStatus::ExpectingReport => {
                reference.status = RefStatus::AtomicPushFailed;
            }
            _ => {}
        }
    }
}

fn shallow_entries(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    hash: HashKind,
) -> Result<Vec<Oid>> {
    let Some(path) = crate::reachable::shallow_path(repository, environment, directory) else {
        return Ok(Vec::new());
    };
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new());
        }
        Err(error) => return Err(Error::io("cannot read", &path, &error)),
    };
    let mut oids = Vec::new();
    for line in text.split_inclusive(|&byte| byte == b'\n') {
        for chunk in line.chunks(1023) {
            let oid = chunk
                .get(..hash.hex_len())
                .and_then(|hex| Oid::from_hex(hash, hex))
                .ok_or_else(|| Error::Fatal(message([&"bad shallow line: " as _, &chunk as _])))?;
            oids.push(oid);
        }
    }
    Ok(oids)
}

fn refspec_raws(refspec: &Refspec) -> Vec<Vec<u8>> {
    refspec
        .items()
        .iter()
        .map(|item| {
            let mut spec = Vec::new();
            if item.negative {
                spec.push(b'^');
            } else if item.force {
                spec.push(b'+');
            }
            if item.matching {
                spec.push(b':');
                return spec;
            }
            if let Some(src) = &item.src {
                spec.extend_from_slice(src);
            }
            if let Some(dst) = &item.dst {
                spec.push(b':');
                spec.extend_from_slice(dst);
            }
            spec
        })
        .collect()
}

fn get_commons_through_negotiation(
    environment: &Environment,
    repository: &Repository,
    url: &[u8],
    remote_refs: &[Ref],
    negotiation_include: &[Vec<u8>],
    negotiation_restrict: &[Vec<u8>],
    err: &mut dyn Write,
) -> Result<Vec<Oid>> {
    let mut arguments: Vec<OsString> = Vec::new();
    let mut count = 0usize;
    if !negotiation_restrict.is_empty() {
        for item in negotiation_restrict {
            let mut argument = b"--negotiation-restrict=".to_vec();
            argument.extend_from_slice(item);
            arguments.push(OsString::from_vec(argument));
        }
        count += negotiation_restrict.len();
    } else {
        for reference in remote_refs {
            if reference.new_oid.is_null() {
                continue;
            }
            let mut argument = b"--negotiation-restrict=".to_vec();
            argument.extend_from_slice(reference.new_oid.to_string().as_bytes());
            arguments.push(OsString::from_vec(argument));
            count += 1;
        }
    }
    for item in negotiation_include {
        let mut argument = b"--negotiation-include=".to_vec();
        argument.extend_from_slice(item);
        arguments.push(OsString::from_vec(argument));
        count += 1;
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut child_environment = environment.clone();
    child_environment.set("GIT_DIR", repository.git_dir.as_os_str());
    let program = crate::transport::git_program(&mut child_environment);
    let mut words = vec![program, OsString::from("fetch"), OsString::from("--negotiate-only")];
    words.append(&mut arguments);
    words.push(OsString::from_vec(url.to_vec()));
    let mut process = ChildProcess::new(&child_environment, words);
    process.stdin = ChildStream::Null;
    process.stdout = ChildStream::Pipe;
    process.stderr = ChildStream::Inherit;
    let notices = Notices::default();
    let mut running = process.start(&notices).map_err(|error| {
        let _ = notices.write_to(&mut std::io::stderr().lock());
        Error::fatal(format!("send-pack: unable to fork off fetch subprocess: {}", errno_text(&error)))
    })?;
    let mut output = Vec::new();
    if let Some(mut stdout) = running.stdout.take() {
        let _ = stdout.read_to_end(&mut output);
    }
    let status = running.finish();
    if status != 0 {
        warning_line(err, b"push negotiation failed; proceeding anyway with push")?;
    }
    let mut commons = Vec::new();
    for line in output.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Some(oid) = Oid::from_hex(repository.format.hash, line) else {
            return Err(Error::fatal("invalid hash"));
        };
        commons.push(oid);
    }
    Ok(commons)
}

fn is_url_local(destination: &[u8]) -> bool {
    match connect::parse_connect_url(destination) {
        Ok(parsed) => matches!(
            parsed.scheme,
            crate::url::UrlScheme::Local | crate::url::UrlScheme::File
        ),
        Err(_) => false,
    }
}

fn receive_program(program: &[u8], destination: &[u8]) -> Result<Vec<u8>> {
    if !is_url_local(destination) {
        return Ok(program.to_vec());
    }
    let trimmed = program.iter().position(|byte| !byte.is_ascii_whitespace()).unwrap_or(program.len());
    let rest = &program[trimmed..];
    let end = rest.iter().position(|byte| byte.is_ascii_whitespace()).unwrap_or(rest.len());
    let word = &rest[..end];
    let base = word.rsplit(|&byte| byte == b'/').next().unwrap_or(word);
    if base == b"git-receive-pack" || base == b"git" {
        let exe = std::env::current_exe()
            .map_err(|error| Error::fatal(format!("cannot locate xgit: {error}")))?;
        let mut command = b"exec ".to_vec();
        crate::quote::shell_if_needed(exe.as_os_str().as_encoded_bytes(), &mut command);
        if base == b"git-receive-pack" {
            command.extend_from_slice(b" receive-pack");
        }
        let mut out = command;
        out.extend_from_slice(&rest[end..]);
        return Ok(out);
    }
    Ok(program.to_vec())
}

fn remote_has_url(remote: &Remote, destination: &[u8]) -> bool {
    remote.url.iter().any(|url| url == destination)
        || remote.pushurl.iter().any(|url| url == destination)
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    destination: &[u8],
    refspec: &mut Refspec,
    args: &Args,
    remote: Option<&Remote>,
    helper_status: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    let flags = MatchFlags { all: args.send_all, mirror: args.send_mirror, ..MatchFlags::default() };
    let result = exchange_refs(
        repository,
        environment,
        directory,
        destination,
        refspec,
        args,
        remote,
        flags,
        None,
        None,
        out,
        err,
    )?;
    if !result.matched {
        return Ok(255);
    }
    if result.empty_remote {
        put(
            err,
            b"No refs in common and none specified; doing nothing.\nPerhaps you should specify a branch.\n",
        )?;
    }
    if helper_status {
        print_helper_status(&result.refs, out)?;
    }
    let mut ret = result.exchange_status | result.finish_status;
    if !helper_status {
        print_push_status(
            destination,
            &result.refs,
            args.verbose,
            false,
            &StatusColors::default(),
            err,
        )?;
    }
    if ret == 0 && !refs_pushed(&result.refs) {
        put(err, b"Everything up-to-date\n")?;
    }
    ret &= 0xff;
    Ok(ret as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_are_only_normal_when_under_refs() {
        assert!(check_ref_normal(b"refs/heads/main"));
        assert!(check_ref_normal(b"refs/tags/v1"));
        assert!(!check_ref_normal(b"HEAD"));
        assert!(!check_ref_normal(b"refs/heads/bad..name"));
        assert!(!check_ref_normal(b"refs/"));
    }
}
