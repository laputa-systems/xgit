//! Tracking branch lookup and the tracking summary `git checkout` prints after a switch.
//!
//! Ported from upstream `checkout.c` (`unique_tracking_name`) and the branch comparison
//! of `remote.c`.

use crate::advice::Topic;
use crate::config::Config;
use crate::oid::Oid;
use crate::refspec::{Refspec, RefspecItem};
use crate::refs::Resolution;
use crate::wt_status::{AheadBehind, TrackingContext, format_tracking_info_with};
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

/// Upstream `report_tracking`.
pub fn report_tracking(session: &mut Session<'_, '_>, branch: &[u8]) -> Result<()> {
    let name = if branch == b"HEAD" {
        let Some(current) = current_branch_short(session)? else { return Ok(()) };
        current
    } else {
        branch.to_vec()
    };
    let advice = crate::advice::Advice::load(session.environment, &session.repository.config)?;
    let context = TrackingContext {
        repository: session.repository,
        environment: session.environment,
        refs: session.refs,
        odb: session.odb,
        hints: advice.is_enabled(Topic::StatusHints),
    };
    let Some(text) = format_tracking_info_with(&context, &name, AheadBehind::Full, true)? else {
        return Ok(());
    };
    session.write_out(&text);
    Ok(())
}
