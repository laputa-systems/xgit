//! Changing loose refs. A transaction locks every ref it touches, checks and writes all new values
//! next to the old ones, and only then renames them into place.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use crate::config::Config;
use crate::durability::{Component, Durability};
use crate::error::{errno_text, message};
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::lockfile::{Lock, LockOptions};
use crate::oid::Oid;
use crate::permissions::Sharing;
use crate::refs::name;
use crate::refs::packed::{PackedRefs, Replacement, Rewrite};
use crate::refs::transaction::{
    Change, HookState, LogPolicy, LogRefs, NewValue, OldValue, Pending, PreparedTransaction, ReflogWrite, Refusal, Rejected,
    SymbolicPolicy, TransactionFailure, UpdateContext, aborted_by_hook, check_available, check_old, deletions_input,
    fatal, run_transaction_hook, split_head, split_symbolic,
};
use crate::refs::{Resolution, Target, follow, read};
use crate::repo::create_parents;
use crate::{BREAKING_CHANGES, Error, Result};

use super::Files;
use super::directory;

const SYMLINK_WARNING: &str = "'core.preferSymlinkRefs=true' is nominated for removal.
hint: The use of symbolic links for symbolic refs is deprecated
hint: and will be removed in Git 3.0. The configuration that
hint: tells Git to use them is thus going away. You can unset
hint: it with:
hint:
hint:\tgit config unset core.preferSymlinkRefs
hint:
hint: Git will then use the textual symref format instead.";

/// What the configuration says about writing refs.
#[derive(Clone)]
pub(super) struct Settings<'a> {
    pub context: &'a UpdateContext<'a>,
    pub sharing: Sharing,
    pub log_refs: LogRefs,
    /// For the locks of loose refs.
    lock: LockOptions,
    /// For the lock of `packed-refs`.
    packed_lock: LockOptions,
    durability: Durability,
    ignore_case: bool,
    /// Store symbolic refs as symbolic links.
    links: bool,
    committer: OnceCell<Vec<u8>>,
}

impl<'a> Settings<'a> {
    pub fn load(context: &'a UpdateContext<'a>) -> Result<Self> {
        let config = &context.repository.config;
        let sharing = Sharing::from_config(config)?;
        let record_pid = config.flag("core.lockfilepid")?.unwrap_or(false);
        let options = LockOptions { sharing, record_pid, ..LockOptions::default() };
        Ok(Self {
            context,
            sharing,
            log_refs: LogRefs::load(context.repository)?,
            lock: LockOptions {
                timeout: timeout(config, "core.filesreflocktimeout", 100)?,
                follow_symlinks: false,
                ..options
            },
            packed_lock: LockOptions { timeout: timeout(config, "core.packedrefstimeout", 1000)?, ..options },
            durability: Durability::from_config(config, context.environment, context.odb.notices())?,
            ignore_case: config.flag("core.ignorecase")?.unwrap_or(false),
            links: !BREAKING_CHANGES && config.flag("core.prefersymlinkrefs")?.unwrap_or(false),
            committer: OnceCell::new(),
        })
    }

    /// The committer and the time, as they are in every reflog entry of this command.
    pub fn committer(&self) -> Result<&[u8]> {
        if let Some(committer) = self.committer.get() {
            return Ok(committer);
        }
        let identity = IdentSettings::from_config(&self.context.repository.config)?;
        let line = ident::committer_info(self.context.environment, &identity, IdentFlags::NONE);
        let line = line.map_err(ident::report_failure)?;
        Ok(self.committer.get_or_init(|| line))
    }

    /// Puts `text` into the lock file of a ref, ready for the rename.
    pub fn write(&self, lock: &mut Lock, text: &[u8]) -> std::io::Result<()> {
        lock.write_all(text)?;
        lock.close();
        if self.durability.covers(Component::Reference) {
            self.durability.sync(Component::Reference, &File::open(lock.path())?)?;
        }
        Ok(())
    }
}

