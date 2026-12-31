//! What the backends share about changing refs: which changes are allowed at all, and which
//! names can exist together.

use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;

use crate::config::Entry;
use crate::environment::Environment;
use crate::error::message;
use crate::hooks;
use crate::object::ObjectKind;
use crate::odb::{Odb, Tag};
use crate::oid::{HashKind, Oid};
use crate::reflog::ReflogEntry;
use crate::repository::Repository;
use crate::{Error, Result};

use super::name;
use super::{Backend, Refs, Target};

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

/// Upstream `enum ref_transaction_error`: which failures a batch may skip and report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Generic,
    NameConflict,
    CreateExists,
    NonexistentRef,
    IncorrectOldValue,
    InvalidNewValue,
    ExpectedSymref,
    CaseConflict,
}

impl Refusal {
    /// Upstream `ref_transaction_error_msg`.
    pub fn message(self) -> &'static [u8] {
        match self {
            Self::NameConflict => b"refname conflict",
            Self::CreateExists => b"reference already exists",
            Self::NonexistentRef => b"reference does not exist",
            Self::IncorrectOldValue => b"incorrect old value provided",
            Self::InvalidNewValue => b"invalid new value provided",
            Self::ExpectedSymref => b"expected symref but found regular ref",
            Self::CaseConflict => b"reference conflict due to case-insensitive filesystem",
            Self::Generic => b"unknown failure",
        }
    }
}

/// One update that a batch skipped, as the rejection callback of `update-ref.c` sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejected {
    pub name: Vec<u8>,
    /// The new side as printed: an id, zeros when the command carried none, or a target.
    pub new: Vec<u8>,
    pub old: Vec<u8>,
    pub reason: Refusal,
    /// The message a fatal update would have died with.
    pub details: Vec<u8>,
}

impl Rejected {
    pub(super) fn from_change(change: &Change, reason: Refusal, details: Vec<u8>, hash: HashKind) -> Self {
        let zeros = Oid::null(hash).to_string().into_bytes();
        let new = match &change.new {
            Some(NewValue::Oid(oid)) => oid.to_string().into_bytes(),
            Some(NewValue::Deleted | NewValue::Symbolic(_)) => zeros.clone(),
            None => b"(null)".to_vec(),
        };
        let old = match &change.old {
            Some(OldValue::Oid(oid)) => oid.to_string().into_bytes(),
            Some(OldValue::Missing | OldValue::Symbolic(_)) => zeros,
            None => b"(null)".to_vec(),
        };
        Self { name: change.name.clone(), new, old, reason, details }
    }

    /// At update time the command passes only the values it read itself: an absent old side
    /// has no pointer to print, and a target is printed as its text.
    pub(super) fn from_update(update: &RefUpdate, reason: Refusal, details: Vec<u8>, hash: HashKind) -> Self {
        let zeros = Oid::null(hash).to_string().into_bytes();
        let new = match &update.new {
            Some(NewValue::Oid(oid)) => oid.to_string().into_bytes(),
            Some(NewValue::Deleted) => zeros.clone(),
            Some(NewValue::Symbolic(target)) => target.clone(),
            None => b"(null)".to_vec(),
        };
        let old = match &update.old {
            Some(OldValue::Oid(oid)) => oid.to_string().into_bytes(),
            Some(OldValue::Symbolic(target)) => target.clone(),
            Some(OldValue::Missing) | None => b"(null)".to_vec(),
        };
        Self { name: update.name.clone(), new, old, reason, details }
    }
}

/// A failure inside a transaction, with what a batch needs to know about it.
#[derive(Debug)]
pub(crate) struct TransactionFailure {
    pub refusal: Refusal,
    pub error: Error,
}

impl TransactionFailure {
    pub fn new(refusal: Refusal, parts: &[&[u8]]) -> Self {
        Self { refusal, error: Error::Fatal(parts.concat()) }
    }

    pub fn refused(refusal: Refusal, text: Vec<u8>) -> Self {
        Self { refusal, error: Error::Fatal(text) }
    }

    pub fn generic(error: Error) -> Self {
        Self { refusal: Refusal::Generic, error }
    }

    pub fn rejectable(&self) -> bool {
        self.refusal != Refusal::Generic
    }

