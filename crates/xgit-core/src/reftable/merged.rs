//! Several tables read as one: for equal keys the record of the newest table counts.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::rc::Rc;

use super::record::{LogRecord, Record, RefRecord, log_key};
use super::table::{Table, TableIter};
use super::{Failure, Result};
use crate::oid::HashKind;

/// Tables from the oldest to the newest.
#[derive(Clone, Debug)]
pub struct Merged {
    tables: Vec<Rc<Table>>,
}

impl Merged {
    pub fn new(tables: Vec<Rc<Table>>, hash: HashKind) -> Result<Self> {
        if tables.iter().any(|table| table.hash() != hash) {
            return Err(Failure::Format);
        }
        Ok(Self { tables })
    }

    pub fn tables(&self) -> &[Rc<Table>] {
        &self.tables
    }

    /// Zero without tables, as is `max_update_index`.
    pub fn min_update_index(&self) -> u64 {
        self.tables.iter().map(|table| table.min_update_index()).min().unwrap_or(0)
    }

    pub fn max_update_index(&self) -> u64 {
        self.tables.iter().map(|table| table.max_update_index()).max().unwrap_or(0)
    }

    /// Refs from `name` on, by name, with the tombstones of deleted ones.
    pub fn refs_from(&self, name: &[u8]) -> Result<MergedIter<RefRecord>> {
        let mut refs = MergedIter::new(&self.tables);
        refs.seek(name)?;
        Ok(refs)
    }

    /// Log entries from the newest one of `name` on, by name, with tombstones.
    pub fn logs_from(&self, name: &[u8]) -> Result<MergedIter<LogRecord>> {
        let mut logs = MergedIter::new(&self.tables);
        logs.seek(&log_key(name, u64::MAX))?;
        Ok(logs)
    }

    pub fn read_ref(&self, name: &[u8]) -> Result<Option<RefRecord>> {
        let record = self.refs_from(name)?.read_next()?;
        Ok(record.filter(|record| record.name == name && !record.is_deletion()))
    }

    /// The entries of one ref, from the newest to the oldest, without tombstones.
    pub fn read_logs(&self, name: &[u8]) -> Result<Vec<LogRecord>> {
        let mut logs = self.logs_from(name)?;
        let mut found = Vec::new();
        while let Some(record) = logs.read_next()?.filter(|record| record.name == name) {
            if !record.is_deletion() {
                found.push(record);
            }
        }
        Ok(found)
    }
}

/// The next record of one table. The heap's greatest entry is the one to yield first: the
/// smallest key, and for equal keys the newest table.
#[derive(Debug)]
pub(super) struct Head<T> {
    pub(super) key: Vec<u8>,
    pub(super) table: usize,
    pub(super) record: T,
}

impl<T> Ord for Head<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        other.key.cmp(&self.key).then(self.table.cmp(&other.table))
    }
}

impl<T> PartialOrd for Head<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> PartialEq for Head<T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<T> Eq for Head<T> {}

/// The records of one kind across tables. It keeps its tables, so it stays valid when the
/// stack they came from changes.
#[derive(Debug)]
pub struct MergedIter<T> {
    tables: Vec<TableIter<T>>,
    heads: BinaryHeap<Head<T>>,
    /// The table whose record was yielded last and has no head yet.
    behind: Option<usize>,
}

impl<T: Record> MergedIter<T> {
    fn new(tables: &[Rc<Table>]) -> Self {
        let tables = tables.iter().map(|table| TableIter::new(Rc::clone(table))).collect();
        Self { tables, heads: BinaryHeap::new(), behind: None }
    }

    /// Moves before the first record whose key is at least `key`.
    pub fn seek(&mut self, key: &[u8]) -> Result<()> {
        self.heads.clear();
        self.behind = None;
        for table in 0..self.tables.len() {
            self.tables[table].seek(key)?;
            self.advance(table)?;
        }
        Ok(())
    }

    pub fn read_next(&mut self) -> Result<Option<T>> {
        if let Some(table) = self.behind.take() {
            self.advance(table)?;
        }
        let Some(first) = self.heads.pop() else { return Ok(None) };
        while self.heads.peek().is_some_and(|head| head.key == first.key) {
            if let Some(hidden) = self.heads.pop() {
                self.advance(hidden.table)?;
            }
        }
        self.behind = Some(first.table);
        Ok(Some(first.record))
    }

    fn advance(&mut self, table: usize) -> Result<()> {
        if let Some(record) = self.tables[table].read_next()? {
            self.heads.push(Head { key: record.key(), table, record });
        }
        Ok(())
    }
}
