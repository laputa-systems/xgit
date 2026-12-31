//! Mapping the advertised refs and updating the destination refs and HEAD.

use std::io::Write;

use crate::environment::Environment;
use crate::error::message;
use crate::odb::{Odb, Tag};
use crate::oid::{HashKind, Oid};
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, SymbolicPolicy, UpdateContext};
use crate::remote::{self, FetchRef, RefList};
use crate::repository::Repository;
use crate::{Error, Result};

pub fn find_remote_branch<'a>(refs: &'a [FetchRef], branch: &[u8]) -> Option<&'a FetchRef> {
    let mut full = b"refs/heads/".to_vec();
    full.extend_from_slice(branch);
    if let Some(found) = remote::find_ref_by_name(refs, &full) {
        return Some(found);
    }
    let mut full = b"refs/tags/".to_vec();
    full.extend_from_slice(branch);
    remote::find_ref_by_name(refs, &full)
}

pub fn guess_remote_head_single(
    environment: &Environment,
    repository: &Repository,
    head: Option<&FetchRef>,
    refs: &[FetchRef],
) -> Result<Option<FetchRef>> {
    let Some(head) = head else { return Ok(None) };
    if let Some(target) = &head.symref {
        return Ok(remote::find_ref_by_name(refs, target).cloned());
    }
    let default = crate::refname::default_branch(environment, &repository.config)?;
    let mut default_ref = b"refs/heads/".to_vec();
    default_ref.extend_from_slice(&default);
    if let Some(found) = remote::find_ref_by_name(refs, &default_ref)
        && found.old_oid == head.old_oid
    {
        return Ok(Some(found.clone()));
    }
    if let Some(found) = remote::find_ref_by_name(refs, b"refs/heads/master")
        && found.old_oid == head.old_oid
    {
        return Ok(Some(found.clone()));
    }
    Ok(refs
        .iter()
        .find(|reference| {
            reference.name != head.name
                && reference.name.starts_with(b"refs/heads/")
                && reference.old_oid == head.old_oid
        })
        .cloned())
}

pub struct CloneHeadOptions {
    pub wants_head: bool,
    pub single_branch: bool,
    pub option_branch: Option<Vec<u8>>,
}

/// Upstream `wanted_peer_refs`. `refs` is `None` when the transport advertised nothing.
pub fn wanted_peer_refs(
    environment: &Environment,
    repository: &Repository,
    local_refs: &Refs,
    hash: HashKind,
    refs: Option<&[FetchRef]>,
    refspec: &RefList,
    options: &CloneHeadOptions,
    err: &mut dyn Write,
) -> Result<Option<Vec<FetchRef>>> {
    let Some(refs) = refs else { return Ok(None) };
    let mut mapped: Vec<FetchRef> = Vec::new();
    let mut source_refs: Option<Vec<FetchRef>> = None;
    if options.wants_head {
        if let Some(head) = remote::find_ref_by_name(refs, b"HEAD") {
            let mut head = head.clone();
            head.peer_ref = None;
            mapped.push(head);
        }
        if options.single_branch {
            let head = remote::find_ref_by_name(refs, b"HEAD");
            let guessed = guess_remote_head_single(environment, repository, head, refs)?;
            source_refs = Some(guessed.into_iter().collect());
        }
    } else if options.single_branch {
        let branch = options.option_branch.clone().unwrap_or_default();
        source_refs = Some(find_remote_branch(refs, &branch).cloned().into_iter().collect());
    }
    let source_slice: &[FetchRef] = source_refs.as_deref().unwrap_or(refs);
    for item in &refspec.items {
        // get_fetch_map works on a slice; a temporary vector collects each spec's matches.
        remote::get_fetch_map(source_slice, item, &mut mapped, false, local_refs, hash, err)?;
    }
    // Keep only entries that still have a peer ref or were the HEAD entry added above.
    if mapped.is_empty() {
        return Ok(None);
    }
    Ok(Some(mapped))
}

fn update_error(error: Error) -> Error {
    match error {
        Error::Status(_) => Error::fatal("unable to update refs"),
        other => other,
    }
}

