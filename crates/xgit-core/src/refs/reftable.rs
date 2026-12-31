//! Refs in reftables. Upstream `refs/reftable-backend.c`.
//!
//! Each worktree has a stack for its own refs, besides the one that all share. An update of refs
//! from several stacks locks and checks them all first, but then they change one after another.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::num::{NonZeroU8, NonZeroU16};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use crate::config::Config;
use crate::durability::Durability;
use crate::environment::Environment;
use crate::ident::{self, IdentFlags, IdentSettings, Role};
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;
use crate::reflog::{Reflog, ReflogEntry};
use crate::reftable::{
    Addition, Failure, LogRecord, LogUpdate, LogValue, Record as _, RefRecord, RefValue, Stack, WriteOptions,
};
use crate::{Error, Result};

use super::files::{is_missing, parse_loose};
use super::name::{self, Owner};
use super::transaction::{
    Change, LogPolicy, LogRefs, NewValue, OldValue, Pending, PreparedTransaction, ReflogWrite, Refusal, Rejected,
    SymbolicPolicy, TransactionFailure, UpdateContext, check_available, check_old, fatal, peel, split_head,
    split_symbolic,
};
use super::{
    Backend, Duplication, Effort, OptimizeOptions, Original, Peeled, ReflogExpiry, Resolution, Stored, Target, follow,
    read,
};

type SharedStack = Rc<RefCell<Stack>>;

pub(super) struct Reftable {
    /// Where the files next to the refs are, such as `FETCH_HEAD`.
    git_dir: PathBuf,
    /// The stack of the current worktree.
    own: PathBuf,
    common: PathBuf,
    worktrees: PathBuf,
    hash: HashKind,
    stacks: RefCell<BTreeMap<PathBuf, SharedStack>>,
}

#[derive(Clone, Copy, Debug)]
struct Settings {
    options: WriteOptions,
    log_refs: LogRefs,
}

impl Settings {
    /// Upstream `reftable_be_write_options`.
    fn load(context: &UpdateContext<'_>) -> Result<Self> {
        let config = &context.repository.config;
        let default = WriteOptions::default();
        let block_size = number(config, "reftable.blocksize", "reftable block size cannot exceed 16MB", |value| {
            u32::try_from(value).ok().filter(|size| *size < 1 << 24)
        })?;
        let restart_interval =
            number(config, "reftable.restartinterval", "reftable block size cannot exceed 65535", |value| {
                u16::try_from(value).ok()
            })?;
        let geometric_factor =
            number(config, "reftable.geometricfactor", "reftable geometric factor cannot exceed 255", |value| {
                u8::try_from(value).ok()
            })?;
        let lock_timeout = match config.integer("reftable.locktimeout")? {
            None => Some(Duration::from_millis(100)),
            Some(-1) => None,
            Some(value) => Some(Duration::from_millis(u64::try_from(value).map_err(|_| {
                Error::fatal("reftable lock timeout does not support negative values other than -1")
            })?)),
        };
        let durability = Durability::from_config(config, context.environment, context.odb.notices())?;
        let options = WriteOptions {
            block_size: block_size.filter(|size| *size > 0).unwrap_or(default.block_size),
            restart_interval: restart_interval.and_then(NonZeroU16::new).unwrap_or(default.restart_interval),
            index_objects: config.flag("reftable.indexobjects")?.unwrap_or(default.index_objects),
            auto_compact: context.environment.flag("GIT_TEST_REFTABLE_AUTOCOMPACTION", true)?,
            geometric_factor: geometric_factor.and_then(NonZeroU8::new).unwrap_or(default.geometric_factor),
            lock_timeout,
            // `log_message` brings them into shape.
            exact_log_message: true,
            sharing: Sharing::from_config(config)?,
            durability: Some(durability),
            ..default
        };
        Ok(Self { options, log_refs: LogRefs::load(context.repository)? })
    }
}

fn number<T>(config: &Config, key: &str, problem: &str, convert: impl Fn(i64) -> Option<T>) -> Result<Option<T>> {
    let Some(value) = config.integer(key)? else { return Ok(None) };
    convert(value).map(Some).ok_or_else(|| Error::fatal(problem))
}

/// Who changes refs, and when.
#[derive(Clone, Debug)]
struct Committer {
    name: Vec<u8>,
    email: Vec<u8>,
    time: u64,
    /// Minutes east of UTC.
    offset: i16,
}

