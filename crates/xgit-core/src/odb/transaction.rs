//! Publishing new loose objects all at once: they are written below an `tmp_objdir-transaction-*`
//! directory inside the object database and only moved into place when the transaction commits.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use crate::compat_object::Publishing;
use crate::durability::{self, Component, Durability};
use crate::error::{errno_text, message};
use crate::interrupt::{create_temporary, create_temporary_directory, finish_temporary, finish_temporary_directory};
use crate::loose::{Existing, Named, Placement};
use crate::object::ObjectKind;
use crate::oid::{HashKind, Hasher, Oid};
use crate::pack::{self, HashFile, Trailer};
use crate::packidx::{Contents, IndexOptions, Packed};
use crate::tempfile::random_suffix;
use crate::zlib;
use crate::{Error, Result};

use super::Odb;
use super::stores::Store;

const ATTEMPTS: usize = 16384;

pub(super) struct Transaction {
    path: PathBuf,
    shown: PathBuf,
    placement: Placement,
    mappings: BTreeMap<Oid, (Oid, Publishing)>,
    /// Packs that index-pack wrote into the quarantine under these names.
    pack_names: Vec<Vec<u8>>,
    store: Store,
    pack: Option<PackFile>,
}

struct PackFile {
    temp: PathBuf,
    file: fs::File,
    offset: u64,
    entries: Vec<Packed>,
}

#[derive(Clone, Copy)]
struct StreamMark {
    offset: u64,
    entries: usize,
}

struct CheckedWriter<'a> {
    file: &'a mut fs::File,
    crc: u32,
    len: u64,
}

