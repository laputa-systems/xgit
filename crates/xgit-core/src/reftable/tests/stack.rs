use std::fs;
use std::num::NonZeroU8;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use super::super::{
    Failure, LogExpiry, LogRecord, LogValue, RefRecord, RefValue, Result, Segment, Stack, WriteOptions, Writer,
    suggest_compaction,
};
use super::{SHA1, filled, log, log_deletion, reference, starting, symbolic, update};
use crate::odb::tests::Scratch;
use crate::oid::HashKind;
use crate::permissions::Sharing;

fn manual() -> WriteOptions {
    WriteOptions { auto_compact: false, ..WriteOptions::default() }
}

fn open(scratch: &Scratch) -> Stack {
    Stack::open(scratch.path(), SHA1).unwrap()
}

fn write_ref(record: &RefRecord) -> impl FnOnce(&mut Writer) -> Result<()> {
    |writer| {
        writer.set_limits(record.update_index, record.update_index)?;
        writer.add_ref(record)
    }
}

fn add_ref(stack: &mut Stack, options: WriteOptions, record: &RefRecord) -> Result<()> {
    stack.add(options, |_, writer| write_ref(record)(writer))
}

fn add_log(stack: &mut Stack, options: WriteOptions, record: &LogRecord) -> Result<()> {
    stack.add(options, |stack, writer| {
        let update_index = stack.next_update_index()?;
        writer.set_limits(update_index, update_index)?;
        writer.add_log(record)
    })
}

fn numbered(stack: &Stack, name: &str) -> RefRecord {
    symbolic(name, stack.next_update_index().unwrap(), "master")
}

fn add_tables(stack: &mut Stack, count: usize) {
    for i in 0..count {
        let update_index = stack.next_update_index().unwrap();
        let record = reference(&format!("refs/heads/branch-{i:04}"), update_index, RefValue::Oid(filled(SHA1, i)));
        add_ref(stack, manual(), &record).unwrap();
    }
}

fn table_path(scratch: &Scratch, stack: &Stack, index: usize) -> PathBuf {
    scratch.path().join(str::from_utf8(stack.tables()[index].name()).unwrap())
}

fn lock_table(scratch: &Scratch, stack: &Stack, index: usize) {
    fs::write(table_path(scratch, stack, index).with_extension("ref.lock"), "").unwrap();
}

