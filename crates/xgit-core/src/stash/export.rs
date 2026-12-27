//! `git stash export` and `git stash import`.

use std::path::Path;

use crate::commit_object::Commit as CommitObject;
use crate::environment::Environment;
use crate::error::message;
use crate::loose;
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{RefUpdate, Refs, SymbolicPolicy};
use crate::repository::Repository;
use crate::{Error, Result};

use super::{
    Identity, check_stash_topology, failed, parse_stash_revision, store_stash, update_context,
    write_commit,
};

const EXPORT_BASE_IDENT: &[u8] = b"git stash <git@stash> 1000684800 +0000";

fn fixed_identity() -> Identity {
    Identity { author: EXPORT_BASE_IDENT.to_vec(), committer: EXPORT_BASE_IDENT.to_vec() }
}

fn resolve_commit(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    rev: &[u8],
    quiet: bool,
) -> Result<Option<Oid>> {
    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let options = NameOptions { hint: Hint::Any, quiet, ..NameOptions::default() };
    match names.resolve(rev, &options) {
        Ok(Answer::Found(named)) => {
            match odb.read_peeled(&named.oid, ObjectKind::Commit)? {
                Some((oid, _)) => Ok(Some(oid)),
                None => Ok(None),
            }
        }
        Ok(_) => Ok(None),
        Err(Error::Status(_)) if quiet => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_commit_parts(odb: &Odb, oid: &Oid) -> Result<Option<(Vec<u8>, Vec<u8>, Vec<u8>)>> {
    let Some((_, object)) = odb.read_peeled(oid, ObjectKind::Commit)? else { return Ok(None) };
    let commit = CommitObject::parse(&object.data, odb.hash())?;
    Ok(Some((commit.author, commit.committer, commit.message)))
}

fn complete_line(mut message: Vec<u8>) -> Vec<u8> {
    if !message.ends_with(b"\n") {
        message.push(b'\n');
    }
    message
}

fn selected_stashes(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    arguments: &[Vec<u8>],
) -> Result<Vec<Oid>> {
    let mut items = Vec::new();
    if arguments.is_empty() {
        let log = refs.reflog(super::REF_STASH)?.unwrap_or_default();
        for entry in log.entries.iter().rev() {
            if entry.new.is_null() {
                continue;
            }
            let Some(oid) = odb
                .read_peeled(&entry.new, ObjectKind::Commit)?
                .map(|(oid, _)| oid)
            else {
                continue;
            };
            if !check_stash_topology(odb, &oid)? {
                return Err(failed(message([
                    &oid.to_string().as_bytes() as _,
                    &" does not look like a stash commit" as _,
                ])));
            }
            items.push(oid);
        }
    } else {
        for argument in arguments {
            let Some(revision) = parse_stash_revision(refs, Some(argument))? else {
                return Err(failed(message([&"unable to find stash entry " as _, argument as _])));
            };
            let Some(oid) = resolve_commit(repository, environment, refs, odb, directory, &revision, true)? else {
                return Err(failed(message([&"unable to find stash entry " as _, argument as _])));
            };
            if !check_stash_topology(odb, &oid)? {
                return Err(failed(message([
                    &revision as _,
                    &" does not look like a stash commit" as _,
                ])));
            }
            items.push(oid);
        }
    }
    items.reverse();
    Ok(items)
}


/// Upstream `do_export_stash`. Returns the id to print when `reference` is `None`.
#[allow(clippy::too_many_arguments)]
pub fn export_stash(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    reference: Option<&[u8]>,
    arguments: &[Vec<u8>],
) -> Result<Oid> {
    let identity = fixed_identity();
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    let empty = crate::object::hash_object(odb.hash(), ObjectKind::Tree, b"")?;
    let mut previous = write_commit(&writer, empty, &[], b"", &identity)?;
    let items = selected_stashes(repository, environment, refs, odb, directory, arguments)?;
    for stash in items {
        let Some((author, committer, message)) = read_commit_parts(odb, &stash)? else {
            return Err(failed(message([&"could not read commit " as _, &stash.to_string().as_bytes() as _])));
        };
        let mut text = b"git stash: ".to_vec();
        text.extend_from_slice(&message);
        let text = complete_line(text);
        let identity = Identity { author, committer };
        previous = write_commit(&writer, empty, &[previous, stash], &text, &identity)?;
    }
    match reference {
        Some(name) => {
            let update = RefUpdate {
                name: name.to_vec(),
                new: Some(crate::refs::NewValue::Oid(previous)),
                old: None,
                symbolic: SymbolicPolicy::Follow,
                log: crate::refs::LogPolicy::Configured,
                message: Vec::new(),
            };
            let context = update_context(repository, environment, odb);
            refs.update(vec![update], &context)?;
        }
        None => {}
    }
    Ok(previous)
}

/// Upstream `do_import_stash`.
pub fn import_stash(
    repository: &Repository,
    environment: &Environment,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    rev: &[u8],
) -> Result<()> {
    let Some(chain) = resolve_commit(repository, environment, refs, odb, directory, rev, false)? else {
        return Err(failed(message([&"not a valid revision: " as _, &rev as _])));
    };
    let empty = crate::object::hash_object(odb.hash(), ObjectKind::Tree, b"")?;
    let mut current = chain;
    let mut items: Vec<(Oid, Vec<u8>)> = Vec::new();
    loop {
        let Some((_, object)) = odb.read_peeled(&current, ObjectKind::Commit)? else {
            return Err(failed(message([&"not a commit: " as _, &rev as _])));
        };
        let commit = CommitObject::parse(&object.data, odb.hash())?;
        if commit.tree != empty || !(commit.parents.is_empty() || commit.parents.len() == 2) {
            return Err(failed(message([
                &current.to_string().as_bytes() as _,
                &" is not a valid exported stash commit" as _,
            ])));
        }
        if commit.parents.is_empty() {
            if commit.author != EXPORT_BASE_IDENT || commit.committer != EXPORT_BASE_IDENT {
                return Err(failed(message([
                    &"found root commit " as _,
                    &current.to_string().as_bytes() as _,
                    &" with invalid data" as _,
                ])));
            }
            break;
        }
        if !commit.message.starts_with(b"git stash: ") {
            return Err(failed(message([
                &"found stash commit " as _,
                &current.to_string().as_bytes() as _,
                &" without expected prefix" as _,
            ])));
        }
        let stash = commit.parents[1];
        let chain_parent = commit.parents[0];
        if odb.commit(&stash)?.is_none() || odb.commit(&chain_parent)?.is_none() {
            return Err(failed(message([
                &"cannot parse parents of commit: " as _,
                &current.to_string().as_bytes() as _,
            ])));
        }
        if !check_stash_topology(odb, &stash)? {
            return Err(failed(message([
                &stash.to_string().as_bytes() as _,
                &" does not look like a stash commit" as _,
            ])));
        }
        let (_, stash_object) = odb
            .read_peeled(&stash, ObjectKind::Commit)?
            .ok_or_else(|| failed(b"cannot parse stash commit"))?;
        let stash_commit = CommitObject::parse(&stash_object.data, odb.hash())?;
        items.insert(0, (stash, stash_commit.message));
        current = chain_parent;
    }
    let context = update_context(repository, environment, odb);
    for (oid, msg) in items {
        if store_stash(refs, &context, oid, &msg, true).is_err() {
            return Err(failed(message([
                &"cannot save the stash for " as _,
                &oid.to_string().as_bytes() as _,
            ])));
        }
    }
    Ok(())
}
