use super::super::codec::crc32;
use super::super::{
    BlockIter, BlockKind, Failure, IndexRecord, LogRecord, ObjRecord, RefRecord, RefValue, Table, WriteOptions,
};
use super::{SHA1, filled, iter, log, reference, starting, table, update, write};

fn main_ref() -> RefRecord {
    reference("refs/heads/main", 0, RefValue::Oid(starting(&[42])))
}

#[test]
fn seek_once_and_reseek() {
    let table = table(write(SHA1, WriteOptions::default(), &[main_ref()], &[]));
    let mut refs = iter::<RefRecord>(&table);
    for _ in 0..5 {
        refs.seek(b"").unwrap();
        assert_eq!(refs.read_next(), Ok(Some(main_ref())));
        assert_eq!(refs.read_next(), Ok(None));
    }
}

#[test]
fn block_iterator() {
    let name = |i| format!("refs/heads/branch-{i:03}");
    let refs: Vec<_> = (0..500).map(|i| reference(&name(i), 0, RefValue::Oid(filled(SHA1, 0)))).collect();
    let table = table(write(SHA1, WriteOptions::default(), &refs, &[]));
    let found: Vec<_> = table.blocks().map(|block| {
        let block = block.unwrap();
        let mut records = BlockIter::new(block.clone());
        let mut count = 0;
        while match block.kind() {
            BlockKind::Ref => records.read_next::<RefRecord>().unwrap().is_some(),
            BlockKind::Index => records.read_next::<IndexRecord>().unwrap().is_some(),
            BlockKind::Obj => records.read_next::<ObjRecord>().unwrap().is_some(),
            BlockKind::Log => records.read_next::<LogRecord>().unwrap().is_some(),
        } {
            count += 1;
        }
        (block.kind(), block.header_length(), block.restart_count(), count)
    }).collect();
    assert_eq!(found, [
        (BlockKind::Ref, 24, 10, 158),
        (BlockKind::Ref, 0, 10, 159),
        (BlockKind::Ref, 0, 10, 159),
        (BlockKind::Ref, 0, 2, 24),
        (BlockKind::Index, 0, 1, 4),
        (BlockKind::Obj, 0, 1, 1),
    ]);
}

#[test]
fn seek_invalid_log_offset() {
    let zero = filled(SHA1, 0);
    let logs = [log("refs/heads/main", 1, update(zero, zero))];
    let mut data = write(SHA1, WriteOptions::default(), &[main_ref()], &logs).data;
    let footer = data.len() - 68;
    data[footer + 24 + 24..footer + 24 + 32].copy_from_slice(&[0xff; 8]);
    let end = data.len() - 4;
    let checksum = crc32(&data[footer..end]);
    data[end..].copy_from_slice(&checksum.to_be_bytes());
    let table = Table::parse(b"name", data).unwrap();
    assert_eq!(iter::<LogRecord>(&table).seek(b""), Err(Failure::Format));
}

#[test]
fn new_with_truncated_table() {
    let mut data = write(SHA1, WriteOptions::default(), &[main_ref()], &[]).data;
    data.truncate(67);
    assert_eq!(Table::parse(b"name", data).unwrap_err(), Failure::Format);
}