/// Milliseconds, where a negative value means to wait forever.
fn timeout(config: &Config, key: &str, default: u64) -> Result<Option<Duration>> {
    let milliseconds = match config.integer(key)? {
        None => Some(default),
        Some(value) => u64::try_from(value).ok(),
    };
    Ok(milliseconds.map(Duration::from_millis))
}

/// The text of an error that becomes part of another message.
pub(super) fn reason(error: Error) -> Vec<u8> {
    crate::refs::transaction::error_text(&error)
}

fn unresolved(name: &[u8]) -> Vec<u8> {
    [b"unable to resolve reference '", name, b"'"].concat()
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut path = OsString::from(path);
    path.push(suffix);
    path.into()
}

/// Upstream `unable_to_lock_message`.
fn unable_to_lock(path: &Path, error: &io::Error) -> Vec<u8> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let lock = suffixed(&absolute, ".lock");
    let reason = errno_text(error);
    let mut text = message([&"Unable to create '" as _, &lock.as_path() as _, &"': " as _, &reason as _]);
    if error.kind() == ErrorKind::AlreadyExists {
        let advice = "Another git process seems to be running in this repository, or the lock \
                      file may be stale";
        text.extend_from_slice(b".\n\n");
        text.extend_from_slice(advice.as_bytes());
    }
    text
}

/// Why a transaction runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Purpose {
    Change,
    /// Remove loose refs that `packed-refs` has too. The refs themselves stay.
    Prune,
}

/// One change with the lock of its ref.
struct Step {
    pending: Pending,
    /// The change of the symbolic ref that led to this one.
    parent: Option<usize>,
    /// The change that this entry repeats in the reflog of `HEAD`.
    mirrors: Option<usize>,
    /// What the ref resolves to before the change, or the null id.
    current: Oid,
    /// The ref has no loose file.
    is_packed: bool,
    lock: Option<Lock>,
    /// The lock file holds the new value.
    is_written: bool,
    /// A batch reported this update instead of failing.
    rejected: bool,
}

/// A prepared delete-only transaction for `packed-refs`, with the hook input its updates give.
struct PackedTransaction {
    feed: Vec<u8>,
    replacement: Replacement,
}

struct Transaction<'a> {
    files: &'a Files,
    settings: Settings<'a>,
    purpose: Purpose,
    names: BTreeSet<Vec<u8>>,
    reflogs: Vec<ReflogWrite>,
    steps: Vec<Step>,
    /// Steps whose ref does not exist yet, with the name to check.
    fresh: Vec<(usize, Vec<u8>)>,
    /// The ref that `HEAD` points to.
    head: Option<Vec<u8>>,
    /// Held so that nobody packs a ref which is about to go away.
    packed_lock: Option<Lock>,
    packed: Option<PackedTransaction>,
    allow_failure: bool,
    rejections: Vec<Rejected>,
}

/// Makes all `changes`, or on an error before the first rename none.
pub(super) fn run(
    files: &Files,
    settings: &Settings<'_>,
    changes: Vec<Change>,
    names: BTreeSet<Vec<u8>>,
    purpose: Purpose,
) -> Result<()> {
    let mut transaction = make(files, settings.clone(), changes, Vec::new(), names, purpose, false)?;
    let result = transaction.prepare().map_err(TransactionFailure::into_error).and_then(|()| transaction.finish());
    transaction.release();
    result
}

fn make<'a>(
    files: &'a Files,
    settings: Settings<'a>,
    changes: Vec<Change>,
    reflogs: Vec<ReflogWrite>,
    names: BTreeSet<Vec<u8>>,
    purpose: Purpose,
    allow_failure: bool,
) -> Result<Transaction<'a>> {
    let head = match files.read_raw(b"HEAD")?.map(|raw| raw.target) {
        Ok(Some(Target::Symbolic(target))) => Some(target),
        _ => None,
    };
    let mut transaction = Transaction {
        files,
        settings,
        purpose,
        names,
        reflogs,
        steps: Vec::new(),
        fresh: Vec::new(),
        head,
        packed_lock: None,
        packed: None,
        allow_failure,
        rejections: Vec::new(),
    };
    for change in changes {
        transaction.push(change.into(), None, None);
    }
    Ok(transaction)
}

