//! A directory of tables. `tables.list` names those in use, from the oldest to the newest,
//! and is replaced under a lock, so readers always find a consistent set.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher as _, RandomState};
use std::io::{self, Write as _};
use std::num::NonZeroU8;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::codec::parse_names;
use super::merged::Merged;
use super::record::{LogRecord, LogValue, Record as _, RefRecord};
use super::table::{Table, Version};
use super::writer::{WriteOptions, Writer, Written};
use super::{Failure, Result};
use crate::durability::{Component, Durability};
use crate::interrupt::{create_temporary, finish_temporary};
use crate::lockfile::{Lock, LockOptions};
use crate::oid::HashKind;

const LIST: &str = "tables.list";
/// How long to follow a stack that keeps changing while it is read.
const RELOAD_TIMEOUT: Duration = Duration::from_secs(3);
const RELOAD_ATTEMPTS: u32 = 3;

/// What compaction did so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactionStats {
    pub bytes: u64,
    pub entries_written: u64,
    pub attempts: u64,
    /// Attempts that met a lock.
    pub failures: u64,
}

/// Which log entries `Stack::compact_all` drops.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogExpiry {
    /// Drop entries older than this time.
    pub time: u64,
    /// Drop entries with a smaller update index.
    pub min_update_index: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Range {
    Whole,
    /// Compact the newest tables of the range when older ones are locked.
    BestEffort,
}

/// The tables of one directory as they were at the last reload.
#[derive(Debug)]
pub struct Stack {
    directory: PathBuf,
    hash: HashKind,
    merged: Merged,
    stats: CompactionStats,
}

impl Stack {
    /// Opens the stack in `directory`. One without `tables.list` is empty.
    pub fn open(directory: &Path, hash: HashKind) -> Result<Self> {
        let merged = Merged::new(Vec::new(), hash)?;
        let mut stack =
            Self { directory: directory.to_owned(), hash, merged, stats: CompactionStats::default() };
        stack.reload()?;
        Ok(stack)
    }

    pub fn merged(&self) -> &Merged {
        &self.merged
    }

    pub fn tables(&self) -> &[Rc<Table>] {
        self.merged.tables()
    }

    pub fn hash(&self) -> HashKind {
        self.hash
    }

    pub fn compaction_stats(&self) -> CompactionStats {
        self.stats
    }

    /// The update index for the next table.
    pub fn next_update_index(&self) -> Result<u64> {
        let last = self.tables().last().map_or(0, |table| table.max_update_index());
        last.checked_add(1).ok_or(Failure::Format)
    }

    /// Takes in what other processes changed. On an error the old tables stay.
    pub fn reload(&mut self) -> Result<()> {
        let started = Instant::now();
        let mut names = self.listed()?;
        let mut attempt = 0;
        let mut delay = 0;
        while !self.has(&names) {
            attempt += 1;
            match self.load(&names) {
                Ok(tables) => {
                    self.merged = Merged::new(tables, self.hash)?;
                    return Ok(());
                }
                Err(Failure::NotExist) => {}
                Err(error) => return Err(error),
            }
            // Compaction may have removed the table since the list was read. Then the list
            // is another one now.
            let current = self.listed()?;
            if current == names || (attempt >= RELOAD_ATTEMPTS && started.elapsed() >= RELOAD_TIMEOUT) {
                return Err(Failure::NotExist);
            }
            names = current;
            delay += 1 + u64::from(random()) % (delay + 1);
            std::thread::sleep(Duration::from_millis(delay));
        }
        Ok(())
    }

    fn list(&self) -> PathBuf {
        self.directory.join(LIST)
    }