impl io::Write for CheckedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.crc = pack::crc32(self.crc, &bytes[..written]);
        self.len += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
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
                    return Ok(Self {
                        path,
                        shown,
                        placement,
                        mappings: BTreeMap::new(),
                        pack_names: Vec::new(),
                        store,
                        pack: None,
                    });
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
        let Some(mut transaction) = self.transaction.borrow_mut().take() else { return Ok(()) };
        let placed = self
            .flush_batched_fsync(durability)
            .and_then(|()| transaction.flush_pack(self.hash))
            .and_then(|()| self.sync_pack_files(&transaction, durability))
            .and_then(|()| self.write_pack_lockfiles(&transaction))
            .and_then(|()| self.place_transaction(&transaction));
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

    fn sync_pack_files(&self, transaction: &Transaction, durability: Durability) -> Result<()> {
        let directory = transaction.path.join("pack");
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(Error::io("unable to read", &directory, &error)),
        };
        let mut files = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| Error::io("unable to read", &directory, &error))?;
            let path = entry.path();
            if entry.file_name().as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let extension = path.extension().map(OsStr::as_bytes);
            if matches!(extension, Some(b"pack" | b"idx" | b"rev")) {
                files.push(path);
            }
        }
        files.sort_by_key(|path| path.extension().map(OsStr::as_bytes) != Some(b"pack"));
        for path in files {
            let component = if path.extension().map(OsStr::as_bytes) == Some(b"pack") {
                Component::Pack
            } else {
                Component::PackMetadata
            };
            let file = fs::File::open(&path).map_err(|error| Error::io("could not open", &path, &error))?;
            durability.sync(component, &file).map_err(|error| Error::io("fsync error on", &path, &error))?;
        }
        Ok(())
    }

    /// Streams a blob into the transaction's packfile, as upstream `index_fd` does above
    /// `core.bigFileThreshold`. Returns the object ids, the mark to roll back to, and whether
    /// the object was already in this packfile.
    pub(crate) fn stream_object(
        &self,
        kind: ObjectKind,
        source: &mut fs::File,
        size: u64,
        level: i32,
        size_limit: u64,
        compat: Option<HashKind>,
    ) -> Result<(Oid, Option<Oid>)> {
        let (oid, compat_oid, mark, duplicate) = {
            let mut slot = self.transaction.borrow_mut();
            let Some(transaction) = slot.as_mut() else {
                return Err(Error::fatal("object database transaction not started"));
            };
            transaction.write_stream(self.hash, kind, source, size, level, size_limit, compat)?
        };
        if duplicate {
            return Ok((oid, compat_oid));
        }
        if self.exists(&oid)? {
            let mut slot = self.transaction.borrow_mut();
            if let Some(transaction) = slot.as_mut() {
                transaction.rollback_stream(mark)?;
            }
        }
        Ok((oid, compat_oid))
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

    fn write_pack_lockfiles(&self, transaction: &Transaction) -> Result<()> {
        if transaction.pack_names.is_empty() {
            return Ok(());
        }
        let (objects, _) = self.directory();
        let directory = objects.join("pack");
        fs::create_dir_all(&directory).map_err(|error| Error::io("unable to create", &directory, &error))?;
        let mut host = crate::system::hostname();
        if host.is_empty() {
            host = b"localhost".to_vec();
        }
        let mut contents = format!("receive-pack {} on ", std::process::id()).into_bytes();
        contents.extend_from_slice(&host);
        contents.push(b'\n');
        for name in &transaction.pack_names {
            self.write_pack_lockfile(&directory, name, &contents)?;
        }
        Ok(())
    }

    fn write_pack_lockfile(&self, directory: &Path, name: &[u8], contents: &[u8]) -> Result<()> {
        let file_name = [&b"pack-"[..], name, b".keep"].concat();
        let path = directory.join(OsString::from_vec(file_name));
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create_new(true).mode(0o600);
        let mut file = create_temporary(&path, || options.open(&path))
            .map_err(|error| Error::io("unable to create", &path, &error))?;
        let written = file
            .write_all(contents)
            .map_err(|error| Error::io("unable to write", &path, &error));
        drop(file);
        if let Err(error) = written {
            let _ = finish_temporary(&path, || fs::remove_file(&path));
            return Err(error);
        }
        self.pack_lockfiles.borrow_mut().push(path);
        Ok(())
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

    /// Records a pack index-pack wrote into the transaction so its migration is protected by a
    /// `.keep` lockfile.
    pub(crate) fn note_transaction_pack(&self, name: &[u8]) {
        if let Some(transaction) = self.transaction.borrow_mut().as_mut() {
            transaction.pack_names.push(name.to_vec());
        }
    }

    /// Deletes the `.keep` lockfiles written when a transaction committed its packs.
    pub(crate) fn finalize_transaction(&self) {
        let lockfiles: Vec<PathBuf> = std::mem::take(&mut *self.pack_lockfiles.borrow_mut());
        for path in lockfiles {
            let removed = finish_temporary(&path, || match fs::remove_file(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                removed => removed,
            });
            if let Err(error) = removed {
                self.notices().warning(message([
                    &"failed to unlink '" as _,
                    &path.as_path() as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ]));
            }
        }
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

impl Transaction {
    fn create_pack(&self) -> Result<PackFile> {
        let directory = self.path.join("pack");
        let (temp, mut file) = create_temp_file(&directory, "pack")?;
        let mut header = [0u8; 12];
        header[..4].copy_from_slice(b"PACK");
        header[4..8].copy_from_slice(&2u32.to_be_bytes());
        header[8..12].copy_from_slice(&1u32.to_be_bytes());
        if let Err(error) = file.write_all(&header) {
            drop(file);
            let _ = finish_temporary(&temp, || fs::remove_file(&temp));
            return Err(Error::io("unable to write", &temp, &error));
        }
        Ok(PackFile { temp, file, offset: 12, entries: Vec::new() })
    }

    fn write_stream(
        &mut self,
        hash: HashKind,
        kind: ObjectKind,
        source: &mut fs::File,
        size: u64,
        level: i32,
        size_limit: u64,
        compat: Option<HashKind>,
    ) -> Result<(Oid, Option<Oid>, StreamMark, bool)> {
        if let Some(pack) = &self.pack
            && !pack.entries.is_empty()
            && size_limit != 0
            && size_limit < pack.offset.saturating_add(size)
        {
            self.flush_pack(hash)?;
        }
        if self.pack.is_none() {
            self.pack = Some(self.create_pack()?);
        }
        let Some(pack) = self.pack.as_mut() else {
            return Err(Error::fatal("unable to create transaction packfile"));
        };
        let mark = StreamMark { offset: pack.offset, entries: pack.entries.len() };
        let temp = pack.temp.clone();
        pack.file
            .seek(SeekFrom::Start(mark.offset))
            .map_err(|error| Error::io("unable to seek in", &temp, &error))?;

        let header = format!("{} {}\0", kind.name(), size);
        let mut hasher = hash.hasher();
        hasher.update(header.as_bytes());
        let mut compat_hasher = compat.map(|other| {
            let mut hasher = other.hasher();
            hasher.update(header.as_bytes());
            hasher
        });
        let entry_header = pack::object_header(kind, size);
        let mut checked = CheckedWriter { file: &mut pack.file, crc: 0, len: 0 };
        checked
            .write_all(&entry_header)
            .map_err(|error| Error::io("unable to write", &temp, &error))?;
        let mut deflater = zlib::Writer::new(checked, level);
        let mut buffer = [0u8; 16 * 1024];
        let mut bytes_read = 0u64;
        loop {
            let read = source
                .read(&mut buffer)
                .map_err(|error| Error::io("unable to read", &temp, &error))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            if let Some(compat_hasher) = compat_hasher.as_mut() {
                compat_hasher.update(&buffer[..read]);
            }
            deflater
                .write_all(&buffer[..read])
                .map_err(|error| Error::io("unable to write", &temp, &error))?;
            bytes_read += read as u64;
        }
        if bytes_read != size {
            return Err(Error::fatal(format!(
                "read {bytes_read} bytes of object data, but expected {size}"
            )));
        }
        let checked = deflater
            .finish()
            .map_err(|error| Error::io("unable to write", &temp, &error))?;
        let crc = checked.crc;
        let entry_len = checked.len;
        let oid = finish_hash(hasher)?;
        let compat_oid = match compat_hasher {
            Some(hasher) => Some(finish_hash(hasher)?),
            None => None,
        };
        if pack.entries.iter().any(|entry| entry.oid == oid) {
            pack.file
                .set_len(mark.offset)
                .map_err(|error| Error::io("unable to truncate", &temp, &error))?;
            pack.file
                .seek(SeekFrom::Start(mark.offset))
                .map_err(|error| Error::io("unable to seek in", &temp, &error))?;
            pack.offset = mark.offset;
            return Ok((oid, compat_oid, mark, true));
        }
        pack.entries.push(Packed { oid, offset: mark.offset, crc32: crc });
        pack.offset = mark.offset + entry_len;
        Ok((oid, compat_oid, mark, false))
    }

    fn rollback_stream(&mut self, mark: StreamMark) -> Result<()> {
        let Some(pack) = self.pack.as_mut() else { return Ok(()) };
        let temp = pack.temp.clone();
        pack.entries.truncate(mark.entries);
        pack.file
            .set_len(mark.offset)
            .map_err(|error| Error::io("unable to truncate", &temp, &error))?;
        pack.file
            .seek(SeekFrom::Start(mark.offset))
            .map_err(|error| Error::io("unable to seek in", &temp, &error))?;
        pack.offset = mark.offset;
        Ok(())
    }

    fn flush_pack(&mut self, hash: HashKind) -> Result<()> {
        let Some(mut pack) = self.pack.take() else { return Ok(()) };
        if pack.entries.is_empty() {
            drop(pack.file);
            let _ = finish_temporary(&pack.temp, || match fs::remove_file(&pack.temp) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                removed => removed,
            });
            return Ok(());
        }
        let temp = pack.temp.clone();
        let count = u32::try_from(pack.entries.len())
            .map_err(|_| Error::fatal("too many objects for a pack"))?;
        let mut header = [0u8; 12];
        header[..4].copy_from_slice(b"PACK");
        header[4..8].copy_from_slice(&2u32.to_be_bytes());
        header[8..12].copy_from_slice(&count.to_be_bytes());
        pack.file
            .seek(SeekFrom::Start(0))
            .map_err(|error| Error::io("unable to seek in", &temp, &error))?;
        pack.file
            .write_all(&header)
            .map_err(|error| Error::io("unable to write", &temp, &error))?;
        pack.file
            .seek(SeekFrom::Start(0))
            .map_err(|error| Error::io("unable to seek in", &temp, &error))?;
        let mut hasher = hash.hasher();
        let mut remaining = pack.offset;
        let mut buffer = [0u8; 64 * 1024];
        while remaining > 0 {
            let want = remaining.min(buffer.len() as u64) as usize;
            let read = pack
                .file
                .read(&mut buffer[..want])
                .map_err(|error| Error::io("unable to read", &temp, &error))?;
            if read == 0 {
                return Err(Error::Fatal(message([
                    &"unable to checksum '" as _,
                    &temp.as_path() as _,
                    &"': unexpected end of pack" as _,
                ])));
            }
            hasher.update(&buffer[..read]);
            remaining -= read as u64;
        }
        let checksum = finish_hash(hasher)?;
        pack.file
            .seek(SeekFrom::Start(pack.offset))
            .map_err(|error| Error::io("unable to seek in", &temp, &error))?;
        pack.file
            .write_all(checksum.as_raw())
            .map_err(|error| Error::io("unable to write", &temp, &error))?;
        let PackFile { temp, file, offset: _, entries } = pack;
        drop(file);
        let directory = self.path.join("pack");
        let hex = checksum.to_string();
        let final_pack = directory.join(format!("pack-{hex}.pack"));
        self.placement.finalize(
            Named { path: &temp, shown: &temp },
            Named { path: &final_pack, shown: &final_pack },
            Existing::Trust,
        )?;
        let contents = Contents::new(entries, checksum)?;
        let (idx_temp, idx_file) = create_temp_file(&directory, "idx")?;
        let mut hashed = HashFile::write(idx_file, &idx_temp, hash);
        contents.write_index(&mut hashed, &IndexOptions::default())?;
        let (_, idx_file) = hashed.finish(Trailer::Append)?;
        drop(idx_file);
        let final_idx = directory.join(format!("pack-{hex}.idx"));
        self.placement.finalize(
            Named { path: &idx_temp, shown: &idx_temp },
            Named { path: &final_idx, shown: &final_idx },
            Existing::Trust,
        )?;
        Ok(())
    }
}

fn finish_hash(hasher: Hasher) -> Result<Oid> {
    hasher.finish().map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))
}