/// Checks and locks all `changes`, keeping the locks for `commit`. Upstream
/// `files_transaction_prepare`.
pub(super) fn prepare<'a>(
    files: &'a Files,
    settings: Settings<'a>,
    changes: Vec<Change>,
    reflogs: Vec<ReflogWrite>,
    names: BTreeSet<Vec<u8>>,
    purpose: Purpose,
    allow_failure: bool,
) -> std::result::Result<(Box<dyn PreparedTransaction + 'a>, Vec<Rejected>, Vec<Change>), TransactionFailure> {
    let mut transaction = make(files, settings, changes, reflogs, names, purpose, allow_failure)
        .map_err(TransactionFailure::generic)?;
    if let Err(failure) = transaction.prepare() {
        transaction.release();
        return Err(failure);
    }
    let hook_changes = transaction
        .steps
        .iter()
        .filter(|step| !step.pending.log_only)
        .map(|step| step.pending.change.clone())
        .collect();
    let rejections = std::mem::take(&mut transaction.rejections);
    Ok((Box::new(PreparedFiles { transaction: Some(transaction) }), rejections, hook_changes))
}

struct PreparedFiles<'a> {
    transaction: Option<Transaction<'a>>,
}

impl PreparedTransaction for PreparedFiles<'_> {
    fn commit(&mut self) -> Result<()> {
        let Some(mut transaction) = self.transaction.take() else { return Ok(()) };
        let result = transaction.finish();
        transaction.release();
        result
    }

    fn abort(&mut self) {
        if let Some(mut transaction) = self.transaction.take() {
            transaction.release();
        }
    }
}

impl Drop for PreparedFiles<'_> {
    fn drop(&mut self) {
        self.abort();
    }
}