impl Committer {
    fn load(context: &UpdateContext<'_>) -> Result<Self> {
        let settings = IdentSettings::from_config(&context.repository.config)?;
        let line = ident::committer_info(context.environment, &settings, IdentFlags::NONE)
            .map_err(ident::report_failure)?;
        let malformed = || fatal(&[b"malformed committer identity '", &line, b"'"]);
        let split = ident::split_ident_line(&line).ok_or_else(malformed)?;
        let text = |bytes| std::str::from_utf8(bytes).ok();
        let time = split.date.and_then(text).and_then(|date| date.parse().ok()).ok_or_else(malformed)?;
        let zone: i16 = split.tz.and_then(text).and_then(|zone| zone.parse().ok()).ok_or_else(malformed)?;
        Ok(Self { name: split.name.to_vec(), email: split.mail.to_vec(), time, offset: zone / 100 * 60 + zone % 100 })
    }

    fn log(&self, name: &[u8], update_index: u64, (old, new): (Oid, Oid), message: &[u8]) -> LogRecord {
        let Self { name: committer, email, time, offset } = self.clone();
        let update = LogUpdate { old, new, name: committer, email, time, offset, message: message.to_vec() };
        LogRecord { name: name.to_vec(), update_index, value: LogValue::Update(update) }
    }
}

/// The records of one new table.
#[derive(Debug, Default)]
struct Batch {
    refs: Vec<RefRecord>,
    logs: Vec<LogRecord>,
}

/// A change that is ready to be written.
#[derive(Debug)]
struct Queued {
    /// The name in the stack.
    name: Vec<u8>,
    change: Pending,
    /// What the ref resolves to now, or the null id.
    current: Oid,
    is_symbolic: bool,
}

struct Locked {
    directory: PathBuf,
    stack: SharedStack,
    addition: Addition,
    queued: Vec<Queued>,
    reflogs: Vec<ReflogWrite>,
}

struct Transaction<'a> {
    refs: &'a Reftable,
    context: &'a UpdateContext<'a>,
    options: WriteOptions,
    log_refs: LogRefs,
    /// What the transaction changes, apart from logs.
    names: BTreeSet<Vec<u8>>,
    pending: VecDeque<Pending>,
    locked: Vec<Locked>,
    /// Changes whose ref does not exist yet, which the final check can reject.
    fresh: Vec<Change>,
    /// The ref that `HEAD` points to.
    head: Option<Vec<u8>>,
    allow_failure: bool,
    rejections: Vec<Rejected>,
}

pub(super) fn is_marker(update: &LogUpdate) -> bool {
    update.old.is_null() && update.new.is_null()
}

fn tombstone(name: &[u8], update_index: u64) -> LogRecord {
    LogRecord { name: name.to_vec(), update_index, value: LogValue::Deletion }
}

fn direct(oid: Oid, peeled: Option<Oid>) -> RefValue {
    match peeled {
        Some(target) => RefValue::Peeled { value: oid, target },
        None => RefValue::Oid(oid),
    }
}

/// The minutes east of UTC for a reflog entry's `[+-]HHMM` time zone.
fn log_offset(zone: i32) -> Result<i16> {
    let minutes = crate::date::tz_to_minutes(zone);
    i16::try_from(minutes).map_err(|_| Error::fatal("reflog entry has an invalid time zone"))
}

/// The line to store for a message, which is cut to fit into a block. Upstream allows it half
/// of one.
fn log_message(message: &[u8], options: &WriteOptions) -> Vec<u8> {
    let limit = usize::try_from(options.block_size / 2).unwrap_or(usize::MAX);
    [&message[..message.len().min(limit)], b"\n"].concat()
}

impl Reftable {
    pub fn new(git_dir: &Path, common_dir: &Path, hash: HashKind) -> Self {
        Self {
            git_dir: git_dir.to_owned(),
            own: git_dir.join("reftable"),
            common: common_dir.join("reftable"),
            worktrees: common_dir.join("worktrees"),
            hash,
            stacks: RefCell::default(),
        }
    }

