//! What the backends share about changing refs: which changes are allowed at all, and which
//! names can exist together.

use std::collections::BTreeSet;

use crate::config::Entry;
use crate::environment::Environment;
use crate::hooks;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::repository::Repository;
use crate::{Error, Result};

use super::name;
use super::{Backend, Target};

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

/// A change on its way through a backend's transaction.
#[derive(Clone, Debug)]
pub(super) struct Pending {
    pub change: Change,
    /// Only write the reflog, because another change has the ref itself.
    pub log_only: bool,
    /// Comes from an update of `HEAD`, which already has its log entry.
    pub via_head: bool,
    /// The name the caller used, for messages.
    pub origin: Vec<u8>,
}

impl From<Change> for Pending {
    fn from(change: Change) -> Self {
        Self { origin: change.name.clone(), change, log_only: false, via_head: false }
    }
}

/// Which reflogs come into existence with the first entry. `core.logAllRefUpdates`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LogRefs {
    Existing,
    /// Also the logs of `HEAD`, branches, remote-tracking branches and notes.
    Usual,
    All,
}

impl LogRefs {
    pub fn load(repository: &Repository) -> Result<Self> {
        Ok(match repository.config.get("core.logallrefupdates") {
            None if repository.is_bare() => Self::Existing,
            None => Self::Usual,
            Some(Entry { value: Some(value), .. }) if value.eq_ignore_ascii_case(b"always") => Self::All,
            Some(entry) => if entry.flag()? { Self::Usual } else { Self::Existing },
        })
    }

    /// Upstream `should_autocreate_reflog`.
    pub fn creates(self, name: &[u8]) -> bool {
        let is_usual = || {
            name == b"HEAD"
                || [&b"refs/heads/"[..], b"refs/remotes/", b"refs/notes/"].iter().any(|start| name.starts_with(start))
        };
        match self {
            Self::All => true,
            Self::Usual => is_usual(),
            Self::Existing => false,
        }
    }
}

/// Fails where upstream would not start a transaction, or where a hook has a say in it.
pub(super) fn permit(context: &UpdateContext<'_>) -> Result<()> {
    if context.environment.get("GIT_QUARANTINE_PATH").is_some() {
        return Err(Error::fatal("ref updates forbidden inside quarantine environment"));
    }
    hooks::refuse(context.repository, context.environment, "reference-transaction")
}

/// The reflog entry of `HEAD` for a change of the ref it points to. Upstream
/// `split_head_update`.
pub(super) fn split_head(names: &mut BTreeSet<Vec<u8>>, pending: &Pending) -> Result<Pending> {
    let change = &pending.change;
    let head = b"HEAD".to_vec();
    if !names.insert(head.clone()) {
        let start = b"multiple updates for 'HEAD' (including one via its referent '";
        return Err(fatal(&[start, &change.name, b"') are not allowed"]));
    }
    let new = change.new.clone().map(|new| match new {
        NewValue::Symbolic(_) => NewValue::Deleted,
        new => new,
    });
    let change = Change { name: head.clone(), new, old: None, symbolic: SymbolicPolicy::Replace, ..change.clone() };
    Ok(Pending { change, log_only: true, via_head: false, origin: head })
}

/// Moves a change of a symbolic ref on to its `referent`, and leaves `pending` with the reflog
/// entry. Upstream `split_symref_update`.
pub(super) fn split_symbolic(
    names: &mut BTreeSet<Vec<u8>>,
    pending: &mut Pending,
    referent: &[u8],
    is_head: bool,
) -> Result<Pending> {
    if !names.insert(referent.to_vec()) {
        let middle = b"' (including one via symref '";
        let start = b"multiple updates for '";
        return Err(fatal(&[start, referent, middle, &pending.change.name, b"') are not allowed"]));
    }
    let mut moved = pending.clone();
    moved.change.name = referent.to_vec();
    moved.via_head |= is_head;
    pending.log_only = true;
    pending.change.symbolic = SymbolicPolicy::Replace;
    Ok(moved)
}

/// Compares the ref with what the caller expects it to be.
pub(super) fn check_old(pending: &Pending, current: &Oid, referent: Option<&[u8]>) -> Result<()> {
    let Pending { change, log_only, origin, .. } = pending;
    let refuse = |reason: &[u8]| Err(fatal(&[b"cannot lock ref '", origin, b"': ", reason]));
    let expected = match &change.old {
        Some(OldValue::Symbolic(expected)) => {
            return match referent {
                None => {
                    refuse(&[b"expected symref with target '", &expected[..], b"': but is a regular ref"].concat())
                }
                Some(target) if target == expected => Ok(()),
                Some(target) => Err(fatal(&[
                    b"verifying symref target: '", origin, b"': is at ", target, b" but expected ", expected,
                ])),
            };
        }
        None => return Ok(()),
        Some(_) if *log_only => return Ok(()),
        Some(OldValue::Missing) => None,
        Some(OldValue::Oid(expected)) => Some(expected),
    };
    match expected {
        // Creating a ref must not replace a symbolic one that leads nowhere.
        None if current.is_null() && referent.is_some() => refuse(b"dangling symref already exists"),
        None if current.is_null() => Ok(()),
        None => refuse(b"reference already exists"),
        Some(expected) if expected == current => Ok(()),
        Some(expected) if current.is_null() => {
            refuse(format!("reference is missing but expected {expected}").as_bytes())
        }
        Some(expected) => refuse(format!("is at {current} but expected {expected}").as_bytes()),
    }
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
    // A check changes nothing that a message could be about.
    let message = if new.is_some() { normalize(&message) } else { Vec::new() };
    Ok(Change { name, new, old, peeled, symbolic, log, message })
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

/// The refs that a new name must fit in with.
pub(super) trait Namespace {
    fn holds(&self, name: &[u8]) -> Result<bool>;
    /// The names that start with `directory`, sorted.
    fn below(&self, directory: &[u8]) -> Result<Vec<Vec<u8>>>;
}

impl<T: Backend + ?Sized> Namespace for T {
    fn holds(&self, name: &[u8]) -> Result<bool> {
        Ok(self.read(name)?.is_some_and(|target| target != Target::Broken))
    }

    fn below(&self, directory: &[u8]) -> Result<Vec<Vec<u8>>> {
        Ok(self.list(directory)?.into_iter().map(|stored| stored.name).collect())
    }
}

/// Checks that `name` can come to exist: no other ref may be a directory of it, or lie below
/// it. `others` change in the same transaction, and `leaving` goes away. Upstream
/// `refs_verify_refnames_available`.
pub(super) fn check_available(
    refs: &(impl Namespace + ?Sized),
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
        if refs.holds(directory)? {
            return Err(exists(directory));
        }
        if others.contains(directory) {
            return Err(clashes(directory));
        }
    }
    let below = [name, b"/"].concat();
    let is_leaving = |other: &[u8]| leaving == Some(other);
    if let Some(other) = refs.below(&below)?.iter().find(|other| !is_leaving(other)) {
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
