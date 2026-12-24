use super::super::codec::{crc32, to_be24};
use super::super::{Failure, LogRecord, RefRecord, RefValue, Result, Table, WriteOptions};
use super::{filled, iter, log, log_deletion, reference, small_blocks, symbolic, update, write};
use crate::oid::HashKind;

const HASHES: [HashKind; 2] = [HashKind::Sha1, HashKind::Sha256];

fn header_length(hash: HashKind) -> usize {
    if hash == HashKind::Sha1 { 24 } else { 28 }
}

/// A table with several blocks of every kind.
fn sample(hash: HashKind) -> Vec<u8> {
    let name = |i| format!("refs/heads/branch{i:02}");
    let refs: Vec<_> = (0..40).map(|i| {
        let value = match i % 4 {
            0 => RefValue::Deletion,
            1 => RefValue::Oid(filled(hash, i)),
            2 => RefValue::Peeled { value: filled(hash, i), target: filled(hash, i + 1) },
            _ => return symbolic(&name(i), 3, "refs/heads/main"),
        };
        reference(&name(i), 3, value)
    }).collect();
    let logs: Vec<_> = (0..12).map(|i| {
        if i % 4 == 0 {
            return log_deletion(&name(i), 3);
        }
        let mut update = update(filled(hash, i), filled(hash, i + 1));
        update.name = b"A U Thor".to_vec();
        update.email = b"author@example.com".to_vec();
        update.message = b"commit: message\n".to_vec();
        log(&name(i), 3, update)
    }).collect();
    let written = write(hash, small_blocks(), &refs, &logs);
    assert!(written.stats.refs.index_offset > 0 && written.stats.objs.blocks > 0);
    assert!(written.stats.logs.index_offset > 0);
    written.data
}

/// Reads everything, and stops at the first error.
fn walk(data: Vec<u8>, hash: HashKind) -> Result<()> {
    // Every record takes a byte or more, except in compressed blocks.
    let limit = data.len() * 1100;
    let table = Table::parse(b"table", data)?;
    for block in table.blocks() {
        block?;
    }
    let mut count = 0;
    let mut refs = iter::<RefRecord>(&table);
    refs.seek(b"")?;
    while refs.read_next()?.is_some() {
        count += 1;
        assert!(count < limit);
    }
    refs.seek(b"refs/heads/branch20")?;
    refs.read_next()?;
    let mut logs = iter::<LogRecord>(&table);
    logs.seek(b"")?;
    while logs.read_next()?.is_some() {
        count += 1;
        assert!(count < limit);
    }
    logs.seek(b"refs/heads/branch07")?;
    logs.read_next()?;
    if table.hash() == hash {
        table.refs_for(&filled(hash, 5))?;
    }
    Ok(())
}

fn fix_checksum(data: &mut [u8], hash: HashKind) {
    let end = data.len() - 4;
    let footer = data.len() - header_length(hash) - 44;
    let checksum = crc32(&data[footer..end]);
    data[end..].copy_from_slice(&checksum.to_be_bytes());
}

#[test]
fn truncated_tables_are_refused() {
    for hash in HASHES {
        let data = sample(hash);
        assert_eq!(walk(data.clone(), hash), Ok(()));
        for length in 0..data.len() {
            assert_eq!(walk(data[..length].to_vec(), hash), Err(Failure::Format), "{length}");
        }
    }
}

#[test]
fn a_damaged_footer_fails_its_checksum() {
    for hash in HASHES {
        let data = sample(hash);
        for position in data.len() - header_length(hash) - 44..data.len() {
            let mut data = data.clone();
            data[position] ^= 0x10;
            assert_eq!(walk(data, hash), Err(Failure::Format), "{position}");
        }
    }
}

/// Damage that the checksum does not show must end in an error or in other records.
#[test]
fn damaged_tables_never_panic() {
    for hash in HASHES {
        let data = sample(hash);
        for position in 0..data.len() {
            for damage in [|_| 0xff, |byte| byte ^ 1, |byte: u8| byte ^ 0x80] {
                let mut data = data.clone();
                data[position] = damage(data[position]);
                fix_checksum(&mut data, hash);
                let _ = walk(data, hash);
            }
        }
    }
}

#[test]
fn a_log_block_that_inflates_to_another_size_is_refused() {
    let hash = HashKind::Sha1;
    let zero = filled(hash, 0);
    let data = write(hash, WriteOptions::default(), &[], &[log("branch", 1, update(zero, zero))]).data;
    for size in [10, 40, 200, 0xff_ffff] {
        let mut data = data.clone();
        data[25..28].copy_from_slice(&to_be24(size));
        assert!(matches!(walk(data, hash), Err(Failure::Format | Failure::Zlib)), "{size}");
    }
}