    /// The directory of the stack that `name` belongs to, and its name there.
    fn locate<'a>(&self, name: &'a [u8]) -> (PathBuf, &'a [u8]) {
        match name::owner(name) {
            Owner::Current => (self.own.clone(), name),
            Owner::Shared => (self.common.clone(), name),
            Owner::Main { name } => (self.common.clone(), name),
            Owner::Linked { id, name } => {
                let directory = self.worktrees.join(OsStr::from_bytes(id)).join("reftable");
                // One stack must not be opened twice, or it would wait for its own lock.
                match (fs::canonicalize(&directory), fs::canonicalize(&self.own)) {
                    (Ok(path), Ok(own)) if path == own => (self.own.clone(), name),
                    _ => (directory, name),
                }
            }
        }
    }

    /// The stack in `directory` as it is now.
    fn stack(&self, directory: &Path) -> Result<SharedStack> {
        if let Some(stack) = self.stacks.borrow().get(directory) {
            stack.borrow_mut().reload().map_err(unreadable)?;
            return Ok(Rc::clone(stack));
        }
        let stack = Rc::new(RefCell::new(Stack::open(directory, self.hash).map_err(unreadable)?));
        self.stacks.borrow_mut().insert(directory.to_owned(), Rc::clone(&stack));
        Ok(stack)
    }

    fn stack_of<'a>(&self, name: &'a [u8]) -> Result<(SharedStack, &'a [u8])> {
        let (directory, name) = self.locate(name);
        Ok((self.stack(&directory)?, name))
    }

    fn is_linked(&self) -> bool {
        self.own != self.common
    }

    /// The names that one worktree sees, out of what the shared stack and its own one have.
    fn visible<T>(
        &self,
        list: impl Fn(&Stack) -> Result<Vec<T>, Failure>,
        name: impl Fn(&T) -> &[u8],
    ) -> Result<Vec<T>> {
        let mut found = list(&self.stack(&self.common)?.borrow()).map_err(unreadable)?;
        if self.is_linked() {
            found.retain(|item| name::owner(name(item)) == Owner::Shared);
            let own = list(&self.stack(&self.own)?.borrow()).map_err(unreadable)?;
            let own_names: BTreeSet<Vec<u8>> = own.iter().map(|item| name(item).to_vec()).collect();
            found.retain(|item| !own_names.contains(name(item)));
            found.extend(own);
            found.sort_by(|a, b| name(a).cmp(name(b)));
        }
        Ok(found)
    }

    fn log_exists(&self, name: &[u8]) -> Result<bool> {
        let (stack, name) = self.stack_of(name)?;
        let logs = stack.borrow().merged().read_logs(name).map_err(unreadable)?;
        Ok(!logs.is_empty())
    }

    /// Upstream `should_write_log`.
    fn wants_log(&self, name: &[u8], log_refs: LogRefs) -> Result<bool> {
        Ok(log_refs.creates(name) || self.log_exists(name)?)
    }

    /// The records for the changes queued for one stack. Upstream `write_transaction_table`.
    fn records(
        &self,
        locked: &Locked,
        options: &WriteOptions,
        log_refs: LogRefs,
        committer: &Committer,
    ) -> Result<Batch> {
        // Not borrowed for long, because looking for other refs reloads the stack.
        let stack = &locked.stack;
        let update_index = stack.borrow().next_update_index().map_err(unwritable)?;
        let mut batch = Batch::default();
        for Queued { name, change: Pending { change, log_only, .. }, current, is_symbolic } in &locked.queued {
            let Some(new) = &change.new else { continue };
            if *new == NewValue::Deleted && !is_symbolic {
                let logs = stack.borrow().merged().read_logs(name).map_err(unwritable)?;
                batch.logs.extend(logs.iter().map(|log| tombstone(name, log.update_index)));
            } else if change.log == LogPolicy::Always
                || (change.log == LogPolicy::Configured && self.wants_log(&change.name, log_refs)?)
            {
                let oid = match new {
                    NewValue::Deleted => Some(Oid::null(self.hash)),
                    NewValue::Oid(oid) => Some(*oid),
                    NewValue::Symbolic(target) => match follow(self, target, read(self, target)?)? {
                        Resolution::Found { oid, .. } => Some(oid),
                        _ => None,
                    },
                };
                if let Some(oid) = oid {
                    let message = log_message(&change.message, options);
                    batch.logs.push(committer.log(name, update_index, (*current, oid), &message));
                }
            }
            if *log_only {
                continue;
            }
            let value = match new {
                NewValue::Deleted => RefValue::Deletion,
                NewValue::Oid(oid) => direct(*oid, change.peeled),
                NewValue::Symbolic(target) => RefValue::Symbolic(target.clone()),
            };
            batch.refs.push(RefRecord { name: name.clone(), update_index, value });
        }
        for write in &locked.reflogs {
            let ReflogWrite { name, entry, index } = write;
            let split = ident::split_ident_line(&entry.committer).ok_or_else(|| {
                Error::Fatal(crate::error::message([
                    &"malformed committer identity '" as _,
                    &entry.committer as _,
                    &"'" as _,
                ]))
            })?;
            let time = u64::try_from(entry.time)
                .map_err(|_| Error::fatal("reflog entry has a negative timestamp"))?;
            let offset = log_offset(entry.zone)?;
            let record_index = update_index
                .checked_add(*index)
                .ok_or_else(|| Error::fatal("reflog update index overflow"))?;
            let message = log_message(&entry.message, options);
            batch.logs.push(LogRecord {
                name: name.clone(),
                update_index: record_index,
                value: LogValue::Update(LogUpdate {
                    old: entry.old,
                    new: entry.new,
                    name: split.name.to_vec(),
                    email: split.mail.to_vec(),
                    time,
                    offset,
                    message,
                }),
            });
        }
        Ok(batch)
    }
}