fn create_temp_file(directory: &Path, tag: &str) -> Result<(PathBuf, fs::File)> {
    let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
    for _ in 0..ATTEMPTS {
        let path = directory.join(format!(".tmp_{tag}_{}", random_suffix()));
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create_new(true).mode(0o600);
        match create_temporary(&path, || options.open(&path)) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = error,
            Err(error) => return Err(Error::io("unable to create", &path, &error)),
        }
    }
    Err(Error::io("unable to create temporary file in", directory, &last))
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
    fn streamed_blobs_are_written_as_one_pack_and_duplicates_are_skipped() {
        let mut fixture = Fixture::new("transaction-stream-pack", HashKind::Sha1);
        fixture.configure("[core]\n\tcompression = 0\n");
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        let content: Vec<u8> = (0..2048u32).map(|value| (value * 37 + 11) as u8).collect();
        let source = fixture.root().join("blob");
        fs::write(&source, &content).unwrap();
        writer.begin_transaction().unwrap();
        let mut file = fs::File::open(&source).unwrap();
        let oid = writer.write_blob_file(&mut file, content.len() as u64, unexpected).unwrap();
        let mut again = fs::File::open(&source).unwrap();
        assert_eq!(writer.write_blob_file(&mut again, content.len() as u64, unexpected).unwrap(), oid);
        writer.commit_transaction().unwrap();
        assert!(!loose_path(&fixture, oid).exists());
        assert!(temporary_directories(&fixture).is_empty());
        let packs: Vec<PathBuf> = fs::read_dir(fixture.objects().join("pack"))
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|extension| extension == "pack"))
            .collect();
        assert_eq!(packs.len(), 1);
        let bytes = fs::read(&packs[0]).unwrap();
        assert_eq!(u32::from_be_bytes(bytes[8..12].try_into().unwrap()), 1);
        let object = odb.read_verified(&oid).unwrap().unwrap();
        assert_eq!((object.kind, object.data), (ObjectKind::Blob, content));
    }

    #[test]
    fn a_pack_size_limit_flushes_the_transaction_pack() {
        let mut fixture = Fixture::new("transaction-stream-limit", HashKind::Sha1);
        fixture.configure("[core]\n\tcompression = 0\n[pack]\n\tpacksizelimit = 100\n");
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        let data: Vec<u8> = (0..2048u32).map(|value| (value * 37 + 11) as u8).collect();
        writer.begin_transaction().unwrap();
        for (index, byte) in [b'a', b'b'].into_iter().enumerate() {
            let mut content = data.clone();
            content[0] = byte;
            let path = fixture.root().join(format!("blob-{index}"));
            fs::write(&path, &content).unwrap();
            let mut file = fs::File::open(&path).unwrap();
            writer.write_blob_file(&mut file, content.len() as u64, unexpected).unwrap();
        }
        writer.commit_transaction().unwrap();
        let packs = fs::read_dir(fixture.objects().join("pack"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "pack"))
            .count();
        assert_eq!(packs, 2);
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

    #[test]
    fn committing_received_packs_writes_a_keep_lockfile_until_finalized() {
        let fixture = Fixture::new("transaction-pack-keep", HashKind::Sha1);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        let name = "0123456789abcdef0123456789abcdef01234567";
        writer.begin_transaction().unwrap();
        odb.note_transaction_pack(name.as_bytes());
        writer.commit_transaction().unwrap();
        let keep = fixture.objects().join("pack").join(format!("pack-{name}.keep"));
        let host = crate::system::hostname();
        let host = if host.is_empty() { &b"localhost"[..] } else { &host };
        let mut expected = format!("receive-pack {} on ", std::process::id()).into_bytes();
        expected.extend_from_slice(host);
        expected.push(b'\n');
        assert_eq!(fs::read(&keep).unwrap(), expected);
        assert!(temporary_directories(&fixture).is_empty());
        odb.finalize_transaction();
        assert!(!keep.exists());
    }

    #[test]
    fn a_failed_migration_removes_the_lockfile_it_wrote_on_finalize() {
        let fixture = Fixture::new("transaction-pack-keep-migrate-fails", HashKind::Sha1);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        let name = "0123456789abcdef0123456789abcdef01234567";
        writer.begin_transaction().unwrap();
        let (directory, _) = odb.transaction_directory().unwrap();
        fs::write(directory.join("pack").join(format!("pack-{name}.pack")), b"incoming").unwrap();
        let target = fixture.objects().join("pack").join(format!("pack-{name}.pack"));
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"other").unwrap();
        odb.note_transaction_pack(name.as_bytes());
        odb.notices().take();
        assert!(writer.commit_transaction().is_err());
        let keep = fixture.objects().join("pack").join(format!("pack-{name}.keep"));
        assert!(keep.exists(), "the lockfile is written before the pack is migrated");
        odb.finalize_transaction();
        assert!(!keep.exists(), "finalize removes a lockfile left by a failed migration");
        assert_eq!(fs::read(&target).unwrap(), b"other");
    }

    #[test]
    fn a_received_pack_keeps_an_existing_lockfile_and_does_not_migrate() {
        let fixture = Fixture::new("transaction-pack-keep-exists", HashKind::Sha1);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        let name = "0123456789abcdef0123456789abcdef01234567";
        writer.begin_transaction().unwrap();
        let (directory, _) = odb.transaction_directory().unwrap();
        fs::write(directory.join("pack").join(format!("pack-{name}.pack")), b"incoming").unwrap();
        let keep = fixture.objects().join("pack").join(format!("pack-{name}.keep"));
        fs::create_dir_all(keep.parent().unwrap()).unwrap();
        fs::write(&keep, b"baz\n").unwrap();
        odb.note_transaction_pack(name.as_bytes());
        odb.notices().take();
        let error = writer.commit_transaction().unwrap_err();
        assert_eq!(error, Error::fatal("failed to commit object transaction"));
        assert!(notice_mentions(&odb.notices().take(), b"unable to create"));
        assert_eq!(fs::read(&keep).unwrap(), b"baz\n", "the other process keeps its lockfile");
        assert!(
            !fixture.objects().join("pack").join(format!("pack-{name}.pack")).exists(),
            "the pack is not migrated when its lockfile cannot be created"
        );
        assert!(temporary_directories(&fixture).is_empty());
        odb.finalize_transaction();
        assert_eq!(fs::read(&keep).unwrap(), b"baz\n");
    }

    #[test]
    fn a_refused_lockfile_makes_finalize_remove_the_lockfiles_written_before_it() {
        let fixture = Fixture::new("transaction-pack-keep-later", HashKind::Sha1);
        let odb = fixture.odb();
        let writer = writer(&fixture, &odb);
        let first = "1111111111111111111111111111111111111111";
        let second = "2222222222222222222222222222222222222222";
        writer.begin_transaction().unwrap();
        let keep_first = fixture.objects().join("pack").join(format!("pack-{first}.keep"));
        let keep_second = fixture.objects().join("pack").join(format!("pack-{second}.keep"));
        fs::create_dir_all(keep_second.parent().unwrap()).unwrap();
        fs::write(&keep_second, b"baz\n").unwrap();
        odb.note_transaction_pack(first.as_bytes());
        odb.note_transaction_pack(second.as_bytes());
        odb.notices().take();
        assert!(writer.commit_transaction().is_err());
        assert!(keep_first.exists(), "the first lockfile is written before the second is refused");
        odb.finalize_transaction();
        assert!(!keep_first.exists());
        assert_eq!(fs::read(&keep_second).unwrap(), b"baz\n");
    }
}
