use std::collections::BinaryHeap;

use super::super::merged::Head;
use super::super::{Failure, LogRecord, Merged, RefRecord, RefValue, WriteOptions, log_key};
use super::{SHA1, log, log_deletion, reference, small_blocks, starting, table, update, write};
use crate::oid::{HashKind, Oid};

fn merge_refs(tables: &[&[RefRecord]]) -> Merged {
    let tables = tables.iter().map(|refs| table(write(SHA1, small_blocks(), refs, &[]))).collect();
    Merged::new(tables, SHA1).unwrap()
}

fn at(name: &str, update_index: u64, bytes: &[u8]) -> RefRecord {
    reference(name, update_index, RefValue::Oid(starting(bytes)))
}

#[test]
fn single_record() {
    let deleted = reference("a", 2, RefValue::Deletion);
    let refs = [at("b", 1, &[1, 2, 3, 0]), deleted, reference("c", 3, RefValue::Deletion)];
    let merged = merge_refs(&[&refs[..1], &refs[1..2], &refs[2..]]);
    assert_eq!(merged.refs_from(b"a").unwrap().read_next().as_ref(), Ok(&Some(refs[1].clone())));
}

#[test]
fn refs() {
    let r1 = [at("a", 1, &[1]), at("b", 1, &[1]), at("c", 1, &[1])];
    let r2 = [reference("a", 2, RefValue::Deletion)];
    let r3 = [at("c", 3, &[2]), at("d", 3, &[1])];
    let merged = merge_refs(&[&r1, &r2, &r3]);
    assert_eq!((merged.min_update_index(), merged.max_update_index()), (1, 3));
    let mut refs = merged.refs_from(b"a").unwrap();
    for want in [&r2[0], &r1[1], &r3[0], &r3[1]] {
        assert_eq!(refs.read_next().as_ref(), Ok(&Some(want.clone())));
    }
    assert_eq!(refs.read_next(), Ok(None));
    assert_eq!(refs.read_next(), Ok(None));
    assert_eq!(merged.read_ref(b"a"), Ok(None));
    assert_eq!(merged.read_ref(b"c"), Ok(Some(r3[0].clone())));
    assert_eq!(merged.read_ref(b"cc"), Ok(None));
}

#[test]
fn seek_multiple_times() {
    let r1 = [at("a", 1, &[1]), at("c", 1, &[2])];
    let r2 = [at("b", 2, &[3]), at("d", 2, &[4])];
    let mut refs = merge_refs(&[&r1, &r2]).refs_from(b"").unwrap();
    for _ in 0..5 {
        refs.seek(b"c").unwrap();
        assert_eq!(refs.read_next().as_ref(), Ok(&Some(r1[1].clone())));
        assert_eq!(refs.read_next().as_ref(), Ok(&Some(r2[1].clone())));
        assert_eq!(refs.read_next(), Ok(None));
    }
}

#[test]
fn seek_multiple_times_no_drain() {
    let r1 = [at("a", 1, &[1]), at("c", 1, &[2])];
    let r2 = [at("b", 2, &[3]), at("d", 2, &[4])];
    let mut refs = merge_refs(&[&r1, &r2]).refs_from(b"b").unwrap();
    assert_eq!(refs.read_next().as_ref(), Ok(&Some(r2[0].clone())));
    refs.seek(b"a").unwrap();
    assert_eq!(refs.read_next().as_ref(), Ok(&Some(r1[0].clone())));
}

#[test]
fn logs() {
    let entry = |index, old: &[u8], new: &[u8]| {
        let mut update = update(starting(old), starting(new));
        update.name = b"jane doe".to_vec();
        update.email = b"jane@invalid".to_vec();
        update.message = format!("message{index}").into_bytes();
        log("a", index, update)
    };
    let r1 = [entry(2, &[2], &[]), entry(1, &[1], &[2])];
    let r2 = [entry(3, &[], &[3])];
    let r3 = [log_deletion("a", 2)];
    let options = WriteOptions { exact_log_message: true, ..small_blocks() };
    let tables: [&[LogRecord]; 3] = [&r1, &r2, &r3];
    let tables = tables.iter().map(|logs| table(write(SHA1, options, &[], logs))).collect();
    let merged = Merged::new(tables, SHA1).unwrap();
    assert_eq!((merged.min_update_index(), merged.max_update_index()), (1, 3));

    let mut logs = merged.logs_from(b"a").unwrap();
    for want in [&r2[0], &r3[0], &r1[1]] {
        assert_eq!(logs.read_next().as_ref(), Ok(&Some(want.clone())));
    }
    assert_eq!(logs.read_next(), Ok(None));
    logs.seek(&log_key(b"a", 2)).unwrap();
    assert_eq!(logs.read_next().as_ref(), Ok(&Some(r3[0].clone())));
    assert_eq!(merged.read_logs(b"a"), Ok(vec![r2[0].clone(), r1[1].clone()]));
}

/// Upstream `default_write_opts`.
#[test]
fn a_table_of_another_hash_is_refused() {
    let refs = [reference("master", 1, RefValue::Deletion)];
    let table = table(write(SHA1, WriteOptions::default(), &refs, &[]));
    assert_eq!(table.hash(), SHA1);
    assert_eq!(Merged::new(vec![table.clone()], HashKind::Sha256).unwrap_err(), Failure::Format);
    assert!(Merged::new(vec![table], SHA1).is_ok());
}

fn head(key: &str, table: usize) -> Head<Oid> {
    Head { key: key.into(), table, record: starting(&[]) }
}

/// Upstream `u-reftable-pq.c`, `record`.
#[test]
fn heads_come_out_by_key() {
    let mut heads = BinaryHeap::new();
    let mut i = 1;
    loop {
        heads.push(head(&format!("{i:02}"), 0));
        i = i * 7 % 53;
        if i == 1 {
            break;
        }
    }
    let count = heads.len();
    let keys: Vec<_> = std::iter::from_fn(|| heads.pop()).map(|head| head.key).collect();
    assert_eq!(keys.len(), count);
    assert!(keys.is_sorted());
}

/// Upstream `u-reftable-pq.c`, `index` and `merged_iter_pqueue_top`.
#[test]
fn heads_with_equal_keys_come_out_from_the_newest_table() {
    let mut heads: BinaryHeap<_> = [1, 7, 10, 5, 9, 11, 12, 6, 3, 8, 4, 2].map(|i| head("refs/heads/master", i)).into();
    for want in (1..13).rev() {
        assert_eq!(heads.peek().map(|head| head.table), Some(want));
        assert_eq!(heads.pop().map(|head| head.table), Some(want));
    }
}