impl Transaction<'_> {
    /// The position in `locked` of the stack for `name`, which gets locked if it is not yet.
    fn lock(&mut self, name: &[u8]) -> Result<usize> {
        let (directory, _) = self.refs.locate(name);
        if let Some(position) = self.locked.iter().position(|locked| locked.directory == directory) {
            return Ok(position);
        }
        let stack = self.refs.stack(&directory)?;
        let addition = begin(&stack, self.options)?;
        self.locked.push(Locked { directory, stack, addition, queued: Vec::new(), reflogs: Vec::new() });
        Ok(self.locked.len() - 1)
    }

    fn queue(&mut self, change: Pending, current: Oid, is_symbolic: bool) -> Result<()> {
        let position = self.lock(&change.change.name)?;
        let name = self.refs.locate(&change.change.name).1.to_vec();
        self.locked[position].queued.push(Queued { name, change, current, is_symbolic });
        Ok(())
    }

    /// Checks one change against what the ref is now, and splits it when it goes through a
    /// symbolic ref. Upstream `prepare_single_update`.
    fn prepare_pending(&mut self, mut pending: Pending) -> std::result::Result<Option<Change>, TransactionFailure> {
        let Pending { change, origin, .. } = &pending;
        let (name, origin) = (change.name.clone(), origin.clone());
        let refuse = |refusal: Refusal, reason: &[u8]| {
            TransactionFailure::refused(
                refusal,
                [&b"cannot lock ref '"[..], &origin[..], &b"': "[..], reason].concat(),
            )
        };
        let local = self.refs.locate(&name).1;

        if self.head.as_deref() == Some(local) && !pending.log_only && !pending.via_head {
            self.pending.push_back(split_head(&mut self.names, &pending)?);
        }

        // Upstream reads first, so another process can still change a ref in a second stack.
        self.lock(&name).map_err(TransactionFailure::generic)?;
        let mut current = Oid::null(self.refs.hash);
        let mut referent = None;
        match self.refs.read(&name).map_err(TransactionFailure::generic)? {
            Some(Target::Oid(oid)) => current = oid,
            Some(Target::Symbolic(target)) => referent = Some(target),
            Some(Target::Broken) => return Err(refuse(Refusal::Generic, b"error reading reference")),
            None if matches!(change.old, None | Some(OldValue::Missing)) => {
                self.fresh.push(change.clone());
                let effective = (!pending.log_only).then(|| pending.change.clone());
                if !matches!(change.new, None | Some(NewValue::Deleted)) {
                    self.queue(pending, current, false).map_err(TransactionFailure::generic)?;
                }
                return Ok(effective);
            }
            None => {
                return Err(refuse(
                    Refusal::NonexistentRef,
                    &[&b"unable to resolve reference '"[..], &name[..], &b"'"[..]].concat(),
                ));
            }
        }

        if let Some(target) = &referent {
            let replaces = change.symbolic == SymbolicPolicy::Replace;
            if !replaces && name::is_valid(target) {
                self.lock(target).map_err(TransactionFailure::generic)?;
            }
            let resolution = follow(self.refs, &name, Some(Target::Symbolic(target.clone())))
                .map_err(TransactionFailure::generic)?;
            match resolution {
                Resolution::Found { oid, .. } => current = oid,
                Resolution::Broken | Resolution::TooDeep if replaces && change.old.is_some() => {
                    return Err(refuse(Refusal::Generic, b"error reading reference"));
                }
                _ => {}
            }
            if !replaces {
                self.pending.push_back(split_symbolic(&mut self.names, &mut pending, target, local == b"HEAD")?);
            }
        }

        check_old(&pending, &current, referent.as_deref())?;
        let changes = match &pending.change.new {
            None => false,
            Some(NewValue::Deleted) => !current.is_null(),
            Some(NewValue::Oid(oid)) => *oid != current,
            Some(NewValue::Symbolic(_)) => true,
        };
        let effective = (!pending.log_only).then(|| pending.change.clone());
        if changes || pending.log_only || referent.is_some() {
            self.queue(pending, current, referent.is_some()).map_err(TransactionFailure::generic)?;
        }
        Ok(effective)
    }

    /// Records that a batch skips this change and drops what it queued.
    fn reject(&mut self, change: &Change, failure: TransactionFailure) {
        let rejected = Rejected::from_change(change, failure.refusal, failure.details(), self.refs.hash);
        self.rejections.push(rejected);
        self.names.remove(&change.name);
        for locked in &mut self.locked {
            locked.queued.retain(|queued| queued.change.change.name != change.name);
        }
    }
}

