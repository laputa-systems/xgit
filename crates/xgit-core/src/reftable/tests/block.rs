use std::fmt::Debug;
use std::num::NonZeroU16;
use std::rc::Rc;

use super::super::block::{BlockWriter, Layout};
use super::super::codec::to_be24;
use super::super::{Block, BlockIter, BlockKind, Failure, IndexRecord, ObjRecord, Record, RefValue, Result};
use super::{SHA1, filled, log, reference, update};

const INTERVAL: NonZeroU16 = NonZeroU16::new(16).unwrap();

fn read(data: &[u8], header: usize, block_size: u32, kind: BlockKind) -> Result<Block> {
    let layout = Layout { header, block_size, hash: SHA1, min_update_index: 0 };
    Block::read(data, layout, Some(kind)).map(Option::unwrap)
}

fn write<T: Record>(records: &[T], header: usize, size: u32) -> Vec<u8> {
    let mut writer = BlockWriter::new(T::KIND, header, size, INTERVAL).unwrap();
    for record in records {
        writer.add(record).unwrap();
    }
    writer.finish().unwrap().data
}

/// Reads `records` back in order and finds each by its key. With `seek_shortened`, a key
/// without its last digit must lead to the first of ten records.
fn read_write<T>(records: &[T], size: u32, seek_shortened: bool, key: impl Fn(&T) -> Vec<u8>)
where
    T: Record + Debug + PartialEq,
{
    let mut data = write(records, 21, size);
    data.resize(usize::try_from(size).unwrap(), 0);
    let block = Rc::new(read(&data, 21, size, T::KIND).unwrap());
    let mut iter = BlockIter::new(block);
    for record in records {
        assert_eq!(iter.read_next().as_ref(), Ok(&Some(record.clone())));
    }
    assert_eq!(iter.read_next::<T>(), Ok(None));
    for (position, record) in records.iter().enumerate() {
        let mut key = key(record);
        iter.seek(&key).unwrap();
        assert_eq!(iter.read_next().as_ref(), Ok(&Some(record.clone())));
        if seek_shortened {
            key.pop();
            iter.seek(&key).unwrap();
            assert_eq!(iter.read_next().as_ref(), Ok(&Some(records[10 * (position / 10)].clone())));
        }
    }
}

fn names() -> impl Iterator<Item = (usize, String)> {
    (0..30).map(|i| (i, format!("branch{i:02}")))
}

#[test]
fn ref_blocks_read_write() {
    let mut writer = BlockWriter::new(BlockKind::Ref, 21, 1024, INTERVAL).unwrap();
    assert_eq!(writer.add(&reference("", 0, RefValue::Deletion)), Err(Failure::Api));

    let records: Vec<_> = names().map(|(i, name)| reference(&name, 0, RefValue::Oid(filled(SHA1, i)))).collect();
    read_write(&records, 1024, true, Record::key);
}

#[test]
fn log_read_write() {
    let zero = filled(SHA1, 0);
    let records: Vec<_> = names().map(|(i, name)| log(&name, i as u64, update(zero, zero))).collect();
    read_write(&records, 2048, true, |record| record.name.clone());
}

#[test]
fn obj_read_write() {
    let prefix = |i: u8| vec![i, i + 1, i + 2, i + 3, i + 5];
    let records: Vec<_> = (0..30).map(|i| ObjRecord { prefix: prefix(i), offsets: Vec::new() }).collect();
    read_write(&records, 1024, false, Record::key);
}

/// Upstream calls this `ref_read_write` as well.
#[test]
fn index_read_write() {
    let records: Vec<_> = names().map(|(i, name)| IndexRecord { last_key: name.into(), offset: i as u64 }).collect();
    read_write(&records, 1024, true, Record::key);
}

#[test]
fn iterator() {
    let name = |i| format!("refs/heads/branch-{i:02}");
    let records: Vec<_> = (0..20).map(|i| reference(&name(i), 0, RefValue::Oid(filled(SHA1, i)))).collect();
    let data = write(&records, 0, 1024);
    let size = u32::try_from(data.len()).unwrap();
    let mut iter = BlockIter::new(Rc::new(read(&data, 0, size, BlockKind::Ref).unwrap()));
    for record in &records {
        assert_eq!(iter.read_next().as_ref(), Ok(&Some(record.clone())));
    }
    assert_eq!(iter.read_next::<super::RefRecord>(), Ok(None));
    iter.seek(b"refs/heads/does-not-exist").unwrap();
    assert_eq!(iter.read_next::<super::RefRecord>(), Ok(None));
    iter.seek(b"refs/heads/branch-13").unwrap();
    assert_eq!(iter.read_next().as_ref(), Ok(&Some(records[13].clone())));
    assert_eq!(iter.read_next::<super::LogRecord>(), Err(Failure::Api));
}

fn one_ref() -> Vec<u8> {
    write(&[reference("refs/heads/main", 0, RefValue::Oid(filled(SHA1, 0)))], 0, 1024)
}

#[test]
fn corrupt_log_block_size() {
    let zero = filled(SHA1, 0);
    let mut data = write(&[log("refs/heads/main", 1, update(zero, zero))], 0, 1024);
    let size = u32::try_from(data.len()).unwrap();
    data[1..4].copy_from_slice(&to_be24(1));
    assert_eq!(read(&data, 0, size, BlockKind::Log).unwrap_err(), Failure::Format);
}

#[test]
fn corrupt_block_size() {
    let mut data = one_ref();
    assert_eq!(data[1..4], to_be24(47));
    data[1..4].copy_from_slice(&to_be24(48));
    assert_eq!(read(&data, 0, 47, BlockKind::Ref).unwrap_err(), Failure::Format);
}

#[test]
fn corrupt_restart_count() {
    let mut data = one_ref();
    let end = data.len();
    data[end - 2..].copy_from_slice(&[0xff, 0xff]);
    assert_eq!(read(&data, 0, 47, BlockKind::Ref).unwrap_err(), Failure::Format);
}

#[test]
fn corrupt_restart_offset() {
    let mut data = one_ref();
    let restarts_at = read(&data, 0, 47, BlockKind::Ref).unwrap().restarts_at;
    data[restarts_at..restarts_at + 3].copy_from_slice(&[0xff; 3]);
    let mut iter = BlockIter::new(Rc::new(read(&data, 0, 47, BlockKind::Ref).unwrap()));
    assert_eq!(iter.seek(b"refs/heads/main"), Err(Failure::Format));
}
