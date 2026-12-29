//! Remotes, branch tracking, configuration and ref maps.
//!
//! Ported from upstream `remote.c`, `refspec.c`, `refs.c` and `branch.c`.


use crate::config::{Pattern, WriteOptions, rename_section, set_multivar};
use crate::environment::Environment;
use crate::error::message;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::refs::{Refs, Target};
use crate::refname::{RefNameOptions, check_refname_format};
use crate::refspec::{self, Refspec, RefspecItem};
use crate::repository::Repository;
use crate::transport::Remote as TransportRemote;
use crate::{Error, Result};

mod config;
pub mod builtin;
pub use config::{BranchInfo, RebaseValue, branch_infos};

/// Upstream `TAG_REFSPEC`.
pub const TAG_REFSPEC: &[u8] = b"refs/tags/*:refs/tags/*";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowRemoteHead {
    Unconfigured,
    Never,
    Create,
    Warn,
    Always,
}

/// A mutable list of refspec items in one direction. The shared `Refspec` reads and matches;
/// this owns the items so callers can append and rewrite them.
#[derive(Clone, Debug)]
pub struct RefList {
    pub hash: HashKind,
    pub items: Vec<RefspecItem>,
    fetch: bool,
}

fn serialize_item(item: &RefspecItem) -> Vec<u8> {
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
}

impl RefList {
    pub fn new(hash: HashKind) -> Self {
        Self { hash, items: Vec::new(), fetch: true }
    }

    pub fn new_push(hash: HashKind) -> Self {
        Self { hash, items: Vec::new(), fetch: false }
    }

    pub fn from_refspec(rs: &Refspec, hash: HashKind) -> Self {
        Self { hash, items: rs.items().to_vec(), fetch: rs.fetch }
    }

    pub fn is_push(&self) -> bool {
        !self.fetch
    }

    /// Each item as written in configuration. Upstream keeps the original text; serializing
    /// the parsed item gives the same text for every refspec that parses.
    pub fn raw_items(&self) -> Vec<Vec<u8>> {
        self.items.iter().map(serialize_item).collect()
    }

