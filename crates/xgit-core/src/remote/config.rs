//! Reading remote, branch and URL-rewrite configuration. Upstream `remote.c`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;

use super::{Branch, FollowRemoteHead, Remote, RemoteOrigin, State};
use crate::config::{Config, Scope, parse_bool, split_key};
use crate::environment::Environment;
use crate::error::message;
use crate::refs::{Refs, Target};
use crate::refname;
use crate::refspec::RefspecItem;
use crate::repository::Repository;
use crate::{BREAKING_CHANGES, Error, Result};

#[derive(Clone, Debug)]
pub(super) struct Rewrite {
    pub base: Vec<u8>,
    pub instead_of: Vec<Vec<u8>>,
}

fn rewrite_named<'a>(rewrites: &'a mut Vec<Rewrite>, base: &[u8]) -> &'a mut Rewrite {
    if let Some(at) = rewrites.iter().position(|rewrite| rewrite.base == base) {
        return &mut rewrites[at];
    }
    rewrites.push(Rewrite { base: base.to_vec(), instead_of: Vec::new() });
    let at = rewrites.len() - 1;
    &mut rewrites[at]
}

fn alias_url(url: &[u8], rewrites: &[Rewrite]) -> Option<Vec<u8>> {
    let mut longest: Option<(&Rewrite, &[u8])> = None;
    for rewrite in rewrites {
        for instead_of in &rewrite.instead_of {
            if url.starts_with(instead_of)
                && longest.is_none_or(|(_, best)| best.len() < instead_of.len())
            {
                longest = Some((rewrite, instead_of));
            }
        }
    }
    let (rewrite, instead_of) = longest?;
    let mut result = rewrite.base.clone();
    result.extend_from_slice(&url[instead_of.len()..]);
    Some(result)
}

fn add_url(remote: &mut Remote, url: &[u8]) {
    if url.is_empty() {
        remote.url.clear();
    } else {
        remote.url.push(url.to_vec());
    }
}

fn add_pushurl(remote: &mut Remote, url: &[u8]) {
    if url.is_empty() {
        remote.pushurl.clear();
    } else {
        remote.pushurl.push(url.to_vec());
    }
}

fn add_url_alias(remote: &mut Remote, url: &[u8], rewrites: &[Rewrite], push_rewrites: &[Rewrite]) {
    let alias = alias_url(url, rewrites);
    add_url(remote, alias.as_deref().unwrap_or(url));
    if let Some(push) = alias_url(url, push_rewrites) {
        add_pushurl(remote, &push);
    }
}

fn warning(err: &mut dyn Write, text: &[u8]) {
    let _ = err.write_all(b"warning: ");
    let _ = err.write_all(text);
    let _ = err.write_all(b"\n");
}

fn error_line(err: &mut dyn Write, text: &[u8]) {
    let _ = err.write_all(b"error: ");
    let _ = err.write_all(text);
    let _ = err.write_all(b"\n");
}

fn missing_value(err: &mut dyn Write, key: &[u8]) {
    error_line(err, &message([&"missing value for '" as _, &key as _, &"'" as _]));
}

fn trim_start_ascii(text: &[u8]) -> &[u8] {
    let start = text.iter().position(|byte| !crate::ctype::is_space(*byte)).unwrap_or(text.len());
    &text[start..]
}

fn trim_end_ascii(text: &[u8]) -> &[u8] {
    let end = text.iter().rposition(|byte| !crate::ctype::is_space(*byte)).map_or(0, |at| at + 1);
    &text[..end]
}

