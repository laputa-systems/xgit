//! The behavior behind `git remote`. Upstream `builtin/remote.c`.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use super::{
    BranchInfo, FetchRef, Remote, RebaseValue, RemoteOrigin, State, branch_infos,
    find_ref_by_name, find_tracking, get_fetch_map, get_stale_heads, guess_remote_head_all,
    push_url_of_remote, remote_is_configured, transport_of, valid_remote_name,
};
use crate::config::{Config, Pattern};
use crate::environment::Environment;
use crate::error::message;
use crate::fetch;
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::lockfile::{Lock, LockOptions};
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;
use crate::refs::{
    LogPolicy, NewValue, OldValue, RefUpdate, Refs, ReflogWrite, Resolution, SymbolicPolicy, Target, UpdateContext,
};
use crate::refspec::{self, RefspecItem};
use crate::repository::{RefFormat, Repository};
use crate::revwalk::Walk;
use crate::send_pack::{self, MatchFlags};
use crate::transport::{LsRefsOptions, Transport};
use crate::{Error, Result};

fn put(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::Fatal(
                format!("write failure on standard output: {}", crate::error::errno_text(&error))
                    .into_bytes(),
            )
        }
    })
}

fn warning_line(err: &mut dyn Write, text: &[u8]) {
    let _ = err.write_all(b"warning: ");
    let _ = err.write_all(text);
    let _ = err.write_all(b"\n");
}

fn error_line(err: &mut dyn Write, text: &[u8]) {
    let _ = err.write_all(b"error: ");
    let _ = err.write_all(text);
    let _ = err.write_all(b"\n");
}

fn abbrev_branch(name: &[u8]) -> &[u8] {
    name.strip_prefix(b"refs/heads/").unwrap_or(name)
}

fn abbrev_ref<'a>(name: &'a [u8], prefix: &[u8]) -> &'a [u8] {
    name.strip_prefix(prefix).unwrap_or(name)
}

fn ref_exists(refs: &Refs, name: &[u8]) -> Result<bool> {
    Ok(matches!(refs.resolve(name)?, Resolution::Found { .. }))
}

