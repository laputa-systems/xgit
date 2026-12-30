//! Object storage for fast-import: the in-memory object table, the pack being built,
//! loose packing of small packs, marks files and pack edges.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::time::Duration;

use crate::config::Config;
use crate::error::{errno_text, message};
use crate::lockfile::{Lock, LockOptions};
use crate::object::{self, ObjectKind};
use crate::oid::Oid;
use crate::pack::{self, HashFile, Trailer};
use crate::packidx::{Contents, IndexOptions, Packed, Version};
use crate::permissions::Sharing;
use crate::{Error, Result, loose, tempfile, zlib};

use super::options::read_marks_file;
use super::{Engine, MAX_PACK_ID};

#[derive(Clone, Debug)]
pub(crate) struct ObjectRecord {
    pub(crate) kind: ObjectKind,
    pub(crate) data: Option<Vec<u8>>,
    pub(crate) pack_id: u32,
    pub(crate) depth: u32,
    pub(crate) offset: u64,
}

/// The last object a delta chain can be based on, as upstream `struct last_object`.
#[derive(Clone, Debug, Default)]
pub(crate) struct LastObject {
    pub(crate) data: Vec<u8>,
    pub(crate) offset: u64,
    pub(crate) depth: u32,
}

impl LastObject {
    pub(crate) fn clear(&mut self) {
        self.data.clear();
        self.offset = 0;
        self.depth = 0;
    }
}

fn delta_header(size: u64) -> Vec<u8> {
    let mut header = Vec::new();
    let mut byte = 6u8 << 4 | (size & 15) as u8;
    let mut rest = size >> 4;
    while rest > 0 {
        header.push(byte | 0x80);
        byte = (rest & 0x7f) as u8;
        rest >>= 7;
    }
    header.push(byte);
    header
}

fn delta_offset(mut ofs: u64) -> Vec<u8> {
    let mut out = vec![(ofs & 127) as u8];
    loop {
        ofs >>= 7;
        if ofs == 0 {
            break;
        }
        ofs -= 1;
        out.push((0x80 | (ofs & 127)) as u8);
    }
    out.reverse();
    out
}

#[derive(Clone, Debug)]
pub(crate) struct PackEntry {
    pub(crate) oid: Oid,
    pub(crate) offset: u64,
    pub(crate) crc32: u32,
    pub(crate) bytes: Vec<u8>,
}

pub(crate) struct PackBuilder {
    pub(crate) entries: Vec<PackEntry>,
    pub(crate) size: u64,
}

impl PackBuilder {
    pub(crate) fn new() -> Self {
        Self { entries: Vec::new(), size: 12 }
    }

    pub(crate) fn reset(&mut self) {
        self.entries.clear();
        self.size = 12;
    }
}

pub(crate) fn pack_compression_level(config: &Config) -> Result<i32> {
    let mut level = -1_i32;
    let mut pack_seen = false;
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"core.compression" => {
                let value = entry.integer()?;
                let value = if value == -1 { -1 } else { value };
                if !(-1..=9).contains(&value) {
                    return Err(Error::fatal(format!("bad zlib compression level {value}")));
                }
                if !pack_seen {
                    level = value as i32;
                }
            }
            b"pack.compression" => {
                let value = entry.integer()?;
                if !(-1..=9).contains(&value) {
                    return Err(Error::fatal(format!("bad pack compression level {value}")));
                }
                level = value as i32;
                pack_seen = true;
            }
            _ => {}
        }
    }
    Ok(level)
}

fn compress(data: &[u8], level: i32) -> Result<Vec<u8>> {
    let mut writer = zlib::Writer::new(Vec::new(), level);
    writer.write_all(data).map_err(|error| Error::fatal(format!("deflate failed: {error}")))?;
    writer.finish().map_err(|error| Error::fatal(format!("deflate failed: {error}")))
}

fn kind_index(kind: ObjectKind) -> usize {
    match kind {
        ObjectKind::Commit => 0,
        ObjectKind::Tree => 1,
        ObjectKind::Blob => 2,
        ObjectKind::Tag => 3,
    }
}