    pub fn details(&self) -> Vec<u8> {
        error_text(&self.error)
    }

    pub fn into_error(self) -> Error {
        self.error
    }
}

/// The text of an error that becomes part of another message.
pub(super) fn error_text(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Unsupported(text) => text.clone(),
        Error::Failed { message, .. } => message.clone(),
        Error::Usage { text, .. } => text.clone(),
        Error::Status(status) => format!("status {status}").into_bytes(),
        Error::ClosedOutput => b"closed output".to_vec(),
    }
}

/// Why adding an update failed: it breaks the command, or a batch reports and skips it.
#[derive(Debug)]
pub enum AddFailure {
    Error(Error),
    Rejected(Rejected),
}

/// A backend's transaction between preparation and finish.
pub(crate) trait PreparedTransaction {
    fn commit(&mut self) -> Result<()>;
    fn abort(&mut self);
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

/// One reflog entry written with the values given, without changing a ref. Upstream
/// `ref_transaction_update_reflog` with `REF_LOG_ONLY` and `REF_LOG_USE_PROVIDED_OIDS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ReflogWrite {
    /// The full name of the ref whose reflog gets the entry.
    pub name: Vec<u8>,
    pub entry: ReflogEntry,
    /// Orders the entries of one transaction, as upstream `update->index`.
    pub index: u64,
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

/// Fails where upstream would not start a transaction.
pub(super) fn permit(context: &UpdateContext<'_>) -> Result<()> {
    if context.environment.get("GIT_QUARANTINE_PATH").is_some() {
        return Err(Error::fatal("ref updates forbidden inside quarantine environment"));
    }
    Ok(())
}

/// Refuses a ref change that upstream reports through the reference-transaction hook but that
/// does not go through a [`Transaction`].
pub(super) fn refuse_hook(context: &UpdateContext<'_>) -> Result<()> {
    hooks::refuse(context.repository, context.environment, "reference-transaction")
}

/// The reflog entry of `HEAD` for a change of the ref it points to. Upstream
/// `split_head_update`.
pub(super) fn split_head(
    names: &mut BTreeSet<Vec<u8>>,
    pending: &Pending,
) -> std::result::Result<Pending, TransactionFailure> {
    let change = &pending.change;
    let head = b"HEAD".to_vec();
    if !names.insert(head.clone()) {
        let start = b"multiple updates for 'HEAD' (including one via its referent '";
        return Err(TransactionFailure::new(Refusal::NameConflict, &[start, &change.name, b"') are not allowed"]));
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
) -> std::result::Result<Pending, TransactionFailure> {
    if !names.insert(referent.to_vec()) {
        let middle = b"' (including one via symref '";
        let start = b"multiple updates for '";
        return Err(TransactionFailure::new(
            Refusal::NameConflict,
            &[start, referent, middle, &pending.change.name, b"') are not allowed"],
        ));
    }
    let mut moved = pending.clone();
    moved.change.name = referent.to_vec();
    moved.via_head |= is_head;
    pending.log_only = true;
    pending.change.symbolic = SymbolicPolicy::Replace;
    Ok(moved)
}

/// Compares the ref with what the caller expects it to be.
pub(super) fn check_old(
    pending: &Pending,
    current: &Oid,
    referent: Option<&[u8]>,
) -> std::result::Result<(), TransactionFailure> {
    let Pending { change, log_only, origin, .. } = pending;
    let refuse = |reason: Refusal, text: Vec<u8>| {
        Err(TransactionFailure::refused(
            reason,
            [&b"cannot lock ref '"[..], &origin[..], &b"': "[..], &text].concat(),
        ))
    };
    let expected = match &change.old {
        Some(OldValue::Symbolic(expected)) => {
            return match referent {
                None => refuse(
                    Refusal::ExpectedSymref,
                    [&b"expected symref with target '"[..], &expected[..], &b"': but is a regular ref"[..]].concat(),
                ),
                Some(target) if target == expected => Ok(()),
                Some(target) => Err(TransactionFailure::refused(
                    Refusal::IncorrectOldValue,
                    [
                        &b"verifying symref target: '"[..],
                        &origin[..],
                        &b"': is at "[..],
                        target,
                        &b" but expected "[..],
                        expected,
                    ]
                    .concat(),
                )),
            };
        }
        None => return Ok(()),
        Some(_) if *log_only => return Ok(()),
        Some(OldValue::Missing) => None,
        Some(OldValue::Oid(expected)) => Some(*expected),
    };
    match expected {
        // Creating a ref must not replace a symbolic one that leads nowhere.
        None if current.is_null() && referent.is_some() => {
            refuse(Refusal::CreateExists, b"dangling symref already exists".to_vec())
        }
        None if current.is_null() => Ok(()),
        None => refuse(Refusal::CreateExists, b"reference already exists".to_vec()),
        Some(expected) if expected == *current => Ok(()),
        Some(expected) if current.is_null() => refuse(
            Refusal::NonexistentRef,
            format!("reference is missing but expected {expected}").into_bytes(),
        ),
        Some(expected) => refuse(
            Refusal::IncorrectOldValue,
            format!("is at {current} but expected {expected}").into_bytes(),
        ),
    }
}

pub(super) fn fatal(parts: &[&[u8]]) -> Error {
    Error::Fatal(parts.concat())
}

/// Upstream `ref_transaction_update`.
pub(super) fn check(
    update: RefUpdate,
    context: &UpdateContext<'_>,
) -> std::result::Result<Change, TransactionFailure> {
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
        return Err(TransactionFailure::new(Refusal::Generic, &[b"refusing to update pseudoref '", &name, b"'"]));
    }
    let is_allowed = match new {
        Some(NewValue::Oid(_)) => name::is_valid(&name),
        _ => name::is_safe(&name),
    };
    if !is_allowed {
        return Err(TransactionFailure::new(
            Refusal::Generic,
            &[b"refusing to update ref with bad name '", &name, b"'"],
        ));
    }
    if let Some(NewValue::Symbolic(target)) = &new
        && !name::is_valid(target)
    {
        return Err(TransactionFailure::new(
            Refusal::Generic,
            &[b"Refusing to set '", &name, b"' to invalid ref '", target, b"'"],
        ));
    }
    let peeled = match &new {
        Some(NewValue::Oid(oid)) => peel_new_value(&name, oid, context.odb)?,
        _ => None,
    };
    // A check changes nothing that a message could be about.
    let message = if new.is_some() { normalize(&message) } else { Vec::new() };
    Ok(Change { name, new, old, peeled, symbolic, log, message })
}

fn peel_new_value(
    name: &[u8],
    oid: &Oid,
    odb: &Odb,
) -> std::result::Result<Option<Oid>, TransactionFailure> {
    let object = odb.read_verified(oid).map_err(|error| TransactionFailure::generic(error.into()))?;
    let Some(object) = object else {
        let missing = format!("' with nonexistent object {oid}");
        return Err(TransactionFailure::new(
            Refusal::InvalidNewValue,
            &[b"trying to write ref '", name, missing.as_bytes()],
        ));
    };
    if object.kind != ObjectKind::Commit && name.starts_with(b"refs/heads/") {
        let start = format!("trying to write non-commit object {oid} to branch '");
        return Err(TransactionFailure::new(Refusal::InvalidNewValue, &[start.as_bytes(), name, b"'"]));
    }
    if object.kind == ObjectKind::Tag {
        // Upstream ignores a tag that does not peel cleanly here: the ref is still written,
        // just without a peeled value, after the peeling error reaches the notices.
        return match peel(oid, odb) {
            Ok(peeled) => Ok(peeled),
            Err(Error::Fatal(_)) | Err(Error::Failed { .. }) => Ok(None),
            Err(error) => Err(TransactionFailure::generic(error)),
        };
    }
    Ok(None)
}

/// What a tag finally points to, without following a tag whose declared type disagrees with
/// the object it names. `None` when `oid` is no tag, or cannot be peeled consistently.
/// Upstream `peel_object` with `PEEL_OBJECT_VERIFY_TAGGED_OBJECT_TYPE`.
pub(super) fn peel(oid: &Oid, odb: &Odb) -> Result<Option<Oid>> {
    let Some(info) = odb.info(oid)? else { return Ok(None) };
    if info.kind != ObjectKind::Tag {
        return Ok(None);
    }
    let mut current = *oid;
    let mut seen = HashSet::new();
    while seen.insert(current) {
        let Some(object) = odb.read_verified(&current)? else { return Ok(None) };
        if object.kind != ObjectKind::Tag {
            return Ok(Some(current));
        }
        let tag = match Tag::parse(&current, &object.data) {
            Ok(Some(tag)) => tag,
            Ok(None) => return Ok(None),
            Err(Error::Fatal(text)) => {
                odb.notices().error(text);
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        current = tag.target;
        let Some(info) = odb.info(&current)? else { return Ok(None) };
        if info.kind != tag.kind {
            let text = format!("object {current} is a {}, not a {}", tag.kind.name(), info.kind.name());
            odb.notices().error(text);
            return Ok(None);
        }
    }
    Ok(None)
}

/// Upstream `normalize_reflog_message`.
pub(super) fn normalize(message: &[u8]) -> Vec<u8> {
    let is_space = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r');
    let words: Vec<&[u8]> = message.split(is_space).filter(|word| !word.is_empty()).collect();
    words.join(&b' ')
}

/// The names that `changes` update, each once.
pub(super) fn distinct_names(changes: &[Change]) -> std::result::Result<BTreeSet<Vec<u8>>, TransactionFailure> {
    let mut names = BTreeSet::new();
    for change in changes {
        if !names.insert(change.name.clone()) {
            return Err(TransactionFailure::new(
                Refusal::Generic,
                &[b"multiple updates for ref '", &change.name, b"' not allowed"],
            ));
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
) -> std::result::Result<(), TransactionFailure> {
    let exists = |other: &[u8]| {
        TransactionFailure::new(Refusal::NameConflict, &[b"'", other, b"' exists; cannot create '", name, b"'"])
    };
    let clashes = |other: &[u8]| {
        TransactionFailure::new(Refusal::NameConflict, &[b"cannot process '", name, b"' and '", other, b"' at the same time"])
    };
    let slashes = name.iter().enumerate().filter(|&(_, &byte)| byte == b'/');
    for directory in slashes.map(|(at, _)| &name[..at]) {
        if leaving == Some(directory) {
            continue;
        }
        if refs.holds(directory).map_err(TransactionFailure::generic)? {
            return Err(exists(directory));
        }
        if others.contains(directory) {
            return Err(clashes(directory));
        }
    }
    let below = [name, b"/"].concat();
    let is_leaving = |other: &[u8]| leaving == Some(other);
    let found = refs.below(&below).map_err(TransactionFailure::generic)?;
    if let Some(other) = found.iter().find(|other| !is_leaving(other)) {
        return Err(exists(other));
    }
    let mut others = others.range(below.clone()..).take_while(|other| other.starts_with(&below));
    match others.find(|other| !is_leaving(other)) {
        Some(other) => Err(clashes(other)),
        None => Ok(()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransactionState {
    Open,
    Prepared,
    Closed,
}

/// A transaction that a command builds up one update at a time. Upstream `ref_transaction`.
pub struct Transaction<'a> {
    refs: &'a Refs,
    context: &'a UpdateContext<'a>,
    allow_failure: bool,
    state: TransactionState,
    changes: Vec<Change>,
    reflogs: Vec<ReflogWrite>,
    /// What the reference-transaction hook gets on its standard input, kept after `changes` goes
    /// to the backend so that the hook can still see it.
    feed: Vec<u8>,
    rejections: Vec<Rejected>,
    prepared: Option<Box<dyn PreparedTransaction + 'a>>,
}

impl fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transaction")
            .field("state", &self.state)
            .field("updates", &self.changes.len())
            .field("rejections", &self.rejections.len())
            .finish_non_exhaustive()
    }
}

impl<'a> Transaction<'a> {
    pub(super) fn new(refs: &'a Refs, context: &'a UpdateContext<'a>, allow_failure: bool) -> Self {
        Self {
            refs,
            context,
            allow_failure,
            state: TransactionState::Open,
            changes: Vec::new(),
            reflogs: Vec::new(),
            feed: Vec::new(),
            rejections: Vec::new(),
            prepared: None,
        }
    }

    /// Upstream `ref_transaction_update`. A batch reports what it cannot take and goes on.
    pub fn add(&mut self, update: RefUpdate) -> std::result::Result<(), AddFailure> {
        if self.state != TransactionState::Open {
            return Err(AddFailure::Error(Error::fatal(
                "BUG: update called for transaction that is not open",
            )));
        }
        let candidate = update.clone();
        match check(update, self.context) {
            Ok(change) => {
                self.changes.push(change);
                Ok(())
            }
            Err(failure) if self.allow_failure && failure.rejectable() => {
                let rejected =
                    Rejected::from_update(&candidate, failure.refusal, failure.details(), self.refs.hash);
                Err(AddFailure::Rejected(rejected))
            }
            Err(failure) => Err(AddFailure::Error(failure.into_error())),
        }
    }

    /// Queues one reflog entry to write with provided values. Upstream `ref_transaction_update_reflog`.
    pub(crate) fn add_reflog(&mut self, write: ReflogWrite) -> Result<()> {
        if self.state != TransactionState::Open {
            return Err(Error::fatal("BUG: update called for transaction that is not open"));
        }
        if name::is_pseudo(&write.name) {
            return Err(Error::Fatal(message([
                &"refusing to update reflog for pseudoref '" as _,
                &write.name as _,
                &"'" as _,
            ])));
        }
        let allowed = if write.entry.new.is_null() {
            name::is_safe(&write.name)
        } else {
            name::is_valid(&write.name)
        };
        if !allowed {
            return Err(Error::Fatal(message([
                &"refusing to update reflog with bad name '" as _,
                &write.name as _,
                &"'" as _,
            ])));
        }
        let mut write = write;
        write.entry.message = normalize(&write.entry.message);
        self.reflogs.push(write);
        Ok(())
    }

    /// Upstream `ref_transaction_prepare`.
    pub fn prepare(&mut self) -> Result<()> {
        match self.state {
            TransactionState::Open => {}
            TransactionState::Prepared | TransactionState::Closed => {
                return Err(Error::fatal("BUG: prepare called on a closed or prepared reference transaction"));
            }
        }
        permit(self.context)?;
        let names = distinct_names(&self.changes).map_err(TransactionFailure::into_error)?;
        self.feed = updates_input(&self.changes, self.refs.hash);
        if self.run_hook(HookState::Preparing)? != 0 {
            let _ = self.run_hook(HookState::Aborted);
            self.state = TransactionState::Closed;
            return Err(aborted_by_hook(HookState::Preparing));
        }
        let changes = std::mem::take(&mut self.changes);
        let reflogs = std::mem::take(&mut self.reflogs);
        match self.refs.backend.prepare(changes, reflogs, names, self.context, self.allow_failure) {
            Ok((prepared, rejections, hook_changes)) => {
                self.feed = updates_input(&hook_changes, self.refs.hash);
                self.prepared = Some(prepared);
                self.rejections = rejections;
                if self.run_hook(HookState::Prepared)? != 0 {
                    if let Some(mut prepared) = self.prepared.take() {
                        prepared.abort();
                    }
                    let _ = self.run_hook(HookState::Aborted);
                    self.state = TransactionState::Closed;
                    return Err(aborted_by_hook(HookState::Prepared));
                }
                self.state = TransactionState::Prepared;
                Ok(())
            }
            Err(failure) => {
                self.state = TransactionState::Closed;
                Err(failure.into_error())
            }
        }
    }

    /// Runs the reference-transaction hook in one state.
    fn run_hook(&self, state: HookState) -> Result<i32> {
        run_transaction_hook(self.context, state, &self.feed)
    }

    /// Upstream `ref_transaction_commit`.
    pub fn commit(&mut self) -> Result<()> {
        match self.state {
            TransactionState::Open => self.prepare()?,
            TransactionState::Prepared => {}
            TransactionState::Closed => {
                return Err(Error::fatal("BUG: commit called on a closed reference transaction"));
            }
        }
        let result = match self.prepared.take() {
            Some(mut prepared) => prepared.commit(),
            None => Ok(()),
        };
        self.state = TransactionState::Closed;
        result?;
        let _ = self.run_hook(HookState::Committed);
        Ok(())
    }

    /// Upstream `ref_transaction_abort`.
    pub fn abort(&mut self) -> Result<()> {
        match self.state {
            TransactionState::Open => {
                permit(self.context)?;
                self.feed = updates_input(&self.changes, self.refs.hash);
                self.state = TransactionState::Closed;
            }
            TransactionState::Prepared => {
                if let Some(mut prepared) = self.prepared.take() {
                    prepared.abort();
                }
                self.state = TransactionState::Closed;
            }
            TransactionState::Closed => {
                return Err(Error::fatal("BUG: abort called on a closed reference transaction"));
            }
        }
        let _ = self.run_hook(HookState::Aborted);
        Ok(())
    }

    /// Begins a fresh transaction once one has been committed or aborted.
    pub fn restart(&mut self) {
        self.state = TransactionState::Open;
        self.changes.clear();
        self.reflogs.clear();
        self.feed.clear();
        self.rejections.clear();
        self.prepared = None;
    }

    /// The updates that preparation rejected and skipped.
    pub fn rejections(&self) -> &[Rejected] {
        &self.rejections
    }
}

/// The state a reference-transaction hook is called in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HookState {
    Preparing,
    Prepared,
    Aborted,
    Committed,
}

impl HookState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Prepared => "prepared",
            Self::Aborted => "aborted",
            Self::Committed => "committed",
        }
    }
}

/// Runs the reference-transaction hook in one state. Upstream `run_transaction_hook`.
pub(super) fn run_transaction_hook(context: &UpdateContext<'_>, state: HookState, feed: &[u8]) -> Result<i32> {
    let repository = context.repository;
    let environment = context.environment;
    let directory = repository.setup.directory.as_path();
    let place = hooks::Place {
        repository: Some(repository),
        directory,
        prefix: repository.prefix(directory).unwrap_or_default(),
    };
    let arguments = [OsString::from(state.as_str())];
    let options = hooks::RunOptions { arguments: &arguments, ..hooks::RunOptions::default() };
    let advises = hooks::advises(&repository.config)?;
    let hooks =
        hooks::Hooks::load(place, &repository.config, environment, advises, context.odb.notices())?;
    hooks.run_with_input(OsStr::new("reference-transaction"), &options, Some(feed))
}

fn hook_line(input: &mut Vec<u8>, old: &[u8], new: &[u8], name: &[u8]) {
    input.extend_from_slice(old);
    input.push(b' ');
    input.extend_from_slice(new);
    input.push(b' ');
    input.extend_from_slice(name);
    input.push(b'\n');
}

/// The input of the reference-transaction hook for `changes`. Upstream `transaction_hook_feed_stdin`.
fn updates_input(changes: &[Change], hash: HashKind) -> Vec<u8> {
    let null = Oid::null(hash).to_string().into_bytes();
    let mut input = Vec::new();
    for change in changes {
        let old = match &change.old {
            Some(OldValue::Oid(oid)) => oid.to_string().into_bytes(),
            Some(OldValue::Symbolic(target)) => [b"ref:".as_slice(), target.as_slice()].concat(),
            None | Some(OldValue::Missing) => null.clone(),
        };
        let new = match &change.new {
            Some(NewValue::Oid(oid)) => oid.to_string().into_bytes(),
            Some(NewValue::Symbolic(target)) => [b"ref:".as_slice(), target.as_slice()].concat(),
            None | Some(NewValue::Deleted) => null.clone(),
        };
        hook_line(&mut input, &old, &new, &change.name);
    }
    input
}

/// The input of the reference-transaction hook for the delete-only packed transaction that the
/// files backend builds from deletions. Upstream feeds it a null old and new id per ref.
pub(super) fn deletions_input(names: &[Vec<u8>], hash: HashKind) -> Vec<u8> {
    let null = Oid::null(hash).to_string().into_bytes();
    let mut input = Vec::new();
    for name in names {
        hook_line(&mut input, &null, &null, name);
    }
    input
}

pub(super) fn aborted_by_hook(state: HookState) -> Error {
    let state = state.as_str();
    Error::Fatal(message([&"in '" as _, &state.as_bytes() as _, &"' phase, update aborted by the reference-transaction hook" as _]))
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