struct PreparedReftable<'a> {
    transaction: Option<Transaction<'a>>,
}

impl PreparedTransaction for PreparedReftable<'_> {
    fn commit(&mut self) -> Result<()> {
        let Some(mut transaction) = self.transaction.take() else { return Ok(()) };
        let committer = Committer::load(transaction.context)?;
        let (refs, options, log_refs) = (transaction.refs, transaction.options, transaction.log_refs);
        let mut result = Ok(());
        for locked in transaction.locked.drain(..) {
            let batch = match refs.records(&locked, &options, log_refs, &committer) {
                Ok(batch) => batch,
                Err(error) => {
                    result = Err(error);
                    break;
                }
            };
            let mut last = match locked.stack.borrow().next_update_index() {
                Ok(last) => last,
                Err(failure) => {
                    result = Err(unwritable(failure));
                    break;
                }
            };
            if let Some(max) = locked.reflogs.iter().map(|write| write.index).max() {
                let Some(raised) = last.checked_add(max) else {
                    result = Err(Error::fatal("reflog update index overflow"));
                    break;
                };
                last = raised;
            }
            if let Err(error) = finish(&locked.stack, locked.addition, last, batch) {
                result = Err(error);
                break;
            }
        }
        result
    }

    fn abort(&mut self) {
        self.transaction.take();
    }
}

impl Drop for PreparedReftable<'_> {
    fn drop(&mut self) {
        self.abort();
    }
}

fn unreadable(failure: Failure) -> Error {
    Error::fatal(format!("reftable: reading failure: {failure}"))
}

fn unwritable(failure: Failure) -> Error {
    Error::fatal(format!("reftable: transaction failure: {failure}"))
}

fn begin(stack: &SharedStack, options: WriteOptions) -> Result<Addition> {
    stack.borrow_mut().begin(options).map_err(|failure| match failure {
        Failure::Locked => Error::fatal("cannot lock references"),
        failure => Error::fatal(format!("reftable: transaction prepare: {failure}")),
    })
}

/// Writes `batch` as one table. Its records have update indexes up to `last`, or are log
/// entries that stay under the one they have.
fn finish(stack: &SharedStack, mut addition: Addition, last: u64, mut batch: Batch) -> Result<()> {
    write(stack, &mut addition, last, &mut batch)?;
    stack.borrow_mut().commit(addition).map_err(unwritable)
}

fn write(stack: &SharedStack, addition: &mut Addition, last: u64, batch: &mut Batch) -> Result<()> {
    let first = stack.borrow().next_update_index().map_err(unwritable)?;
    batch.refs.sort_by(|a, b| a.name.cmp(&b.name));
    batch.logs.sort_by_cached_key(LogRecord::key);
    let written = addition.add(|writer| {
        writer.set_limits(first, last)?;
        batch.refs.iter().try_for_each(|record| writer.add_ref(record))?;
        batch.logs.iter().try_for_each(|record| writer.add_log(record))
    });
    written.map_err(unwritable)
}

/// The entry as readers of any format see it.
fn entry(update: &LogUpdate) -> Option<ReflogEntry> {
    let (name, email) = (Some(&update.name[..]), Some(&update.email[..]));
    let flags = IdentFlags::NONE.no_date();
    // Nothing is left to look up in the environment, except for an empty name.
    let (environment, settings) = (Environment::default(), IdentSettings::default());
    let committer = ident::fmt_ident(&environment, &settings, name, email, Role::Committer, None, flags).ok()?;
    let offset = i32::from(update.offset);
    Some(ReflogEntry {
        old: update.old,
        new: update.new,
        committer,
        time: i64::try_from(update.time).ok()?,
        zone: offset / 60 * 100 + offset % 60,
        message: update.message.strip_suffix(b"\n").unwrap_or(&update.message).to_vec(),
    })
}

fn stored(RefRecord { name, value, .. }: RefRecord) -> Result<Stored> {
    let (target, peeled) = match value {
        _ if !name::is_valid(&name) => (Target::Broken, Peeled::Unknown),
        RefValue::Deletion => (Target::Broken, Peeled::Unknown),
        RefValue::Oid(oid) => (Target::Oid(oid), Peeled::Unknown),
        RefValue::Peeled { value, target } => (Target::Oid(value), Peeled::To(target)),
        RefValue::Symbolic(target) => (Target::Symbolic(target), Peeled::Unknown),
    };
    if !name::is_valid(&name) && !name::is_safe(&name) {
        return Err(fatal(&[b"refname is dangerous: ", &name]));
    }
    Ok(Stored { name, target, peeled })
}