pub fn write_remote_refs(
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    mapped: &[FetchRef],
    msg: &[u8],
) -> Result<()> {
    let context = UpdateContext { repository, environment, odb };
    let mut updates = Vec::new();
    for reference in mapped {
        let Some(peer) = &reference.peer_ref else { continue };
        if reference.old_oid.is_null() {
            return Err(Error::fatal(message([
                &"'" as _,
                &peer.name as _,
                &"' has neither a valid OID nor a target" as _,
            ])));
        }
        updates.push(RefUpdate {
            name: peer.name.clone(),
            new: Some(NewValue::Oid(reference.old_oid)),
            old: Some(OldValue::Missing),
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: msg.to_vec(),
        });
    }
    if updates.is_empty() {
        return Ok(());
    }
    refs.update_initial(updates, &context).map_err(update_error)
}

pub fn write_followtags(
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    advertised: &[FetchRef],
    msg: &[u8],
) -> Result<()> {
    let context = UpdateContext { repository, environment, odb };
    for reference in advertised {
        if !reference.name.starts_with(b"refs/tags/") || reference.name.ends_with(b"^{}") {
            continue;
        }
        if !odb.exists(&reference.old_oid).map_err(Error::from)? {
            continue;
        }
        refs.update(
            vec![RefUpdate {
                name: reference.name.clone(),
                new: Some(NewValue::Oid(reference.old_oid)),
                old: None,
                symbolic: SymbolicPolicy::Follow,
                log: LogPolicy::Configured,
                message: msg.to_vec(),
            }],
            &context,
        )
        .map_err(update_error)?;
    }
    Ok(())
}

fn update_symref(
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    name: &[u8],
    target: &[u8],
    msg: Option<&[u8]>,
) -> Result<()> {
    let context = UpdateContext { repository, environment, odb };
    let update = RefUpdate {
        name: name.to_vec(),
        new: Some(NewValue::Symbolic(target.to_vec())),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: if msg.is_some() { LogPolicy::Configured } else { LogPolicy::Never },
        message: msg.unwrap_or_default().to_vec(),
    };
    refs.update(vec![update], &context).map_err(update_error)
}

#[allow(clippy::too_many_arguments)]
pub fn update_remote_refs(
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    advertised: &[FetchRef],
    mapped: &[FetchRef],
    remote_head_points_at: Option<&FetchRef>,
    branch_top: &[u8],
    msg: &[u8],
    check_connectivity: bool,
    progress: bool,
    single_branch: bool,
    option_tags: bool,
    bare: bool,
) -> Result<()> {
    if check_connectivity {
        let roots: Vec<Oid> = mapped
            .iter()
            .filter(|reference| reference.peer_ref.is_some())
            .map(|reference| reference.old_oid)
            .collect();
        let connected = crate::fetch::connectivity::check_connected(
            odb,
            repository,
            environment,
            &repository.git_dir,
            &roots,
            &crate::fetch::connectivity::Options {
                is_deepening_fetch: false,
                allow_promisor: odb.has_promisor_remote(),
                quiet: true,
                shallow_file: None,
            },
        )?;
        if !connected {
            let _ = progress;
            return Err(Error::fatal("remote did not send all necessary objects"));
        }
    }
    write_remote_refs(environment, repository, refs, odb, mapped, msg)?;
    if single_branch && option_tags {
        write_followtags(environment, repository, refs, odb, advertised, msg)?;
    }
    if let Some(remote_head) = remote_head_points_at
        && remote_head.peer_ref.is_some()
        && !bare
    {
        let mut head_ref = branch_top.to_vec();
        head_ref.extend_from_slice(b"HEAD");
        let target = &remote_head.peer_ref.as_ref().unwrap().name;
        update_symref(environment, repository, refs, odb, &head_ref, target, Some(msg))
            .map_err(|_| Error::fatal(message([&"unable to update " as _, &head_ref as _])))?;
    }
    Ok(())
}