    fn listed(&self) -> Result<Vec<Vec<u8>>> {
        match fs::read(self.list()) {
            Ok(text) => parse_names(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(_) => Err(Failure::Io),
        }
    }

    fn has(&self, names: &[Vec<u8>]) -> bool {
        names.iter().map(Vec::as_slice).eq(self.tables().iter().map(|table| table.name()))
    }

    fn load(&self, names: &[Vec<u8>]) -> Result<Vec<Rc<Table>>> {
        let load = |name: &Vec<u8>| match self.tables().iter().find(|table| table.name() == name) {
            Some(table) => Ok(Rc::clone(table)),
            None => read_table(&self.directory, name),
        };
        names.iter().map(load).collect()
    }

    /// Adds one table and compacts. `write` must set the writer's limits to
    /// `next_update_index` or more before it adds records.
    pub fn add(&mut self, options: WriteOptions, write: impl FnOnce(&Self, &mut Writer) -> Result<()>) -> Result<()> {
        let mut addition = self.begin(options)?;
        addition.add(|writer| write(self, writer))?;
        self.commit(addition)
    }

    /// Locks the stack against other writers and reloads it.
    pub fn begin(&mut self, options: WriteOptions) -> Result<Addition> {
        let lock = lock_list(&self.list(), &options)?;
        self.reload()?;
        Ok(Addition {
            directory: self.directory.clone(),
            hash: self.hash,
            options,
            lock,
            tables: Vec::new(),
            next_update_index: self.next_update_index()?,
        })
    }

    /// Makes the tables of `addition` part of the stack and compacts.
    pub fn commit(&mut self, mut addition: Addition) -> Result<()> {
        if addition.directory != self.directory {
            return Err(Failure::Api);
        }
        if addition.tables.is_empty() {
            return Ok(());
        }
        let names = self.tables().iter().map(|table| table.name());
        let names = names.chain(addition.tables.iter().map(Vec::as_slice));
        replace_list(&mut addition.lock, names, addition.options.durability)?;
        addition.tables.clear();
        let options = addition.options;
        drop(addition);
        self.reload()?;
        if options.auto_compact {
            // Whoever holds a lock compacts already, and whoever changed the stack will.
            match self.auto_compact(options) {
                Err(Failure::Locked | Failure::Outdated) => {}
                compacted => compacted?,
            }
        }
        Ok(())
    }

    /// Merges all tables into one and drops tombstones, and with `expiry` old log entries.
    pub fn compact_all(&mut self, options: WriteOptions, expiry: Option<LogExpiry>) -> Result<()> {
        let last = self.tables().len().saturating_sub(1);
        self.compact(0, last, options, expiry, Range::Whole)
    }

    /// Merges the tables that break the geometric sequence of sizes, if any.
    pub fn auto_compact(&mut self, options: WriteOptions) -> Result<()> {
        match self.compaction_segment(options.geometric_factor) {
            Some(segment) => self.compact(segment.start, segment.end - 1, options, None, Range::BestEffort),
            None => Ok(()),
        }
    }

    /// Whether `auto_compact` would do something.
    pub fn needs_auto_compaction(&self, options: WriteOptions) -> bool {
        self.compaction_segment(options.geometric_factor).is_some()
    }

    fn compaction_segment(&self, factor: NonZeroU8) -> Option<Segment> {
        let overhead = Version::of(self.hash).header_length() as u64 - 1;
        let sizes: Vec<u64> = self.tables().iter().map(|table| table.size() - overhead).collect();
        suggest_compaction(&sizes, factor)
    }

    fn compact(
        &mut self,
        first: usize,
        last: usize,
        options: WriteOptions,
        expiry: Option<LogExpiry>,
        range: Range,
    ) -> Result<()> {
        if self.tables().is_empty() || (first == last && expiry.is_none()) {
            return Ok(());
        }
        self.stats.attempts += 1;
        let compacted = self.compact_range(first, last, options, expiry, range);
        if compacted == Err(Failure::Locked) {
            self.stats.failures += 1;
        }
        compacted
    }

    fn compact_range(
        &mut self,
        mut first: usize,
        last: usize,
        options: WriteOptions,
        expiry: Option<LogExpiry>,
        range: Range,
    ) -> Result<()> {
        let lock = lock_list(&self.list(), &options)?;
        if !self.has(&self.listed()?) {
            return Err(Failure::Outdated);
        }
        // From the newest to the oldest: while another process compacts old tables, this one
        // can still take care of those it added.
        let mut claims = Vec::new();
        for index in (first..=last).rev() {
            match Marker::claim(&self.table_path(index)) {
                Ok(claim) => claims.push(claim),
                Err(Failure::Locked) if range == Range::BestEffort && claims.len() >= 2 => {
                    first = index + 1;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        // Others may add tables while this merges its own.
        drop(lock);

        let written = self.merge(first, last, options, expiry)?;
        let temporary = if written.is_empty {
            None
        } else {
            let range = (written.min_update_index, written.max_update_index);
            Some(Temporary::write(&self.directory, range, &written.data, options)?)
        };

        let mut lock = lock_list(&self.list(), &options)?;
        let names = self.listed()?;
        let old: Vec<Vec<u8>> = self.tables()[first..=last].iter().map(|table| table.name().to_vec()).collect();
        let start = names.windows(old.len()).position(|window| window == old).ok_or(Failure::Outdated)?;
        let new = temporary.map(Temporary::keep).transpose()?;
        let kept = names[..start].iter().chain(&new).chain(&names[start + old.len()..]);
        if let Err(error) = replace_list(&mut lock, kept.map(Vec::as_slice), options.durability) {
            if let Some(new) = &new {
                let _ = fs::remove_file(self.path(new));
            }
            return Err(error);
        }
        drop(lock);
        self.reload()?;
        for name in &old {
            // Readers that still need the table notice that the list changed.
            let _ = fs::remove_file(self.path(name));
        }
        Ok(())
    }

    fn path(&self, name: &[u8]) -> PathBuf {
        self.directory.join(OsStr::from_bytes(name))
    }

    fn table_path(&self, index: usize) -> PathBuf {
        self.path(self.tables()[index].name())
    }

    fn merge(
        &mut self,
        first: usize,
        last: usize,
        options: WriteOptions,
        expiry: Option<LogExpiry>,
    ) -> Result<Written> {
        let tables = self.tables()[first..=last].to_vec();
        self.stats.bytes += tables.iter().map(|table| table.size()).sum::<u64>();
        let mut writer = Writer::new(self.hash, WriteOptions { exact_log_message: true, ..options })?;
        let limits = (tables[0].min_update_index(), tables[tables.len() - 1].max_update_index());
        writer.set_limits(limits.0, limits.1)?;
        let merged = Merged::new(tables, self.hash)?;
        // A tombstone hides records of older tables. Without any it has nothing to hide.
        let drop_tombstones = first == 0;

        let mut refs = merged.refs_from(b"")?;
        while let Some(record) = refs.read_next()? {
            if !(drop_tombstones && record.is_deletion()) {
                writer.add_ref(&record)?;
                self.stats.entries_written += 1;
            }
        }
        let mut logs = merged.logs_from(b"")?;
        while let Some(record) = logs.read_next()? {
            if !(drop_tombstones && record.is_deletion()) && !expiry.is_some_and(|expiry| expiry.drops(&record)) {
                writer.add_log(&record)?;
                self.stats.entries_written += 1;
            }
        }
        writer.finish()
    }

    /// Deletes tables that are not in use and hold nothing newer than the stack. They stay
    /// behind when a process dies during compaction.
    pub fn clean(&mut self) -> Result<()> {
        let _lock = self.begin(WriteOptions::default())?;
        let max = self.merged.max_update_index();
        for entry in fs::read_dir(&self.directory).map_err(|_| Failure::Io)? {
            let name = entry.map_err(|_| Failure::Io)?.file_name();
            let name = name.as_bytes();
            if !name.ends_with(b".ref") || self.tables().iter().any(|table| table.name() == name) {
                continue;
            }
            if read_table(&self.directory, name).is_ok_and(|table| table.max_update_index() <= max) {
                let _ = fs::remove_file(self.path(name));
            }
        }
        Ok(())
    }

    pub fn read_ref(&self, name: &[u8]) -> Result<Option<RefRecord>> {
        self.merged.read_ref(name)
    }

    /// The newest log entry of `name`, unless that one was deleted.
    pub fn read_log(&self, name: &[u8]) -> Result<Option<LogRecord>> {
        let record = self.merged.logs_from(name)?.read_next()?;
        Ok(record.filter(|record| record.name == name && !record.is_deletion()))
    }
}

impl LogExpiry {
    fn drops(&self, record: &LogRecord) -> bool {
        let time = match &record.value {
            LogValue::Deletion => 0,
            LogValue::Update(update) => update.time,
        };
        record.update_index < self.min_update_index || time < self.time
    }
}

/// New tables for a stack that stays locked until `Stack::commit`. Dropping it removes them.
#[derive(Debug)]
pub struct Addition {
    directory: PathBuf,
    hash: HashKind,
    options: WriteOptions,
    lock: Option<Lock>,
    tables: Vec<Vec<u8>>,
    next_update_index: u64,
}

impl Addition {
    /// Writes one table. It is left out when `write` adds no record.
    pub fn add(&mut self, write: impl FnOnce(&mut Writer) -> Result<()>) -> Result<()> {
        let mut writer = Writer::new(self.hash, self.options)?;
        write(&mut writer)?;
        let written = writer.finish()?;
        if written.is_empty {
            return Ok(());
        }
        if written.min_update_index < self.next_update_index {
            return Err(Failure::Api);
        }
        let range = (written.min_update_index, written.max_update_index);
        let table = Temporary::write(&self.directory, range, &written.data, self.options)?;
        self.tables.push(table.keep()?);
        Ok(())
    }
}

impl Drop for Addition {
    fn drop(&mut self) {
        for name in &self.tables {
            let _ = fs::remove_file(self.directory.join(OsStr::from_bytes(name)));
        }
    }
}

fn lock_list(list: &Path, options: &WriteOptions) -> Result<Option<Lock>> {
    let options = LockOptions {
        mode: 0o666,
        sharing: options.sharing,
        timeout: options.lock_timeout,
        follow_symlinks: false,
        record_pid: false,
    };
    Lock::try_acquire(list, options).map(Some).map_err(lock_failure)
}

fn lock_failure(error: io::Error) -> Failure {
    if error.kind() == io::ErrorKind::AlreadyExists { Failure::Locked } else { Failure::Io }
}

fn replace_list<'a>(
    lock: &mut Option<Lock>,
    names: impl Iterator<Item = &'a [u8]>,
    durability: Option<Durability>,
) -> Result<()> {
    let mut lock = lock.take().ok_or(Failure::Api)?;
    let mut text = Vec::new();
    for name in names {
        text.extend_from_slice(name);
        text.push(b'\n');
    }
    lock.write_all(&text)
        .and_then(|()| match durability {
            Some(durability) => lock.sync_component(durability, Component::Reference),
            None => Ok(()),
        })
        .and_then(|()| lock.commit())
        .map_err(|_| Failure::Io)
}

fn read_table(directory: &Path, name: &[u8]) -> Result<Rc<Table>> {
    // Compaction deletes tables by name, so none may lead out of the directory.
    if name.contains(&b'/') {
        return Err(Failure::Format);
    }
    match fs::read(directory.join(OsStr::from_bytes(name))) {
        Ok(data) => Table::parse(name, data),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Failure::NotExist),
        Err(_) => Err(Failure::Io),
    }
}

/// `<table>.lock`, which claims a table for compaction. The file is not kept open: there can
/// be more tables than file descriptors.
#[derive(Debug)]
struct Marker(PathBuf);

impl Marker {
    fn claim(table: &Path) -> Result<Self> {
        let mut path = table.as_os_str().to_owned();
        path.push(".lock");
        let path = PathBuf::from(path);
        create_temporary(&path, || create(&path)).map_err(lock_failure)?;
        Ok(Self(path))
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        let _ = finish_temporary(&self.0, || fs::remove_file(&self.0));
    }
}

/// A table that does not have its final name yet.
#[derive(Debug)]
struct Temporary {
    directory: PathBuf,
    path: PathBuf,
    range: (u64, u64),
}

impl Temporary {
    fn write(directory: &Path, range: (u64, u64), data: &[u8], options: WriteOptions) -> Result<Self> {
        let path = directory.join(format!("{}.temp.{:08x}", table_name(range), random()));
        let mut file = create_temporary(&path, || create(&path)).map_err(|_| Failure::Io)?;
        let table = Self { directory: directory.to_owned(), path, range };
        options.sharing.apply(&table.path).map_err(|_| Failure::Io)?;
        file.write_all(data).map_err(|_| Failure::Io)?;
        if let Some(durability) = options.durability {
            durability.sync(Component::Reference, &file).map_err(|_| Failure::Io)?;
        }
        Ok(table)
    }

    /// Gives the table its final name and returns it. The stack must be locked.
    fn keep(self) -> Result<Vec<u8>> {
        loop {
            let name = format!("{}.ref", table_name(self.range));
            let target = self.directory.join(&name);
            if target.symlink_metadata().is_err() {
                finish_temporary(&self.path, || fs::rename(&self.path, target)).map_err(|_| Failure::Io)?;
                return Ok(name.into_bytes());
            }
        }
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = finish_temporary(&self.path, || fs::remove_file(&self.path));
    }
}

fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).open(path)
}