pub(super) fn load(
    _environment: &Environment,
    repository: &Repository,
    err: &mut dyn Write,
) -> Result<State> {
    let refs = Refs::open(repository)?;
    let current_branch = match refs.read(b"HEAD")? {
        Some(Target::Symbolic(target)) => target.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec),
        _ => None,
    };
    let hash = repository.format.hash;
    let mut state = State {
        remotes: Vec::new(),
        branches: Vec::new(),
        current_branch,
        pushremote_name: None,
        configured: Vec::new(),
        rewrites: Vec::new(),
        push_rewrites: Vec::new(),
    };
    for entry in repository.config.entries() {
        let key = entry.key.as_slice();
        if let Some((Some(name), sub)) = split_key(key, "branch") {
            if name.is_empty() {
                return Err(Error::fatal(message([
                    &"bad config variable '" as _,
                    &key as _,
                    &"'" as _,
                ])));
            }
            let branch = state.branch_named(name);
            if sub == b"remote" {
                branch.remote_name = Some(entry.string()?.to_vec());
            } else if sub == b"pushremote" {
                branch.pushremote_name = Some(entry.string()?.to_vec());
            } else if sub == b"merge" {
                let value = entry.string()?.to_vec();
                branch.merge.push(RefspecItem { src: Some(value), ..RefspecItem::default() });
            }
            continue;
        }
        if let Some((Some(base), sub)) = split_key(key, "url") {
            if base.is_empty() {
                continue;
            }
            if sub == b"insteadof" || sub == b"pushinsteadof" {
                let Some(value) = entry.value.as_deref() else {
                    missing_value(err, key);
                    continue;
                };
                let rewrites = if sub == b"insteadof" { &mut state.rewrites } else { &mut state.push_rewrites };
                rewrite_named(rewrites, base).instead_of.push(value.to_vec());
            }
            continue;
        }
        let Some((name, sub)) = split_key(key, "remote") else { continue };
        let Some(name) = name else {
            if sub == b"pushdefault" {
                state.pushremote_name = Some(entry.string()?.to_vec());
            }
            continue;
        };
        if name.is_empty() {
            continue;
        }
        if name.first() == Some(&b'/') {
            warning(
                err,
                &message([&"config remote shorthand cannot begin with '/': " as _, &name as _]),
            );
            continue;
        }
        let at = match state.configured.iter().position(|remote| remote.name == name) {
            Some(at) => at,
            None => {
                state.configured.push(Remote::unset(name, hash));
                state.remotes.push(name.to_vec());
                state.configured.len() - 1
            }
        };
        let remote = &mut state.configured[at];
        remote.origin = RemoteOrigin::Config;
        if matches!(entry.scope, Scope::Local | Scope::Worktree) {
            remote.configured_in_repo = true;
        }
        match sub {
            b"mirror" => remote.mirror = entry.flag()?,
            b"skipdefaultupdate" | b"skipfetchall" => remote.skip_default_update = entry.flag()?,
            b"prune" => remote.prune = Some(entry.flag()?),
            b"prunetags" => remote.prune_tags = Some(entry.flag()?),
            b"url" => {
                let Some(value) = entry.value.as_deref() else {
                    missing_value(err, key);
                    continue;
                };
                add_url(remote, value);
            }
            b"pushurl" => {
                let Some(value) = entry.value.as_deref() else {
                    missing_value(err, key);
                    continue;
                };
                add_pushurl(remote, value);
            }
            b"push" => {
                let Some(value) = entry.value.as_deref() else {
                    missing_value(err, key);
                    continue;
                };
                remote.push.append(value)?;
            }
            b"fetch" => {
                let Some(value) = entry.value.as_deref() else {
                    missing_value(err, key);
                    continue;
                };
                remote.fetch.append(value)?;
            }
            b"receivepack" => {
                let Some(value) = entry.value.as_deref() else {
                    missing_value(err, key);
                    continue;
                };
                if remote.receivepack.is_none() {
                    remote.receivepack = Some(value.to_vec());
                } else {
                    error_line(err, b"more than one receivepack given, using the first");
                }
            }
            b"uploadpack" => {
                let Some(value) = entry.value.as_deref() else {
                    missing_value(err, key);
                    continue;
                };
                if remote.uploadpack.is_none() {
                    remote.uploadpack = Some(value.to_vec());
                } else {
                    error_line(err, b"more than one uploadpack given, using the first");
                }
            }
            b"tagopt" => {
                let Some(value) = entry.value.as_deref() else {
                    warning(err, &message([&"missing value for '" as _, &key as _, &"'" as _]));
                    continue;
                };
                if value == b"--no-tags" {
                    remote.fetch_tags = -1;
                } else if value == b"--tags" {
                    remote.fetch_tags = 2;
                }
            }
            b"proxy" => remote.http_proxy = entry.value.clone(),
            b"proxyauthmethod" => remote.http_proxy_authmethod = entry.value.clone(),
            b"vcs" => remote.foreign_vcs = entry.value.clone(),
            b"serveroption" => parse_transport_option(remote, entry.value.as_deref(), key, &TransportOption::Server, err)?,
            b"negotiationrestrict" => {
                parse_transport_option(remote, entry.value.as_deref(), key, &TransportOption::Restrict, err)?
            }
            b"negotiationinclude" => {
                parse_transport_option(remote, entry.value.as_deref(), key, &TransportOption::Include, err)?
            }
            b"followremotehead" => {
                let Some(value) = entry.value.as_deref() else {
                    warning(err, b"unrecognized followRemoteHEAD value '' ignored");
                    continue;
                };
                if value == b"never" {
                    remote.follow_remote_head = FollowRemoteHead::Never;
                } else if value == b"create" {
                    remote.follow_remote_head = FollowRemoteHead::Create;
                } else if value == b"warn" {
                    remote.follow_remote_head = FollowRemoteHead::Warn;
                    remote.no_warn_branch = None;
                } else if let Some(branch) = value.strip_prefix(b"warn-if-not-") {
                    remote.follow_remote_head = FollowRemoteHead::Warn;
                    remote.no_warn_branch = Some(branch.to_vec());
                } else if value == b"always" {
                    remote.follow_remote_head = FollowRemoteHead::Always;
                } else {
                    warning(
                        err,
                        &message([
                            &"unrecognized followRemoteHEAD value '" as _,
                            &value as _,
                            &"' ignored" as _,
                        ]),
                    );
                }
            }
            _ => {}
        }
    }
    alias_all_urls(&mut state);
    Ok(state)
}

