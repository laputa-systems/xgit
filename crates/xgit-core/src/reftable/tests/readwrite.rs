use super::super::{Failure, LogRecord, RefRecord, RefValue, Table, WriteOptions, Writer, log_key};
use super::{SHA1, filled, iter, log, reference, small_blocks, starting, symbolic, table, update, write};
use crate::oid::{HashKind, Oid};

const UPDATE_INDEX: u64 = 5;

fn branch(i: usize) -> String {
    format!("refs/heads/branch{i:02}")
}

fn write_table(hash: HashKind, count: usize, block_size: u32) -> Vec<u8> {
    let refs: Vec<_> =
        (0..count).map(|i| reference(&branch(i), UPDATE_INDEX, RefValue::Oid(filled(hash, i)))).collect();
    let logs: Vec<_> = (0..count).map(|i| {
        let mut update = update(filled(hash, 0), filled(hash, i));
        update.message = b"message".to_vec();
        log(&branch(i), UPDATE_INDEX, update)
    }).collect();
    write(hash, WriteOptions { block_size, ..WriteOptions::default() }, &refs, &logs).data
}

/// Bytes that do not compress.
fn noise(length: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_u32;
    std::iter::repeat_with(|| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state.to_le_bytes()[0]
    }).take(length).collect()
}

fn commit(update_index: u64, message: &[u8]) -> LogRecord {
    let mut update = update(starting(&[1]), starting(&[2]));
    update.name = b"Han-Wen Nienhuys".to_vec();
    update.email = b"hanwen@google.com".to_vec();
    update.offset = 100;
    update.time = 0x5e43_0672;
    update.message = message.to_vec();
    log("refs/heads/master", update_index, update)
}

fn writer(options: WriteOptions, min: u64, max: u64) -> Writer {
    let mut writer = Writer::new(SHA1, options).unwrap();
    writer.set_limits(min, max).unwrap();
    writer
}

/// The compressed block is larger than what it holds.
#[test]
fn log_buffer_size() {
    let raw = noise(40);
    let mut record = commit(UPDATE_INDEX, b"commit: 9\n");
    if let super::LogValue::Update(update) = &mut record.value {
        update.old = Oid::from_raw(SHA1, &raw[..20]).unwrap();
        update.new = Oid::from_raw(SHA1, &raw[20..]).unwrap();
    }
    let table = table(write(SHA1, WriteOptions::default(), &[], std::slice::from_ref(&record)));
    let mut logs = iter::<LogRecord>(&table);
    logs.seek(b"").unwrap();
    assert_eq!(logs.read_next(), Ok(Some(record)));
}

#[test]
fn log_overflow() {
    let mut writer = writer(small_blocks(), UPDATE_INDEX, UPDATE_INDEX);
    assert_eq!(writer.add_log(&commit(UPDATE_INDEX, &[b'x'; 255])), Err(Failure::EntryTooBig));
}

#[test]
fn log_write_limits() {
    let mut writer = writer(WriteOptions::default(), 1, 1);
    let at = |name: &str, index| LogRecord { name: name.into(), ..commit(index, b"") };
    assert_eq!(writer.add_log(&at("a", 0)), Ok(()));
    assert_eq!(writer.add_log(&at("b", 1)), Ok(()));
    assert_eq!(writer.add_log(&at("c", 3)), Err(Failure::Api));
}

#[test]
fn log_write_read() {
    let name = |i: u64| format!("b{i:02}{:0130}", 7);
    let mut writer = writer(small_blocks(), 0, 2);
    for i in 0..2 {
        writer.add_ref(&reference(&name(i), i, RefValue::Deletion)).unwrap();
    }
    for i in 0..2_u8 {
        let update = update(filled(SHA1, i.into()), filled(SHA1, usize::from(i) + 1));
        writer.add_log(&log(&name(i.into()), i.into(), update)).unwrap();
    }
    let written = writer.finish().unwrap();
    assert!(written.stats.logs.blocks > 0);
    let table = table(written);

    let mut refs = iter::<RefRecord>(&table);
    refs.seek(name(1).as_bytes()).unwrap();
    assert_eq!(refs.read_next(), Ok(Some(reference(&name(1), 1, RefValue::Deletion))));
    assert_eq!(refs.read_next(), Ok(None));

    let mut logs = iter::<LogRecord>(&table);
    logs.seek(&log_key(b"", u64::MAX)).unwrap();
    for i in 0..2 {
        let record = logs.read_next().unwrap().unwrap();
        assert_eq!((record.name, record.update_index), (name(i).into_bytes(), i));
    }
    assert_eq!(logs.read_next(), Ok(None));
}

