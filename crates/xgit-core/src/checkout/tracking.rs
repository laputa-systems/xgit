//! Tracking branch lookup and the tracking summary `git checkout` prints after a switch.
//!
//! Ported from upstream `checkout.c` (`unique_tracking_name`) and the branch comparison
//! of `remote.c`.

use std::collections::HashSet;

use crate::advice::Topic;
use crate::config::Config;
use crate::oid::Oid;
use crate::refspec::{Refspec, RefspecItem};
use crate::refs::Resolution;
use crate::Result;

use super::Session;

struct Remote {
    name: Vec<u8>,
    fetch: Refspec,
}

fn split_key<'a>(key: &'a [u8], section: &[u8]) -> Option<(Option<&'a [u8]>, &'a [u8])> {
    let dot = key.iter().position(|&byte| byte == b'.')?;
    if !key[..dot].eq_ignore_ascii_case(section) {
        return None;
    }
    let rest = &key[dot + 1..];
    match rest.iter().rposition(|&byte| byte == b'.') {
        Some(last) => Some((Some(&rest[..last]), &rest[last + 1..])),
        None => Some((None, rest)),
    }
}

fn remotes(config: &Config, hash: crate::oid::HashKind) -> Result<Vec<Remote>> {
    let mut found: Vec<Remote> = Vec::new();
    for entry in config.entries() {
        let Some((Some(name), subkey)) = split_key(&entry.key, b"remote") else { continue };
        if name.is_empty() || name.first() == Some(&b'/') {
            continue;
        }
        let index = match found.iter().position(|remote| remote.name == name) {
            Some(index) => index,
            None => {
                found.push(Remote { name: name.to_vec(), fetch: Refspec::new_fetch(hash) });
                found.len() - 1
            }
        };
        if subkey.eq_ignore_ascii_case(b"fetch") {
            found[index].fetch.append(entry.string()?)?;
        }
    }
    Ok(found)
}

/// Upstream `unique_tracking_name`, with the names of the remotes that matched.
pub struct TrackingName {
    pub dst_ref: Option<Vec<u8>>,
    pub oid: Option<Oid>,
    pub matches: usize,
    pub remote_names: Vec<Vec<u8>>,
}

pub fn unique_tracking_name(session: &Session<'_, '_>, name: &[u8], dwim_remotes: bool) -> Result<TrackingName> {
    let config = &session.repository.config;
    let hash = session.repository.format.hash;
    let default_remote = config.string("checkout.defaultremote")?.map(<[u8]>::to_vec);
    let src_ref = [b"refs/heads/".as_slice(), name].concat();
    let mut result = TrackingName { dst_ref: None, oid: None, matches: 0, remote_names: Vec::new() };
    let mut default_dst: Option<(Vec<u8>, Oid)> = None;
    for remote in remotes(config, hash)? {
        let mut query = RefspecItem::query(Some(src_ref.clone()), None);
        if !remote.fetch.find_match(&mut query)? {
            continue;
        }
        let Some(dst) = query.dst else { continue };
        let Resolution::Found { oid, .. } = session.refs.resolve(&dst)? else { continue };
        result.matches += 1;
        if dwim_remotes {
            result.remote_names.push(remote.name.clone());
        }
        if default_remote.as_deref() == Some(remote.name.as_slice()) {
            default_dst = Some((dst.clone(), oid));
        }
        if result.dst_ref.is_none() {
            result.dst_ref = Some(dst);
            result.oid = Some(oid);
        }
    }
    if result.matches == 1 {
        return Ok(result);
    }
    result.dst_ref = None;
    result.oid = None;
    if let Some((dst, oid)) = default_dst {
        result.dst_ref = Some(dst);
        result.oid = Some(oid);
    }
    Ok(result)
}

/// The upstream branch of a local branch, or `None` when it has none.
pub fn upstream_for_branch(session: &Session<'_, '_>, branch: &[u8]) -> Result<Option<Vec<u8>>> {
    let config = &session.repository.config;
    let mut remote: Option<Vec<u8>> = None;
    let mut merges: Vec<Vec<u8>> = Vec::new();
    for entry in config.entries() {
        let Some((Some(name), subkey)) = split_key(&entry.key, b"branch") else { continue };
        if name != branch {
            continue;
        }
        if subkey.eq_ignore_ascii_case(b"remote") {
            remote = Some(entry.string()?.to_vec());
        } else if subkey.eq_ignore_ascii_case(b"merge") {
            merges.push(entry.string()?.to_vec());
        }
    }
    let (Some(remote), Some(merge)) = (remote, merges.into_iter().next()) else { return Ok(None) };
    if remote != b"." {
        let hash = session.repository.format.hash;
        for configured in remotes(config, hash)? {
            if configured.name != remote {
                continue;
            }
            let mut query = RefspecItem::query(Some(merge.clone()), None);
            if configured.fetch.find_match(&mut query)?
                && let Some(dst) = query.dst
            {
                return Ok(Some(dst));
            }
        }
        return Ok(None);
    }
    let names = session.names();
    let found = names.dwim_ref(&merge)?;
    if found.len() == 1 {
        return Ok(Some(found[0].0.clone()));
    }
    Ok(Some(merge))
}