enum TransportOption {
    Server,
    Restrict,
    Include,
}

fn parse_transport_option(
    remote: &mut Remote,
    value: Option<&[u8]>,
    key: &[u8],
    which: &TransportOption,
    err: &mut dyn Write,
) -> Result<()> {
    let Some(value) = value else {
        missing_value(err, key);
        return Ok(());
    };
    let list = match which {
        TransportOption::Server => &mut remote.server_options,
        TransportOption::Restrict => &mut remote.negotiation_restrict,
        TransportOption::Include => &mut remote.negotiation_include,
    };
    if value.is_empty() {
        list.clear();
    } else {
        list.push(value.to_vec());
    }
    Ok(())
}

fn alias_all_urls(state: &mut State) {
    let rewrites = &state.rewrites;
    let push_rewrites = &state.push_rewrites;
    for remote in &mut state.configured {
        for index in 0..remote.pushurl.len() {
            if let Some(alias) = alias_url(&remote.pushurl[index], rewrites) {
                remote.pushurl[index] = alias;
            }
        }
        let add_pushurl_aliases = remote.pushurl.is_empty();
        for index in 0..remote.url.len() {
            if add_pushurl_aliases {
                let url = remote.url[index].clone();
                if let Some(alias) = alias_url(&url, push_rewrites) {
                    add_pushurl(remote, &alias);
                }
            }
            if let Some(alias) = alias_url(&remote.url[index], rewrites) {
                remote.url[index] = alias;
            }
        }
    }
}

fn valid_remote_nick(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/')
}

fn warn_deprecated_remote_type(err: &mut dyn Write, kind: &str, name: &[u8]) {
    warning(
        err,
        &message([
            &format!("reading remote from \"{kind}/") as _,
            &name as _,
            &format!("\", which is nominated for removal.\n\nIf you still use the \"{kind}/\" directory it is recommended to\nmigrate to config-based remotes:\n\n\tgit remote rename ") as _,
            &name as _,
            &" " as _,
            &name as _,
            &"\n\nIf you cannot, please let us know why you still need to use it by\nsending an e-mail to <git@vger.kernel.org>." as _,
        ]),
    );
}