impl Transaction<'_> {
    fn push(&mut self, pending: Pending, parent: Option<usize>, mirrors: Option<usize>) {
        let current = Oid::null(self.files.hash);
        self.steps.push(Step {
            pending,
            parent,
            mirrors,
            current,
            is_packed: false,
            lock: None,
            is_written: false,
            rejected: false,
        });
    }

    /// Whether the step removes the ref, and not only its loose file.
    fn deletes(&self, step: &Step) -> bool {
        self.purpose == Purpose::Change && !step.rejected && removes(step)
    }

    /// Upstream `files_transaction_prepare`.
    fn prepare(&mut self) -> std::result::Result<(), TransactionFailure> {
        let mut at = 0;
        while at < self.steps.len() {
            match self.prepare_step(at) {
                Ok(()) => {}
                Err(failure) if self.allow_failure && failure.rejectable() => self.reject(at, failure),
                Err(failure) => return Err(failure),
            }
            at += 1;
        }
        let packed = self.files.packed().map_err(TransactionFailure::generic)?;
        let fresh = std::mem::take(&mut self.fresh);
        for (step_at, name) in fresh {
            if self.steps[step_at].rejected {
                continue;
            }
            match check_available(&*packed, &name, &self.names, None) {
                Ok(()) => {}
                Err(failure) if self.allow_failure && failure.rejectable() => self.reject(step_at, failure),
                Err(failure) => return Err(failure),
            }
        }
        // Root refs such as `ORIG_HEAD` are never packed.
        let gone: Vec<Vec<u8>> = self
            .steps
            .iter()
            .filter(|step| self.deletes(step) && step.pending.change.name.contains(&b'/'))
            .map(|step| step.pending.change.name.clone())
            .collect();
        if gone.is_empty() {
            return Ok(());
        }
        let (lock, packed) = self.files.lock_packed(&self.settings).map_err(TransactionFailure::generic)?;
        let feed = deletions_input(&gone, self.files.hash);
        let rewrite: BTreeMap<Vec<u8>, Rewrite> =
            gone.iter().map(|name| (name.clone(), Rewrite::Remove)).collect();
        if !gone.iter().any(|name| packed.find(name).is_some()) {
            let _ = run_transaction_hook(self.settings.context, HookState::Aborted, &feed);
            self.packed_lock = Some(lock);
            return Ok(());
        }
        if run_transaction_hook(self.settings.context, HookState::Preparing, &feed)
            .map_err(TransactionFailure::generic)?
            != 0
        {
            let _ = run_transaction_hook(self.settings.context, HookState::Aborted, &feed);
            return Err(TransactionFailure::generic(aborted_by_hook(HookState::Preparing)));
        }
        let replacement = self
            .settings
            .replace_packed(&lock, &packed.rewritten(&rewrite))
            .map_err(TransactionFailure::generic)?;
        if run_transaction_hook(self.settings.context, HookState::Prepared, &feed)
            .map_err(TransactionFailure::generic)?
            != 0
        {
            drop(replacement);
            let _ = run_transaction_hook(self.settings.context, HookState::Aborted, &feed);
            return Err(TransactionFailure::generic(aborted_by_hook(HookState::Prepared)));
        }
        self.packed = Some(PackedTransaction { feed, replacement });
        self.packed_lock = Some(lock);
        Ok(())
    }

    /// Records that a batch skips this step. Upstream `ref_transaction_maybe_set_rejected`.
    fn reject(&mut self, at: usize, failure: TransactionFailure) {
        let pending = self.steps[at].pending.clone();
        let rejected = Rejected::from_change(&pending.change, failure.refusal, failure.details(), self.files.hash);
        self.steps[at].rejected = true;
        self.names.remove(&pending.change.name);
        self.rejections.push(rejected);
    }

    /// Locks one ref, checks it, and writes the new value to the lock file. Upstream
    /// `lock_ref_for_update`.
    fn prepare_step(&mut self, at: usize) -> std::result::Result<(), TransactionFailure> {
        let pending = &self.steps[at].pending;
        let Pending { change, log_only, via_head, origin } = pending.clone();
        let name = &change.name;
        let refuse = |refusal: Refusal, reason: &[u8]| {
            TransactionFailure::refused(
                refusal,
                [&b"cannot lock ref '"[..], &origin[..], &b"': "[..], reason].concat(),
            )
        };

        let is_plain = !log_only && !via_head && self.purpose == Purpose::Change;
        if is_plain && change.log != LogPolicy::Never && self.head.as_ref() == Some(name) {
            let mut head = split_head(&mut self.names, pending)?;
            head.origin.clone_from(&origin);
            self.push(head, None, Some(at));
        }

        let must_exist = !log_only && !matches!(change.old, None | Some(OldValue::Missing));
        let case_conflict = self.steps[..at]
            .iter()
            .any(|step| step.pending.change.name.eq_ignore_ascii_case(name));
        let lock = self.files.lock_ref(&self.settings, name, &self.names, must_exist, case_conflict);
        let lock = lock.map_err(|(refusal, reason)| refuse(refusal, &reason))?;
        self.steps[at].lock = Some(lock);

        let raw = self.files.read_raw(name).map_err(TransactionFailure::generic)?;
        let raw = raw.map_err(|error| {
            refuse(
                Refusal::Generic,
                &[&unresolved(name)[..], b": ", errno_text(&error).as_bytes()].concat(),
            )
        })?;
        self.steps[at].is_packed = raw.is_packed;
        let mut current = Oid::null(self.files.hash);
        let mut referent = None;
        match raw.target {
            Some(Target::Oid(oid)) => current = oid,
            Some(Target::Symbolic(target)) => referent = Some(target),
            Some(Target::Broken) => {
                return Err(refuse(Refusal::Generic, &[&unresolved(name)[..], b": reference broken"].concat()));
            }
            None if must_exist => return Err(refuse(Refusal::NonexistentRef, &unresolved(name))),
            None => {
                self.clear_place(name).map_err(|failure| refuse(failure.refusal, &failure.details()))?;
                let is_folded = self.settings.ignore_case;
                let stored = if is_folded { name.to_ascii_lowercase() } else { name.clone() };
                self.fresh.push((at, stored));
            }
        }

        if let Some(mirrored) = self.steps[at].mirrors {
            let Step { pending: Pending { change: mirrored, .. }, current: before, .. } = &self.steps[mirrored];
            if referent.as_ref() != Some(&mirrored.name) {
                return Err(TransactionFailure::new(Refusal::Generic, &[b"HEAD has been racily updated"]));
            }
            current = match &mirrored.old {
                Some(OldValue::Oid(oid)) => *oid,
                Some(OldValue::Missing) => Oid::null(self.files.hash),
                Some(OldValue::Symbolic(_)) | None => *before,
            };
        } else if let Some(target) = &referent {
            let is_valid = name::is_valid(target);
            if change.symbolic == SymbolicPolicy::Follow {
                let pending = &mut self.steps[at].pending;
                let moved = split_symbolic(&mut self.names, pending, target, name == b"HEAD")?;
                self.push(moved, Some(at), None);
            } else {
                let has_old_id = matches!(change.old, Some(OldValue::Missing | OldValue::Oid(_)));
                let read_target = read(self.files, target).map_err(TransactionFailure::generic)?;
                let resolution =
                    follow(self.files, target, read_target).map_err(TransactionFailure::generic)?;
                match resolution {
                    Resolution::Found { oid, .. } => current = oid,
                    Resolution::Missing | Resolution::Dangling if is_valid => {}
                    _ if has_old_id => return Err(refuse(Refusal::Generic, b"error reading reference")),
                    _ => {}
                }
                check_old(&self.steps[at].pending, &current, Some(target))?;
            }
        } else {
            check_old(&self.steps[at].pending, &current, None)?;
            let mut parent = self.steps[at].parent;
            while let Some(at) = parent {
                self.steps[at].current = current;
                parent = self.steps[at].parent;
            }
        }
        self.steps[at].current = current;
        self.write(at, referent.is_some()).map_err(TransactionFailure::generic)
    }

    /// Removes empty directories that a deleted ref left where `name` is to be a file.
    fn clear_place(&self, name: &[u8]) -> std::result::Result<(), TransactionFailure> {
        let path = self.files.path("", name);
        if !path.is_dir() || directory::remove_empty(&path).is_ok() {
            return Ok(());
        }
        check_available(self.files, name, &self.names, None)?;
        Err(TransactionFailure::refused(
            Refusal::NameConflict,
            message([
                &"there is a non-empty directory '" as _,
                &self.files.shown_path("", name).as_path() as _,
                &"' blocking reference '" as _,
                &name as _,
                &"'" as _,
            ]),
        ))
    }

    fn write(&mut self, at: usize, is_symbolic: bool) -> Result<()> {
        let Step { pending: Pending { change, log_only, .. }, current, lock, is_written, .. } = &mut self.steps[at];
        let Some(lock) = lock else { return Ok(()) };
        let text = match &change.new {
            Some(NewValue::Symbolic(target)) if !*log_only => [b"ref: ", &target[..], b"\n"].concat(),
            Some(NewValue::Oid(oid)) if !*log_only && (is_symbolic || oid != current) => {
                format!("{oid}\n").into_bytes()
            }
            _ => {
                lock.close();
                return Ok(());
            }
        };
        self.settings.write(lock, &text).map_err(|_| {
            let start = [b"cannot update ref '", &change.name[..], b"': couldn't write '"].concat();
            Error::Fatal(message([&&start[..] as _, &lock.path() as _, &"'" as _]))
        })?;
        *is_written = true;
        Ok(())
    }

    /// Upstream `files_transaction_finish`.
    fn finish(&mut self) -> Result<()> {
        // Who the committer is must be known before anything changes. Whether a new symbolic ref
        // gets an entry shows only later.
        let is_logged = |step: &Step| {
            let change = &step.pending.change;
            !step.rejected
                && (step.is_written || step.pending.log_only)
                && !matches!(change.new, Some(NewValue::Symbolic(_)))
                && self.files.wants_log(&self.settings, change)
        };
        if self.steps.iter().any(is_logged) {
            self.settings.committer()?;
        }
        // Updates come first, so that commits stay reachable all the time.
        for at in 0..self.steps.len() {
            if self.steps[at].rejected {
                continue;
            }
            if self.steps[at].is_written || self.steps[at].pending.log_only {
                self.log(&self.steps[at])?;
            }
            if self.steps[at].is_written {
                self.commit(at)?;
            }
        }
        // A ref without its reflog is less bad than a reflog without its ref.
        for step in self.steps.iter().filter(|step| self.deletes(step)) {
            let name = &step.pending.change.name;
            let path = self.files.path("logs", name);
            match directory::remove_file(&path) {
                Ok(()) => directory::remove_empty_parents(&path, spare_depth(name)),
                Err(error) => self.settings.context.odb.notices().warning(message([
                    &"unable to unlink '" as _,
                    &path.as_path() as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ])),
            }
        }
        let mut provided: Vec<&ReflogWrite> = self.reflogs.iter().collect();
        provided.sort_by_key(|write| write.index);
        for write in provided {
            self.files.append_provided_log(&self.settings, &write.name, &write.entry).map_err(Error::Fatal)?;
        }
        if let Some(PackedTransaction { feed, replacement }) = self.packed.take() {
            replacement.commit()?;
            let _ = run_transaction_hook(self.settings.context, HookState::Committed, &feed);
        }
        for step in self.steps.iter().filter(|step| !step.rejected && removes(step) && !step.is_packed) {
            let path = self.files.path("", &step.pending.change.name);
            directory::remove_file(&path).map_err(|error| Error::io("unable to unlink", &path, &error))?;
        }
        Ok(())
    }

    /// Upstream `parse_and_write_reflog`. An update that only checks a symbolic ref gets an entry
    /// too, with the null id.
    fn log(&self, step: &Step) -> Result<()> {
        let change = &step.pending.change;
        let new = match &change.new {
            Some(NewValue::Oid(oid)) => *oid,
            Some(NewValue::Deleted) | None => Oid::null(self.files.hash),
            Some(NewValue::Symbolic(target)) => match follow(self.files, target, read(self.files, target)?)? {
                Resolution::Found { oid, .. } => oid,
                _ => return Ok(()),
            },
        };
        self.files.write_log(&self.settings, change, (step.current, new)).map_err(|reason| {
            fatal(&[b"cannot update the ref '", &change.name, b"': ", &reason])
        })
    }

    fn commit(&mut self, at: usize) -> Result<()> {
        let step = &mut self.steps[at];
        let name = &step.pending.change.name;
        let path = self.files.path("", name);
        if self.settings.links
            && let Some(NewValue::Symbolic(target)) = &step.pending.change.new
        {
            let linked = directory::remove_file(&path).and_then(|()| symlink(OsStr::from_bytes(target), &path));
            self.settings.context.odb.notices().warning(SYMLINK_WARNING);
            if linked.is_ok() {
                return Ok(());
            }
        }
        match step.lock.take() {
            Some(lock) => commit_ref(lock, &path, name),
            None => Ok(()),
        }
    }

    /// Gives all locks back, aborts a prepared packed transaction, and removes directories that
    /// are empty now.
    fn release(&mut self) {
        for step in &mut self.steps {
            step.lock = None;
        }
        let packed = self.packed.take();
        for step in &self.steps {
            let name = &step.pending.change.name;
            directory::remove_empty_parents(&self.files.path("", name), spare_depth(name));
        }
        if let Some(packed) = packed {
            drop(packed.replacement);
            let _ = run_transaction_hook(self.settings.context, HookState::Aborted, &packed.feed);
        }
        self.packed_lock = None;
    }
}