fn current_branch_short(session: &Session<'_, '_>) -> Result<Option<Vec<u8>>> {
    let mut name = b"HEAD".to_vec();
    for _ in 0..5 {
        match session.refs.read(&name)? {
            Some(crate::refs::Target::Symbolic(next)) => name = next,
            Some(crate::refs::Target::Oid(_)) => return Ok(None),
            Some(crate::refs::Target::Broken) | None => {
                if name == b"HEAD" {
                    return Ok(None);
                }
                break;
            }
        }
    }
    Ok(name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec))
}

fn ancestors(session: &Session<'_, '_>, start: Oid) -> Result<HashSet<Oid>> {
    let mut seen = HashSet::new();
    let mut stack = vec![start];
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) {
            continue;
        }
        let Some(commit) = session.odb.commit(&oid)? else { continue };
        stack.extend(commit.parents);
    }
    Ok(seen)
}

fn counts_between(session: &Session<'_, '_>, ours: Oid, theirs: Oid) -> Result<(u32, u32)> {
    let our_set = ancestors(session, ours)?;
    let their_set = ancestors(session, theirs)?;
    let ahead = our_set.iter().filter(|oid| !their_set.contains(*oid)).count() as u32;
    let behind = their_set.iter().filter(|oid| !our_set.contains(*oid)).count() as u32;
    Ok((ahead, behind))
}

/// Upstream `report_tracking`.
pub fn report_tracking(session: &mut Session<'_, '_>, branch: &[u8]) -> Result<()> {
    let name = if branch == b"HEAD" {
        let Some(current) = current_branch_short(session)? else { return Ok(()) };
        current
    } else {
        branch.to_vec()
    };
    let Some(upstream) = upstream_for_branch(session, &name)? else { return Ok(()) };
    let Resolution::Found { oid: their_oid, .. } = session.refs.resolve(&upstream)? else { return Ok(()) };
    let branch_ref = [b"refs/heads/".as_slice(), &name].concat();
    let Resolution::Found { oid: our_oid, .. } = session.refs.resolve(&branch_ref)? else { return Ok(()) };
    let short = session.refs.shorten(&upstream, false)?;
    let advice = crate::advice::Advice::load(session.environment, &session.repository.config)?;
    let mut text = Vec::new();
    if our_oid == their_oid {
        text.extend_from_slice(b"Your branch is up to date with '");
        text.extend_from_slice(&short);
        text.extend_from_slice(b"'.\n");
    } else {
        let (ours, theirs) = counts_between(session, our_oid, their_oid)?;
        if theirs == 0 {
            text.extend_from_slice(b"Your branch is ahead of '");
            text.extend_from_slice(&short);
            if ours == 1 {
                text.extend_from_slice(b"' by 1 commit.\n");
            } else {
                text.extend_from_slice(b"' by ");
                text.extend_from_slice(ours.to_string().as_bytes());
                text.extend_from_slice(b" commits.\n");
            }
            if advice.is_enabled(Topic::StatusHints) {
                text.extend_from_slice(b"  (use \"git push\" to publish your local commits)\n");
            }
        } else if ours == 0 {
            text.extend_from_slice(b"Your branch is behind '");
            text.extend_from_slice(&short);
            if theirs == 1 {
                text.extend_from_slice(b"' by 1 commit, and can be fast-forwarded.\n");
            } else {
                text.extend_from_slice(b"' by ");
                text.extend_from_slice(theirs.to_string().as_bytes());
                text.extend_from_slice(b" commits, and can be fast-forwarded.\n");
            }
            if advice.is_enabled(Topic::StatusHints) {
                text.extend_from_slice(b"  (use \"git pull\" to update your local branch)\n");
            }
        } else {
            text.extend_from_slice(b"Your branch and '");
            text.extend_from_slice(&short);
            text.extend_from_slice(b"' have diverged,\nand have ");
            text.extend_from_slice(ours.to_string().as_bytes());
            text.extend_from_slice(b" and ");
            text.extend_from_slice(theirs.to_string().as_bytes());
            if ours + theirs == 1 {
                text.extend_from_slice(b" different commit each, respectively.\n");
            } else {
                text.extend_from_slice(b" different commits each, respectively.\n");
            }
            if advice.is_enabled(Topic::StatusHints) {
                text.extend_from_slice(b"  (use \"git pull\" if you want to integrate the remote branch with yours)\n");
            }
        }
    }
    session.write_out(&text);
    Ok(())
}