#[test]
fn log_zlib_corruption() {
    let message: Vec<u8> = noise(99).into_iter().map(|byte| byte % 64 + b' ').collect();
    let mut writer = writer(small_blocks(), 1, 1);
    writer.add_log(&commit(0, &message)).unwrap();
    let written = writer.finish().unwrap();
    assert!(written.stats.logs.blocks > 0);
    let mut data = written.data;
    data[50] ^= 0x99;
    let table = Table::parse(b"file.log", data).unwrap();
    assert_eq!(iter::<LogRecord>(&table).seek(b"refname"), Err(Failure::Zlib));
}

#[test]
fn table_read_write_sequential() {
    let table = Table::parse(b"file.ref", write_table(SHA1, 50, 256)).unwrap();
    let mut refs = iter::<RefRecord>(&table);
    refs.seek(b"").unwrap();
    for i in 0..50 {
        assert_eq!(refs.read_next(), Ok(Some(reference(&branch(i), UPDATE_INDEX, RefValue::Oid(filled(SHA1, i))))));
    }
    assert_eq!(refs.read_next(), Ok(None));
}

#[test]
fn table_write_small_table() {
    assert!(write_table(SHA1, 1, 4096).len() < 200);
}

fn seek_each(mut table: Table, hash: HashKind, indexed: bool) {
    assert_eq!(table.hash(), hash);
    assert!(table.offsets.ref_index > 0);
    if !indexed {
        table.offsets.ref_index = 0;
    }
    let table = std::rc::Rc::new(table);
    let mut refs = iter::<RefRecord>(&table);
    for i in 1..50 {
        refs.seek(branch(i).as_bytes()).unwrap();
        assert_eq!(refs.read_next(), Ok(Some(reference(&branch(i), UPDATE_INDEX, RefValue::Oid(filled(hash, i))))));
    }
    refs.seek(format!("{}/", branch(49)).as_bytes()).unwrap();
    assert_eq!(refs.read_next(), Ok(None));
}

#[test]
fn table_read_write_seek() {
    for hash in [SHA1, HashKind::Sha256] {
        for indexed in [false, true] {
            let table = Table::parse(b"file.ref", write_table(hash, 50, 256)).unwrap();
            seek_each(std::rc::Rc::into_inner(table).unwrap(), hash, indexed);
        }
    }
}

#[test]
fn table_refs_for() {
    let want = filled(SHA1, 4);
    let mut writer = Writer::new(SHA1, small_blocks()).unwrap();
    let mut wanted = Vec::new();
    for i in 0..50 {
        let name: String = format!("br{i:02}{}", "x".repeat(50))[..40].to_owned();
        let value = RefValue::Peeled { value: filled(SHA1, i / 4), target: filled(SHA1, 3 + i / 4) };
        let record = reference(&name, 0, value);
        writer.add_ref(&record).unwrap();
        if i / 4 == 4 || i / 4 == 1 {
            wanted.push(record);
        }
    }
    let table = table(writer.finish().unwrap());
    assert!(table.offsets.obj > 0);
    assert_eq!(table.refs_for(&want), Ok(wanted.clone()));
    assert_eq!(table.refs_for(&filled(SHA1, 99)), Ok(vec![]));

    let mut unindexed = std::rc::Rc::into_inner(table).unwrap();
    unindexed.offsets.obj = 0;
    assert_eq!(std::rc::Rc::new(unindexed).refs_for(&want), Ok(wanted));
}

/// An object in more ref blocks than one record can list is stored without the list.
#[test]
fn refs_for_an_object_with_too_many_blocks() {
    let mut writer = writer(WriteOptions { block_size: 75, ..WriteOptions::default() }, 1, 1);
    let records: Vec<_> =
        (0..256).map(|i| reference(&format!("ref{i:05}"), 1, RefValue::Oid(starting(&[42])))).collect();
    for record in &records {
        writer.add_ref(record).unwrap();
    }
    let table = table(writer.finish().unwrap());
    assert_eq!(table.refs_for(&starting(&[42])), Ok(records));
}

#[test]
fn write_empty_table() {
    let written = writer(WriteOptions::default(), 1, 1).finish().unwrap();
    assert!(written.is_empty);
    assert_eq!(written.data.len(), 24 + 68);
    let table = table(written);
    let mut refs = iter::<RefRecord>(&table);
    refs.seek(b"").unwrap();
    assert_eq!(refs.read_next(), Ok(None));
    assert_eq!(table.blocks().count(), 0);
}

#[test]
fn write_object_id_min_length_and_length() {
    for (varying, want) in [(false, 2), (true, 16)] {
        let mut writer = writer(WriteOptions { block_size: 75, ..WriteOptions::default() }, 1, 1);
        for i in 0..=255 {
            let mut raw = [0; 20];
            raw[0] = 42;
            raw[15] = if varying { i } else { 0 };
            let record = reference(&format!("ref{i:05}"), 1, RefValue::Oid(starting(&raw)));
            writer.add_ref(&record).unwrap();
        }
        assert_eq!(writer.finish().unwrap().stats.object_id_length, want);
    }
}