fn peel_to_commit(odb: &Odb, oid: &Oid, name: &[u8], err: &mut dyn Write) -> Result<Oid> {
    let mut current = *oid;
    for _ in 0..100 {
        let Some(object) = odb.read(&current).map_err(Error::from)? else {
            return Err(Error::fatal(message([&"could not parse " as _, &name as _])));
        };
        match object.kind {
            crate::object::ObjectKind::Tag => {
                let Some(tag) = Tag::parse(&current, &object.data)? else {
                    return Err(Error::fatal(message([&"could not parse " as _, &name as _])));
                };
                current = tag.target;
            }
            crate::object::ObjectKind::Commit => return Ok(current),
            kind => {
                let line = format!("error: object {current} is a {}, not a commit\n", kind.name()).into_bytes();
                let _ = err.write_all(&line);
                return Err(Error::fatal(message([&"could not parse " as _, &name as _])));
            }
        }
    }
    Err(Error::fatal(message([&"could not parse " as _, &name as _])))
}

#[allow(clippy::too_many_arguments)]
pub fn update_head(
    environment: &Environment,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    our: Option<&FetchRef>,
    remote: Option<&FetchRef>,
    unborn: Option<&[u8]>,
    msg: &[u8],
    detach: bool,
    bare: bool,
    remote_name: &[u8],
    err: &mut dyn Write,
) -> Result<()> {
    let context = UpdateContext { repository, environment, odb };
    if let Some(our) = our
        && !detach
        && let Some(head) = our.name.strip_prefix(b"refs/heads/")
    {
        update_symref(environment, repository, refs, odb, b"HEAD", &our.name, None)
            .map_err(|_| Error::fatal("unable to update HEAD"))?;
        if !bare {
            refs.update(
                vec![RefUpdate {
                    name: b"HEAD".to_vec(),
                    new: Some(NewValue::Oid(our.old_oid)),
                    old: None,
                    symbolic: SymbolicPolicy::Follow,
                    log: LogPolicy::Configured,
                    message: msg.to_vec(),
                }],
                &context,
            )
            .map_err(update_error)?;
            crate::remote::install_branch_config(environment, repository, head, Some(remote_name), &our.name)?;
        }
    } else if let Some(our) = our {
        let commit = peel_to_commit(odb, &our.old_oid, &our.name, err)?;
        refs.update(
            vec![RefUpdate {
                name: b"HEAD".to_vec(),
                new: Some(NewValue::Oid(commit)),
                old: None,
                symbolic: SymbolicPolicy::Replace,
                log: LogPolicy::Configured,
                message: msg.to_vec(),
            }],
            &context,
        )
        .map_err(update_error)?;
    } else if let Some(remote) = remote {
        refs.update(
            vec![RefUpdate {
                name: b"HEAD".to_vec(),
                new: Some(NewValue::Oid(remote.old_oid)),
                old: None,
                symbolic: SymbolicPolicy::Replace,
                log: LogPolicy::Configured,
                message: msg.to_vec(),
            }],
            &context,
        )
        .map_err(update_error)?;
    } else if let Some(unborn) = unborn
        && let Some(head) = unborn.strip_prefix(b"refs/heads/")
    {
        update_symref(environment, repository, refs, odb, b"HEAD", unborn, None)
            .map_err(|_| Error::fatal("unable to update HEAD"))?;
        if !bare {
            crate::remote::install_branch_config(environment, repository, head, Some(remote_name), unborn)?;
        }
    }
    Ok(())
}

/// Upstream `branch_top`.
pub fn branch_top(bare: bool, mirror: bool, revision: Option<&[u8]>, remote_name: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let source_ref_prefix: Vec<u8> = if mirror { b"refs/".to_vec() } else { b"refs/heads/".to_vec() };
    let mut top = Vec::new();
    if bare {
        top.extend_from_slice(&source_ref_prefix);
    } else if revision.is_none() {
        top.extend_from_slice(b"refs/remotes/");
        top.extend_from_slice(remote_name);
        top.push(b'/');
    }
    (source_ref_prefix, top)
}