impl Backend for Reftable {
    fn read(&self, name: &[u8]) -> Result<Option<Target>> {
        if name::is_pseudo(name) {
            let path = self.git_dir.join(OsStr::from_bytes(name));
            return match fs::read(&path) {
                Ok(text) => Ok(Some(parse_loose(&text, self.hash))),
                Err(error) if is_missing(&error) => Ok(None),
                Err(error) => Err(Error::io("unable to read ref", &path, &error)),
            };
        }
        let (stack, name) = self.stack_of(name)?;
        let record = stack.borrow().read_ref(name).map_err(unreadable)?;
        Ok(record.and_then(|record| match record.value {
            RefValue::Deletion => None,
            RefValue::Oid(oid) | RefValue::Peeled { value: oid, .. } => Some(Target::Oid(oid)),
            RefValue::Symbolic(target) => Some(Target::Symbolic(target)),
        }))
    }

    fn list_root(&self) -> Result<Vec<Stored>> {
        let list = |stack: &Stack| {
            let mut found = Vec::new();
            let mut refs = stack.merged().refs_from(b"")?;
            while let Some(record) = refs.read_next()? {
                if record.name.starts_with(b"refs/") {
                    break;
                }
                if !record.is_deletion() && crate::reflog::write::is_root_ref(&record.name) {
                    found.push(record);
                }
            }
            Ok(found)
        };
        let found = self.visible(list, |record| &record.name)?;
        found.into_iter().map(stored).collect()
    }

    fn list(&self, prefix: &[u8]) -> Result<Vec<Stored>> {
        let list = |stack: &Stack| {
            let mut found = Vec::new();
            let mut refs = stack.merged().refs_from(prefix.max(b"refs/"))?;
            while let Some(record) = refs.read_next()? {
                if !record.name.starts_with(prefix) || !record.name.starts_with(b"refs/") {
                    break;
                }
                if !record.is_deletion() {
                    found.push(record);
                }
            }
            Ok(found)
        };
        let found = self.visible(list, |record| &record.name)?;
        found.into_iter().map(stored).collect()
    }

    fn read_log(&self, name: &[u8]) -> Result<Option<Reflog>> {
        let (stack, name) = self.stack_of(name)?;
        let logs = stack.borrow().merged().read_logs(name).map_err(unreadable)?;
        if logs.is_empty() {
            return Ok(None);
        }
        let mut reflog = Reflog::default();
        let updates = logs.iter().rev().filter_map(|log| match &log.value {
            LogValue::Update(update) if !is_marker(update) => Some(update),
            _ => None,
        });
        for (at, update) in updates.enumerate() {
            match entry(update) {
                Some(entry) => reflog.entries.push(entry),
                None => reflog.malformed.push(at + 1),
            }
        }
        Ok(Some(reflog))
    }

    fn append_log(
        &self,
        name: &[u8],
        old: Oid,
        new: Oid,
        message: &[u8],
        context: &UpdateContext<'_>,
    ) -> Result<()> {
        let settings = Settings::load(context)?;
        let committer = Committer::load(context)?;
        let (stack, name) = self.stack_of(name)?;
        let addition = begin(&stack, settings.options)?;
        let update_index = stack.borrow().next_update_index().map_err(unwritable)?;
        let logs = if new.is_null() {
            // Upstream `write_transaction_table` deletes the logs of a log-only update with a
            // null new id, where the files backend appends an entry with it.
            stack
                .borrow()
                .merged()
                .read_logs(name)
                .map_err(unwritable)?
                .iter()
                .map(|log| tombstone(name, log.update_index))
                .collect()
        } else {
            let message = log_message(message, &settings.options);
            vec![committer.log(name, update_index, (old, new), &message)]
        };
        finish(&stack, addition, update_index, Batch { refs: Vec::new(), logs })
    }

    fn log_names(&self) -> Result<Vec<Vec<u8>>> {
        let list = |stack: &Stack| {
            let mut found: Vec<Vec<u8>> = Vec::new();
            let mut logs = stack.merged().logs_from(b"")?;
            while let Some(record) = logs.read_next()? {
                if !record.is_deletion() && found.last() != Some(&record.name) && name::is_valid(&record.name) {
                    found.push(record.name);
                }
            }
            Ok(found)
        };
        self.visible(list, |name| name)
    }