#[test]
fn write_empty_key() {
    let mut writer = writer(WriteOptions::default(), 1, 1);
    assert_eq!(writer.add_ref(&reference("", 1, RefValue::Deletion)), Err(Failure::Api));
    assert!(writer.finish().unwrap().is_empty);
}

#[test]
fn write_key_order() {
    let mut writer = writer(WriteOptions::default(), 1, 1);
    assert_eq!(writer.add_ref(&symbolic("b", 1, "target")), Ok(()));
    assert_eq!(writer.add_ref(&symbolic("a", 1, "target")), Err(Failure::Api));
    assert_eq!(writer.add_ref(&symbolic("b", 2, "target")), Err(Failure::Api));
}

#[test]
fn write_multiple_indices() {
    let mut writer = writer(WriteOptions { block_size: 100, ..WriteOptions::default() }, 1, 1);
    let name = |i| format!("refs/heads/{i:04}");
    for i in 0..100 {
        writer.add_ref(&reference(&name(i), 1, RefValue::Oid(starting(&[i])))).unwrap();
    }
    for i in 0..100 {
        writer.add_log(&log(&name(i), 1, update(starting(&[i]), starting(&[i])))).unwrap();
    }
    let written = writer.finish().unwrap();
    assert!(written.stats.refs.index_offset > 0);
    assert!(written.stats.objs.index_offset > 0);
    assert!(written.stats.logs.index_offset > 0);
    let table = table(written);
    let mut logs = iter::<LogRecord>(&table);
    logs.seek(&log_key(b"", u64::MAX)).unwrap();
    for i in 0..100 {
        assert_eq!(logs.read_next().unwrap().unwrap().name, name(i).into_bytes());
    }
    assert_eq!(logs.read_next(), Ok(None));
    assert_eq!(table.refs_for(&starting(&[7])).unwrap().len(), 1);
}

#[test]
fn write_multi_level_index() {
    let mut writer = writer(WriteOptions { block_size: 100, ..WriteOptions::default() }, 1, 1);
    let name = |i| format!("refs/heads/{i:03}");
    for i in 0..200 {
        writer.add_ref(&reference(&name(i), 1, RefValue::Oid(starting(&[i])))).unwrap();
    }
    let written = writer.finish().unwrap();
    assert_eq!(written.stats.refs.index_levels, 2);
    let table = table(written);
    let mut refs = iter::<RefRecord>(&table);
    for i in 0..200 {
        refs.seek(name(i).as_bytes()).unwrap();
        assert_eq!(refs.read_next().unwrap().unwrap().name, name(i).into_bytes());
    }
}

#[test]
fn unpadded_tables_and_every_restart_interval_read_back() {
    let refs: Vec<_> =
        (0..300).map(|i| reference(&format!("refs/heads/{i:03}"), 1, RefValue::Oid(filled(SHA1, i)))).collect();
    for interval in [1, 2, 300] {
        let restart_interval = std::num::NonZeroU16::new(interval).unwrap();
        let options = WriteOptions { padded: false, restart_interval, ..small_blocks() };
        let mut writer = writer(options, 1, 1);
        refs.iter().for_each(|record| writer.add_ref(record).unwrap());
        let table = table(writer.finish().unwrap());
        let mut found = iter::<RefRecord>(&table);
        found.seek(b"").unwrap();
        for record in &refs {
            assert_eq!(found.read_next().as_ref(), Ok(&Some(record.clone())), "{interval}");
        }
        assert_eq!(found.read_next(), Ok(None));
        found.seek(refs[250].name.as_slice()).unwrap();
        assert_eq!(found.read_next().as_ref(), Ok(&Some(refs[250].clone())), "{interval}");
    }
}

#[test]
fn block_sizes_out_of_range_are_refused() {
    for block_size in [0, 1 << 24] {
        let options = WriteOptions { block_size, ..WriteOptions::default() };
        assert!(matches!(Writer::new(SHA1, options), Err(Failure::Api)));
    }
    let mut writer = writer(WriteOptions { block_size: 20, ..WriteOptions::default() }, 1, 1);
    assert_eq!(writer.add_ref(&symbolic("a", 1, "b")), Err(Failure::EntryTooBig));
}

#[test]
fn corrupt_table() {
    assert_eq!(Table::parse(b"file.log", Vec::new()).unwrap_err(), Failure::Format);
    assert_eq!(Table::parse(b"file.log", vec![0; 1024]).unwrap_err(), Failure::Format);
}
