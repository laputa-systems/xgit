//! Upstream `t/unit-tests/u-reftable-*.c`, case by case, then damaged input.
//!
//! Left out are the cases for what the standard library does here: `binsearch*`, `names_*`,
//! `put_get_be{16,32,64}`, `alloc_grow*`, `ref_record_compare_name`, the block source
//! (`readwrite__buffer`), the tree (`u-reftable-tree.c`), and `write_flush_after_footer`,
//! because a table is complete before it reaches a file. `table_read_api` asks a ref iterator
//! for a log, which does not compile.

mod basics;
mod block;
mod hostile;
mod merged;
mod readwrite;
mod record;
mod stack;
mod table;

use std::rc::Rc;

use super::{LogRecord, LogUpdate, LogValue, RefRecord, RefValue, Table, TableIter, WriteOptions, Writer, Written};
use crate::oid::{HashKind, Oid};

const SHA1: HashKind = HashKind::Sha1;

/// The id with every byte set to `byte`.
fn filled(hash: HashKind, byte: usize) -> Oid {
    Oid::from_raw(hash, &vec![u8::try_from(byte % 256).unwrap(); hash.raw_len()]).unwrap()
}

/// The id that starts with `bytes` and goes on with zeros.
fn starting(bytes: &[u8]) -> Oid {
    let mut raw = vec![0; SHA1.raw_len()];
    raw[..bytes.len()].copy_from_slice(bytes);
    Oid::from_raw(SHA1, &raw).unwrap()
}

fn reference(name: &str, update_index: u64, value: RefValue) -> RefRecord {
    RefRecord { name: name.into(), update_index, value }
}

fn symbolic(name: &str, update_index: u64, target: &str) -> RefRecord {
    reference(name, update_index, RefValue::Symbolic(target.into()))
}

/// An update without a committer or a message.
fn update(old: Oid, new: Oid) -> LogUpdate {
    LogUpdate { old, new, name: Vec::new(), email: Vec::new(), time: 0, offset: 0, message: Vec::new() }
}

fn log(name: &str, update_index: u64, update: LogUpdate) -> LogRecord {
    LogRecord { name: name.into(), update_index, value: LogValue::Update(update) }
}

fn log_deletion(name: &str, update_index: u64) -> LogRecord {
    LogRecord { name: name.into(), update_index, value: LogValue::Deletion }
}

/// Upstream `cl_reftable_write_to_buf`.
fn write(hash: HashKind, options: WriteOptions, refs: &[RefRecord], logs: &[LogRecord]) -> Written {
    let indices = refs.iter().map(|record| record.update_index).chain(logs.iter().map(|record| record.update_index));
    let mut writer = Writer::new(hash, options).unwrap();
    writer.set_limits(indices.clone().min().unwrap_or(u64::from(u32::MAX)), indices.max().unwrap_or(0)).unwrap();
    for record in refs {
        writer.add_ref(record).unwrap();
    }
    for record in logs {
        writer.add_log(record).unwrap();
    }
    let written = writer.finish().unwrap();
    for block in 0..usize::try_from(written.stats.refs.blocks).unwrap() {
        let header = if hash == SHA1 { 24 } else { 28 };
        let offset = if block == 0 { header } else { block * usize::try_from(options.block_size).unwrap() };
        assert_eq!(written.data[offset], b'r', "block {block}");
    }
    assert_eq!(written.stats.refs.blocks > 0, !refs.is_empty());
    assert_eq!(written.stats.logs.blocks > 0, !logs.is_empty());
    written
}

fn table(written: Written) -> Rc<Table> {
    Table::parse(b"name", written.data).unwrap()
}

fn small_blocks() -> WriteOptions {
    WriteOptions { block_size: 256, ..WriteOptions::default() }
}

fn iter<T: super::Record>(table: &Rc<Table>) -> TableIter<T> {
    TableIter::new(Rc::clone(table))
}
