//! Publishing new loose objects all at once: they are written below an `tmp_objdir-transaction-*`
//! directory inside the object database and only moved into place when the transaction commits.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use crate::compat_object::Publishing;
use crate::durability::{self, Durability};
use crate::error::{errno_text, message};
use crate::interrupt::{create_temporary, create_temporary_directory, finish_temporary, finish_temporary_directory};
use crate::loose::{Existing, Named, Placement};
use crate::oid::Oid;
use crate::tempfile::random_suffix;
use crate::{Error, Result};

use super::Odb;
use super::stores::Store;

const ATTEMPTS: usize = 16384;

pub(super) struct Transaction {
    path: PathBuf,
    shown: PathBuf,
    placement: Placement,
    mappings: BTreeMap<Oid, (Oid, Publishing)>,
    store: Store,
}

impl Transaction {
    pub(super) fn store(&self) -> &Store {
        &self.store
    }

    fn begin(odb: &Odb, placement: Placement) -> Result<Self> {
        let (objects, objects_shown) = odb.directory();
        let mut last = None;
        for _ in 0..ATTEMPTS {
            let name = format!("tmp_objdir-transaction-{}", random_suffix());
            let path = objects.join(&name);
            let created = create_temporary_directory(&path, || fs::DirBuilder::new().mode(0o700).create(&path));
            match created {
                Ok(()) => {
                    if let Err(error) = fs::DirBuilder::new().mode(0o777).create(path.join("pack")) {
                        let _ = finish_temporary_directory(&path, || fs::remove_dir_all(&path));
                        return Err(odb.failed_to_begin(objects_shown, &error));
                    }
                    let shown = objects_shown.join(&name);
                    let store = Store::new(path.clone(), shown.clone(), odb.hash(), odb.notices().clone(), false, crate::midx::ReadFlags::ALL);
                    return Ok(Self { path, shown, placement, mappings: BTreeMap::new(), store });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = Some(error),
                Err(error) => return Err(odb.failed_to_begin(objects_shown, &error)),
            }
        }
        let error = last.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists));
        Err(odb.failed_to_begin(objects_shown, &error))
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        let _ = finish_temporary_directory(&self.path, || fs::remove_dir_all(&self.path));
    }
}

impl Odb {
    fn failed_to_begin(&self, objects_shown: &Path, error: &io::Error) -> Error {
        self.notices().error(message([
            &"unable to create temporary object directory in " as _,
            &objects_shown as _,
            &": " as _,
            &errno_text(error) as _,
        ]));
        Error::fatal("failed to start object transaction")
    }

    pub(crate) fn begin_transaction(&self, placement: Placement) -> Result<()> {
        let mut slot = self.transaction.borrow_mut();
        if slot.is_some() {
            self.notices().error("object database transaction already pending");
            return Err(Error::fatal("failed to start object transaction"));
        }
        *slot = Some(Transaction::begin(self, placement)?);
        Ok(())
    }

    pub(crate) fn transaction_pending(&self) -> bool {
        self.transaction.borrow().is_some()
    }

    pub(crate) fn abort_transaction(&self) {
        if self.transaction.borrow_mut().take().is_some()
            && let Some(mapping) = self.mapping()
        {
            mapping.clear_pending();
        }
    }

    /// Moves the objects written during the transaction into the object database and records
    /// their other ids. The temporary directory goes away on success and failure.
    pub(crate) fn commit_transaction(&self, durability: Durability) -> Result<()> {
        let Some(transaction) = self.transaction.borrow_mut().take() else { return Ok(()) };
        let placed = self.flush_batched_fsync(durability).and_then(|()| self.place_transaction(&transaction));
        if let Some(mapping) = self.mapping() {
            mapping.clear_pending();
        }
        match placed {
            Ok(()) => Ok(()),
            Err(error) => {
                self.notice_failure(&error);
                Err(Error::fatal("failed to commit object transaction"))
            }
        }
    }

    fn notice_failure(&self, error: &Error) {
        self.notices().report(error.clone());
    }