fn read_remotes_file(
    repository: &Repository,
    remote: &mut Remote,
    rewrites: &[Rewrite],
    push_rewrites: &[Rewrite],
    err: &mut dyn Write,
) -> Result<()> {
    let path = repository.git_dir.join("remotes").join(OsStr::from_bytes(&remote.name));
    let Ok(content) = std::fs::read(&path) else { return Ok(()) };
    warn_deprecated_remote_type(err, "remotes", &remote.name);
    remote.configured_in_repo = true;
    remote.origin = RemoteOrigin::Remotes;
    for line in content.split(|&byte| byte == b'\n') {
        let line = trim_end_ascii(line);
        if let Some(rest) = line.strip_prefix(b"URL:") {
            add_url_alias(remote, trim_start_ascii(rest), rewrites, push_rewrites);
        } else if let Some(rest) = line.strip_prefix(b"Push:") {
            remote.push.append(trim_start_ascii(rest))?;
        } else if let Some(rest) = line.strip_prefix(b"Pull:") {
            remote.fetch.append(trim_start_ascii(rest))?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn read_branches_file(
    environment: &Environment,
    config: &Config,
    repository: &Repository,
    remote: &mut Remote,
    rewrites: &[Rewrite],
    push_rewrites: &[Rewrite],
    err: &mut dyn Write,
) -> Result<()> {
    let path = repository.git_dir.join("branches").join(OsStr::from_bytes(&remote.name));
    let Ok(content) = std::fs::read(&path) else { return Ok(()) };
    warn_deprecated_remote_type(err, "branches", &remote.name);
    let first = content.split(|&byte| byte == b'\n').next().unwrap_or_default();
    let first = trim_end_ascii(trim_start_ascii(first));
    if first.is_empty() {
        return Ok(());
    }
    remote.configured_in_repo = true;
    remote.origin = RemoteOrigin::Branches;
    let (url, branch) = match first.iter().position(|&byte| byte == b'#') {
        Some(at) => (first[..at].to_vec(), first[at + 1..].to_vec()),
        None => (first.to_vec(), refname::default_branch(environment, config)?),
    };
    add_url_alias(remote, &url, rewrites, push_rewrites);
    let fetch_spec = [&b"refs/heads/"[..], &branch, b":refs/heads/", &remote.name].concat();
    remote.fetch.append(&fetch_spec)?;
    let push_spec = [&b"HEAD:refs/heads/"[..], &branch].concat();
    remote.push.append(&push_spec)?;
    remote.fetch_tags = 1;
    Ok(())
}

fn validate_remote_url(config: &Config, remote: &Remote, err: &mut dyn Write) -> Result<()> {
    let Some(mode) = config.string("transfer.credentialsinurl")? else { return Ok(()) };
    let warn = if mode == b"warn" {
        true
    } else if mode == b"die" {
        false
    } else if mode == b"allow" {
        return Ok(());
    } else {
        return Err(Error::fatal(message([
            &"unrecognized value transfer.credentialsInUrl: '" as _,
            &mode as _,
            &"'" as _,
        ])));
    };
    for url in &remote.url {
        let Ok(info) = crate::url::url_normalize(url) else { continue };
        if info.passwd_off == 0 {
            continue;
        }
        let mut redacted = info.url[..info.passwd_off].to_vec();
        redacted.extend_from_slice(b"<redacted>");
        redacted.extend_from_slice(&info.url[info.passwd_off + info.passwd_len..]);
        let text = message([&"URL '" as _, &redacted as _, &"' uses plaintext credentials" as _]);
        if warn {
            warning(err, &text);
        } else {
            return Err(Error::Fatal(text));
        }
    }
    Ok(())
}

fn branch_remote_for<'a>(state: &'a State, branch_name: &[u8]) -> Option<&'a [u8]> {
    state
        .branches
        .iter()
        .find(|candidate| candidate.name == branch_name)
        .and_then(|candidate| candidate.remote_name.as_deref())
}

fn branch_pushremote_for<'a>(state: &'a State, branch_name: &[u8]) -> Option<&'a [u8]> {
    state
        .branches
        .iter()
        .find(|candidate| candidate.name == branch_name)
        .and_then(|candidate| candidate.pushremote_name.as_deref())
}

pub(super) fn remote_for_branch_name(state: &State, branch_name: Option<&[u8]>) -> Vec<u8> {
    if let Some(name) = branch_name.and_then(|name| branch_remote_for(state, name)) {
        return name.to_vec();
    }
    if state.configured.len() == 1 {
        return state.configured[0].name.clone();
    }
    b"origin".to_vec()
}

pub(super) fn pushremote_for_branch_name(state: &State, branch_name: Option<&[u8]>) -> Vec<u8> {
    if let Some(name) = branch_name.and_then(|name| branch_pushremote_for(state, name)) {
        return name.to_vec();
    }
    if let Some(name) = &state.pushremote_name {
        return name.clone();
    }
    remote_for_branch_name(state, branch_name)
}