fn table_name((min, max): (u64, u64)) -> String {
    format!("0x{min:012x}-0x{max:012x}-{:08x}", random())
}

/// Different in every process and call, which is all that names and delays need.
fn random() -> u32 {
    let [a, b, c, d, ..] = RandomState::new().hash_one(std::process::id()).to_le_bytes();
    u32::from_le_bytes([a, b, c, d])
}

/// Tables `start..end`, which compaction merges into one of about `bytes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub start: usize,
    pub end: usize,
    pub bytes: u64,
}

/// Which tables to merge so that each is at least `factor` times larger than the next.
pub fn suggest_compaction(sizes: &[u64], factor: NonZeroU8) -> Option<Segment> {
    let is_short = |size: u64, next: u64| size < next.saturating_mul(u64::from(factor.get()));
    // The newest table that is too large for the one before it.
    let last = (1..sizes.len()).rev().find(|&index| is_short(sizes[index - 1], sizes[index]))?;
    let mut segment = Segment { start: last, end: last + 1, bytes: sizes[last] };
    // Merging makes the tables behind larger, which can break the sequence further ahead.
    let mut bytes = sizes[last];
    for start in (0..last).rev() {
        let merged = bytes;
        bytes = bytes.saturating_add(sizes[start]);
        if is_short(sizes[start], merged) {
            segment = Segment { start, end: last + 1, bytes };
        }
    }
    Some(segment)
}