    fn flush_batched_fsync(&self, durability: Durability) -> Result<()> {
        if !durability.batch_loose() {
            return Ok(());
        }
        let (objects, shown) = self.directory();
        let name = format!("bulk_fsync_{}", random_suffix());
        let path = objects.join(&name);
        let shown_path = shown.join(&name);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
        let file = create_temporary(&path, || options.open(&path))
            .map_err(|error| Error::io("unable to create", &shown_path, &error))?;
        let result =
            durability::hardware_flush(&file).map_err(|error| Error::io("fsync error on", &shown_path, &error));
        drop(file);
        let _ = finish_temporary(&path, || match fs::remove_file(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            removed => removed,
        });
        result
    }

    fn place_transaction(&self, transaction: &Transaction) -> Result<()> {
        let (objects, _) = self.directory();
        let placed = migrate(transaction.placement, &transaction.path, objects, false)
            .and_then(|()| self.record_mappings(transaction));
        match placed {
            Ok(()) => Ok(()),
            Err(error) => {
                self.notice_failure(&error);
                Err(Error::failed("unable to migrate temporary objects"))
            }
        }
    }

    fn record_mappings(&self, transaction: &Transaction) -> Result<()> {
        let Some(mapping) = self.mapping() else { return Ok(()) };
        for (&native, &(compat, how)) in &transaction.mappings {
            mapping.add(native, compat, how)?;
        }
        Ok(())
    }

    pub(crate) fn write_directory(&self) -> (PathBuf, PathBuf) {
        match self.transaction_directory() {
            Some(directory) => directory,
            None => {
                let (path, shown) = self.directory();
                (path.to_path_buf(), shown.to_path_buf())
            }
        }
    }

    pub(crate) fn transaction_directory(&self) -> Option<(PathBuf, PathBuf)> {
        self.transaction.borrow().as_ref().map(|transaction| (transaction.path.clone(), transaction.shown.clone()))
    }

    pub(crate) fn stage_mapping(&self, native: Oid, compat: Oid, how: Publishing) -> bool {
        match self.transaction.borrow_mut().as_mut() {
            Some(transaction) => {
                if let std::collections::btree_map::Entry::Vacant(slot) = transaction.mappings.entry(native) {
                    slot.insert((compat, how));
                    if let Some(mapping) = self.mapping() {
                        mapping.stage(native, compat);
                    }
                }
                true
            }
            None => false,
        }
    }
}

fn migrate(placement: Placement, source: &Path, target: &Path, trust: bool) -> Result<()> {
    let entries = fs::read_dir(source).map_err(io_failure)?;
    let mut names: Vec<OsString> = Vec::new();
    for entry in entries {
        let name = entry.map_err(io_failure)?.file_name();
        if !name.as_encoded_bytes().starts_with(b".") {
            names.push(name);
        }
    }
    names.sort_by_key(|name| copy_priority(name.as_encoded_bytes()));
    for name in names {
        let from = source.join(&name);
        let to = target.join(&name);
        let metadata = fs::metadata(&from).map_err(io_failure)?;
        if metadata.is_dir() {
            placement.create_directory(&to).map_err(io_failure)?;
            migrate(placement, &from, &to, trust || is_shard(&name))?;
        } else {
            let existing = if trust { Existing::Trust } else { Existing::Compare };
            placement
                .finalize(Named { path: &from, shown: &from }, Named { path: &to, shown: &to }, existing)?;
        }
    }
    Ok(())
}

fn is_shard(name: &OsStr) -> bool {
    let bytes = name.as_encoded_bytes();
    bytes.len() == 2 && bytes.iter().all(u8::is_ascii_hexdigit)
}

fn io_failure(error: io::Error) -> Error {
    Error::failed(errno_text(&error))
}