pub(super) fn remote_get(
    state: &State,
    environment: &Environment,
    repository: &Repository,
    name: Option<&[u8]>,
    err: &mut dyn Write,
) -> Result<Option<Remote>> {
    let hash = repository.format.hash;
    let (chosen, name_given) = match name {
        Some(name) => (name.to_vec(), true),
        None => {
            let branch = state.current_branch.as_deref();
            let explicit = branch.and_then(|name| branch_remote_for(state, name)).is_some();
            (remote_for_branch_name(state, branch), explicit)
        }
    };
    load_remote(state, environment, repository, hash, chosen, name_given, err)
}

pub(super) fn pushremote_get(
    state: &State,
    environment: &Environment,
    repository: &Repository,
    _hash: crate::oid::HashKind,
    name: Option<&[u8]>,
    err: &mut dyn Write,
) -> Result<Option<Remote>> {
    let hash = repository.format.hash;
    let (chosen, name_given) = match name {
        Some(name) => (name.to_vec(), true),
        None => {
            let branch = state.current_branch.as_deref();
            let explicit = branch.and_then(|name| branch_pushremote_for(state, name)).is_some()
                || state.pushremote_name.is_some()
                || branch.and_then(|name| branch_remote_for(state, name)).is_some();
            (pushremote_for_branch_name(state, branch), explicit)
        }
    };
    load_remote(state, environment, repository, hash, chosen, name_given, err)
}

fn load_remote(
    state: &State,
    environment: &Environment,
    repository: &Repository,
    hash: crate::oid::HashKind,
    chosen: Vec<u8>,
    name_given: bool,
    err: &mut dyn Write,
) -> Result<Option<Remote>> {
    let mut remote = match state.configured.iter().find(|remote| remote.name == chosen) {
        Some(remote) => remote.clone(),
        None => Remote::unset(&chosen, hash),
    };
    if !BREAKING_CHANGES && valid_remote_nick(&chosen) {
        if remote.url.is_empty() {
            read_remotes_file(repository, &mut remote, &state.rewrites, &state.push_rewrites, err)?;
        }
        if remote.url.is_empty() {
            read_branches_file(
                environment,
                &repository.config,
                repository,
                &mut remote,
                &state.rewrites,
                &state.push_rewrites,
                err,
            )?;
        }
    }
    if name_given && remote.url.is_empty() {
        add_url_alias(&mut remote, &chosen, &state.rewrites, &state.push_rewrites);
    }
    if remote.url.is_empty() {
        return Ok(None);
    }
    remote.configured = remote.origin != RemoteOrigin::Unset;
    validate_remote_url(&repository.config, &remote, err)?;
    Ok(Some(remote))
}

fn tracking_for_push_dest(state: &State, remote: &Remote, refname: &[u8]) -> Result<Option<Vec<u8>>> {
    let remote = super::remote_for_push_tracking(remote, &state.configured);
    remote.fetch.apply(refname)
}

/// Upstream `branch_get_push`: the tracking ref that a push from `branch` updates.
pub(super) fn branch_get_push(
    state: &mut State,
    branch: &Branch,
    environment: &Environment,
    repository: &Repository,
    err: &mut dyn Write,
) -> Result<Option<Vec<u8>>> {
    let (remote_name, name_given) = if let Some(name) = branch.pushremote_name.as_ref() {
        (name.clone(), true)
    } else if let Some(name) = state.pushremote_name.as_ref() {
        (name.clone(), true)
    } else if let Some(name) = branch.remote_name.as_ref() {
        (name.clone(), true)
    } else if state.configured.len() == 1 {
        (state.configured[0].name.clone(), false)
    } else {
        (b"origin".to_vec(), false)
    };
    let hash = repository.format.hash;
    let Some(remote) = load_remote(state, environment, repository, hash, remote_name, name_given, err)? else {
        return Ok(None);
    };
    let refname = [b"refs/heads/".as_slice(), &branch.name].concat();
    if !remote.push.is_empty() {
        let Some(dst) = remote.push.apply(&refname)? else { return Ok(None) };
        return tracking_for_push_dest(state, &remote, &dst);
    }
    if remote.mirror {
        return tracking_for_push_dest(state, &remote, &refname);
    }
    let mode = repository.config.string("push.default")?.unwrap_or(b"simple");
    match mode {
        b"nothing" => Ok(None),
        b"matching" | b"current" => tracking_for_push_dest(state, &remote, &refname),
        b"upstream" | b"tracking" => Ok(branch.merge.first().and_then(|item| item.dst.clone())),
        _ => {
            let mut up = None;
            if remote.name == state.remote_for_branch_name(Some(&branch.name)) {
                let Some(found) = branch.merge.first().and_then(|item| item.dst.clone()) else {
                    return Ok(None);
                };
                up = Some(found);
            }
            let Some(current) = tracking_for_push_dest(state, &remote, &refname)? else {
                return Ok(None);
            };
            if let Some(up) = up
                && current != up
            {
                return Ok(None);
            }
            Ok(Some(current))
        }
    }
}