fn removes(step: &Step) -> bool {
    !step.pending.log_only && step.pending.change.new == Some(NewValue::Deleted)
}

/// How many directories above a ref go away with it. The first two, such as `refs/heads`, stay.
fn spare_depth(name: &[u8]) -> usize {
    name.iter().filter(|&&byte| byte == b'/').count().saturating_sub(2)
}

/// Renames a finished lock file into place. Upstream `commit_ref`.
pub(super) fn commit_ref(lock: Lock, path: &Path, name: &[u8]) -> Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        // If it is not empty, the rename fails and tells.
        let _ = directory::remove_empty(path);
    }
    lock.commit().map_err(|_| fatal(&[b"couldn't set '", name, b"'"]))
}

impl Files {
    /// Locks the loose file of a ref, which need not exist. Upstream `lock_raw_ref`.
    pub(super) fn lock_ref(
        &self,
        settings: &Settings<'_>,
        name: &[u8],
        others: &BTreeSet<Vec<u8>>,
        must_exist: bool,
        case_conflict: bool,
    ) -> std::result::Result<Lock, (Refusal, Vec<u8>)> {
        let path = self.path("", name);
        let mut attempts = 3;
        loop {
            attempts -= 1;
            match create_parents(&path, settings.sharing) {
                Ok(()) => {}
                Err(obstacle) if obstacle.kind() == ErrorKind::NotFound && attempts > 0 => continue,
                Err(obstacle) if obstacle.kind() == ErrorKind::AlreadyExists => {
                    let failure = match check_available(self, name, others, None) {
                        Err(_) if must_exist => {
                            return Err((Refusal::NonexistentRef, unresolved(name)));
                        }
                        Err(failure) => return Err((failure.refusal, failure.details())),
                        Ok(()) => (
                            Refusal::Generic,
                            message([
                                &"unable to create lock file " as _,
                                &path.as_path() as _,
                                &".lock; non-directory in the way" as _,
                            ]),
                        ),
                    };
                    return Err(failure);
                }
                Err(_) => {
                    return Err((
                        Refusal::Generic,
                        message([&"unable to create directory for " as _, &path.as_path() as _]),
                    ));
                }
            }
            match Lock::try_acquire(&path, settings.lock) {
                Ok(lock) => return Ok(lock),
                // Not held, so maybe the directory went away again.
                Err(_) if attempts > 0 && !suffixed(&path, ".lock").exists() => {}
                Err(error) => {
                    let refusal = if error.kind() == ErrorKind::AlreadyExists {
                        if settings.ignore_case && case_conflict {
                            Refusal::CaseConflict
                        } else {
                            Refusal::CreateExists
                        }
                    } else {
                        Refusal::Generic
                    };
                    return Err((refusal, unable_to_lock(&path, &error)));
                }
            }
        }
    }

    /// Locks `packed-refs`, and reads what it holds now.
    pub(super) fn lock_packed(&self, settings: &Settings<'_>) -> Result<(Lock, Rc<PackedRefs>)> {
        let mut lock = Lock::acquire(&self.common_dir.join("packed-refs"), settings.packed_lock)?;
        lock.close();
        // A new file can have the size and the time of the one that was read before.
        self.packed.replace(None);
        Ok((lock, self.packed()?))
    }
}

impl Settings<'_> {
    /// Stages the content of `packed-refs`, whose lock is held.
    pub fn replace_packed(&self, lock: &Lock, text: &[u8]) -> Result<Replacement> {
        Replacement::create(&lock.path().with_extension(""), text, self.sharing, self.durability)
    }
}