fn fetch_remote_refs(
    environment: &Environment,
    repository: &Repository,
    remote: &Remote,
) -> Result<Vec<FetchRef>> {
    let base = transport_of(remote)?;
    let mut transport = Transport::get(environment, &repository.config, &base, None, None)?;
    let advertisement = transport.get_remote_refs(&LsRefsOptions::default())?;
    let _ = transport.disconnect();
    Ok(advertisement
        .refs
        .iter()
        .map(|reference| FetchRef::advertised(reference.name.clone(), reference.oid, reference.symref.clone()))
        .collect())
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
        Ok(Some((target, object))) if object.kind == ObjectKind::Commit => Ok(Some(target)),
        Ok(_) => Ok(None),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

fn ref_newer(odb: &Odb, walk: &mut Walk<'_>, new_oid: Oid, old_oid: Oid) -> Result<bool> {
    let Some(old_commit) = commit_oid(odb, &old_oid)? else { return Ok(false) };
    let Some(new_commit) = commit_oid(odb, &new_oid)? else { return Ok(false) };
    walk.is_ancestor(old_commit, new_commit)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PushStatus {
    Create,
    Delete,
    UpToDate,
    FastForward,
    OutOfDate,
    NotQueried,
}

#[derive(Clone)]
struct PushInfo {
    src: Vec<u8>,
    dest: Vec<u8>,
    forced: bool,
    status: PushStatus,
}


fn ref_states(
    remote: &Remote,
    remote_refs: &[FetchRef],
    refs: &Refs,
    hash: HashKind,
    err: &mut dyn Write,
) -> Result<(Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<(Vec<u8>, Vec<u8>)>)> {
    let mut fetch_map = Vec::new();
    for item in &remote.fetch.items {
        get_fetch_map(remote_refs, item, &mut fetch_map, true, refs, hash, err)?;
    }
    let fetch_rs = remote.fetch.to_refspec()?;
    let mut new_refs = Vec::new();
    let mut skipped = Vec::new();
    let mut tracked = Vec::new();
    for reference in &fetch_map {
        let short = abbrev_branch(&reference.name).to_vec();
        if refspec::refname_matches_negative_refspec_item(&reference.name, &fetch_rs) {
            skipped.push(short);
        } else if reference
            .peer_ref
            .as_ref()
            .is_none_or(|peer| !ref_exists(refs, &peer.name).unwrap_or(false))
        {
            new_refs.push(short);
        } else {
            tracked.push(short);
        }
    }
    let stale_refs = get_stale_heads(&remote.fetch, &fetch_map, refs)?;
    let mut stale: Vec<(Vec<u8>, Vec<u8>)> =
        stale_refs.into_iter().map(|reference| (abbrev_branch(&reference.name).to_vec(), reference.name)).collect();
    new_refs.sort();
    skipped.sort();
    tracked.sort();
    stale.sort_by(|left, right| left.0.cmp(&right.0));
    Ok((new_refs, skipped, tracked, stale))
}

fn head_names(
    remote_refs: &[FetchRef],
    refs: &Refs,
    hash: HashKind,
    err: &mut dyn Write,
) -> Result<Vec<Vec<u8>>> {
    let mut fetch_map = Vec::new();
    let item = RefspecItem {
        pattern: true,
        src: Some(b"refs/heads/*".to_vec()),
        dst: Some(b"refs/heads/*".to_vec()),
        ..RefspecItem::default()
    };
    get_fetch_map(remote_refs, &item, &mut fetch_map, false, refs, hash, err)?;
    let head = find_ref_by_name(remote_refs, b"HEAD");
    Ok(guess_remote_head_all(head, &fetch_map)
        .into_iter()
        .map(|reference| abbrev_branch(&reference.name).to_vec())
        .collect())
}

#[allow(clippy::too_many_arguments)]
fn push_states(
    environment: &Environment,
    repository: &Repository,
    directory: &Path,
    remote: &Remote,
    remote_refs: &[FetchRef],
    refs: &Refs,
    odb: &Odb,
    err: &mut dyn Write,
) -> Result<Vec<PushInfo>> {
    if remote.mirror {
        return Ok(Vec::new());
    }
    let local = send_pack::get_local_heads(refs)?;
    let hash = repository.format.hash;
    let mut push_map: Vec<send_pack::Ref> = remote_refs
        .iter()
        .map(|reference| {
            let mut entry = send_pack::Ref::fresh(hash, reference.name.clone());
            entry.old_oid = reference.old_oid;
            entry
        })
        .collect();
    let mut specs = remote.push.to_refspec()?;
    let _ = send_pack::match_push_refs(
        &local,
        &mut push_map,
        &mut specs,
        MatchFlags::default(),
        repository,
        environment,
        directory,
        refs,
        odb,
        err,
    )?;
    let mut walk = Walk::new(odb, repository, environment, directory);
    let mut result = Vec::new();
    for reference in &push_map {
        let Some(peer) = &reference.peer_ref else { continue };
        let new_oid = peer.new_oid;
        let old_oid = reference.old_oid;
        let status = if new_oid.is_null() {
            PushStatus::Delete
        } else if old_oid == new_oid {
            PushStatus::UpToDate
        } else if old_oid.is_null() {
            PushStatus::Create
        } else if object_exists(odb, &old_oid)? && ref_newer(odb, &mut walk, new_oid, old_oid)? {
            PushStatus::FastForward
        } else {
            PushStatus::OutOfDate
        };
        result.push(PushInfo {
            src: abbrev_branch(&peer.name).to_vec(),
            dest: abbrev_branch(&reference.name).to_vec(),
            forced: reference.force,
            status,
        });
    }
    Ok(result)
}

fn noquery_tracked(remote: &Remote, refs: &Refs) -> Result<Vec<Vec<u8>>> {
    let mut tracked = Vec::new();
    for reference in refs.list(b"refs/")? {
        if reference.is_symbolic {
            continue;
        }
        let mut query = RefspecItem::query(None, Some(reference.name));
        if remote.fetch.find_match(&mut query)? {
            if let Some(src) = query.src {
                tracked.push(abbrev_branch(&src).to_vec());
            }
        }
    }
    tracked.sort();
    Ok(tracked)
}

fn noquery_push(remote: &Remote) -> Vec<PushInfo> {
    if remote.mirror {
        return Vec::new();
    }
    let mut result = Vec::new();
    if remote.push.items.is_empty() {
        result.push(PushInfo {
            src: b"(matching)".to_vec(),
            dest: b"(matching)".to_vec(),
            forced: false,
            status: PushStatus::NotQueried,
        });
    }
    for item in &remote.push.items {
        let src = if item.matching {
            b"(matching)".to_vec()
        } else if item.src.as_deref().is_some_and(|src| !src.is_empty()) {
            item.src.clone().unwrap_or_default()
        } else {
            b"(delete)".to_vec()
        };
        let dest = item.dst.clone().unwrap_or_else(|| src.clone());
        result.push(PushInfo { src, dest, forced: item.force, status: PushStatus::NotQueried });
    }
    result
}

pub struct Context<'a> {
    pub environment: &'a Environment,
    pub repository: &'a Repository,
    pub directory: &'a Path,
    pub hash: HashKind,
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
}

fn partial_clone_filter(repository: &Repository, name: &[u8]) -> Option<Vec<u8>> {
    let key = [&b"remote."[..], name, b".partialclonefilter"].concat();
    repository
        .config
        .entries()
        .iter()
        .rev()
        .find(|entry| entry.key == key)
        .and_then(|entry| entry.value.clone())
}

/// Upstream `show_all`.
pub fn show_all(context: &mut Context<'_>, verbose: bool) -> Result<u8> {
    let mut entries: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
    let configured = {
        let state = State::load(context.environment, context.repository, context.err)?;
        state.configured_remotes().to_vec()
    };
    for remote in &configured {
        if !remote.url.is_empty() {
            let mut info = remote.url[0].clone();
            info.extend_from_slice(b" (fetch)");
            if let Some(filter) = partial_clone_filter(context.repository, &remote.name) {
                info.extend_from_slice(b" [");
                info.extend_from_slice(&filter);
                info.push(b']');
            }
            entries.push((remote.name.clone(), Some(info)));
        } else {
            entries.push((remote.name.clone(), None));
        }
        for url in push_url_of_remote(remote) {
            let mut info = url.clone();
            info.extend_from_slice(b" (push)");
            entries.push((remote.name.clone(), Some(info)));
        }
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut last: Option<&Vec<u8>> = None;
    for (name, info) in &entries {
        if verbose {
            let mut line = name.clone();
            line.push(b'\t');
            if let Some(info) = info {
                line.extend_from_slice(info);
            }
            line.push(b'\n');
            put(context.out, &line)?;
        } else {
            if last == Some(name) {
                continue;
            }
            last = Some(name);
            let mut line = name.clone();
            line.push(b'\n');
            put(context.out, &line)?;
        }
    }
    Ok(0)
}

struct ShowState {
    remote: Remote,
    queried: bool,
    new_refs: Vec<Vec<u8>>,
    skipped: Vec<Vec<u8>>,
    tracked: Vec<Vec<u8>>,
    stale: Vec<(Vec<u8>, Vec<u8>)>,
    heads: Vec<Vec<u8>>,
    push: Vec<PushInfo>,
}

fn remote_states(
    context: &mut Context<'_>,
    name: &[u8],
    query: u8,
) -> Result<(ShowState, Vec<BranchInfo>)> {
    const GET_REF_STATES: u8 = 1;
    const GET_HEAD_NAMES: u8 = 2;
    const GET_PUSH_REF_STATES: u8 = 4;
    let refs = Refs::open(context.repository)?;
    let odb = Odb::open(context.repository, context.environment, context.directory, &refs)?;
    let remote = {
        let mut state = State::load(context.environment, context.repository, context.err)?;
        match state.remote_get(context.environment, context.repository, context.hash, Some(name), context.err)? {
            Some(remote) => remote,
            None => {
                error_line(context.err, &message([&"No such remote: '" as _, &name as _, &"'" as _]));
                let branch_list = branch_infos(&context.repository.config, context.err)?;
                let placeholder = Remote::unset(name, context.hash);
                return Ok((
                    ShowState {
                        remote: placeholder,
                        queried: false,
                        new_refs: Vec::new(),
                        skipped: Vec::new(),
                        tracked: Vec::new(),
                        stale: Vec::new(),
                        heads: Vec::new(),
                        push: Vec::new(),
                    },
                    branch_list,
                ));
            }
        }
    };
    let branch_list = branch_infos(&context.repository.config, context.err)?;
    let mut shown = ShowState {
        remote: remote.clone(),
        queried: false,
        new_refs: Vec::new(),
        skipped: Vec::new(),
        tracked: Vec::new(),
        stale: Vec::new(),
        heads: Vec::new(),
        push: Vec::new(),
    };
    if query != 0 {
        let remote_refs = fetch_remote_refs(context.environment, context.repository, &remote)?;
        shown.queried = true;
        if query & GET_REF_STATES != 0 {
            let (new_refs, skipped, tracked, stale) =
                ref_states(&remote, &remote_refs, &refs, context.hash, context.err)?;
            shown.new_refs = new_refs;
            shown.skipped = skipped;
            shown.tracked = tracked;
            shown.stale = stale;
        }
        if query & GET_HEAD_NAMES != 0 {
            shown.heads = head_names(&remote_refs, &refs, context.hash, context.err)?;
        }
        if query & GET_PUSH_REF_STATES != 0 {
            shown.push = push_states(
                context.environment,
                context.repository,
                context.directory,
                &remote,
                &remote_refs,
                &refs,
                &odb,
                context.err,
            )?;
        }
    } else {
        shown.tracked = noquery_tracked(&remote, &refs)?;
        shown.push = noquery_push(&remote);
    }
    Ok((shown, branch_list))
}

fn push_pad(out: &mut Vec<u8>, bytes: &[u8], width: usize) {
    out.extend_from_slice(bytes);
    for _ in bytes.len()..width {
        out.push(b' ');
    }
}

fn show_one(context: &mut Context<'_>, name: &[u8], no_query: bool) -> Result<()> {
    let query = if no_query { 0 } else { 7 };
    let (shown, branch_infos) = remote_states(context, name, query)?;
    let branch_list = &branch_infos[..];
    let mut line = b"* remote ".to_vec();
    line.extend_from_slice(name);
    line.push(b'\n');
    put(context.out, &line)?;
    let url0 = shown.remote.url.first().map(Vec::as_slice).unwrap_or_default();
    let mut line = b"  Fetch URL: ".to_vec();
    line.extend_from_slice(url0);
    line.push(b'\n');
    put(context.out, &line)?;
    let push_urls = push_url_of_remote(&shown.remote);
    for url in push_urls {
        let mut line = b"  Push  URL: ".to_vec();
        line.extend_from_slice(url);
        line.push(b'\n');
        put(context.out, &line)?;
    }
    if push_urls.is_empty() {
        put(context.out, b"  Push  URL: (no URL)\n")?;
    }
    if no_query {
        put(context.out, b"  HEAD branch: (not queried)\n")?;
    } else if shown.heads.is_empty() {
        put(context.out, b"  HEAD branch: (unknown)\n")?;
    } else if shown.heads.len() == 1 {
        let mut line = b"  HEAD branch: ".to_vec();
        line.extend_from_slice(&shown.heads[0]);
        line.push(b'\n');
        put(context.out, &line)?;
    } else {
        put(
            context.out,
            b"  HEAD branch (remote HEAD is ambiguous, may be one of the following):\n",
        )?;
        for head in &shown.heads {
            let mut line = b"    ".to_vec();
            line.extend_from_slice(head);
            line.push(b'\n');
            put(context.out, &line)?;
        }
    }
    let mut names: std::collections::BTreeSet<Vec<u8>> = std::collections::BTreeSet::new();
    let mut width = 0usize;
    for list in [&shown.new_refs, &shown.skipped, &shown.tracked] {
        for item in list {
            width = width.max(item.len());
            names.insert(item.clone());
        }
    }
    for (name, _) in &shown.stale {
        width = width.max(name.len());
        names.insert(name.clone());
    }
    if !names.is_empty() {
        let singular = names.len() == 1;
        let header: &[u8] = if singular { b"  Remote branch:" } else { b"  Remote branches:" };
        let mut line = header.to_vec();
        if no_query {
            line.extend_from_slice(b" (status not queried)");
        }
        line.push(b'\n');
        put(context.out, &line)?;
    }
    for name in &names {
        let mut line = b"    ".to_vec();
        if shown.queried {
            push_pad(&mut line, name, width);
            if shown.new_refs.contains(name) {
                line.extend_from_slice(b" new (next fetch will store in remotes/");
                line.extend_from_slice(&shown.remote.name);
                line.extend_from_slice(b")");
            } else if shown.tracked.contains(name) {
                line.extend_from_slice(b" tracked");
            } else if shown.skipped.contains(name) {
                line.extend_from_slice(b" skipped");
            } else if shown.stale.iter().any(|(stale, _)| stale == name) {
                line.extend_from_slice(b" stale (use 'git remote prune' to remove)");
            } else {
                line.extend_from_slice(b" ???");
            }
        } else {
            line.extend_from_slice(name);
        }
        line.push(b'\n');
        put(context.out, &line)?;
    }
    let selected: Vec<&BranchInfo> = branch_list
        .iter()
        .filter(|info| {
            !info.merge.is_empty() && info.remote_name.as_deref() == Some(shown.remote.name.as_slice())
        })
        .collect();
    let mut pull_width = 0usize;
    let mut any_rebase = false;
    for info in &selected {
        pull_width = pull_width.max(info.name.len());
        if info.rebase.at_least_true() {
            any_rebase = true;
        }
    }
    if !selected.is_empty() {
        let header: &[u8] = if selected.len() == 1 {
            b"  Local branch configured for 'git pull':\n"
        } else {
            b"  Local branches configured for 'git pull':\n"
        };
        put(context.out, header)?;
    }
    for info in &selected {
        if info.rebase.at_least_true() && info.merge.len() > 1 {
            let mut text = b"invalid branch.".to_vec();
            text.extend_from_slice(&info.name);
            text.extend_from_slice(b".merge; cannot rebase onto > 1 branch");
            error_line(context.err, &text);
            continue;
        }
        let mut line = b"    ".to_vec();
        push_pad(&mut line, &info.name, pull_width);
        line.push(b' ');
        if info.rebase.at_least_true() {
            let msg: &[u8] = match info.rebase {
                RebaseValue::Interactive => b"rebases interactively onto remote ",
                RebaseValue::Merges => b"rebases interactively (with merges) onto remote ",
                _ => b"rebases onto remote ",
            };
            line.extend_from_slice(msg);
            line.extend_from_slice(&info.merge[0]);
            line.push(b'\n');
            put(context.out, &line)?;
            continue;
        }
        if any_rebase {
            line.extend_from_slice(b" merges with remote ");
        } else {
            line.extend_from_slice(b"merges with remote ");
        }
        line.extend_from_slice(&info.merge[0]);
        line.push(b'\n');
        put(context.out, &line)?;
        let mut rest_width = pull_width + 4;
        if any_rebase {
            rest_width += 1;
        }
        for merge in info.merge.iter().skip(1) {
            let mut line = Vec::new();
            push_pad(&mut line, b"", rest_width);
            line.extend_from_slice(b"    and with remote ");
            line.extend_from_slice(merge);
            line.push(b'\n');
            put(context.out, &line)?;
        }
    }
    if shown.remote.mirror {
        put(context.out, b"  Local refs will be mirrored by 'git push'\n")?;
    }
    let mut width = 0usize;
    let mut width2 = 0usize;
    for info in &shown.push {
        width = width.max(info.src.len());
        width2 = width2.max(info.dest.len());
    }
    let mut pushes = shown.push.clone();
    pushes.sort_by(|left, right| left.src.cmp(&right.src).then_with(|| left.dest.cmp(&right.dest)));
    if !pushes.is_empty() {
        let mut line: Vec<u8> = if pushes.len() == 1 {
            b"  Local ref configured for 'git push'".to_vec()
        } else {
            b"  Local refs configured for 'git push'".to_vec()
        };
        if no_query {
            line.extend_from_slice(b" (status not queried)");
        }
        line.extend_from_slice(b":\n");
        put(context.out, &line)?;
    }
    for info in &pushes {
        let mut line = b"    ".to_vec();
        let src: &[u8] = if info.status == PushStatus::Delete { b"(none)" } else { &info.src };
        push_pad(&mut line, src, width);
        line.extend_from_slice(if info.forced { b" forces to " } else { b" pushes to " });
        let status: Option<&[u8]> = match info.status {
            PushStatus::Create => Some(b"create"),
            PushStatus::Delete => Some(b"delete"),
            PushStatus::UpToDate => Some(b"up to date"),
            PushStatus::FastForward => Some(b"fast-forwardable"),
            PushStatus::OutOfDate => Some(b"local out of date"),
            PushStatus::NotQueried => None,
        };
        if let Some(status) = status {
            push_pad(&mut line, &info.dest, width2);
            line.extend_from_slice(b" (");
            line.extend_from_slice(status);
            line.push(b')');
        } else {
            line.extend_from_slice(&info.dest);
        }
        line.push(b'\n');
        put(context.out, &line)?;
    }
    Ok(())
}

/// Upstream `show`.
pub fn show(context: &mut Context<'_>, no_query: bool, names: &[Vec<u8>], verbose: bool) -> Result<u8> {
    if names.is_empty() {
        return show_all(context, verbose);
    }
    for name in names {
        show_one(context, name, no_query)?;
    }
    Ok(0)
}

fn dangling_target(refs: &Refs, name: &[u8]) -> Result<Option<Vec<u8>>> {
    match refs.read(name)? {
        Some(Target::Symbolic(mut target)) => {
            for _ in 0..5 {
                match refs.read(&target)? {
                    Some(Target::Symbolic(next)) => target = next,
                    _ => break,
                }
            }
            Ok(Some(target))
        }
        _ => Ok(None),
    }
}

/// Upstream `prune_remote`.
pub fn prune(context: &mut Context<'_>, names: &[Vec<u8>], dry_run: bool) -> Result<u8> {
    let mut status = 0u8;
    for name in names {
        let (shown, _) = remote_states(context, name, 1)?;
        if shown.stale.is_empty() {
            continue;
        }
        let mut line = b"Pruning ".to_vec();
        line.extend_from_slice(name);
        line.push(b'\n');
        put(context.out, &line)?;
        let url0 = shown.remote.url.first().map(Vec::as_slice).unwrap_or_default();
        let mut line = b"URL: ".to_vec();
        line.extend_from_slice(url0);
        line.push(b'\n');
        put(context.out, &line)?;
        let mut refnames: Vec<Vec<u8>> = shown.stale.iter().map(|(_, full)| full.clone()).collect();
        refnames.sort();
        if !dry_run {
            let refs = Refs::open(context.repository)?;
            let odb = Odb::open(context.repository, context.environment, context.directory, &refs)?;
            let update = UpdateContext {
                repository: context.repository,
                environment: context.environment,
                odb: &odb,
            };
            let updates: Vec<RefUpdate> = refnames
                .iter()
                .map(|name| RefUpdate {
                    name: name.clone(),
                    new: Some(NewValue::Deleted),
                    old: None,
                    symbolic: SymbolicPolicy::Follow,
                    log: LogPolicy::Configured,
                    message: b"remote: prune".to_vec(),
                })
                .collect();
            if let Err(error) = refs.update(updates, &update) {
                report_error(context.err, &error);
                status = 1;
            }
        }
        for (_, full) in &shown.stale {
            let mut line = if dry_run {
                b" * [would prune] ".to_vec()
            } else {
                b" * [pruned] ".to_vec()
            };
            line.extend_from_slice(abbrev_ref(full, b"refs/remotes/"));
            line.push(b'\n');
            put(context.out, &line)?;
        }
        let refs = Refs::open(context.repository)?;
        let mut all_names: Vec<Vec<u8>> = Vec::new();
        for entry in refs.list_all(b"refs/")? {
            let name = match entry {
                Ok(reference) => reference.name,
                Err(unresolved) => unresolved.name,
            };
            all_names.push(name);
        }
        for refname in all_names {
            let Some(resolves_to) = dangling_target(&refs, &refname)? else { continue };
            if !refnames.contains(&resolves_to) {
                continue;
            }
            let mut line = b" ".to_vec();
            line.extend_from_slice(&refname);
            if dry_run {
                line.extend_from_slice(b" will become dangling after ");
                line.extend_from_slice(&resolves_to);
                line.extend_from_slice(b" is deleted\n");
            } else {
                line.extend_from_slice(b" has become dangling after ");
                line.extend_from_slice(&resolves_to);
                line.extend_from_slice(b" was deleted\n");
            }
            put(context.out, &line)?;
        }
    }
    Ok(status)
}

fn report_error(err: &mut dyn Write, error: &Error) {
    match error {
        Error::Fatal(text) => {
            let _ = err.write_all(b"fatal: ");
            let _ = err.write_all(text);
            let _ = err.write_all(b"\n");
        }
        Error::Failed { message, .. } => {
            let _ = err.write_all(b"error: ");
            let _ = err.write_all(message);
            let _ = err.write_all(b"\n");
        }
        Error::Unsupported(what) => {
            let _ = err.write_all(b"xgit: unsupported: ");
            let _ = err.write_all(what);
            let _ = err.write_all(b"\n");
        }
        Error::Usage { text, .. } => {
            let _ = err.write_all(text);
        }
        Error::Status(_) | Error::ClosedOutput => {}
    }
}

/// Upstream `set_head`.
pub fn set_head(
    context: &mut Context<'_>,
    name: &[u8],
    branch: Option<&[u8]>,
    auto: bool,
    delete: bool,
) -> Result<u8> {
    let b_head = [&b"refs/remotes/"[..], name, b"/HEAD"].concat();
    let follow = {
        let mut state = State::load(context.environment, context.repository, context.err)?;
        state
            .remote_get(context.environment, context.repository, context.hash, Some(name), context.err)?
            .map(|remote| remote.follow_remote_head)
            .unwrap_or(super::FollowRemoteHead::Unconfigured)
    };
    let mut result = 0u8;
    let mut head_name: Option<Vec<u8>> = None;
    if !auto && !delete && branch.is_some() {
        head_name = branch.map(<[u8]>::to_vec);
    } else if auto && !delete && branch.is_none() {
        let (shown, _) = remote_states(context, name, 2)?;
        if shown.heads.is_empty() {
            error_line(context.err, b"Cannot determine remote HEAD");
            result = 1;
        } else if shown.heads.len() > 1 {
            error_line(
                context.err,
                b"Multiple remote HEAD branches. Please choose one explicitly with:",
            );
            for head in &shown.heads {
                let mut line = b"  git remote set-head ".to_vec();
                line.extend_from_slice(name);
                line.push(b' ');
                line.extend_from_slice(head);
                line.push(b'\n');
                let _ = context.err.write_all(&line);
            }
            result = 1;
        } else {
            head_name = Some(shown.heads[0].clone());
        }
    } else if delete && !auto && branch.is_none() {
        let refs = Refs::open(context.repository)?;
        let odb = Odb::open(context.repository, context.environment, context.directory, &refs)?;
        let update = UpdateContext {
            repository: context.repository,
            environment: context.environment,
            odb: &odb,
        };
        let change = RefUpdate {
            name: b_head.clone(),
            new: Some(NewValue::Deleted),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: Vec::new(),
        };
        if refs.update(vec![change], &update).is_err() {
            error_line(context.err, &message([&"Could not delete " as _, &b_head as _]));
            result = 1;
        }
    } else {
        return Ok(2);
    }
    let Some(head_name) = head_name else { return Ok(result) };
    let b_remote_head = [&b"refs/remotes/"[..], name, b"/", &head_name].concat();
    let refs = Refs::open(context.repository)?;
    let odb = Odb::open(context.repository, context.environment, context.directory, &refs)?;
    if !ref_exists(&refs, &b_remote_head)? {
        let mut text = b"Not a valid ref: ".to_vec();
        text.extend_from_slice(&b_remote_head);
        error_line(context.err, &text);
        return Ok(1);
    }
    let raw = refs.read(&b_head)?;
    let (local_head, was_detached) = match raw {
        Some(Target::Symbolic(target)) => (target, false),
        Some(Target::Oid(oid)) => (oid.to_string().into_bytes(), true),
        _ => (Vec::new(), false),
    };
    let update = UpdateContext {
        repository: context.repository,
        environment: context.environment,
        odb: &odb,
    };
    let change = RefUpdate {
        name: b_head.clone(),
        new: Some(NewValue::Symbolic(b_remote_head.clone())),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Configured,
        message: b"remote set-head".to_vec(),
    };
    if let Err(error) = refs.update(vec![change], &update) {
        report_error(context.err, &error);
        error_line(context.err, &message([&"Could not set up " as _, &b_head as _]));
        return Ok(1);
    }
    if auto {
        let prefix = [&b"refs/remotes/"[..], name, b"/"].concat();
        let prev = local_head.strip_prefix(&prefix[..]);
        let mut out = Vec::new();
        let shown_name = head_name.as_slice();
        let push = |out: &mut Vec<u8>, left: &[u8], right: &[u8]| {
            out.extend_from_slice(left);
            out.extend_from_slice(right);
        };
        push(&mut out, b"'", name);
        out.extend_from_slice(b"/HEAD' ");
        if prev == Some(shown_name) {
            out.extend_from_slice(b"is unchanged and points to '");
            push(&mut out, b"", shown_name);
            out.extend_from_slice(b"'\n");
        } else if let Some(prev) = prev {
            out.extend_from_slice(b"has changed from '");
            out.extend_from_slice(prev);
            out.extend_from_slice(b"' and now points to '");
            out.extend_from_slice(shown_name);
            out.extend_from_slice(b"'\n");
        } else if local_head.is_empty() {
            out.extend_from_slice(b"is now created and points to '");
            out.extend_from_slice(shown_name);
            out.extend_from_slice(b"'\n");
        } else if was_detached {
            out.extend_from_slice(b"was detached at '");
            out.extend_from_slice(&local_head);
            out.extend_from_slice(b"' and now points to '");
            out.extend_from_slice(shown_name);
            out.extend_from_slice(b"'\n");
        } else {
            out.extend_from_slice(b"used to point to '");
            out.extend_from_slice(&local_head);
            out.extend_from_slice(b"' (which is not a remote branch), but now points to '");
            out.extend_from_slice(shown_name);
            out.extend_from_slice(b"'\n");
        }
        put(context.out, &out)?;
    }
    if follow == super::FollowRemoteHead::Always {
        let key = [&b"remote."[..], name, b".followremotehead"].concat();
        super::set_config(context.environment, context.repository, &key, Some(b"warn"), Pattern::Any)?;
    }
    Ok(result)
}

fn configured_remote(context: &mut Context<'_>, name: &[u8]) -> Result<Remote> {
    let mut state = State::load(context.environment, context.repository, context.err)?;
    let remote = state.remote_get(context.environment, context.repository, context.hash, Some(name), context.err)?;
    match remote {
        Some(remote) if remote.configured_in_repo => Ok(remote),
        _ => Err(Error::Failed {
            message: [&b"No such remote '"[..], name, b"'"].concat(),
            status: 2,
        }),
    }
}

/// Upstream `get_url`.
pub fn get_url(context: &mut Context<'_>, name: &[u8], push_mode: bool, all_mode: bool) -> Result<u8> {
    let remote = configured_remote(context, name)?;
    let urls = if push_mode { push_url_of_remote(&remote) } else { &remote.url };
    if all_mode {
        for url in urls {
            let mut line = url.clone();
            line.push(b'\n');
            put(context.out, &line)?;
        }
    } else if let Some(first) = urls.first() {
        let mut line = first.clone();
        line.push(b'\n');
        put(context.out, &line)?;
    }
    Ok(0)
}

/// Upstream `set_url`.
pub fn set_url(
    context: &mut Context<'_>,
    name: &[u8],
    newurl: &[u8],
    oldurl: Option<&[u8]>,
    push_mode: bool,
    add_mode: bool,
    delete_mode: bool,
) -> Result<u8> {
    if add_mode && delete_mode {
        return Err(Error::fatal("--add --delete doesn't make sense"));
    }
    let remote = configured_remote(context, name)?;
    let key = if push_mode {
        [&b"remote."[..], name, b".pushurl"].concat()
    } else {
        [&b"remote."[..], name, b".url"].concat()
    };
    let oldurl = if delete_mode { Some(newurl) } else { oldurl };
    if (oldurl.is_none() && !delete_mode) || add_mode {
        if add_mode {
            super::config_apply(context.environment, context.repository, &key, Some(newurl), Pattern::Regex(b"^$"), false)?;
        } else {
            super::config_apply(context.environment, context.repository, &key, Some(newurl), Pattern::Any, false)?;
        }
        return Ok(0);
    }
    let oldurl = oldurl.unwrap_or_default();
    let utf8 = crate::regex::uses_utf8(context.environment);
    let regex = crate::regex::Regex::compile(
        oldurl,
        crate::regex::Syntax::Extended,
        crate::regex::Flags { utf8, ..Default::default() },
    )
    .map_err(|_| {
        let mut text = b"Invalid old URL pattern: ".to_vec();
        text.extend_from_slice(oldurl);
        Error::Fatal(text)
    })?;
    let urlset = if push_mode { &remote.pushurl } else { &remote.url };
    let mut matches = 0usize;
    let mut negative = 0usize;
    for url in urlset {
        if regex.is_match(url)? {
            matches += 1;
        } else {
            negative += 1;
        }
    }
    if !delete_mode && matches == 0 {
        let mut text = b"No such URL found: ".to_vec();
        text.extend_from_slice(oldurl);
        return Err(Error::Fatal(text));
    }
    if delete_mode && negative == 0 && !push_mode {
        return Err(Error::fatal("Will not delete all non-push URLs"));
    }
    if delete_mode {
        match super::config_apply(
            context.environment,
            context.repository,
            &key,
            None,
            Pattern::Regex(oldurl),
            true,
        ) {
            Ok(()) | Err(Error::Status(5)) => {}
            Err(error) => return Err(error),
        }
    } else {
        super::config_apply(
            context.environment,
            context.repository,
            &key,
            Some(newurl),
            Pattern::Regex(oldurl),
            false,
        )?;
    }
    Ok(0)
}

/// Upstream `set_branches`.
pub fn set_branches(
    context: &mut Context<'_>,
    name: &[u8],
    branches: &[Vec<u8>],
    add_mode: bool,
) -> Result<u8> {
    let remote = configured_remote(context, name)?;
    let key = [&b"remote."[..], name, b".fetch"].concat();
    if !add_mode {
        match super::config_apply(context.environment, context.repository, &key, None, Pattern::Any, true) {
            Ok(()) | Err(Error::Status(5)) => {}
            Err(Error::Status(_)) => return Ok(1),
            Err(error) => return Err(error),
        }
    }
    for branch in branches {
        let value = if remote.mirror {
            [&b"+refs/"[..], branch, b":refs/", branch].concat()
        } else {
            [&b"+refs/heads/"[..], branch, b":refs/remotes/", name, b"/", branch].concat()
        };
        super::config_apply(
            context.environment,
            context.repository,
            &key,
            Some(&value),
            Pattern::Regex(b"^$"),
            false,
        )?;
    }
    Ok(0)
}

fn fresh_repository(environment: &Environment, repository: &Repository) -> Result<Repository> {
    let mut fresh = Repository {
        git_dir: repository.git_dir.clone(),
        common_dir: repository.common_dir.clone(),
        work_tree: repository.work_tree.clone(),
        worktree_config_is_bogus: repository.worktree_config_is_bogus,
        format: repository.format.clone(),
        config: repository.config.clone(),
        setup: repository.setup.clone(),
    };
    fresh.config = Config::load(environment, Some((&fresh).into()))?;
    Ok(fresh)
}

fn fetch_remote(context: &mut Context<'_>, name: &[u8], verbose: bool) -> Result<bool> {
    let mut line = b"Updating ".to_vec();
    line.extend_from_slice(name);
    line.push(b'\n');
    put(context.out, &line)?;
    let args = fetch::Args { verbosity: i32::from(verbose), ..fetch::Args::default() };
    let positionals = vec![OsString::from_vec(name.to_vec())];
    let mut argv = vec![OsString::from("fetch")];
    if verbose {
        argv.push(OsString::from("-v"));
    }
    argv.push(OsString::from_vec(name.to_vec()));
    let fresh = fresh_repository(context.environment, context.repository)?;
    match fetch::run(
        context.environment,
        &fresh,
        context.directory,
        &args,
        &argv,
        &positionals,
        &mut *context.out,
        &mut *context.err,
    ) {
        Ok(0) => Ok(true),
        Ok(_) => Ok(false),
        Err(error) => {
            report_error(context.err, &error);
            Ok(false)
        }
    }
}

/// Upstream `update`.
pub fn update(
    context: &mut Context<'_>,
    prune: Option<bool>,
    verbose: bool,
    words: &[Vec<u8>],
) -> Result<u8> {
    let mut args = fetch::Args { multiple: true, prune, verbosity: i32::from(verbose), ..fetch::Args::default() };
    let mut list: Vec<Vec<u8>> = words.to_vec();
    if list.is_empty() {
        list.push(b"default".to_vec());
    }
    let mut replaced = false;
    if list.last().map(Vec::as_slice) == Some(b"default") {
        let defined = context.repository.config.entries().iter().any(|entry| entry.key == b"remotes.default");
        if !defined {
            list.pop();
            args.all = Some(true);
            replaced = true;
        }
    }
    let positionals: Vec<OsString> = if replaced {
        Vec::new()
    } else {
        list.iter().map(|word| OsString::from_vec(word.clone())).collect()
    };
    let mut argv = vec![OsString::from("fetch")];
    if let Some(prune) = prune {
        argv.push(OsString::from(if prune { "--prune" } else { "--no-prune" }));
    }
    if verbose {
        argv.push(OsString::from("-v"));
    }
    argv.push(OsString::from("--multiple"));
    if replaced {
        argv.push(OsString::from("--all"));
    } else {
        argv.extend(positionals.iter().cloned());
    }
    let fresh = fresh_repository(context.environment, context.repository)?;
    match fetch::run(
        context.environment,
        &fresh,
        context.directory,
        &args,
        &argv,
        &positionals,
        &mut *context.out,
        &mut *context.err,
    ) {
        Ok(0) => Ok(0),
        Ok(_) => Ok(1),
        Err(error) => {
            report_error(context.err, &error);
            Ok(1)
        }
    }
}

/// Options of `git remote add` after parsing.
pub struct AddOptions {
    pub fetch: bool,
    pub tags: Option<bool>,
    pub track: Vec<Vec<u8>>,
    pub master: Option<Vec<u8>>,
    pub mirror_fetch: bool,
    pub mirror_push: bool,
    pub verbose: bool,
}

/// Upstream `add_branch`.
fn add_branch(
    context: &mut Context<'_>,
    key: &[u8],
    branch: &[u8],
    remote_name: &[u8],
    mirror: bool,
) -> Result<()> {
    let value = if mirror {
        [&b"+refs/"[..], branch, b":refs/", branch].concat()
    } else {
        [&b"+refs/heads/"[..], branch, b":refs/remotes/", remote_name, b"/", branch].concat()
    };
    super::config_apply(
        context.environment,
        context.repository,
        key,
        Some(&value),
        Pattern::Regex(b"^$"),
        false,
    )
}

/// Upstream `add`.
pub fn add(context: &mut Context<'_>, name: &[u8], url: &[u8], options: &AddOptions) -> Result<u8> {
    let mirror = options.mirror_fetch || options.mirror_push;
    if mirror && options.master.is_some() {
        return Err(Error::fatal("specifying a master branch makes no sense with --mirror"));
    }
    if mirror && !options.mirror_fetch && !options.track.is_empty() {
        return Err(Error::fatal("specifying branches to track makes sense only with fetch mirrors"));
    }
    let state = State::load(context.environment, context.repository, context.err)?;
    let existing = {
        let mut state_copy = State::load(context.environment, context.repository, context.err)?;
        state_copy.remote_get(context.environment, context.repository, context.hash, Some(name), context.err)?
    };
    if remote_is_configured(existing.as_ref(), true) {
        return Err(Error::Failed {
            message: [&b"remote "[..], name, b" already exists."].concat(),
            status: 3,
        });
    }
    if !valid_remote_name(name, context.hash) {
        return Err(Error::Fatal([&b"'"[..], name, b"' is not a valid remote name"].concat()));
    }
    let _ = &state;
    for other in state.configured_remotes() {
        let other_name = other.name.as_slice();
        if let Some(rest) = name.strip_prefix(other_name)
            && rest.first() == Some(&b'/')
        {
            let mut text = b"remote name '".to_vec();
            text.extend_from_slice(name);
            text.extend_from_slice(b"' is a subset of existing remote '");
            text.extend_from_slice(other_name);
            text.push(b'\'');
            return Err(Error::Fatal(text));
        }
        if let Some(rest) = other_name.strip_prefix(name)
            && rest.first() == Some(&b'/')
        {
            let mut text = b"remote name '".to_vec();
            text.extend_from_slice(name);
            text.extend_from_slice(b"' is a superset of existing remote '");
            text.extend_from_slice(other_name);
            text.push(b'\'');
            return Err(Error::Fatal(text));
        }
    }
    let url_key = [&b"remote."[..], name, b".url"].concat();
    super::set_config(context.environment, context.repository, &url_key, Some(url), Pattern::Any)?;
    if !mirror || options.mirror_fetch {
        let key = [&b"remote."[..], name, b".fetch"].concat();
        if options.track.is_empty() {
            add_branch(context, &key, b"*", name, mirror)?;
        } else {
            for branch in &options.track {
                add_branch(context, &key, branch, name, mirror)?;
            }
        }
    }
    if options.mirror_push {
        let key = [&b"remote."[..], name, b".mirror"].concat();
        super::set_config(context.environment, context.repository, &key, Some(b"true"), Pattern::Any)?;
    }
    if let Some(tags) = options.tags {
        let key = [&b"remote."[..], name, b".tagOpt"].concat();
        super::set_config(
            context.environment,
            context.repository,
            &key,
            Some(if tags { b"--tags" } else { b"--no-tags" }),
            Pattern::Any,
        )?;
    }
    let mut result = 0u8;
    if options.fetch && !fetch_remote(context, name, options.verbose)? {
        let mut text = b"Could not fetch ".to_vec();
        text.extend_from_slice(name);
        error_line(context.err, &text);
        result = 1;
        return Ok(result);
    }
    if let Some(master) = &options.master {
        let b_head = [&b"refs/remotes/"[..], name, b"/HEAD"].concat();
        let target = [&b"refs/remotes/"[..], name, b"/", master].concat();
        let refs = Refs::open(context.repository)?;
        let odb = Odb::open(context.repository, context.environment, context.directory, &refs)?;
        let update = UpdateContext {
            repository: context.repository,
            environment: context.environment,
            odb: &odb,
        };
        let change = RefUpdate {
            name: b_head.clone(),
            new: Some(NewValue::Symbolic(target)),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: b"remote add".to_vec(),
        };
        if refs.update(vec![change], &update).is_err() {
            let mut text = b"Could not setup master '".to_vec();
            text.extend_from_slice(master);
            text.push(b'\'');
            error_line(context.err, &text);
            result = 1;
        }
    }
    Ok(result)
}

fn unset_gently(context: &mut Context<'_>, key: &[u8]) -> Result<()> {
    match super::config_apply(context.environment, context.repository, key, None, Pattern::Any, false) {
        Ok(()) | Err(Error::Status(5)) => Ok(()),
        Err(_) => {
            let mut text = b"could not unset '".to_vec();
            text.extend_from_slice(key);
            text.push(b'\'');
            Err(Error::Fatal(text))
        }
    }
}

fn set_gently(context: &mut Context<'_>, key: &[u8], value: Option<&[u8]>) -> Result<()> {
    match super::config_apply(context.environment, context.repository, key, value, Pattern::Any, false) {
        Ok(()) | Err(Error::Status(5)) => Ok(()),
        Err(_) => {
            let mut text = if value.is_some() { b"could not set '".to_vec() } else { b"could not unset '".to_vec() };
            text.extend_from_slice(key);
            text.push(b'\'');
            Err(Error::Fatal(text))
        }
    }
}

/// Upstream `handle_push_default`.
pub fn handle_push_default(context: &mut Context<'_>, old_name: &[u8], new_name: Option<&[u8]>) -> Result<()> {
    let found = context.repository.config.entries().iter().rev().find(|entry| {
        entry.key == b"remote.pushdefault" && entry.value.as_deref() == Some(old_name)
    });
    let Some(entry) = found else { return Ok(()) };
    let scope = entry.scope;
    if scope == crate::config::Scope::Command {
        return Ok(());
    }
    if matches!(scope, crate::config::Scope::Local | crate::config::Scope::Worktree) {
        return set_gently(context, b"remote.pushDefault", new_name);
    }
    let origin = match &entry.origin {
        crate::config::Origin::File { line, .. } => format!("file:{line}"),
        crate::config::Origin::Stdin { line } => format!("standard input:{line}"),
        crate::config::Origin::Blob { line, .. } => format!("blob:{line}"),
        crate::config::Origin::CommandLine => "command line".to_owned(),
    };
    let mut text = format!(
        "The {} configuration remote.pushDefault in:\n\t{}\nnow names the non-existent remote '",
        scope.name(),
        origin
    )
    .into_bytes();
    text.extend_from_slice(old_name);
    text.push(b'\'');
    warning_line(context.err, &text);
    Ok(())
}

/// Upstream `rm`.
pub fn remove(context: &mut Context<'_>, name: &[u8]) -> Result<u8> {
    let refs = Refs::open(context.repository)?;
    let odb = Odb::open(context.repository, context.environment, context.directory, &refs)?;
    let (remote, keep) = {
        let mut state = State::load(context.environment, context.repository, context.err)?;
        let remote = state.remote_get(context.environment, context.repository, context.hash, Some(name), context.err)?;
        let remote = match remote {
            Some(remote) if remote.configured_in_repo => remote,
            _ => {
                let mut text = b"No such remote: '".to_vec();
                text.extend_from_slice(name);
                text.push(b'\'');
                return Err(Error::Failed { message: text, status: 2 });
            }
        };
        let keep: Vec<Remote> = state
            .configured_remotes()
            .iter()
            .filter(|other| other.name != remote.name)
            .cloned()
            .collect();
        (remote, keep)
    };
    let branches_info = branch_infos(&context.repository.config, context.err)?;
    for info in &branches_info {
        if info.remote_name.as_deref() == Some(remote.name.as_slice()) {
            for suffix in [".remote", ".merge"] {
                let key = [&b"branch."[..], &info.name, suffix.as_bytes()].concat();
                unset_gently(context, &key)?;
            }
        }
        if info.push_remote_name.as_deref() == Some(remote.name.as_slice()) {
            let key = [&b"branch."[..], &info.name, b".pushremote"].concat();
            unset_gently(context, &key)?;
        }
    }
    let mut branches: Vec<Vec<u8>> = Vec::new();
    let mut skipped: Vec<Vec<u8>> = Vec::new();
    for reference in refs.list(b"refs/")? {
        let mut query = RefspecItem::query(None, Some(reference.name.clone()));
        if !find_tracking(&remote, &mut query)? {
            continue;
        }
        let mut used_by_other = false;
        for other in &keep {
            let mut query = RefspecItem::query(None, Some(reference.name.clone()));
            if find_tracking(other, &mut query)? {
                used_by_other = true;
                break;
            }
        }
        if used_by_other {
            continue;
        }
        if !reference.name.starts_with(b"refs/remotes/") {
            if reference.name.starts_with(b"refs/heads/") {
                skipped.push(abbrev_branch(&reference.name).to_vec());
            }
            continue;
        }
        branches.push(reference.name);
    }
    let mut result = 0u8;
    if !branches.is_empty() {
        let update = UpdateContext {
            repository: context.repository,
            environment: context.environment,
            odb: &odb,
        };
        let updates: Vec<RefUpdate> = branches
            .iter()
            .map(|name| RefUpdate {
                name: name.clone(),
                new: Some(NewValue::Deleted),
                old: None,
                symbolic: SymbolicPolicy::Replace,
                log: LogPolicy::Configured,
                message: b"remote: remove".to_vec(),
            })
            .collect();
        if let Err(error) = refs.update(updates, &update) {
            report_error(context.err, &error);
            result = 1;
        }
    }
    if !skipped.is_empty() {
        let note: &[u8] = if skipped.len() == 1 {
            b"Note: A branch outside the refs/remotes/ hierarchy was not removed;\nto delete it, use:\n"
        } else {
            b"Note: Some branches outside the refs/remotes/ hierarchy were not removed;\nto delete them, use:\n"
        };
        let _ = context.err.write_all(note);
        for name in &skipped {
            let mut line = b"  git branch -d ".to_vec();
            line.extend_from_slice(name);
            line.push(b'\n');
            let _ = context.err.write_all(&line);
        }
    }
    if result == 0 {
        let section = [&b"remote."[..], &remote.name].concat();
        let removed = super::config_rename_section(context.environment, context.repository, &section, None)?;
        if removed < 1 {
            let mut text = b"Could not remove config section '".to_vec();
            text.extend_from_slice(&section);
            text.push(b'\'');
            error_line(context.err, &text);
            return Ok(1);
        }
        handle_push_default(context, &remote.name, None)?;
    }
    Ok(result)
}

fn renamed_ref(name: &[u8], old: &[u8], new: &[u8]) -> Vec<u8> {
    let at = b"refs/remotes/".len();
    if name.len() >= at + old.len() {
        let mut out = Vec::with_capacity(name.len() - old.len() + new.len());
        out.extend_from_slice(&name[..at]);
        out.extend_from_slice(new);
        out.extend_from_slice(&name[at + old.len()..]);
        out
    } else {
        name.to_vec()
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn migrate_file(context: &mut Context<'_>, remote: &Remote) -> Result<u8> {
    let url_key = [&b"remote."[..], &remote.name, b".url"].concat();
    for url in &remote.url {
        super::config_apply(context.environment, context.repository, &url_key, Some(url), Pattern::Regex(b"^$"), false)?;
    }
    let push_key = [&b"remote."[..], &remote.name, b".push"].concat();
    for raw in remote.push.raw_items() {
        super::config_apply(context.environment, context.repository, &push_key, Some(&raw), Pattern::Regex(b"^$"), false)?;
    }
    let fetch_key = [&b"remote."[..], &remote.name, b".fetch"].concat();
    for raw in remote.fetch.raw_items() {
        super::config_apply(context.environment, context.repository, &fetch_key, Some(&raw), Pattern::Regex(b"^$"), false)?;
    }
    if !crate::BREAKING_CHANGES {
        let dir = match remote.origin {
            RemoteOrigin::Remotes => Some("remotes"),
            RemoteOrigin::Branches => Some("branches"),
            _ => None,
        };
        if let Some(dir) = dir {
            let path = context.repository.git_dir.join(dir).join(OsStr::from_bytes(&remote.name));
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    let mut text = b"unable to unlink '".to_vec();
                    text.extend_from_slice(path.as_os_str().as_bytes());
                    text.extend_from_slice(b"': ");
                    text.extend_from_slice(crate::error::errno_text(&error).as_bytes());
                    warning_line(context.err, &text);
                }
            }
        }
    }
    Ok(0)
}

struct RenamePlan {
    updates: Vec<RefUpdate>,
    /// Reflog entries a reftable transaction writes with the ref updates.
    reflog_writes: Vec<ReflogWrite>,
    logs: Vec<(Vec<u8>, Vec<u8>, Vec<crate::reflog::ReflogEntry>, Oid)>,
}

fn malformed_identity(line: &[u8]) -> Error {
    Error::Fatal(message([&"malformed committer identity '" as _, &line as _, &"'" as _]))
}

/// The reflog entry that records a remote rename, as upstream `rename_one_reflog`.
fn rename_log_entry(
    oid: Oid,
    committer_info: &[u8],
    old_ref: &[u8],
    new_ref: &[u8],
) -> Result<crate::reflog::ReflogEntry> {
    let split = ident::split_ident_line(committer_info)
        .ok_or_else(|| malformed_identity(committer_info))?;
    let date = split.date.ok_or_else(|| malformed_identity(committer_info))?;
    let time = std::str::from_utf8(date)
        .ok()
        .and_then(|date| date.parse().ok())
        .ok_or_else(|| malformed_identity(committer_info))?;
    let tz = split.tz.ok_or_else(|| malformed_identity(committer_info))?;
    let zone = std::str::from_utf8(tz)
        .ok()
        .and_then(|zone| zone.parse().ok())
        .ok_or_else(|| malformed_identity(committer_info))?;
    let mut committer = split.name.to_vec();
    committer.extend_from_slice(b" <");
    committer.extend_from_slice(split.mail);
    committer.push(b'>');
    let mut text = b"remote: renamed ".to_vec();
    text.extend_from_slice(old_ref);
    text.extend_from_slice(b" to ");
    text.extend_from_slice(new_ref);
    Ok(crate::reflog::ReflogEntry { old: oid, new: oid, committer, time, zone, message: text })
}

fn collect_ref_renames(
    context: &mut Context<'_>,
    old_name: &[u8],
    new_name: &[u8],
) -> Result<RenamePlan> {
    let refs = Refs::open(context.repository)?;
    let prefix = [&b"refs/remotes/"[..], old_name, b"/"].concat();
    let hash = context.hash;
    let reftable = context.repository.format.refs == RefFormat::Reftable;
    let mut plan = RenamePlan { updates: Vec::new(), reflog_writes: Vec::new(), logs: Vec::new() };
    let mut names: Vec<Vec<u8>> = Vec::new();
    for entry in refs.list_all(&prefix)? {
        names.push(match entry {
            Ok(reference) => reference.name,
            Err(unresolved) => unresolved.name,
        });
    }
    let mut reflog_index = 0u64;
    let mut committer: Option<Vec<u8>> = None;
    for name in names {
        let new_refname = renamed_ref(&name, old_name, new_name);
        let raw = refs.read(&name)?;
        let reflog_oid;
        match raw {
            Some(Target::Symbolic(target)) => {
                let new_target = renamed_ref(&target, old_name, new_name);
                plan.updates.push(RefUpdate {
                    name: name.clone(),
                    new: Some(NewValue::Deleted),
                    old: Some(OldValue::Symbolic(target)),
                    symbolic: SymbolicPolicy::Replace,
                    log: LogPolicy::Configured,
                    message: Vec::new(),
                });
                plan.updates.push(RefUpdate {
                    name: new_refname.clone(),
                    new: Some(NewValue::Symbolic(new_target)),
                    old: None,
                    symbolic: SymbolicPolicy::Replace,
                    log: LogPolicy::Never,
                    message: Vec::new(),
                });
                reflog_oid = Oid::null(hash);
            }
            Some(Target::Oid(oid)) => {
                plan.updates.push(RefUpdate {
                    name: name.clone(),
                    new: Some(NewValue::Deleted),
                    old: Some(OldValue::Oid(oid)),
                    symbolic: SymbolicPolicy::Replace,
                    log: LogPolicy::Configured,
                    message: Vec::new(),
                });
                plan.updates.push(RefUpdate {
                    name: new_refname.clone(),
                    new: Some(NewValue::Oid(oid)),
                    old: None,
                    symbolic: SymbolicPolicy::Replace,
                    log: LogPolicy::Never,
                    message: Vec::new(),
                });
                reflog_oid = oid;
            }
            _ => {
                let mut text = b"cannot rename reference '".to_vec();
                text.extend_from_slice(&name);
                text.extend_from_slice(b"' that cannot be read");
                return Err(Error::Fatal(text));
            }
        }
        if let Some(log) = refs.reflog(&name)? {
            if reftable {
                if committer.is_none() {
                    let settings = IdentSettings::from_config(&context.repository.config)?;
                    committer = Some(
                        ident::committer_info(context.environment, &settings, IdentFlags::NONE)
                            .map_err(ident::report_failure)?,
                    );
                }
                for entry in log.entries {
                    plan.reflog_writes.push(ReflogWrite {
                        name: new_refname.clone(),
                        entry,
                        index: reflog_index,
                    });
                    reflog_index += 1;
                }
                let line = committer.as_deref().unwrap_or_default();
                let entry = rename_log_entry(reflog_oid, line, &name, &new_refname)?;
                plan.reflog_writes.push(ReflogWrite {
                    name: new_refname.clone(),
                    entry,
                    index: reflog_index,
                });
                reflog_index += 1;
            } else {
                plan.logs.push((name, new_refname, log.entries, reflog_oid));
            }
        }
    }
    Ok(plan)
}

fn write_renamed_reflog(
    context: &mut Context<'_>,
    old_ref: &[u8],
    new_ref: &[u8],
    entries: &[crate::reflog::ReflogEntry],
    oid: Oid,
) -> Result<()> {
    let settings = IdentSettings::from_config(&context.repository.config)?;
    let committer = ident::committer_info(context.environment, &settings, IdentFlags::NONE)
        .map_err(ident::report_failure)?;
    let mut contents = Vec::new();
    for entry in entries {
        entry.write_to(&mut contents);
    }
    contents.extend_from_slice(oid.to_string().as_bytes());
    contents.push(b' ');
    contents.extend_from_slice(oid.to_string().as_bytes());
    contents.push(b' ');
    contents.extend_from_slice(&committer);
    contents.extend_from_slice(b"\tremote: renamed ");
    contents.extend_from_slice(old_ref);
    contents.extend_from_slice(b" to ");
    contents.extend_from_slice(new_ref);
    contents.push(b'\n');
    let path = crate::reflog::write::files_path(context.repository, new_ref)?;
    let sharing = Sharing::from_config(&context.repository.config)?;
    crate::repo::create_parents(&path, sharing)
        .map_err(|error| Error::io("unable to create directory for", &path, &error))?;
    let mut lock = Lock::acquire(&path, LockOptions { sharing, ..LockOptions::default() })?;
    lock.write_all(&contents).map_err(|error| Error::io("unable to append to", &path, &error))?;
    lock.commit().map_err(|error| Error::io("unable to write reflog", &path, &error))?;
    Ok(())
}

fn error_text(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Failed { message: text, .. } => text.clone(),
        Error::Unsupported(what) => what.clone(),
        Error::Usage { text, .. } => text.clone(),
        Error::Status(status) => format!("status {status}").into_bytes(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}

fn print_advice(err: &mut dyn Write, text: &[u8]) {
    let mut rest = text;
    while !rest.is_empty() {
        let (line, tail) = match rest.iter().position(|&byte| byte == b'\n') {
            Some(at) => (&rest[..at], &rest[at + 1..]),
            None => (rest, &rest[rest.len()..]),
        };
        let _ = err.write_all(b"hint:");
        if !line.is_empty() {
            let _ = err.write_all(b" ");
            let _ = err.write_all(line);
        }
        let _ = err.write_all(b"\n");
        rest = tail;
    }
}

const CONFLICTING_REFS_ADVICE: &[u8] = b"The remote you are trying to rename has conflicting references in the\nnew target refspec. This is most likely caused by you trying to nest\na remote into itself, e.g. by renaming 'parent' into 'parent/child'\nor by unnesting a remote, e.g. the other way round.\n\nIf that is the case, you can address this by first renaming the\nremote to a different name.";

/// Upstream `mv`.
pub fn rename(
    context: &mut Context<'_>,
    old_name: &[u8],
    new_name: &[u8],
    show_progress: bool,
) -> Result<u8> {
    let mut state = State::load(context.environment, context.repository, context.err)?;
    let old_remote = match state.remote_get(context.environment, context.repository, context.hash, Some(old_name), context.err)? {
        Some(remote) if remote.configured_in_repo => remote,
        _ => {
            let mut text = b"No such remote: '".to_vec();
            text.extend_from_slice(old_name);
            text.push(b'\'');
            return Err(Error::Failed { message: text, status: 2 });
        }
    };
    if old_name == new_name && old_remote.origin != RemoteOrigin::Config {
        return migrate_file(context, &old_remote);
    }
    let new_remote = state.remote_get(context.environment, context.repository, context.hash, Some(new_name), context.err)?;
    if remote_is_configured(new_remote.as_ref(), true) {
        return Err(Error::Failed {
            message: [&b"remote "[..], new_name, b" already exists."].concat(),
            status: 3,
        });
    }
    if !valid_remote_name(new_name, context.hash) {
        return Err(Error::Fatal([&b"'"[..], new_name, b"' is not a valid remote name"].concat()));
    }
    let old_context = [&b":refs/remotes/"[..], old_name, b"/"].concat();
    let refspecs_need_update = old_remote.fetch.raw_items().iter().any(|raw| find_bytes(raw, &old_context).is_some());
    let plan = if refspecs_need_update {
        Some(collect_ref_renames(context, old_name, new_name)?)
    } else {
        None
    };
    let old_section = [&b"remote."[..], old_name].concat();
    let new_section = [&b"remote."[..], new_name].concat();
    let renamed = super::config_rename_section(context.environment, context.repository, &old_section, Some(&new_section))?;
    if renamed < 1 {
        let mut text = b"Could not rename config section '".to_vec();
        text.extend_from_slice(&old_section);
        text.extend_from_slice(b"' to '");
        text.extend_from_slice(&new_section);
        text.push(b'\'');
        error_line(context.err, &text);
        return Ok(1);
    }
    let refs = Refs::open(context.repository)?;
    let odb = Odb::open(context.repository, context.environment, context.directory, &refs)?;
    let update_ctx = UpdateContext {
        repository: context.repository,
        environment: context.environment,
        odb: &odb,
    };
    let mut progress = if refspecs_need_update && show_progress {
        Some(crate::progress::Progress::start_delayed(
            context.environment,
            b"Renaming remote references".to_vec(),
            None,
        )?)
    } else {
        None
    };
    let mut transaction = None;
    if let Some(plan) = plan.as_ref() {
        let mut tx = refs.transaction(&update_ctx);
        let mut failed: Option<Vec<u8>> = None;
        for update in &plan.updates {
            match tx.add(update.clone()) {
                Ok(()) => {}
                Err(crate::refs::AddFailure::Error(error)) => {
                    failed = Some(error_text(&error));
                    break;
                }
                Err(crate::refs::AddFailure::Rejected(rejected)) => {
                    failed = Some(rejected.details);
                    break;
                }
            }
        }
        if failed.is_none() {
            for write in &plan.reflog_writes {
                if let Err(error) = tx.add_reflog(write.clone()) {
                    failed = Some(error_text(&error));
                    break;
                }
            }
        }
        if failed.is_none() {
            if let Err(error) = tx.prepare() {
                failed = Some(error_text(&error));
            }
        }
        if let Some(text) = failed {
            let mut line = b"renaming remote references failed: ".to_vec();
            line.extend_from_slice(&text);
            error_line(context.err, &line);
            print_advice(context.err, CONFLICTING_REFS_ADVICE);
            return Err(Error::Status(128));
        }
        transaction = Some(tx);
    }
    if !old_remote.fetch.items.is_empty() {
        let key = [&b"remote."[..], new_name, b".fetch"].concat();
        match super::config_apply(context.environment, context.repository, &key, None, Pattern::Any, true) {
            Ok(()) | Err(Error::Status(5)) => {}
            Err(error) => return Err(error),
        }
        for raw in old_remote.fetch.raw_items() {
            let value = if let Some(at) = find_bytes(&raw, &old_context) {
                let splice_at = at + b":refs/remotes/".len();
                let end = splice_at + old_name.len();
                let mut out = raw[..splice_at].to_vec();
                out.extend_from_slice(new_name);
                out.extend_from_slice(&raw[end..]);
                out
            } else {
                let mut warn = b"Not updating non-default fetch refspec\n\t".to_vec();
                warn.extend_from_slice(&raw);
                warn.extend_from_slice(b"\n\tPlease update the configuration manually if necessary.");
                warning_line(context.err, &warn);
                raw
            };
            super::config_apply(
                context.environment,
                context.repository,
                &key,
                Some(&value),
                Pattern::Regex(b"^$"),
                false,
            )?;
        }
    }
    let branches_info = branch_infos(&context.repository.config, context.err)?;
    for info in &branches_info {
        if info.remote_name.as_deref() == Some(old_name) {
            let key = [&b"branch."[..], &info.name, b".remote"].concat();
            set_gently(context, &key, Some(new_name))?;
        }
        if info.push_remote_name.as_deref() == Some(old_name) {
            let key = [&b"branch."[..], &info.name, b".pushRemote"].concat();
            set_gently(context, &key, Some(new_name))?;
        }
    }
    if let Some(plan) = plan.as_ref() {
        if let Some(tx) = transaction.as_mut() {
            if let Err(error) = tx.commit() {
                let mut text = b"renaming remote refs failed: ".to_vec();
                text.extend_from_slice(&error_text(&error));
                return Err(Error::Fatal(text));
            }
        }
        for (old_ref, new_ref, entries, oid) in &plan.logs {
            write_renamed_reflog(context, old_ref, new_ref, entries, *oid)?;
        }
        if let Some(progress) = progress.take() {
            progress.stop(context.err);
        }
        handle_push_default(context, old_name, Some(new_name))?;
    }
    Ok(0)
}