/// How `branch.<name>.rebase` reads. Upstream `enum rebase_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebaseValue {
    Invalid,
    False,
    True,
    Merges,
    Interactive,
}

impl RebaseValue {
    pub fn at_least_true(self) -> bool {
        matches!(self, Self::True | Self::Merges | Self::Interactive)
    }
}

/// One branch as `git remote show` reads its configuration.
#[derive(Clone, Debug)]
pub struct BranchInfo {
    pub name: Vec<u8>,
    pub remote_name: Option<Vec<u8>>,
    pub push_remote_name: Option<Vec<u8>>,
    pub merge: Vec<Vec<u8>>,
    pub rebase: RebaseValue,
}

fn parse_rebase(value: &[u8], err: &mut dyn Write) -> RebaseValue {
    if let Some(flag) = parse_bool(value) {
        return if flag { RebaseValue::True } else { RebaseValue::False };
    }
    match value {
        b"merges" | b"m" => RebaseValue::Merges,
        b"interactive" | b"i" => RebaseValue::Interactive,
        b"preserve" | b"p" => {
            error_line(err, &message([&value as _, &": 'preserve' superseded by 'merges'" as _]));
            RebaseValue::Invalid
        }
        _ => RebaseValue::Invalid,
    }
}

/// Upstream `read_branches` with `config_read_branches`, names sorted.
pub fn branch_infos(config: &Config, err: &mut dyn Write) -> Result<Vec<BranchInfo>> {
    let mut branches: BTreeMap<Vec<u8>, BranchInfo> = BTreeMap::new();
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"branch.") else { continue };
        let (name, kind) = if let Some(name) = rest.strip_suffix(b".remote") {
            (name, 0u8)
        } else if let Some(name) = rest.strip_suffix(b".merge") {
            (name, 1u8)
        } else if let Some(name) = rest.strip_suffix(b".rebase") {
            (name, 2u8)
        } else if let Some(name) = rest.strip_suffix(b".pushremote") {
            (name, 3u8)
        } else {
            continue;
        };
        let value = entry.value.as_deref().unwrap_or_default();
        let info = branches.entry(name.to_vec()).or_insert_with(|| BranchInfo {
            name: name.to_vec(),
            remote_name: None,
            push_remote_name: None,
            merge: Vec::new(),
            rebase: RebaseValue::False,
        });
        match kind {
            0 => {
                if info.remote_name.is_some() {
                    warning(err, &message([&"more than one " as _, &entry.key as _]));
                }
                info.remote_name = Some(value.to_vec());
            }
            1 => {
                for token in value.split(|&byte| byte == b' ') {
                    let token = token.strip_prefix(b"refs/heads/").unwrap_or(token);
                    info.merge.push(token.to_vec());
                }
            }
            2 => {
                info.rebase = parse_rebase(value, err);
                if info.rebase == RebaseValue::Invalid {
                    warning(
                        err,
                        &message([
                            &"unhandled branch." as _,
                            &name as _,
                            &".rebase=" as _,
                            &value as _,
                            &"; assuming 'true'" as _,
                        ]),
                    );
                }
            }
            _ => {
                if info.push_remote_name.is_some() {
                    warning(err, &message([&"more than one " as _]));
                }
                info.push_remote_name = Some(value.to_vec());
            }
        }
    }
    Ok(branches.into_values().collect())
}