fn copy_priority(name: &[u8]) -> u8 {
    if !name.starts_with(b"pack") {
        return 0;
    }
    if name.ends_with(b".keep") {
        1
    } else if name.ends_with(b".pack") {
        2
    } else if name.ends_with(b".rev") {
        3
    } else if name.ends_with(b".idx") {
        4
    } else {
        5
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::lockfile::{Lock, LockOptions};
    use crate::loose::Writer;
    use crate::object::ObjectKind;
    use crate::odb::Notice;
    use crate::odb::tests::Fixture;
    use crate::oid::HashKind;

    fn writer<'a>(fixture: &Fixture, odb: &'a Odb) -> Writer<'a> {
        Writer::open(odb, &fixture.repository.config, &fixture.environment).unwrap()
    }

    fn loose_path(fixture: &Fixture, oid: Oid) -> PathBuf {
        let hex = oid.to_string();
        fixture.objects().join(&hex[..2]).join(&hex[2..])
    }

    fn temporary_directories(fixture: &Fixture) -> Vec<OsString> {
        fs::read_dir(fixture.objects())
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
            .filter(|name| name.as_encoded_bytes().starts_with(b"tmp_objdir-"))
            .collect()
    }

    fn unexpected() -> Error {
        Error::fatal("unexpected failure")
    }

    fn notice_mentions(notices: &[Notice], needle: &[u8]) -> bool {
        notices.iter().any(|notice| match notice {
            Notice::Error(text) => text.windows(needle.len()).any(|window| window == needle),
            _ => false,
        })
    }

    fn notice_ends_with(notices: &[Notice], ending: &[u8]) -> bool {
        notices.iter().any(|notice| matches!(notice, Notice::Error(text) if text.ends_with(ending)))
    }

    #[test]
    fn objects_written_in_a_transaction_are_visible_but_published_only_on_commit() {
        let fixture = Fixture::new("transaction-publish", HashKind::Sha1);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        writer.begin_transaction().unwrap();
        let oid = writer.write(ObjectKind::Blob, b"pending", unexpected).unwrap();
        assert!(odb.exists(&oid).unwrap());
        assert_eq!(odb.read(&oid).unwrap().unwrap().data, b"pending");
        assert!(!loose_path(&fixture, oid).exists());
        assert_eq!(temporary_directories(&fixture).len(), 1);

        writer.commit_transaction().unwrap();
        assert!(odb.exists(&oid).unwrap());
        assert!(loose_path(&fixture, oid).exists());
        assert!(temporary_directories(&fixture).is_empty());
        assert_eq!(odb.read(&oid).unwrap().unwrap().data, b"pending");
    }

    #[test]
    fn a_transaction_dropped_before_commit_publishes_nothing() {
        let fixture = Fixture::new("transaction-abandon", HashKind::Sha1);
        let oid;
        {
            let odb = fixture.odb();
            let writer = writer(&fixture, &odb);
            writer.begin_transaction().unwrap();
            oid = writer.write(ObjectKind::Blob, b"abandoned", unexpected).unwrap();
            assert!(odb.exists(&oid).unwrap());
        }
        assert!(!loose_path(&fixture, oid).exists());
        assert!(temporary_directories(&fixture).is_empty());
    }

    #[test]
    fn a_transaction_that_cannot_be_created_reports_the_object_directory() {
        let fixture = Fixture::new("transaction-unwritable", HashKind::Sha1);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        let objects = fixture.objects();
        fs::set_permissions(&objects, fs::Permissions::from_mode(0o555)).unwrap();
        let probe = objects.join("probe");
        if fs::create_dir(&probe).is_ok() {
            let _ = fs::remove_dir(&probe);
            fs::set_permissions(&objects, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        odb.notices().take();
        let error = writer.begin_transaction().unwrap_err();
        fs::set_permissions(&objects, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(error, Error::fatal("failed to start object transaction"));
        let expected = b"unable to create temporary object directory in .git/objects: Permission denied".to_vec();
        assert_eq!(odb.notices().take().last(), Some(&Notice::Error(expected)));
    }

    #[test]
    fn a_second_transaction_is_refused_while_one_is_pending() {
        let fixture = Fixture::new("transaction-pending", HashKind::Sha1);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        writer.begin_transaction().unwrap();
        odb.notices().take();
        let error = writer.begin_transaction().unwrap_err();
        assert_eq!(error, Error::fatal("failed to start object transaction"));
        let expected = b"object database transaction already pending".to_vec();
        assert_eq!(odb.notices().take().last(), Some(&Notice::Error(expected)));
        writer.commit_transaction().unwrap();
        assert!(temporary_directories(&fixture).is_empty());
    }

    #[test]
    fn commit_records_the_other_ids_of_objects_written_in_the_transaction() {
        let mut fixture = Fixture::new("transaction-compat", HashKind::Sha1);
        fixture.repository.format.compat = Some(HashKind::Sha256);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        writer.begin_transaction().unwrap();
        let oid = writer.write(ObjectKind::Blob, b"dual hash", unexpected).unwrap();
        let compat = crate::object::hash_object(HashKind::Sha256, ObjectKind::Blob, b"dual hash").unwrap();
        assert_eq!(odb.translate(&oid, HashKind::Sha256), Some(compat));
        let map = fs::read_to_string(fixture.objects().join("loose-object-idx")).unwrap_or_default();
        assert!(!map.contains(&format!("{oid} {compat}")));
        writer.commit_transaction().unwrap();
        assert_eq!(odb.translate(&oid, HashKind::Sha256), Some(compat));
        assert_eq!(odb.translate(&compat, HashKind::Sha1), Some(oid));
        let map = fs::read_to_string(fixture.objects().join("loose-object-idx")).unwrap();
        assert!(map.contains(&format!("{oid} {compat}")));
    }

    #[test]
    fn a_tree_written_in_a_transaction_names_a_pair_written_in_it() {
        let mut fixture = Fixture::new("transaction-compat-tree", HashKind::Sha1);
        fixture.repository.format.compat = Some(HashKind::Sha256);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        writer.begin_transaction().unwrap();
        let blob = writer.write(ObjectKind::Blob, b"leaf", unexpected).unwrap();
        let mut tree = b"100644 leaf\0".to_vec();
        tree.extend_from_slice(blob.as_raw());
        let subtree = writer.write(ObjectKind::Tree, &tree, unexpected).unwrap();
        let compat_subtree = odb.translate(&subtree, HashKind::Sha256).unwrap();
        let mut nested = b"40000 sub\0".to_vec();
        nested.extend_from_slice(subtree.as_raw());
        let root = writer.write(ObjectKind::Tree, &nested, unexpected).unwrap();
        let mut compat_nested = b"40000 sub\0".to_vec();
        compat_nested.extend_from_slice(compat_subtree.as_raw());
        let compat_root = crate::object::hash_object(HashKind::Sha256, ObjectKind::Tree, &compat_nested).unwrap();
        assert_eq!(odb.translate(&root, HashKind::Sha256), Some(compat_root));
        writer.commit_transaction().unwrap();
        assert_eq!(odb.translate(&subtree, HashKind::Sha256), Some(compat_subtree));
    }

    #[test]
    fn aborting_a_transaction_drops_the_other_ids_it_staged() {
        let mut fixture = Fixture::new("transaction-compat-abort", HashKind::Sha1);
        fixture.repository.format.compat = Some(HashKind::Sha256);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        writer.begin_transaction().unwrap();
        let oid = writer.write(ObjectKind::Blob, b"dropped map", unexpected).unwrap();
        let compat = crate::object::hash_object(HashKind::Sha256, ObjectKind::Blob, b"dropped map").unwrap();
        assert_eq!(odb.translate(&oid, HashKind::Sha256), Some(compat));
        writer.abort_transaction();
        assert_eq!(odb.translate(&oid, HashKind::Sha256), None);
        assert_eq!(odb.translate(&compat, HashKind::Sha1), None);
    }

    #[test]
    fn a_commit_that_cannot_record_the_other_id_publishes_the_native_object_until_it_is_rewritten() {
        let mut fixture = Fixture::new("transaction-map-locked", HashKind::Sha1);
        fixture.repository.format.compat = Some(HashKind::Sha256);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        let map = fixture.objects().join("loose-object-idx");
        let held = Lock::acquire(&map, LockOptions::default()).unwrap();
        writer.begin_transaction().unwrap();
        let oid = writer.write(ObjectKind::Blob, b"unmapped", unexpected).unwrap();
        let compat = crate::object::hash_object(HashKind::Sha256, ObjectKind::Blob, b"unmapped").unwrap();
        odb.notices().take();
        let error = writer.commit_transaction().unwrap_err();
        assert_eq!(error, Error::fatal("failed to commit object transaction"));
        let notices = odb.notices().take();
        assert!(notice_mentions(&notices, b"loose-object-idx.lock"));
        assert!(notice_ends_with(&notices, b"unable to migrate temporary objects"));
        assert!(loose_path(&fixture, oid).exists());
        assert!(!map.exists());
        assert_eq!(odb.translate(&oid, HashKind::Sha256), None);
        assert!(temporary_directories(&fixture).is_empty());

        drop(held);
        let rewritten = writer.write(ObjectKind::Blob, b"unmapped", unexpected).unwrap();
        assert_eq!(rewritten, oid);
        assert_eq!(odb.translate(&oid, HashKind::Sha256), Some(compat));
        assert_eq!(odb.translate(&compat, HashKind::Sha1), Some(oid));
    }

    #[test]
    fn a_commit_does_not_replace_a_differing_pack_file() {
        let fixture = Fixture::new("transaction-collision", HashKind::Sha1);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        writer.begin_transaction().unwrap();
        let (directory, _) = odb.transaction_directory().unwrap();
        fs::write(directory.join("pack").join("pack-test.pack"), b"fresh").unwrap();
        let target = fixture.objects().join("pack").join("pack-test.pack");
        fs::write(&target, b"conflicting").unwrap();
        odb.notices().take();
        let error = writer.commit_transaction().unwrap_err();
        assert_eq!(error, Error::fatal("failed to commit object transaction"));
        let notices = odb.notices().take();
        assert!(notice_mentions(&notices, b"differ in contents"));
        assert!(notice_ends_with(&notices, b"unable to migrate temporary objects"));
        assert_eq!(fs::read(&target).unwrap(), b"conflicting");
        assert!(temporary_directories(&fixture).is_empty());
    }

    #[test]
    fn a_commit_trusts_an_existing_file_under_a_loose_object_shard() {
        let fixture = Fixture::new("transaction-shard-trust", HashKind::Sha1);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        writer.begin_transaction().unwrap();
        let oid = writer.write(ObjectKind::Blob, b"fresh", unexpected).unwrap();
        let target = loose_path(&fixture, oid);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"conflicting").unwrap();
        odb.notices().take();
        writer.commit_transaction().unwrap();
        assert!(odb.notices().take().is_empty());
        assert_eq!(fs::read(&target).unwrap(), b"conflicting");
        assert!(temporary_directories(&fixture).is_empty());
    }

    #[test]
    fn a_write_that_cannot_create_its_temporary_file_publishes_nothing() {
        let fixture = Fixture::new("transaction-write-fails", HashKind::Sha1);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        let data = b"cannot be written";
        let oid = crate::object::hash_object(HashKind::Sha1, ObjectKind::Blob, data).unwrap();
        writer.begin_transaction().unwrap();
        let (directory, _) = odb.transaction_directory().unwrap();
        fs::write(directory.join(&oid.to_string()[..2]), b"not a directory").unwrap();
        odb.notices().take();
        let error = writer.write(ObjectKind::Blob, data, unexpected).unwrap_err();
        assert_eq!(error, Error::fatal("unexpected failure"));
        assert!(notice_mentions(&odb.notices().take(), b"unable to create temporary file"));
        writer.abort_transaction();
        assert!(temporary_directories(&fixture).is_empty());
        assert!(!loose_path(&fixture, oid).exists());
    }
}
