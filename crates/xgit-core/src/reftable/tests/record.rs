use std::fmt::Debug;

use super::super::codec::Input;
use super::super::record::{Value, put_key, read_key};
use super::super::{Failure, IndexRecord, ObjRecord, Record, RefValue};
use super::{SHA1, filled, log, log_deletion, reference, starting, symbolic, update};

fn roundtrip<T: Record + Debug + PartialEq>(record: &T) {
    let mut bytes = Vec::new();
    record.encode(&mut bytes);
    let mut value = Value { input: Input(&bytes), hash: SHA1, min_update_index: 0 };
    assert_eq!(T::decode(&record.key(), record.extra(), &mut value), Ok(record.clone()));
    assert!(value.input.0.is_empty(), "{record:?}");
    for length in 0..bytes.len() {
        let mut value = Value { input: Input(&bytes[..length]), hash: SHA1, min_update_index: 0 };
        assert_eq!(T::decode(&record.key(), record.extra(), &mut value), Err(Failure::Format), "{record:?}");
    }
}

#[test]
fn ref_record_comparison() {
    let master = reference("refs/heads/master", 0, RefValue::Oid(filled(SHA1, 0)));
    let mut other = reference("refs/heads/master", 0, RefValue::Deletion);
    let head = symbolic("HEAD", 0, "refs/heads/master");
    assert_ne!(master, other);
    assert_eq!(master.key(), other.key());
    assert_ne!(other, head);
    assert!(other.key() > head.key());
    other.value = master.value.clone();
    assert_eq!(master, other);
}

#[test]
fn ref_record_roundtrip() {
    let values = [
        RefValue::Deletion,
        RefValue::Oid(starting(&[1])),
        RefValue::Peeled { value: starting(&[1]), target: starting(&[2]) },
        RefValue::Symbolic(b"target".to_vec()),
    ];
    for (extra, value) in (0..).zip(values) {
        let record = reference("refs/heads/master", 0, value);
        assert_eq!(record.extra(), extra);
        assert_eq!(record.is_deletion(), extra == 0);
        roundtrip(&record);
    }
}

#[test]
fn ref_record_decode_invalid_value_type() {
    let mut value = Value { input: Input(&[0; 1024]), hash: SHA1, min_update_index: 0 };
    assert_eq!(super::super::RefRecord::decode(b"refs/heads/master", 4, &mut value), Err(Failure::Format));
}

#[test]
fn log_record_comparison_and_compare_key() {
    let zero = filled(SHA1, 0);
    let entry = |name, index| log(name, index, update(zero, zero));
    assert_ne!(entry("refs/heads/master", 42), entry("refs/heads/master", 22));
    assert!(entry("refs/heads/master", 22).key() > entry("refs/heads/main", 22).key());
    // Newer entries come first.
    assert!(entry("refs/heads/master", 42).key() < entry("refs/heads/master", 22).key());
    assert!(entry("refs/heads/a", 1).key() < entry("refs/heads/b", 2).key());
    assert!(entry("refs/heads/a", 1).key() < entry("refs/heads/b", 1).key());
    assert!(entry("refs/heads/a", 1).key() > entry("refs/heads/a", 3).key());
    assert_eq!(entry("refs/heads/a", 1).key(), entry("refs/heads/a", 1).key());
}

#[test]
fn log_record_roundtrip() {
    let mut full = update(starting(&[2]), starting(&[1]));
    full.name = b"han-wen".to_vec();
    full.email = b"hanwen@google.com".to_vec();
    full.message = b"test".to_vec();
    full.time = 1_577_123_507;
    full.offset = 100;
    let mut west = full.clone();
    west.offset = -480;
    let records = [
        log("refs/heads/master", 42, full),
        log("refs/heads/master", 41, west),
        log_deletion("refs/heads/master", 22),
        log("branch", 33, update(starting(&[4]), starting(&[3]))),
    ];
    for record in records {
        assert_eq!(record.is_deletion(), record.update_index == 22);
        roundtrip(&record);
    }
}

#[test]
fn key_roundtrip() {
    let mut bytes = Vec::new();
    assert_eq!(put_key(&mut bytes, b"refs/heads/master", b"refs/tags/bla", 6), 5);
    let mut key = b"refs/heads/master".to_vec();
    let mut input = Input(&bytes);
    assert_eq!(read_key(&mut input, &mut key), Ok(6));
    assert_eq!(key, b"refs/tags/bla");
    assert!(input.0.is_empty());
}

#[test]
fn obj_record_comparison() {
    let record = |length: usize, offsets: &[u64]| ObjRecord {
        prefix: vec![0, 1, 2, 3, 4, 5, 6][..length].to_vec(),
        offsets: offsets.to_vec(),
    };
    let offsets = [0, 16, 32, 48, 64, 80, 96, 112];
    assert_ne!(record(7, &offsets), record(7, &offsets[..5]));
    assert_eq!(record(7, &offsets).key(), record(7, &offsets[..5]).key());
    assert!(record(7, &offsets).key() > record(5, &[]).key());
}

#[test]
fn obj_record_roundtrip() {
    let offsets = [1, 2, 3, 4, 500, 600, 700, 800, 9000];
    for (count, extra) in [(3, 3), (7, 7), (8, 0), (9, 0), (0, 0)] {
        let record = ObjRecord { prefix: vec![1, 2, 3, 4, 0], offsets: offsets[..count].to_vec() };
        assert_eq!(record.extra(), extra);
        assert!(!record.is_deletion());
        roundtrip(&record);
    }
}

#[test]
fn index_record_comparison() {
    let record = |key: &str, offset| IndexRecord { last_key: key.into(), offset };
    assert_ne!(record("refs/heads/master", 22), record("refs/heads/master", 32));
    assert_eq!(record("refs/heads/master", 22).key(), record("refs/heads/master", 32).key());
    assert!(record("refs/heads/master", 32).key() > record("refs/heads/branch", 32).key());
}

#[test]
fn index_record_roundtrip() {
    roundtrip(&IndexRecord { last_key: b"refs/heads/master".to_vec(), offset: 42 });
}
