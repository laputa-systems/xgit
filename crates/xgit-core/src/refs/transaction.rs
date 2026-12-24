//! What the backends share about changing refs: which changes are allowed at all, and which
//! names can exist together.

use std::collections::BTreeSet;

use crate::environment::Environment;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::repository::Repository;
use crate::{Error, Result};

use super::name;
use super::{Backend, Stored};

/// What a ref becomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NewValue {
    /// The ref goes away, and its reflog with it.
    Deleted,
    Oid(Oid),
    /// The full name of another ref, which need not exist.
    Symbolic(Vec<u8>),
}

/// What a ref must be for its update to go through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OldValue {
    Missing,
    /// The ref resolves to this id.
    Oid(Oid),
    /// The ref itself is symbolic and names this ref.
    Symbolic(Vec<u8>),
}

/// What an update of a symbolic ref changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SymbolicPolicy {
    /// The ref it points to. Both reflogs get an entry.
    #[default]
    Follow,
    /// The symbolic ref itself.
    Replace,
}

/// Whether an update writes a reflog entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogPolicy {
    /// When `core.logAllRefUpdates` says so, or the reflog exists.
    #[default]
    Configured,
    Always,
    Never,
}

/// One change in a transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefUpdate {
    /// The full name.
    pub name: Vec<u8>,
    /// `None` only checks `old`.
    pub new: Option<NewValue>,
    /// `None` accepts any current value.
    pub old: Option<OldValue>,
    pub symbolic: SymbolicPolicy,
    pub log: LogPolicy,
    /// For the reflog. White space, newlines included, becomes single spaces.
    pub message: Vec<u8>,
}

/// What changing refs needs to know besides the refs.
#[derive(Clone, Copy, Debug)]
pub struct UpdateContext<'a> {
    pub repository: &'a Repository,
    /// Names the committer for reflogs.
    pub environment: &'a Environment,
    /// Holds the objects that refs come to point to.
    pub odb: &'a Odb,
}

/// An update that passed [`check`].
#[derive(Clone, Debug)]
pub(crate) struct Change {
    pub name: Vec<u8>,
    /// Never the null id.
    pub new: Option<NewValue>,
    pub old: Option<OldValue>,
    /// What `new` leads to when it is a tag.
    pub peeled: Option<Oid>,
    pub symbolic: SymbolicPolicy,
    pub log: LogPolicy,
    pub message: Vec<u8>,
}

pub(super) fn fatal(parts: &[&[u8]]) -> Error {
    Error::Fatal(parts.concat())
}

/// Upstream `ref_transaction_update`.
pub(super) fn check(update: RefUpdate, context: &UpdateContext<'_>) -> Result<Change> {
    let RefUpdate { name, new, old, symbolic, log, message } = update;
    let new = new.map(|new| match new {
        NewValue::Oid(oid) if oid.is_null() => NewValue::Deleted,
        new => new,
    });
    let old = old.map(|old| match old {
        OldValue::Oid(oid) if oid.is_null() => OldValue::Missing,
        old => old,
    });
    if name::is_pseudo(&name) {
        return Err(fatal(&[b"refusing to update pseudoref '", &name, b"'"]));
    }
    let is_allowed = match new {
        Some(NewValue::Oid(_)) => name::is_valid(&name),
        _ => name::is_safe(&name),
    };
    if !is_allowed {
        return Err(fatal(&[b"refusing to update ref with bad name '", &name, b"'"]));
    }
    if let Some(NewValue::Symbolic(target)) = &new
        && !name::is_valid(target)
    {
        return Err(fatal(&[b"Refusing to set '", &name, b"' to invalid ref '", target, b"'"]));
    }
    let peeled = match &new {
        Some(NewValue::Oid(oid)) => peel_new_value(&name, oid, context.odb)?,
        _ => None,
    };
    Ok(Change { name, new, old, peeled, symbolic, log, message: normalize(&message) })
}

fn peel_new_value(name: &[u8], oid: &Oid, odb: &Odb) -> Result<Option<Oid>> {
    let Some(object) = odb.read_verified(oid)? else {
        let missing = format!("' with nonexistent object {oid}");
        return Err(fatal(&[b"trying to write ref '", name, missing.as_bytes()]));
    };
    if object.kind != ObjectKind::Commit && name.starts_with(b"refs/heads/") {
        let start = format!("trying to write non-commit object {oid} to branch '");
        return Err(fatal(&[start.as_bytes(), name, b"'"]));
    }
    if object.kind == ObjectKind::Tag { peel(oid, odb) } else { Ok(None) }
}

/// What a tag finally points to. `None` when `oid` is no tag, or leads to a missing object.
pub(super) fn peel(oid: &Oid, odb: &Odb) -> Result<Option<Oid>> {
    Ok(odb.peel_tags(oid)?.map(|(target, _)| target).filter(|target| target != oid))
}

/// Upstream `normalize_reflog_message`.
pub(super) fn normalize(message: &[u8]) -> Vec<u8> {
    let is_space = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r');
    let words: Vec<&[u8]> = message.split(is_space).filter(|word| !word.is_empty()).collect();
    words.join(&b' ')
}

/// The names that `changes` update, each once.
pub(super) fn distinct_names(changes: &[Change]) -> Result<BTreeSet<Vec<u8>>> {
    let mut names = BTreeSet::new();
    for change in changes {
        if !names.insert(change.name.clone()) {
            return Err(fatal(&[b"multiple updates for ref '", &change.name, b"' not allowed"]));
        }
    }
    Ok(names)
}

/// Checks that `name` can come to exist: no other ref may be a directory of it, or lie below
/// it. `others` change in the same transaction, and `leaving` goes away. Upstream
/// `refs_verify_refnames_available`.
pub(super) fn check_available(
    backend: &dyn Backend,
    name: &[u8],
    others: &BTreeSet<Vec<u8>>,
    leaving: Option<&[u8]>,
) -> Result<()> {
    let exists = |other: &[u8]| fatal(&[b"'", other, b"' exists; cannot create '", name, b"'"]);
    let clashes = |other: &[u8]| fatal(&[b"cannot process '", name, b"' and '", other, b"' at the same time"]);
    let slashes = name.iter().enumerate().filter(|&(_, &byte)| byte == b'/');
    for directory in slashes.map(|(at, _)| &name[..at]) {
        if leaving == Some(directory) {
            continue;
        }
        if backend.read(directory)?.is_some() {
            return Err(exists(directory));
        }
        if others.contains(directory) {
            return Err(clashes(directory));
        }
    }
    let below = [name, b"/"].concat();
    let is_leaving = |other: &[u8]| leaving == Some(other);
    if let Some(Stored { name: other, .. }) = backend.list(&below)?.iter().find(|stored| !is_leaving(&stored.name)) {
        return Err(exists(other));
    }
    let mut others = others.range(below.clone()..).take_while(|other| other.starts_with(&below));
    match others.find(|other| !is_leaving(other)) {
        Some(other) => Err(clashes(other)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reflog_messages_become_one_line() {
        assert_eq!(normalize(b" \n one\n\n two\tthree \r\n"), b"one two three");
        assert_eq!(normalize(b""), b"");
    }
}