fn entries(scratch: &Scratch) -> usize {
    fs::read_dir(scratch.path()).unwrap().count()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn email(mut record: LogRecord) -> LogRecord {
    if let LogValue::Update(update) = &mut record.value {
        update.email = b"identity@invalid".to_vec();
    }
    record
}

/// Upstream reads a file that does not exist here, because it looks for the template's name.
#[test]
fn read_file() {
    let scratch = Scratch::new("reftable-read-file");
    let mut stack = open(&scratch);
    add_tables(&mut stack, 2);
    let names: Vec<_> = stack.tables().iter().map(|table| String::from_utf8(table.name().to_vec()).unwrap()).collect();
    fs::write(scratch.path().join("tables.list"), format!("{}\n\n{}\n", names[0], names[1])).unwrap();
    assert_eq!(open(&scratch).tables().len(), 2);
    fs::write(scratch.path().join("tables.list"), format!("{}\n{}", names[0], names[1])).unwrap();
    assert_eq!(Stack::open(scratch.path(), SHA1).unwrap_err(), Failure::Format);
}

#[test]
fn add_one() {
    let scratch = Scratch::new("reftable-add-one");
    let options = WriteOptions { sharing: Sharing::Exact(0o660), ..WriteOptions::default() };
    let mut stack = open(&scratch);
    let head = symbolic("HEAD", 1, "master");
    add_ref(&mut stack, options, &head).unwrap();
    assert_eq!(stack.read_ref(b"HEAD"), Ok(Some(head)));
    assert_eq!(stack.tables().len(), 1);
    assert_eq!(mode(&scratch.path().join("tables.list")), 0o660);
    assert_eq!(mode(&table_path(&scratch, &stack, 0)), 0o660);
}

#[test]
fn uptodate() {
    let scratch = Scratch::new("reftable-uptodate");
    let (mut first, mut second) = (open(&scratch), open(&scratch));
    add_ref(&mut first, WriteOptions::default(), &symbolic("HEAD", 1, "master")).unwrap();
    add_ref(&mut second, WriteOptions::default(), &symbolic("branch2", 2, "master")).unwrap();
    assert!(second.read_ref(b"HEAD").unwrap().is_some());
}

#[test]
fn transaction_api() {
    let scratch = Scratch::new("reftable-transaction");
    let mut stack = open(&scratch);
    let head = symbolic("HEAD", 1, "master");
    let mut addition = stack.begin(WriteOptions::default()).unwrap();
    addition.add(write_ref(&head)).unwrap();
    assert_eq!(open(&scratch).read_ref(b"HEAD"), Ok(None));
    stack.commit(addition).unwrap();
    assert_eq!(stack.read_ref(b"HEAD"), Ok(Some(head)));
}

#[test]
fn an_abandoned_transaction_leaves_nothing() {
    let scratch = Scratch::new("reftable-abandoned");
    let mut stack = open(&scratch);
    let mut addition = stack.begin(WriteOptions::default()).unwrap();
    addition.add(write_ref(&symbolic("HEAD", 1, "master"))).unwrap();
    drop(addition);
    assert_eq!(entries(&scratch), 0);
    add_ref(&mut stack, WriteOptions::default(), &symbolic("HEAD", 1, "main")).unwrap();
}

#[test]
fn transaction_with_reload() {
    let scratch = Scratch::new("reftable-transaction-reload");
    let (mut first, mut second) = (open(&scratch), open(&scratch));
    let refs = [("refs/heads/a", 1), ("refs/heads/b", 2)]
        .map(|(name, index)| reference(name, index, RefValue::Oid(starting(b"1"))));
    for (stack, record) in [&mut first, &mut second].into_iter().zip(&refs) {
        let mut addition = stack.begin(WriteOptions::default()).unwrap();
        addition.add(write_ref(record)).unwrap();
        stack.commit(addition).unwrap();
    }
    for record in refs {
        assert_eq!(second.read_ref(&record.name.clone()), Ok(Some(record)));
    }
}

#[test]
fn transaction_api_performs_auto_compaction() {
    let scratch = Scratch::new("reftable-transaction-compacts");
    let mut stack = open(&scratch);
    for i in 0..=20 {
        let record = numbered(&stack, &format!("branch{i:04}"));
        let mut addition = stack.begin(WriteOptions { auto_compact: i == 20, ..manual() }).unwrap();
        addition.add(write_ref(&record)).unwrap();
        stack.commit(addition).unwrap();
        assert_eq!(stack.tables().len(), if i == 20 { 1 } else { i + 1 });
    }
}

#[test]
fn auto_compaction_fails_gracefully() {
    let scratch = Scratch::new("reftable-compaction-fails");
    let mut stack = open(&scratch);
    let at = |index| reference("refs/heads/master", index, RefValue::Oid(starting(&[1])));
    add_ref(&mut stack, WriteOptions::default(), &at(1)).unwrap();
    assert_eq!(stack.tables().len(), 1);
    assert_eq!((stack.compaction_stats().attempts, stack.compaction_stats().failures), (0, 0));
    lock_table(&scratch, &stack, 0);
    add_ref(&mut stack, WriteOptions::default(), &at(2)).unwrap();
    assert_eq!(stack.tables().len(), 2);
    assert_eq!((stack.compaction_stats().attempts, stack.compaction_stats().failures), (1, 1));
}

#[test]
fn update_index_check() {
    let scratch = Scratch::new("reftable-update-index");
    let mut stack = open(&scratch);
    add_ref(&mut stack, WriteOptions::default(), &symbolic("name1", 1, "master")).unwrap();
    assert_eq!(add_ref(&mut stack, WriteOptions::default(), &symbolic("name2", 1, "master")), Err(Failure::Api));
}

#[test]
fn a_failing_writer_leaves_the_stack_unlocked() {
    let scratch = Scratch::new("reftable-lock-failure");
    let mut stack = open(&scratch);
    for failure in [Failure::Io, Failure::Format, Failure::NotExist, Failure::Locked, Failure::Api, Failure::Zlib] {
        assert_eq!(stack.add(WriteOptions::default(), |_, _| Err(failure)), Err(failure));
    }
    assert_eq!(entries(&scratch), 0);
}

#[test]
fn add() {
    let scratch = Scratch::new("reftable-add");
    let options = WriteOptions { exact_log_message: true, sharing: Sharing::Exact(0o660), ..manual() };
    let mut stack = open(&scratch);
    let refs = [1, 2].map(|i| reference(&format!("branch{i:02}"), i, RefValue::Oid(starting(&[1]))));
    let logs = [1, 2].map(|i| {
        email(log(&format!("branch{i:02}"), i + 2, update(filled(SHA1, 0), starting(&[1]))))
    });
    refs.iter().for_each(|record| add_ref(&mut stack, options, record).unwrap());
    logs.iter().for_each(|record| add_log(&mut stack, options, record).unwrap());
    stack.compact_all(options, None).unwrap();
    assert_eq!(stack.tables().len(), 1);
    for (reference, log) in refs.into_iter().zip(logs) {
        assert_eq!(stack.read_log(&reference.name), Ok(Some(log)));
        assert_eq!(stack.read_ref(&reference.name.clone()), Ok(Some(reference)));
    }
    assert_eq!(mode(&scratch.path().join("tables.list")), 0o660);
    assert_eq!(mode(&table_path(&scratch, &stack, 0)), 0o660);
}

#[test]
fn iterator() {
    let scratch = Scratch::new("reftable-iterator");
    let mut stack = open(&scratch);
    let name = |i| format!("branch{i:02}");
    let refs: Vec<_> = (0..10_u8)
        .map(|i| reference(&name(i), u64::from(i) + 1, RefValue::Oid(filled(SHA1, i.into())))).collect();
    let logs: Vec<_> = (0..10_u8).map(|i| {
        let mut update = update(filled(SHA1, 0), filled(SHA1, i.into()));
        update.message = b"commit\n".to_vec();
        email(log(&name(i), u64::from(i) + 1, update))
    }).collect();
    refs.iter().for_each(|record| add_ref(&mut stack, WriteOptions::default(), record).unwrap());
    logs.iter().for_each(|record| add_log(&mut stack, WriteOptions::default(), record).unwrap());
    let mut found = stack.merged().refs_from(b"branch00").unwrap();
    for record in refs {
        assert_eq!(found.read_next(), Ok(Some(record)));
    }
    assert_eq!(found.read_next(), Ok(None));
    let mut found = stack.merged().logs_from(b"branch00").unwrap();
    for record in logs {
        assert_eq!(found.read_next(), Ok(Some(record)));
    }
    assert_eq!(found.read_next(), Ok(None));
}

#[test]
fn log_normalize() {
    let scratch = Scratch::new("reftable-log-normalize");
    let mut stack = open(&scratch);
    let entry = |index, message: &str| {
        let mut update = update(starting(&[2]), starting(&[1]));
        update.message = message.into();
        log("branch", index, update)
    };
    let options = WriteOptions::default();
    assert_eq!(add_log(&mut stack, options, &entry(1, "one\ntwo")), Err(Failure::Api));
    add_log(&mut stack, options, &entry(1, "one")).unwrap();
    assert_eq!(stack.read_log(b"branch"), Ok(Some(entry(1, "one\n"))));
    add_log(&mut stack, options, &entry(2, "two\n")).unwrap();
    assert_eq!(stack.read_log(b"branch"), Ok(Some(entry(2, "two\n"))));
}

#[test]
fn tombstone() {
    let scratch = Scratch::new("reftable-tombstone");
    let mut stack = open(&scratch);
    let zero = filled(SHA1, 0);
    let options = WriteOptions::default();
    add_ref(&mut stack, options, &reference("branch", 1, RefValue::Oid(zero))).unwrap();
    add_ref(&mut stack, options, &reference("branch", 2, RefValue::Deletion)).unwrap();
    add_log(&mut stack, options, &email(log("branch", 1, update(zero, zero)))).unwrap();
    add_log(&mut stack, options, &log_deletion("branch", 1)).unwrap();
    assert_eq!(stack.read_ref(b"branch"), Ok(None));
    assert_eq!(stack.read_log(b"branch"), Ok(None));
    stack.compact_all(options, None).unwrap();
    assert_eq!(stack.read_ref(b"branch"), Ok(None));
    assert_eq!(stack.read_log(b"branch"), Ok(None));
}

/// A tombstone in the middle of the stack still hides what older tables have.
#[test]
fn compacting_newer_tables_keeps_tombstones() {
    let scratch = Scratch::new("reftable-keep-tombstone");
    let mut stack = open(&scratch);
    stack.add(manual(), |_, writer| {
        writer.set_limits(1, 1)?;
        (0..100).try_for_each(|i| writer.add_ref(&symbolic(&format!("branch{i:03}"), 1, "master")))
    }).unwrap();
    add_ref(&mut stack, manual(), &reference("branch050", 2, RefValue::Deletion)).unwrap();
    add_ref(&mut stack, manual(), &symbolic("other", 3, "master")).unwrap();
    stack.auto_compact(manual()).unwrap();
    assert_eq!(stack.tables().len(), 2);
    assert_eq!(stack.read_ref(b"branch050"), Ok(None));
    stack.compact_all(manual(), None).unwrap();
    assert_eq!(stack.tables().len(), 1);
    assert_eq!(stack.read_ref(b"branch050"), Ok(None));
    assert_eq!(stack.tables()[0].min_update_index(), 1);
}

#[test]
fn hash_id() {
    let scratch = Scratch::new("reftable-hash-id");
    let master = symbolic("master", 1, "target");
    add_ref(&mut open(&scratch), WriteOptions::default(), &master).unwrap();
    assert_eq!(Stack::open(scratch.path(), HashKind::Sha256).unwrap_err(), Failure::Format);
    assert_eq!(open(&scratch).read_ref(b"master"), Ok(Some(master)));
}

#[test]
fn suggest_compaction_segment() {
    let factor = NonZeroU8::new(2).unwrap();
    let segment = suggest_compaction(&[512, 64, 17, 16, 9, 9, 9, 16, 2, 16], factor);
    assert_eq!(segment, Some(Segment { start: 1, end: 10, bytes: 158 }));
    assert_eq!(suggest_compaction(&[64, 32, 16, 8, 4, 2], factor), None);
    assert_eq!(suggest_compaction(&[], factor), None);
}

#[test]
fn reflog_expire() {
    let scratch = Scratch::new("reftable-expire");
    let mut stack = open(&scratch);
    let options = WriteOptions::default();
    for i in 1..20_u8 {
        let mut update = update(filled(SHA1, 0), filled(SHA1, i.into()));
        update.time = i.into();
        add_log(&mut stack, options, &email(log(&format!("branch{i:02}"), i.into(), update))).unwrap();
    }
    let has = |stack: &Stack, name: &[u8]| stack.read_log(name).unwrap().is_some();
    stack.compact_all(options, None).unwrap();
    stack.compact_all(options, Some(LogExpiry { time: 10, min_update_index: 0 })).unwrap();
    assert!(!has(&stack, b"branch09"));
    assert!(has(&stack, b"branch11"));
    stack.compact_all(options, Some(LogExpiry { time: 10, min_update_index: 15 })).unwrap();
    assert!(!has(&stack, b"branch14"));
    assert!(has(&stack, b"branch16"));
}

#[test]
fn empty_add() {
    let scratch = Scratch::new("reftable-empty-add");
    open(&scratch).add(WriteOptions::default(), |_, writer| writer.set_limits(1, 1)).unwrap();
    assert!(open(&scratch).tables().is_empty());
    assert_eq!(entries(&scratch), 0);
}

fn log_of(mut size: usize, base: usize) -> usize {
    let mut log = 0;
    while size >= base {
        size /= base;
        log += 1;
    }
    log
}

#[test]
fn auto_compaction() {
    let scratch = Scratch::new("reftable-auto-compaction");
    let mut stack = open(&scratch);
    for i in 0..100 {
        let record = numbered(&stack, &format!("branch{i:04}"));
        add_ref(&mut stack, manual(), &record).unwrap();
        stack.auto_compact(manual()).unwrap();
        assert!(i < 2 || stack.tables().len() < 2 * log_of(i, 2), "{i}");
    }
    assert!(stack.compaction_stats().entries_written < 100 * 6);
}

#[test]
fn auto_compaction_factor() {
    let scratch = Scratch::new("reftable-auto-factor");
    let options = WriteOptions { geometric_factor: NonZeroU8::new(5).unwrap(), ..WriteOptions::default() };
    let mut stack = open(&scratch);
    for i in 0..100 {
        let index = stack.next_update_index().unwrap();
        let record = reference(&format!("branch{i:04}"), index, RefValue::Oid(filled(SHA1, 0)));
        add_ref(&mut stack, options, &record).unwrap();
        assert!(i < 5 || stack.tables().len() < 5 * log_of(i, 5), "{i}");
    }
}

#[test]
fn auto_compaction_with_locked_tables() {
    let scratch = Scratch::new("reftable-auto-locked");
    let mut stack = open(&scratch);
    add_tables(&mut stack, 5);
    assert_eq!(stack.tables().len(), 5);
    lock_table(&scratch, &stack, 2);
    stack.auto_compact(manual()).unwrap();
    assert_eq!(stack.compaction_stats().failures, 0);
    assert_eq!(stack.tables().len(), 4);
}

#[test]
fn add_performs_auto_compaction() {
    let scratch = Scratch::new("reftable-add-compacts");
    let mut stack = open(&scratch);
    for i in 0..=20 {
        let record = numbered(&stack, &format!("branch-{i:04}"));
        add_ref(&mut stack, WriteOptions { auto_compact: i == 20, ..manual() }, &record).unwrap();
        assert_eq!(stack.tables().len(), if i == 20 { 1 } else { i + 1 });
        assert_eq!(stack.needs_auto_compaction(manual()), (1..20).contains(&i));
    }
}

#[test]
fn compaction_with_locked_tables() {
    let scratch = Scratch::new("reftable-compact-locked");
    let mut stack = open(&scratch);
    add_tables(&mut stack, 3);
    lock_table(&scratch, &stack, 1);
    assert_eq!(stack.compact_all(manual(), None), Err(Failure::Locked));
    assert_eq!(stack.compaction_stats().failures, 1);
    assert_eq!(stack.tables().len(), 3);
}

#[test]
fn compaction_concurrent() {
    let scratch = Scratch::new("reftable-compact-concurrent");
    let mut first = open(&scratch);
    add_tables(&mut first, 3);
    let mut second = open(&scratch);
    first.compact_all(WriteOptions::default(), None).unwrap();
    assert_eq!(entries(&scratch), 2);
    assert_eq!(second.compact_all(WriteOptions::default(), None), Err(Failure::Outdated));
    assert_eq!(second.read_ref(b"refs/heads/branch-0002").unwrap().unwrap().update_index, 3);
}

#[test]
fn clean_removes_what_a_dead_process_left() {
    let scratch = Scratch::new("reftable-clean");
    let mut stack = open(&scratch);
    add_tables(&mut stack, 3);
    let old = table_path(&scratch, &stack, 0);
    let data = fs::read(&old).unwrap();
    stack.compact_all(WriteOptions::default(), None).unwrap();
    fs::write(&old, data).unwrap();
    fs::write(scratch.path().join("unreadable.ref"), "").unwrap();
    assert_eq!(entries(&scratch), 4);
    open(&scratch).clean().unwrap();
    assert!(!old.exists());
    assert_eq!(entries(&scratch), 3);
}

#[test]
fn read_across_reload() {
    let scratch = Scratch::new("reftable-read-across");
    let mut first = open(&scratch);
    add_tables(&mut first, 2);
    let mut refs = first.merged().refs_from(b"").unwrap();
    let mut second = open(&scratch);
    second.compact_all(WriteOptions::default(), None).unwrap();
    assert_eq!(second.tables().len(), 1);
    first.reload().unwrap();
    assert_eq!(first.tables().len(), 1);
    assert_eq!(refs.read_next().unwrap().unwrap().name, b"refs/heads/branch-0000");
    assert_eq!(refs.read_next().unwrap().unwrap().name, b"refs/heads/branch-0001");
    assert_eq!(refs.read_next(), Ok(None));
}

#[test]
fn reload_with_missing_table() {
    let scratch = Scratch::new("reftable-missing-table");
    let mut stack = open(&scratch);
    add_tables(&mut stack, 2);
    let list = scratch.path().join("tables.list");
    let names = fs::read_to_string(&list).unwrap();
    fs::write(&list, format!("{names}garbage\n")).unwrap();
    assert_eq!(stack.reload(), Err(Failure::NotExist));
    assert_eq!(stack.tables().len(), 2);
    assert!(stack.read_ref(b"refs/heads/branch-0001").unwrap().is_some());
}

#[test]
fn a_listed_name_cannot_leave_the_directory() {
    let scratch = Scratch::new("reftable-escape");
    let mut stack = open(&scratch);
    add_tables(&mut stack, 1);
    fs::create_dir(scratch.path().join("inner")).unwrap();
    let name = table_path(&scratch, &stack, 0);
    let name = name.file_name().unwrap().to_str().unwrap();
    fs::write(scratch.path().join("inner/tables.list"), format!("../{name}\n")).unwrap();
    assert_eq!(Stack::open(&scratch.path().join("inner"), SHA1).unwrap_err(), Failure::Format);
}

#[test]
fn invalid_limit_updates() {
    let scratch = Scratch::new("reftable-limits");
    let mut stack = open(&scratch);
    let mut addition = stack.begin(WriteOptions::default()).unwrap();
    let written = addition.add(|writer| {
        write_ref(&symbolic("HEAD", 1, "master"))(writer).unwrap();
        writer.set_limits(1, 1)
    });
    assert_eq!(written, Err(Failure::Api));
}

#[test]
fn two_additions() {
    let scratch = Scratch::new("reftable-two-additions");
    let mut stack = open(&scratch);
    let mut first = stack.begin(WriteOptions::default()).unwrap();
    assert_eq!(stack.begin(WriteOptions::default()).unwrap_err(), Failure::Locked);
    first.add(write_ref(&symbolic("HEAD", 1, "master"))).unwrap();
    stack.commit(first).unwrap();
}

#[test]
fn writers_that_wait_for_each_other_lose_nothing() {
    let scratch = Scratch::new("reftable-concurrent");
    let options = WriteOptions { lock_timeout: None, ..WriteOptions::default() };
    std::thread::scope(|scope| {
        for writer in 0..4 {
            let directory = scratch.path();
            scope.spawn(move || {
                let mut stack = Stack::open(directory, SHA1).unwrap();
                for i in 0..25 {
                    let mut addition = stack.begin(options).unwrap();
                    let record = numbered(&stack, &format!("branch-{writer}-{i:02}"));
                    addition.add(write_ref(&record)).unwrap();
                    stack.commit(addition).unwrap();
                }
            });
        }
    });
    let mut stack = open(&scratch);
    assert_eq!(stack.next_update_index(), Ok(101));
    let mut refs = stack.merged().refs_from(b"").unwrap();
    for writer in 0..4 {
        for i in 0..25 {
            assert_eq!(refs.read_next().unwrap().unwrap().name, format!("branch-{writer}-{i:02}").into_bytes());
        }
    }
    assert_eq!(refs.read_next(), Ok(None));
    stack.compact_all(options, None).unwrap();
    assert_eq!(entries(&scratch), 2);
}