    pub fn raw(&self, index: usize) -> Vec<u8> {
        serialize_item(&self.items[index])
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn append(&mut self, spec: &[u8]) -> Result<()> {
        let Some(item) = refspec::parse_refspec(spec, self.hash, self.fetch) else {
            return Err(Error::fatal(message([
                &"invalid refspec '" as _,
                &spec as _,
                &"'" as _,
            ])));
        };
        self.items.push(item);
        Ok(())
    }

    pub fn push_item(&mut self, item: RefspecItem) {
        self.items.push(item);
    }

    pub fn to_refspec(&self) -> Result<Refspec> {
        let mut rs = if self.fetch { Refspec::new_fetch(self.hash) } else { Refspec::new_push(self.hash) };
        for item in &self.items {
            rs.append(&serialize_item(item))?;
        }
        Ok(rs)
    }

    fn as_refspec(&self) -> Result<Refspec> {
        self.to_refspec()
    }

    pub fn apply(&self, name: &[u8]) -> Result<Option<Vec<u8>>> {
        if self.items.is_empty() {
            return Ok(None);
        }
        self.as_refspec()?.apply(name)
    }

    pub fn find_match(&self, query: &mut RefspecItem) -> Result<bool> {
        if self.items.is_empty() {
            return Ok(false);
        }
        self.as_refspec()?.find_match(query)
    }

    pub fn find_all_matches(&self, query: &mut RefspecItem, results: &mut Vec<Vec<u8>>) -> Result<()> {
        if self.items.is_empty() {
            return Ok(());
        }
        self.as_refspec()?.find_all_matches(query, results)
    }

    pub fn ref_prefixes(&self) -> Vec<Vec<u8>> {
        match self.as_refspec() {
            Ok(rs) => rs.ref_prefixes(),
            Err(_) => Vec::new(),
        }
    }

    pub fn negative_matches(&self, name: &[u8]) -> bool {
        self.items.iter().any(|item| {
            if !item.negative {
                return false;
            }
            let src = item.src.as_deref().unwrap_or_default();
            if item.pattern {
                refspec::match_refname_with_pattern(src, name, None).ok().flatten().is_some()
            } else {
                name == src
            }
        })
    }

    /// Upstream `filter_prefetch_refspec`.
    pub fn filter_prefetch(&mut self) {
        let mut at = 0;
        while at < self.items.len() {
            let item = &self.items[at];
            if item.negative {
                at += 1;
                continue;
            }
            let drop = item.dst.is_none()
                || item.src.as_deref().is_some_and(|src| src.starts_with(b"refs/tags/"));
            if drop {
                self.items.remove(at);
                continue;
            }
            let old_dst = item.dst.clone().unwrap_or_default();
            let sub = old_dst.strip_prefix(b"refs/").unwrap_or(&old_dst);
            let mut new_dst = b"refs/prefetch/".to_vec();
            new_dst.extend_from_slice(sub);
            let item = &mut self.items[at];
            item.dst = Some(new_dst);
            item.force = true;
            at += 1;
        }
    }
}

/// One entry of a fetch's ref map. Upstream `struct ref` for fetch.
#[derive(Clone, Debug)]
pub struct FetchRef {
    pub name: Vec<u8>,
    pub old_oid: Oid,
    pub symref: Option<Vec<u8>>,
    pub peer_ref: Option<PeerRef>,
    pub fetch_head_status: FetchHeadStatus,
    pub status: RefStatus,
    pub exact_oid: bool,
}

#[derive(Clone, Debug)]
pub struct PeerRef {
    pub name: Vec<u8>,
    pub old_oid: Oid,
    pub force: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchHeadStatus {
    Merge = -1,
    NotForMerge = 0,
    Ignore = 1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefStatus {
    None,
    RejectShallow,
}

impl FetchRef {
    pub fn advertised(name: Vec<u8>, oid: Oid, symref: Option<Vec<u8>>) -> Self {
        Self {
            name,
            old_oid: oid,
            symref,
            peer_ref: None,
            fetch_head_status: FetchHeadStatus::NotForMerge,
            status: RefStatus::None,
            exact_oid: false,
        }
    }
}

/// Where a remote's settings came from. Upstream `enum { REMOTE_CONFIG, REMOTE_REMOTES,
/// REMOTE_BRANCHES }`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteOrigin {
    Unset,
    Config,
    Remotes,
    Branches,
}

/// A remote's settings. Upstream `struct remote`.
#[derive(Clone, Debug)]
pub struct Remote {
    pub name: Vec<u8>,
    pub url: Vec<Vec<u8>>,
    pub pushurl: Vec<Vec<u8>>,
    pub fetch: RefList,
    pub push: RefList,
    pub uploadpack: Option<Vec<u8>>,
    pub receivepack: Option<Vec<u8>>,
    pub server_options: Vec<Vec<u8>>,
    pub negotiation_restrict: Vec<Vec<u8>>,
    pub negotiation_include: Vec<Vec<u8>>,
    pub http_proxy: Option<Vec<u8>>,
    pub http_proxy_authmethod: Option<Vec<u8>>,
    pub foreign_vcs: Option<Vec<u8>>,
    /// -1 never fetch tags, 0 auto-follow, 1 always auto-follow, 2 always fetch tags.
    pub fetch_tags: i32,
    pub skip_default_update: bool,
    pub mirror: bool,
    pub prune: Option<bool>,
    pub prune_tags: Option<bool>,
    pub follow_remote_head: FollowRemoteHead,
    pub no_warn_branch: Option<Vec<u8>>,
    /// Whether configuration or a legacy file gave this remote settings at all.
    pub configured: bool,
    /// Whether the repository's own configuration or a legacy file defines it.
    pub configured_in_repo: bool,
    pub origin: RemoteOrigin,
}

impl Remote {
    pub fn unset(name: &[u8], hash: HashKind) -> Self {
        Self {
            name: name.to_vec(),
            url: Vec::new(),
            pushurl: Vec::new(),
            fetch: RefList::new(hash),
            push: RefList::new_push(hash),
            uploadpack: None,
            receivepack: None,
            server_options: Vec::new(),
            negotiation_restrict: Vec::new(),
            negotiation_include: Vec::new(),
            http_proxy: None,
            http_proxy_authmethod: None,
            foreign_vcs: None,
            fetch_tags: 0,
            skip_default_update: false,
            mirror: false,
            prune: None,
            prune_tags: None,
            follow_remote_head: FollowRemoteHead::Unconfigured,
            no_warn_branch: None,
            configured: false,
            configured_in_repo: false,
            origin: RemoteOrigin::Unset,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Branch {
    pub name: Vec<u8>,
    pub remote_name: Option<Vec<u8>>,
    pub pushremote_name: Option<Vec<u8>>,
    pub merge: Vec<RefspecItem>,
    pub set_merge: bool,
}

pub struct State {
    pub remotes: Vec<Vec<u8>>,
    pub branches: Vec<Branch>,
    pub current_branch: Option<Vec<u8>>,
    pub pushremote_name: Option<Vec<u8>>,
    configured: Vec<Remote>,
    rewrites: Vec<config::Rewrite>,
    push_rewrites: Vec<config::Rewrite>,
}

impl State {
    pub fn load(
        environment: &Environment,
        repository: &Repository,
        err: &mut dyn std::io::Write,
    ) -> Result<Self> {
        config::load(environment, repository, err)
    }

    /// Every remote the configuration defines, in the order first seen.
    pub fn configured_remotes(&self) -> &[Remote] {
        &self.configured
    }

    fn branch_named(&mut self, name: &[u8]) -> &mut Branch {
        if let Some(at) = self.branches.iter().position(|branch| branch.name == name) {
            return &mut self.branches[at];
        }
        self.branches.push(Branch {
            name: name.to_vec(),
            remote_name: None,
            pushremote_name: None,
            merge: Vec::new(),
            set_merge: false,
        });
        let at = self.branches.len() - 1;
        &mut self.branches[at]
    }

    /// Upstream `remote_get`. `name` `None` picks the current branch's remote.
    pub fn remote_get(
        &mut self,
        environment: &Environment,
        repository: &Repository,
        _hash: HashKind,
        name: Option<&[u8]>,
        err: &mut dyn std::io::Write,
    ) -> Result<Option<Remote>> {
        config::remote_get(self, environment, repository, name, err)
    }

    /// Upstream `pushremote_get` with no name: the branch's pushRemote, then remote.pushDefault,
    /// then the remote for fetching, then the single remote or origin.
    pub fn pushremote_get(
        &mut self,
        environment: &Environment,
        repository: &Repository,
        hash: HashKind,
        name: Option<&[u8]>,
        err: &mut dyn std::io::Write,
    ) -> Result<Option<Remote>> {
        config::pushremote_get(self, environment, repository, hash, name, err)
    }

    /// Upstream `remote_for_branch` for a branch name, or no branch with `None`.
    pub fn remote_for_branch_name(&self, branch_name: Option<&[u8]>) -> Vec<u8> {
        config::remote_for_branch_name(self, branch_name)
    }

    /// Upstream `pushremote_for_branch` for a branch name, or no branch with `None`.
    pub fn pushremote_for_branch_name(&self, branch_name: Option<&[u8]>) -> Vec<u8> {
        config::pushremote_for_branch_name(self, branch_name)
    }

    /// Upstream `branch_get_push`: the tracking ref that a push from `branch` updates, when one
    /// can be resolved.
    pub fn branch_get_push(
        &mut self,
        branch: &Branch,
        environment: &Environment,
        repository: &Repository,
        err: &mut dyn std::io::Write,
    ) -> Result<Option<Vec<u8>>> {
        config::branch_get_push(self, branch, environment, repository, err)
    }

    /// Upstream `branch_get`. `None`, `Some(b"")` or `Some(b"HEAD")` means the current branch.
    #[allow(clippy::too_many_arguments)]
    pub fn branch_get(
        &mut self,
        name: Option<&[u8]>,
        environment: &Environment,
        repository: &Repository,
        refs: &Refs,
        odb: &Odb,
        directory: &std::path::Path,
        hash: HashKind,
        err: &mut dyn std::io::Write,
    ) -> Result<Option<Branch>> {
        let magnitude = match name {
            None | Some(b"") | Some(b"HEAD") => self.current_branch.clone(),
            Some(name) => Some(name.to_vec()),
        };
        let Some(branch_name) = magnitude else { return Ok(None) };
        let mut branch = self
            .branches
            .iter()
            .find(|branch| branch.name == branch_name)
            .cloned()
            .unwrap_or(Branch {
                name: branch_name,
                remote_name: None,
                pushremote_name: None,
                merge: Vec::new(),
                set_merge: false,
            });
        if !branch.set_merge {
            if branch.remote_name.is_none() || branch.merge.is_empty() {
                branch.merge.clear();
            } else {
                branch.set_merge = true;
                let remote_name = branch.remote_name.clone().unwrap_or_default();
                let remote = self.remote_get(environment, repository, hash, Some(&remote_name), err)?;
                for item in &mut branch.merge {
                    let src = item.src.clone().unwrap_or_default();
                    let mut query = RefspecItem::query(Some(src.clone()), None);
                    let tracking = match &remote {
                        Some(remote) => remote.fetch.find_match(&mut query)?,
                        None => false,
                    };
                    if tracking {
                        item.dst = query.dst;
                    } else if remote_name == b"." {
                        let names = ObjectNames::new(repository, environment, directory, refs, odb)
                            .dwim_ref(&src)?;
                        if names.len() == 1 {
                            item.dst = Some(names[0].0.clone());
                        } else {
                            item.dst = Some(src);
                        }
                    }
                }
            }
        }
        Ok(Some(branch))
    }
}

/// Upstream `refname_match`: how well `abbrev` names `full`, higher is better, 0 no match.
pub fn refname_match(abbrev: &[u8], full: &[u8]) -> i32 {
    const RULES: [(&[u8], &[u8]); 6] = [
        (b"", b""),
        (b"refs/", b""),
        (b"refs/tags/", b""),
        (b"refs/heads/", b""),
        (b"refs/remotes/", b""),
        (b"refs/remotes/", b"/HEAD"),
    ];
    for (index, (prefix, suffix)) in RULES.iter().enumerate() {
        if full.len() < prefix.len() + suffix.len()
            || !full.starts_with(prefix)
            || !full.ends_with(suffix)
        {
            continue;
        }
        let middle = &full[prefix.len()..full.len() - suffix.len()];
        if middle == abbrev {
            return (RULES.len() - index) as i32;
        }
    }
    0
}

pub fn find_ref_by_name<'a>(refs: &'a [FetchRef], name: &[u8]) -> Option<&'a FetchRef> {
    refs.iter().find(|reference| reference.name == name)
}

fn find_ref_by_name_abbrev<'a>(refs: &'a [FetchRef], name: &[u8]) -> Option<&'a FetchRef> {
    let mut best: Option<&FetchRef> = None;
    let mut best_score = 0;
    for reference in refs {
        if reference.name.ends_with(b"^{}") {
            continue;
        }
        let score = refname_match(name, &reference.name);
        if score > best_score {
            best = Some(reference);
            best_score = score;
        }
    }
    best
}

fn copy_ref(reference: &FetchRef) -> FetchRef {
    FetchRef {
        name: reference.name.clone(),
        old_oid: reference.old_oid,
        symref: reference.symref.clone(),
        peer_ref: None,
        fetch_head_status: reference.fetch_head_status,
        status: reference.status,
        exact_oid: reference.exact_oid,
    }
}

fn ignore_symref_update(refs: &Refs, name: &[u8]) -> Result<bool> {
    Ok(matches!(refs.read(name)?, Some(Target::Symbolic(_))))
}

fn get_local_ref(name: Option<&[u8]>) -> Option<Vec<u8>> {
    let name = name?;
    if name.is_empty() {
        return None;
    }
    if name.starts_with(b"refs/") {
        return Some(name.to_vec());
    }
    if name.starts_with(b"heads/") || name.starts_with(b"tags/") || name.starts_with(b"remotes/") {
        return Some([b"refs/" as &[u8], name].concat());
    }
    Some([b"refs/heads/" as &[u8], name].concat())
}

fn get_expanded_map(
    remote_refs: &[FetchRef],
    refspec: &RefspecItem,
    refs: &Refs,
    hash: HashKind,
) -> Result<Vec<FetchRef>> {
    let mut out = Vec::new();
    let src = refspec.src.as_deref().unwrap_or_default();
    let dst = refspec.dst.as_deref();
    for reference in remote_refs {
        if reference.name.contains(&b'^') {
            continue;
        }
        let Some(expanded) = refspec::match_refname_with_pattern(src, &reference.name, dst)? else {
            continue;
        };
        if ignore_symref_update(refs, &expanded)? {
            continue;
        }
        let mut copy = copy_ref(reference);
        copy.peer_ref =
            Some(PeerRef { name: expanded, old_oid: Oid::null(hash), force: refspec.force });
        out.push(copy);
    }
    Ok(out)
}

fn valid_peer_name(name: &[u8]) -> bool {
    name.starts_with(b"refs/")
        && check_refname_format(name, RefNameOptions { allow_onelevel: false, refspec_pattern: false })
}

/// Upstream `get_fetch_map`.
#[allow(clippy::too_many_arguments)]
pub fn get_fetch_map(
    remote_refs: &[FetchRef],
    refspec: &RefspecItem,
    out: &mut Vec<FetchRef>,
    missing_ok: bool,
    refs: &Refs,
    hash: HashKind,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    if refspec.negative {
        return Ok(());
    }
    let mut mapped: Vec<FetchRef> = if refspec.pattern {
        get_expanded_map(remote_refs, refspec, refs, hash)?
    } else {
        let src = refspec.src.as_deref().unwrap_or_default();
        let name = if src.is_empty() { b"HEAD".to_vec() } else { src.to_vec() };
        let mut found = if refspec.exact_sha1 {
            let oid = Oid::from_hex(hash, &name).ok_or_else(|| {
                Error::fatal(message([&"invalid object name '" as _, &name as _, &"'" as _]))
            })?;
            let mut entry = FetchRef::advertised(name.clone(), oid, None);
            entry.exact_oid = true;
            Some(entry)
        } else {
            find_ref_by_name_abbrev(remote_refs, &name).map(copy_ref)
        };
        if !missing_ok && found.is_none() {
            return Err(Error::fatal(message([&"couldn't find remote ref " as _, &name as _])));
        }
        if let Some(entry) = found.as_mut()
            && let Some(dst) = get_local_ref(refspec.dst.as_deref())
        {
            entry.peer_ref = Some(PeerRef { name: dst, old_oid: Oid::null(hash), force: refspec.force });
        }
        found.into_iter().collect()
    };
    mapped.retain(|entry| {
        if let Some(peer) = &entry.peer_ref
            && !valid_peer_name(&peer.name)
        {
            let _ = err.write_all(
                &message([
                    &"error: * Ignoring funny ref '" as _,
                    &peer.name as _,
                    &"' locally\n" as _,
                ]),
            );
            return false;
        }
        true
    });
    out.extend(mapped);
    Ok(())
}

/// Upstream `get_remote_ref`.
pub fn get_remote_ref(remote_refs: &[FetchRef], name: &[u8]) -> Option<FetchRef> {
    find_ref_by_name_abbrev(remote_refs, name).map(copy_ref)
}

/// Upstream `ref_remove_duplicates` and `handle_duplicate`.
pub fn ref_remove_duplicates(
    ref_map: Vec<FetchRef>,
    err: &mut dyn std::io::Write,
) -> Result<Vec<FetchRef>> {
    let mut by_peer: std::collections::BTreeMap<Vec<u8>, FetchRef> = std::collections::BTreeMap::new();
    let mut result: Vec<Option<FetchRef>> = Vec::new();
    for reference in ref_map {
        let Some(peer) = reference.peer_ref.clone() else {
            result.push(Some(reference));
            continue;
        };
        let key = peer.name.clone();
        match by_peer.get(&key) {
            Some(existing) => {
                if existing.name != reference.name {
                    if existing.fetch_head_status != FetchHeadStatus::Ignore
                        && reference.fetch_head_status != FetchHeadStatus::Ignore
                    {
                        return Err(Error::fatal(message([
                            &"Cannot fetch both " as _,
                            &existing.name as _,
                            &" and " as _,
                            &reference.name as _,
                            &" to " as _,
                            &peer.name as _,
                        ])));
                    } else if existing.fetch_head_status != FetchHeadStatus::Ignore
                        && reference.fetch_head_status == FetchHeadStatus::Ignore
                    {
                        let _ = err.write_all(
                            &message([
                                &"warning: " as _,
                                &peer.name as _,
                                &" usually tracks " as _,
                                &reference.name as _,
                                &", not " as _,
                                &existing.name as _,
                                &"\n" as _,
                            ]),
                        );
                    } else if existing.fetch_head_status == FetchHeadStatus::Ignore
                        && reference.fetch_head_status == FetchHeadStatus::Ignore
                    {
                        return Err(Error::fatal(message([
                            &peer.name as _,
                            &" tracks both " as _,
                            &existing.name as _,
                            &" and " as _,
                            &reference.name as _,
                        ])));
                    } else {
                        return Err(Error::fatal("BUG: Internal error"));
                    }
                }
            }
            None => {
                by_peer.insert(key, reference.clone());
                result.push(Some(reference));
            }
        }
    }
    Ok(result.into_iter().flatten().collect())
}

/// Upstream `get_stale_heads`.
pub fn get_stale_heads(rs: &RefList, fetch_map: &[FetchRef], refs: &Refs) -> Result<Vec<FetchRef>> {
    let remote_names: Vec<Vec<u8>> = fetch_map.iter().map(|reference| reference.name.clone()).collect();
    let mut stale = Vec::new();
    for reference in refs.list(b"refs/")? {
        let mut query = RefspecItem::query(None, Some(reference.name.clone()));
        let mut matches = Vec::new();
        rs.find_all_matches(&mut query, &mut matches)?;
        if matches.is_empty() || reference.is_symbolic {
            continue;
        }
        if matches.iter().any(|name| remote_names.contains(name)) {
            continue;
        }
        stale.push(FetchRef::advertised(reference.name.clone(), reference.oid, None));
    }
    Ok(stale)
}

/// Upstream `guess_remote_head` with `REMOTE_GUESS_HEAD_ALL`, as `set_head` calls it.
pub fn guess_remote_head_all(head: Option<&FetchRef>, refs: &[FetchRef]) -> Vec<FetchRef> {
    let Some(head) = head else { return Vec::new() };
    if let Some(target) = &head.symref {
        return find_ref_by_name(refs, target).map(copy_ref).into_iter().collect();
    }
    let mut out = Vec::new();
    for reference in refs {
        if reference.name != head.name
            && reference.name.starts_with(b"refs/heads/")
            && reference.old_oid == head.old_oid
        {
            out.push(copy_ref(reference));
        }
    }
    out
}

fn config_file(repository: &Repository) -> std::path::PathBuf {
    repository.common_dir.join("config")
}

pub(crate) fn config_apply(
    environment: &Environment,
    repository: &Repository,
    key: &[u8],
    value: Option<&[u8]>,
    pattern: Pattern<'_>,
    replace_all: bool,
) -> Result<()> {
    let options = WriteOptions::new(environment, &repository.config)?;
    let notices = crate::odb::Notices::default();
    let change = crate::config::Change { key, value, pattern, comment: None, replace_all };
    set_multivar(
        &config_file(repository),
        std::path::Path::new("config"),
        &change,
        options,
        &notices,
    )
}

pub(crate) fn set_config(
    environment: &Environment,
    repository: &Repository,
    key: &[u8],
    value: Option<&[u8]>,
    pattern: Pattern<'_>,
) -> Result<()> {
    config_apply(environment, repository, key, value, pattern, false)
}

pub(crate) fn config_rename_section(
    environment: &Environment,
    repository: &Repository,
    old: &[u8],
    new: Option<&[u8]>,
) -> Result<usize> {
    let options = WriteOptions::new(environment, &repository.config)?;
    let notices = crate::odb::Notices::default();
    rename_section(
        &config_file(repository),
        std::path::Path::new("config"),
        old,
        new,
        options,
        &notices,
    )
}

/// Upstream `push_url_of_remote`.
pub fn push_url_of_remote(remote: &Remote) -> &[Vec<u8>] {
    if remote.pushurl.is_empty() { &remote.url } else { &remote.pushurl }
}

/// Upstream `repo_remote_for_push_tracking`: the configured remote an unconfigured URL remote
/// pushes to, when the URL names exactly one configured remote's push URL.
pub fn remote_for_push_tracking<'a>(remote: &'a Remote, configured: &'a [Remote]) -> &'a Remote {
    if remote.origin != RemoteOrigin::Unset {
        return remote;
    }
    let push_urls = push_url_of_remote(remote);
    if push_urls.len() != 1 {
        return remote;
    }
    let check_url = &push_urls[0];
    let mut first: Option<&Remote> = None;
    for candidate in configured {
        if candidate.name == remote.name
            || candidate.origin == RemoteOrigin::Unset
            || !push_url_of_remote(candidate).iter().any(|url| url == check_url)
        {
            continue;
        }
        if first.is_some() {
            return remote;
        }
        first = Some(candidate);
    }
    first.unwrap_or(remote)
}

/// Upstream `remote_is_configured`.
pub fn remote_is_configured(remote: Option<&Remote>, in_repo: bool) -> bool {
    match remote {
        None => false,
        Some(remote) => if in_repo { remote.configured_in_repo } else { remote.origin != RemoteOrigin::Unset },
    }
}

/// Upstream `valid_remote_name`.
pub fn valid_remote_name(name: &[u8], hash: HashKind) -> bool {
    let refspec = [&b"refs/heads/test:refs/remotes/"[..], name, b"/test"].concat();
    refspec::valid_fetch_refspec(&refspec, hash)
}

/// Upstream `remote_find_tracking`.
pub fn find_tracking(remote: &Remote, query: &mut RefspecItem) -> Result<bool> {
    remote.fetch.find_match(query)
}

/// The transport settings of a configured remote.
pub fn transport_of(remote: &Remote) -> Result<TransportRemote> {
    Ok(TransportRemote {
        name: remote.name.clone(),
        url: remote.url.clone(),
        pushurl: remote.pushurl.clone(),
        uploadpack: remote.uploadpack.clone(),
        server_options: remote.server_options.clone(),
        fetch: remote.fetch.to_refspec()?,
        push: remote.push.to_refspec()?,
        foreign_vcs: remote.foreign_vcs.clone(),
    })
}

fn should_setup_rebase(repository: &Repository, origin: Option<&[u8]>) -> Result<bool> {
    let value = repository.config.string("branch.autosetuprebase")?;
    Ok(match value {
        None | Some(b"never") => false,
        Some(b"local") => origin.is_none(),
        Some(b"remote") => origin.is_some(),
        Some(b"always") => true,
        Some(other) => {
            return Err(Error::fatal(message([
                &"invalid value for 'branch.autosetuprebase': '" as _,
                &other as _,
                &"'" as _,
            ])));
        }
    })
}

/// Upstream `install_branch_config` with a single remote ref and no verbose output.
pub fn install_branch_config(
    environment: &Environment,
    repository: &Repository,
    local: &[u8],
    origin: Option<&[u8]>,
    remote_ref: &[u8],
) -> Result<()> {
    let rebasing = should_setup_rebase(repository, origin)?;
    let key = |suffix: &str| {
        let mut key = b"branch.".to_vec();
        key.extend_from_slice(local);
        key.push(b'.');
        key.extend_from_slice(suffix.as_bytes());
        key
    };
    let remote_key = key("remote");
    let origin_value = origin.unwrap_or(b".");
    set_config(environment, repository, &remote_key, Some(origin_value), Pattern::Any)?;
    let merge_key = key("merge");
    let _ = set_config(environment, repository, &merge_key, None, Pattern::Any);
    set_config(environment, repository, &merge_key, Some(remote_ref), Pattern::Never)?;
    if rebasing {
        let rebase_key = key("rebase");
        set_config(environment, repository, &rebase_key, Some(b"true"), Pattern::Any)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured(name: &[u8], url: &[u8], pushurl: Option<&[u8]>) -> Remote {
        let mut remote = Remote::unset(name, HashKind::Sha1);
        remote.origin = RemoteOrigin::Config;
        remote.url.push(url.to_vec());
        if let Some(pushurl) = pushurl {
            remote.pushurl.push(pushurl.to_vec());
        }
        remote
    }

    fn anonymous(name: &[u8], url: &[u8], pushurl: Option<&[u8]>) -> Remote {
        let mut remote = Remote::unset(name, HashKind::Sha1);
        remote.url.push(url.to_vec());
        if let Some(pushurl) = pushurl {
            remote.pushurl.push(pushurl.to_vec());
        }
        remote
    }

    #[test]
    fn url_push_tracking_uses_the_one_configured_remote_with_that_push_url() {
        let origin = configured(b"origin", b"../fork.git", Some(b"file:///fork.git"));
        let upstream = configured(b"upstream", b"../one", None);
        let candidate = anonymous(b"file:///fork.git", b"file:///fork.git", None);
        assert_eq!(
            remote_for_push_tracking(&candidate, &[upstream.clone(), origin.clone()]).name,
            b"origin"
        );

        let replaced = configured(b"other", b"file:///fork.git", None);
        assert_eq!(remote_for_push_tracking(&replaced, &[upstream.clone(), origin.clone()]).name, b"other");

        let duplicate = configured(b"duplicate", b"file:///fork.git", None);
        assert_eq!(
            remote_for_push_tracking(&candidate, &[origin.clone(), duplicate]).name,
            b"file:///fork.git"
        );

        let unmatched = anonymous(b"file:///else.git", b"file:///else.git", None);
        assert_eq!(
            remote_for_push_tracking(&unmatched, &[upstream, origin]).name,
            b"file:///else.git"
        );
    }

    #[test]
    fn push_instead_of_alias_is_the_push_url_that_matches() {
        let origin = configured(b"origin", b"file:///fork.git", None);
        let alias = anonymous(b"fork:", b"fork:", Some(b"file:///fork.git"));
        assert_eq!(remote_for_push_tracking(&alias, std::slice::from_ref(&origin)).name, b"origin");
    }
}