    fn prepare<'a>(
        &'a self,
        changes: Vec<Change>,
        reflogs: Vec<ReflogWrite>,
        names: BTreeSet<Vec<u8>>,
        context: &'a UpdateContext<'a>,
        allow_failure: bool,
    ) -> std::result::Result<(Box<dyn PreparedTransaction + 'a>, Vec<Rejected>, Vec<Change>), TransactionFailure> {
        let settings = Settings::load(context).map_err(TransactionFailure::generic)?;
        let pending = changes.into_iter().map(Pending::from).collect();
        let mut transaction = Transaction {
            refs: self,
            context,
            options: settings.options,
            log_refs: settings.log_refs,
            names,
            pending,
            locked: Vec::new(),
            fresh: Vec::new(),
            head: None,
            allow_failure,
            rejections: Vec::new(),
        };
        for name in transaction.names.clone() {
            transaction.lock(&name).map_err(TransactionFailure::generic)?;
        }
        for write in reflogs {
            let position = transaction.lock(&write.name).map_err(TransactionFailure::generic)?;
            let local = transaction.refs.locate(&write.name).1.to_vec();
            transaction.locked[position].reflogs.push(ReflogWrite { name: local, ..write });
        }
        if let Some(Target::Symbolic(target)) = self.read(b"HEAD").map_err(TransactionFailure::generic)? {
            transaction.head = Some(target);
        }
        let mut hook_changes = Vec::new();
        while let Some(pending) = transaction.pending.pop_front() {
            let candidate = pending.clone();
            match transaction.prepare_pending(pending) {
                Ok(effective) => hook_changes.extend(effective),
                Err(failure) if transaction.allow_failure && failure.rejectable() => {
                    if !candidate.log_only {
                        hook_changes.push(candidate.change.clone());
                    }
                    transaction.reject(&candidate.change, failure);
                }
                Err(failure) => return Err(failure),
            }
        }
        let fresh = std::mem::take(&mut transaction.fresh);
        for change in fresh {
            if !transaction.names.contains(&change.name) {
                continue;
            }
            match check_available(self, &change.name, &transaction.names, None) {
                Ok(()) => {}
                Err(failure) if transaction.allow_failure && failure.rejectable() => {
                    transaction.reject(&change, failure);
                }
                Err(failure) => return Err(failure),
            }
        }
        let rejections = std::mem::take(&mut transaction.rejections);
        Ok((Box::new(PreparedReftable { transaction: Some(transaction) }), rejections, hook_changes))
    }

    /// Upstream `write_copy_table`.
    fn duplicate(&self, change: Duplication<'_>, context: &UpdateContext<'_>) -> Result<()> {
        let Duplication { from, to, message, original } = change;
        let settings = Settings::load(context)?;
        let committer = Committer::load(context)?;
        let ((from_directory, from_name), (to_directory, to_name)) = (self.locate(from), self.locate(to));
        let stack = self.stack(&to_directory)?;
        let addition = begin(&stack, settings.options)?;

        let failed = |parts: &[&[u8]]| Error::failed(parts.concat());
        let record = if from_directory == to_directory {
            stack.borrow().read_ref(from_name).map_err(unreadable)?
        } else {
            None
        };
        let value = match record.map(|record| record.value) {
            None | Some(RefValue::Deletion) => return Err(failed(&[b"refname ", from, b" not found"])),
            Some(RefValue::Symbolic(_)) => {
                let end = b" is a symbolic ref, copying it is not supported";
                return Err(failed(&[b"refname ", from, end]));
            }
            Some(value) => value,
        };
        let (RefValue::Oid(oid) | RefValue::Peeled { value: oid, .. }) = value else { return Ok(()) };
        if from_name == to_name {
            return Ok(());
        }
        let deletes = original == Original::Delete;
        check_available(self, to, &BTreeSet::new(), deletes.then_some(from)).map_err(|failure| {
            let details = failure.details();
            context.odb.notices().error(details.clone());
            failed(&[&details])
        })?;

        // The new log records that the old ref went away and that the new one came, which
        // takes two entries of different update indexes.
        let deleted_at = stack.borrow().next_update_index().map_err(unwritable)?;
        let created_at = deleted_at + u64::from(deletes);
        let message = &log_message(message, &settings.options);
        let null = Oid::null(self.hash);
        let mut batch = Batch::default();
        batch.refs.push(RefRecord { name: to_name.to_vec(), update_index: created_at, value });
        if deletes {
            let value = RefValue::Deletion;
            batch.refs.push(RefRecord { name: from_name.to_vec(), update_index: deleted_at, value });
            batch.logs.push(committer.log(to_name, deleted_at, (oid, null), message));
            let head = stack.borrow().read_ref(b"HEAD").map_err(unreadable)?;
            if head.is_some_and(|head| head.value == RefValue::Symbolic(from.to_vec())) {
                batch.logs.push(committer.log(b"HEAD", deleted_at, (oid, null), message));
            }
        }
        batch.logs.push(committer.log(to_name, created_at, (null, oid), message));
        for log in stack.borrow().merged().read_logs(from_name).map_err(unreadable)? {
            if deletes {
                batch.logs.push(tombstone(from_name, log.update_index));
            }
            batch.logs.push(LogRecord { name: to_name.to_vec(), ..log });
        }
        finish(&stack, addition, created_at, batch)
    }

    fn create_log(&self, name: &[u8], context: &UpdateContext<'_>) -> Result<()> {
        let settings = Settings::load(context)?;
        let (stack, name) = self.stack_of(name)?;
        let addition = begin(&stack, settings.options)?;
        if !stack.borrow().merged().read_logs(name).map_err(unreadable)?.is_empty() {
            return Ok(());
        }
        let update_index = stack.borrow().next_update_index().map_err(unwritable)?;
        let logs = vec![marker(name, update_index, self.hash)];
        finish(&stack, addition, update_index, Batch { refs: Vec::new(), logs })
    }

    fn delete_log(&self, name: &[u8], context: &UpdateContext<'_>) -> Result<()> {
        let settings = Settings::load(context)?;
        let (stack, name) = self.stack_of(name)?;
        let addition = begin(&stack, settings.options)?;
        let logs = stack.borrow().merged().read_logs(name).map_err(unreadable)?;
        let logs = logs.iter().map(|log| tombstone(name, log.update_index)).collect();
        let update_index = stack.borrow().next_update_index().map_err(unwritable)?;
        finish(&stack, addition, update_index, Batch { refs: Vec::new(), logs })
    }

    /// Upstream `reftable_be_reflog_expire`. Dropped entries take space until compaction.
    fn expire_log(&self, name: &[u8], expiry: ReflogExpiry<'_>, context: &UpdateContext<'_>) -> Result<()> {
        let settings = Settings::load(context)?;
        let (stack, name) = self.stack_of(name)?;
        let mut addition = begin(&stack, settings.options)?;
        let update_index = stack.borrow().next_update_index().map_err(unwritable)?;
        let current = stack.borrow().read_ref(name).map_err(unreadable)?;
        let mut logs = stack.borrow().merged().read_logs(name).map_err(unreadable)?;
        logs.retain(|log| !matches!(&log.value, LogValue::Update(update) if is_marker(update)));

        let mut last = None;
        for log in logs.iter_mut().rev() {
            let LogValue::Update(update) = &mut log.value else { continue };
            if entry(update).is_some_and(|entry| (expiry.drops)(&entry)) {
                log.value = LogValue::Deletion;
                continue;
            }
            if let Some(last) = last.replace(update.new)
                && expiry.rewrite
            {
                update.old = last;
            }
        }
        if logs.iter().all(LogRecord::is_deletion) {
            logs.push(marker(name, update_index, self.hash));
        }
        let mut batch = Batch { refs: Vec::new(), logs };
        let points_to_object = current.is_some_and(|record| match record.value {
            RefValue::Oid(oid) | RefValue::Peeled { value: oid, .. } => !oid.is_null(),
            RefValue::Deletion | RefValue::Symbolic(_) => false,
        });
        if let Some(oid) = last.filter(|oid| expiry.update_ref && points_to_object && !oid.is_null()) {
            let value = direct(oid, peel(&oid, context.odb)?);
            batch.refs.push(RefRecord { name: name.to_vec(), update_index, value });
        }
        if expiry.dry_run {
            return write(&stack, &mut addition, update_index, &mut batch);
        }
        finish(&stack, addition, update_index, batch)
    }

    fn optimize(&self, options: &OptimizeOptions<'_>, context: &UpdateContext<'_>) -> Result<()> {
        let settings = Settings::load(context)?.options;
        let stack = self.stack(&self.own)?;
        let mut stack = stack.borrow_mut();
        let compacted = match options.effort {
            Effort::Full => stack.compact_all(settings, None),
            Effort::Auto => stack.auto_compact(settings),
        };
        compacted.and_then(|()| stack.clean())
            .map_err(|failure| Error::failed(format!("unable to compact stack: {failure}")))
    }

    fn needs_optimizing(&self, options: &OptimizeOptions<'_>, context: &UpdateContext<'_>) -> Result<bool> {
        let settings = Settings::load(context)?.options;
        let stack = self.stack(&self.own)?;
        let stack = stack.borrow();
        Ok(match options.effort {
            Effort::Full => stack.tables().len() > 1,
            Effort::Auto => stack.needs_auto_compaction(settings),
        })
    }
}

/// The entry that keeps an empty reflog in existence. Readers do not see it.
fn marker(name: &[u8], update_index: u64, hash: HashKind) -> LogRecord {
    let null = Oid::null(hash);
    let update = LogUpdate { old: null, new: null, name: vec![], email: vec![], time: 0, offset: 0, message: vec![] };
    LogRecord { name: name.to_vec(), update_index, value: LogValue::Update(update) }
}

#[cfg(test)]
mod tests;