impl Engine<'_> {
    pub(super) fn insert_mark(&mut self, mark: u64, oid: Oid) {
        if self.marks.insert(mark, oid).is_none() {
            self.marks_set_count += 1;
        }
    }

    pub(super) fn find_mark(&self, mark: u64) -> Result<Oid> {
        self.marks
            .get(&mark)
            .copied()
            .ok_or_else(|| Error::fatal(format!("mark :{mark} not declared")))
    }

    pub(super) fn read_object_any(&self, oid: &Oid) -> Result<Option<(ObjectKind, Vec<u8>)>> {
        if let Some(record) = self.objects.get(oid)
            && let Some(data) = &record.data
        {
            return Ok(Some((record.kind, data.clone())));
        }
        match self.odb.read(oid)? {
            Some(object) => Ok(Some((object.kind, object.data))),
            None => Ok(None),
        }
    }

    pub(super) fn object_kind(&self, oid: &Oid) -> Result<Option<ObjectKind>> {
        if let Some(record) = self.objects.get(oid) {
            return Ok(Some(record.kind));
        }
        Ok(self.odb.info(oid)?.map(|info| info.kind))
    }

    pub(super) fn read_peeled_commit(&self, oid: &Oid) -> Result<Option<(Oid, Vec<u8>)>> {
        let mut current = *oid;
        for _ in 0..64 {
            let Some((kind, data)) = self.read_object_any(&current)? else { return Ok(None) };
            if kind == ObjectKind::Commit {
                return Ok(Some((current, data)));
            }
            let key: &[u8] = match kind {
                ObjectKind::Tag => b"object ",
                _ => return Ok(None),
            };
            let Some(hex) = data.strip_prefix(key).and_then(|rest| rest.get(..self.hash.hex_len())) else {
                return Ok(None);
            };
            let Some(next) = Oid::from_hex(self.hash, hex) else { return Ok(None) };
            current = next;
        }
        Ok(None)
    }

    pub(super) fn store_object(&mut self, kind: ObjectKind, data: &[u8], mark: u64) -> Result<(Oid, bool)> {
        self.store_object_with_last(kind, data, mark, None)
    }

    pub(super) fn store_object_with_last(
        &mut self,
        kind: ObjectKind,
        data: &[u8],
        mark: u64,
        last: Option<&mut LastObject>,
    ) -> Result<(Oid, bool)> {
        let oid = object::hash_object(self.hash, kind, data)?;
        if mark != 0 {
            self.insert_mark(mark, oid);
        }
        if self.objects.contains_key(&oid) {
            self.duplicate_count[kind_index(kind)] += 1;
            return Ok((oid, true));
        }
        if self.odb.packed(&oid)? {
            self.objects.insert(
                oid,
                ObjectRecord { kind, data: None, pack_id: MAX_PACK_ID, depth: 0, offset: 0 },
            );
            self.duplicate_count[kind_index(kind)] += 1;
            return Ok((oid, true));
        }
        let raw_len = self.hash.raw_len();
        let mut delta = None;
        if let Some(base) = last.as_deref() {
            if !base.data.is_empty() && u64::from(base.depth) < self.options.max_depth && data.len() > raw_len {
                self.delta_attempts[kind_index(kind)] += 1;
                delta = crate::delta::encode_delta(&base.data, data, data.len() - raw_len);
            }
        }
        let level = pack_compression_level(&self.repository.config)?;
        let mut compressed = compress(delta.as_deref().unwrap_or(data), level)?;
        let threshold = (raw_len * 3) as u64;
        let next = self.pack.size.saturating_add(threshold).saturating_add(compressed.len() as u64);
        if self.options.max_packsize != 0
            && (next > self.options.max_packsize || next < self.pack.size)
        {
            let had_delta = delta.is_some();
            delta = None;
            self.end_packfile()?;
            if had_delta {
                compressed = compress(data, level)?;
            }
        }
        let offset = self.pack.size;
        let mut bytes = Vec::new();
        let depth = if let Some(delta) = delta.as_deref() {
            let base = last.as_deref().ok_or_else(|| Error::fatal("delta without base object"))?;
            self.delta_count[kind_index(kind)] += 1;
            bytes.extend_from_slice(&delta_header(delta.len() as u64));
            bytes.extend_from_slice(&delta_offset(offset - base.offset));
            base.depth + 1
        } else {
            bytes.extend_from_slice(&pack::object_header(kind, data.len() as u64));
            0
        };
        bytes.extend_from_slice(&compressed);
        let crc32 = pack::crc32(0, &bytes);
        self.pack.size += bytes.len() as u64;
        self.pack.entries.push(PackEntry { oid, offset, crc32, bytes });
        self.objects.insert(
            oid,
            ObjectRecord {
                kind,
                data: Some(data.to_vec()),
                pack_id: self.pack_id,
                depth,
                offset,
            },
        );
        self.object_count_by_type[kind_index(kind)] += 1;
        if let Some(base) = last {
            base.data.clear();
            base.data.extend_from_slice(data);
            base.offset = offset;
            base.depth = depth;
        }
        Ok((oid, false))
    }

    fn invalidate_pack_id(&mut self, id: u32) {
        for record in self.objects.values_mut() {
            if record.pack_id == id {
                record.pack_id = MAX_PACK_ID;
            }
        }
        for branch in self.branches.values_mut() {
            if branch.pack_id == id {
                branch.pack_id = MAX_PACK_ID;
            }
        }
        for tag in self.tags.iter_mut() {
            if tag.pack_id == id {
                tag.pack_id = MAX_PACK_ID;
            }
        }
    }

    pub(super) fn end_packfile(&mut self) -> Result<()> {
        self.last_blob.clear();
        let entries = std::mem::take(&mut self.pack.entries);
        self.pack.reset();
        if entries.is_empty() {
            return Ok(());
        }
        if entries.len() as i64 <= self.options.unpack_limit {
            let writer = loose::Writer::open(self.odb, &self.repository.config, self.environment)?;
            for entry in &entries {
                let Some(record) = self.objects.get(&entry.oid) else {
                    return Err(Error::fatal("internal consistency error writing loose object"));
                };
                let data = record.data.clone().unwrap_or_default();
                writer.write(record.kind, &data, || Error::fatal("cannot write loose object"))?;
            }
            let pack_id = self.pack_id;
            self.invalidate_pack_id(pack_id);
            return Ok(());
        }
        self.write_pack(entries)?;
        self.pack_id += 1;
        Ok(())
    }

    fn write_pack(&mut self, entries: Vec<PackEntry>) -> Result<()> {
        let (objects_path, objects_display) = {
            let (path, display) = self.odb.directory();
            (path.to_owned(), display.to_owned())
        };
        let pack_dir = objects_path.join("pack");
        fs::create_dir_all(&pack_dir)
            .map_err(|error| Error::io("cannot create directory", &pack_dir, &error))?;
        let mut header = Vec::with_capacity(12);
        header.extend_from_slice(b"PACK");
        header.extend_from_slice(&2_u32.to_be_bytes());
        header.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        let mut hasher = self.hash.hasher();
        hasher.update(&header);
        for entry in &entries {
            hasher.update(&entry.bytes);
        }
        let checksum = hasher.finish().map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;

        let pack_prefix = [pack_dir.join("tmp_pack_").as_os_str().as_bytes(), b""].concat();
        let (pack_tmp, mut pack_file) = tempfile::create(&pack_prefix)
            .map_err(|error| Error::fatal(message([&"unable to create temporary file: " as _, &errno_text(&error) as _])))?;
        let pack_tmp = PathBuf::from(OsStr::from_bytes(&pack_tmp));
        pack_file.write_all(&header).map_err(|error| Error::io("unable to write pack", &pack_tmp, &error))?;
        for entry in &entries {
            pack_file
                .write_all(&entry.bytes)
                .map_err(|error| Error::io("unable to write pack", &pack_tmp, &error))?;
        }
        pack_file
            .write_all(checksum.as_raw())
            .map_err(|error| Error::io("unable to write pack", &pack_tmp, &error))?;
        drop(pack_file);

        let packed: Vec<Packed> = entries
            .iter()
            .map(|entry| Packed { oid: entry.oid, offset: entry.offset, crc32: entry.crc32 })
            .collect();
        let contents = Contents::new(packed, checksum)?;
        let idx_prefix = [pack_dir.join("tmp_idx_").as_os_str().as_bytes(), b""].concat();
        let (idx_tmp, idx_file) = tempfile::create(&idx_prefix)
            .map_err(|error| Error::fatal(message([&"unable to create temporary file: " as _, &errno_text(&error) as _])))?;
        let idx_tmp = PathBuf::from(OsStr::from_bytes(&idx_tmp));
        let options = IndexOptions {
            version: if self.options.pack_index_version == 1 { Version::One } else { Version::Two },
            ..IndexOptions::default()
        };
        let mut index = HashFile::write(idx_file, &idx_tmp, self.hash);
        contents.write_index(&mut index, &options)?;
        index.finish(Trailer::Append)?;

        let name = format!("pack-{checksum}");
        let final_pack = pack_dir.join(format!("{name}.pack"));
        let final_idx = pack_dir.join(format!("{name}.idx"));
        let keep = pack_dir.join(format!("{name}.keep"));
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&keep)
                .map_err(|error| Error::io("cannot create keep file", &keep, &error))?;
            file.write_all(b"fast-import")
                .map_err(|error| Error::io("failed to write keep file", &keep, &error))?;
        }
        self.keep_files.push(keep);
        fs::rename(&pack_tmp, &final_pack)
            .map_err(|error| Error::io("cannot store pack file", &final_pack, &error))?;
        fs::rename(&idx_tmp, &final_idx)
            .map_err(|error| Error::io("cannot store index file", &final_idx, &error))?;
        self.odb.look_for_new_packs()?;

        if let Some(file) = self.options.pack_edges.as_mut() {
            let display = objects_display.join("pack").join(format!("{name}.pack"));
            file.write_all(display.as_os_str().as_bytes())
                .and_then(|()| file.write_all(b":"))
                .map_err(|error| Error::io("cannot write pack edges", &display, &error))?;
            for branch in self.branches.values() {
                if branch.pack_id == self.pack_id
                    && let Some(oid) = branch.oid
                {
                    write!(file, " {oid}").map_err(|error| Error::io("cannot write pack edges", &display, &error))?;
                }
            }
            for tag in &self.tags {
                if tag.pack_id == self.pack_id {
                    write!(file, " {}", tag.oid).map_err(|error| Error::io("cannot write pack edges", &display, &error))?;
                }
            }
            file.write_all(b"\n").and_then(|()| file.flush())
                .map_err(|error| Error::io("cannot write pack edges", &display, &error))?;
        }
        Ok(())
    }

    pub(super) fn unkeep_all_packs(&mut self) {
        for path in self.keep_files.drain(..) {
            let _ = fs::remove_file(path);
        }
    }

    pub(super) fn read_marks_requested(&mut self) -> Result<()> {
        let files: Vec<(PathBuf, bool)> = if !self.options.command_import_marks.is_empty() {
            std::mem::take(&mut self.options.command_import_marks)
        } else if let Some(entry) = self.options.stream_import_marks.take() {
            vec![entry]
        } else {
            return Ok(());
        };
        for (path, ignore_missing) in files {
            let Some(entries) = read_marks_file(&path, ignore_missing)? else { continue };
            for (mark, oid) in entries {
                if !self.objects.contains_key(&oid) {
                    let Some(kind) = self.odb.info(&oid)?.map(|info| info.kind) else {
                        return Err(Error::fatal(format!("object not found: {oid}")));
                    };
                    self.objects.insert(
                        oid,
                        ObjectRecord { kind, data: None, pack_id: MAX_PACK_ID, depth: 0, offset: 0 },
                    );
                }
                self.insert_mark(mark, oid);
            }
        }
        self.options.import_marks_done = true;
        Ok(())
    }

    pub(super) fn dump_marks(&mut self) -> Result<()> {
        let Some(path) = self.options.export_marks_file.clone() else { return Ok(()) };
        if self.options.import_marks_specified && !self.options.import_marks_done {
            return Ok(());
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(error) = fs::create_dir_all(parent)
        {
            self.report_error(&message([
                &"unable to create leading directories of " as _,
                &path.as_path() as _,
                &": " as _,
                &errno_text(&error) as _,
            ]))?;
            return Ok(());
        }
        let mut lock = match Lock::try_acquire(
            &path,
            LockOptions {
                timeout: Some(Duration::ZERO),
                sharing: Sharing::Umask,
                ..LockOptions::default()
            },
        ) {
            Ok(lock) => lock,
            Err(error) => {
                self.report_error(&message([
                    &"unable to write marks file " as _,
                    &path.as_path() as _,
                    &": " as _,
                    &errno_text(&error) as _,
                ]))?;
                return Ok(());
            }
        };
        for (mark, oid) in &self.marks {
            writeln!(lock, ":{mark} {oid}").map_err(|error| Error::io("unable to write marks file", &path, &error))?;
        }
        if let Err(error) = lock.commit() {
            self.report_error(&message([
                &"unable to write file " as _,
                &path.as_path() as _,
                &": " as _,
                &errno_text(&error) as _,
            ]))?;
        }
        Ok(())
    }
}

