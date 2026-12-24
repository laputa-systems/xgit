//! The object database: loose objects, packs (including deltas), alternates and the
//! compatibility object-id map used when `extensions.compatObjectFormat` is set.
//!
//! Adapted from upstream Git `odb/*.c`, `object-file.c`, `packfile.c`, `loose.c` and
//! `object-file-convert.c`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufReader, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::object::{self, ObjectKind};
use crate::oid::{HashKind, Oid};
use crate::pack::tree;
use crate::packidx::PackIndex;
use crate::zlib;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    Missing,
    Corrupt,
    InvalidType,
}

/// Why an object could not be read. `messages` are the lines upstream prints with `error: `
/// before failing the command.
#[derive(Debug)]
pub struct ReadFailure {
    pub kind: FailureKind,
    pub messages: Vec<Vec<u8>>,
}

impl ReadFailure {
    pub fn missing() -> Self {
        Self { kind: FailureKind::Missing, messages: Vec::new() }
    }

    pub fn invalid_type() -> Self {
        Self { kind: FailureKind::InvalidType, messages: Vec::new() }
    }

    pub fn corrupt(messages: Vec<Vec<u8>>) -> Self {
        Self { kind: FailureKind::Corrupt, messages }
    }

    pub fn is_missing(&self) -> bool {
        self.kind == FailureKind::Missing
    }
}

#[derive(Clone, Debug)]
pub struct RawObject {
    pub oid: Oid,
    pub kind: ObjectKind,
    pub data: Vec<u8>,
    /// Bytes the object occupies in the object store (file size, or compressed pack span).
    pub disk_size: u64,
    /// Immediate delta base id in the repository's storage hash, or the null id.
    pub delta_base: Oid,
}

#[derive(Clone)]
pub enum ObjectSource {
    Loose { path: PathBuf, disk_size: u64 },
    Packed { pack: PathBuf, index: Arc<PackIndex>, offset: u64, disk_size: u64 },
}

#[derive(Clone)]
pub struct ObjectLocation {
    pub oid: Oid,
    pub source: ObjectSource,
}

#[derive(Default)]
pub struct CompatMaps {
    pub storage_to_compat: HashMap<Oid, Oid>,
    pub compat_to_storage: HashMap<Oid, Oid>,
}

impl CompatMaps {
    pub fn add(&mut self, storage: Oid, compat: Oid) {
        self.storage_to_compat.insert(storage, compat);
        self.compat_to_storage.insert(compat, storage);
    }
}

pub struct ObjectStore {
    pub hash: HashKind,
    pub compat: Option<HashKind>,
    pub primary_objects: PathBuf,
    pub env_alternates: Vec<PathBuf>,
}

impl ObjectStore {
    pub fn new(
        hash: HashKind,
        compat: Option<HashKind>,
        primary_objects: PathBuf,
        env_alternates: Vec<PathBuf>,
    ) -> Self {
        Self { hash, compat, primary_objects, env_alternates }
    }

    /// Every object directory in lookup order: the primary one, its alternates recursively,
    /// then `GIT_ALTERNATE_OBJECT_DIRECTORIES`. Re-read on each call so a concurrent writer
    /// of `objects/info/alternates` is seen by a long-running batch.
    pub fn object_dirs(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        let mut queue: std::collections::VecDeque<(PathBuf, usize)> = std::collections::VecDeque::new();
        queue.push_back((self.primary_objects.clone(), 0));
        for alternate in &self.env_alternates {
            queue.push_back((alternate.clone(), 0));
        }
        while let Some((dir, depth)) = queue.pop_front() {
            let key = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            if !visited.insert(key) {
                continue;
            }
            if depth < 5 {
                for (alternate, next) in alternates_of(&dir, depth) {
                    queue.push_back((alternate, next));
                }
            }
            out.push(dir);
        }
        out
    }

    pub fn exists(&self, oid: &Oid) -> bool {
        if oid.kind() != self.hash {
            return false;
        }
        for dir in self.object_dirs() {
            if loose_path(&dir, oid).is_file() {
                return true;
            }
            for index_path in pack_indexes(&dir) {
                let Ok(index) = PackIndex::load(&index_path, self.hash) else { continue };
                if index.lookup(oid).is_some() {
                    return true;
                }
            }
        }
        false
    }

    pub fn lookup(&self, oid: &Oid) -> Result<RawObject, ReadFailure> {
        if oid.kind() != self.hash {
            return Err(ReadFailure::missing());
        }
        for dir in self.object_dirs() {
            let path = loose_path(&dir, oid);
            if let Ok(metadata) = fs::metadata(&path)
                && metadata.is_file()
            {
                let (kind, data) = self.read_loose_at(&path, oid)?;
                return Ok(RawObject {
                    oid: *oid,
                    kind,
                    data,
                    disk_size: metadata.len(),
                    delta_base: Oid::null(self.hash),
                });
            }
            for index_path in pack_indexes(&dir) {
                let index = match PackIndex::load(&index_path, self.hash) {
                    Ok(index) => Arc::new(index),
                    Err(error) => return Err(ReadFailure::corrupt(vec![error_message(&error)])),
                };
                let Some(offset) = index.lookup(oid) else { continue };
                let pack_path = index_path.with_extension("pack");
                let pack_len = fs::metadata(&pack_path).map(|m| m.len()).unwrap_or(0);
                let disk_size = index.disk_size(offset, pack_len, self.hash);
                let (kind, data, delta_base) = self.read_pack_at(&pack_path, &index, offset)?;
                return Ok(RawObject { oid: *oid, kind, data, disk_size, delta_base });
            }
        }
        Err(ReadFailure::missing())
    }

    pub fn read_location(&self, location: &ObjectLocation) -> Result<RawObject, ReadFailure> {
        match &location.source {
            ObjectSource::Loose { path, disk_size } => {
                let (kind, data) = self.read_loose_at(path, &location.oid)?;
                Ok(RawObject {
                    oid: location.oid,
                    kind,
                    data,
                    disk_size: *disk_size,
                    delta_base: Oid::null(self.hash),
                })
            }
            ObjectSource::Packed { pack, index, offset, disk_size } => {
                let (kind, data, delta_base) = self.read_pack_at(pack, index, *offset)?;
                Ok(RawObject {
                    oid: location.oid,
                    kind,
                    data,
                    disk_size: *disk_size,
                    delta_base,
                })
            }
        }
    }

    /// Every object reachable in the primary object directory or an alternate, each id once.
    pub fn enumerate(&self) -> Vec<ObjectLocation> {
        let mut seen: HashSet<Oid> = HashSet::new();
        let mut out = Vec::new();
        for dir in self.object_dirs() {
            let mut loose: Vec<(Oid, PathBuf, u64)> = Vec::new();
            if let Ok(shards) = fs::read_dir(&dir) {
                for shard in shards.flatten() {
                    let shard_name = shard.file_name();
                    let shard_bytes = shard_name.as_bytes();
                    if shard_bytes.len() != 2 || !shard_bytes.iter().all(u8::is_ascii_hexdigit) {
                        continue;
                    }
                    let Ok(files) = fs::read_dir(shard.path()) else { continue };
                    for file in files.flatten() {
                        let name = file.file_name();
                        let bytes = name.as_bytes();
                        if bytes.len() != self.hash.raw_len() * 2 - 2
                            || !bytes.iter().all(u8::is_ascii_hexdigit)
                        {
                            continue;
                        }
                        let mut hex = shard_bytes.to_vec();
                        hex.extend_from_slice(bytes);
                        let Some(oid) = Oid::from_hex(self.hash, &hex) else { continue };
                        let Ok(metadata) = file.metadata() else { continue };
                        if metadata.is_file() {
                            loose.push((oid, file.path(), metadata.len()));
                        }
                    }
                }
            }
            loose.sort_by(|a, b| a.0.as_raw().cmp(b.0.as_raw()));
            for (oid, path, disk_size) in loose {
                if seen.insert(oid) {
                    out.push(ObjectLocation { oid, source: ObjectSource::Loose { path, disk_size } });
                }
            }
            for index_path in pack_indexes(&dir) {
                let Ok(index) = PackIndex::load(&index_path, self.hash) else { continue };
                let index = Arc::new(index);
                let pack_path = index_path.with_extension("pack");
                let pack_len = fs::metadata(&pack_path).map(|m| m.len()).unwrap_or(0);
                for (oid, offset) in index.iter() {
                    if seen.insert(oid) {
                        let disk_size = index.disk_size(offset, pack_len, self.hash);
                        out.push(ObjectLocation {
                            oid,
                            source: ObjectSource::Packed {
                                pack: pack_path.clone(),
                                index: Arc::clone(&index),
                                offset,
                                disk_size,
                            },
                        });
                    }
                }
            }
        }
        out
    }

    pub fn prefix_matches(&self, prefix: &[u8]) -> Vec<Oid> {
        self.enumerate()
            .into_iter()
            .filter(|location| crate::packidx::hex_starts_with(&location.oid, prefix))
            .map(|location| location.oid)
            .collect()
    }

    pub fn compat_maps(&self) -> CompatMaps {
        let mut maps = CompatMaps::default();
        let Some(compat) = self.compat else { return maps };
        maps.add(Oid::null(self.hash), Oid::null(compat));
        for kind in [ObjectKind::Blob, ObjectKind::Tree] {
            if let (Ok(storage), Ok(compat_oid)) = (
                object::hash_object(self.hash, kind, &[]),
                object::hash_object(compat, kind, &[]),
            ) {
                maps.add(storage, compat_oid);
            }
        }
        for dir in self.object_dirs() {
            let Ok(data) = fs::read(dir.join("loose-object-idx")) else { continue };
            for line in data.split(|&byte| byte == b'\n') {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if line.is_empty() || line[0] == b'#' {
                    continue;
                }
                let Some(space) = line.iter().position(|&byte| byte == b' ') else { continue };
                let (Some(storage), Some(compat_oid)) = (
                    Oid::from_hex(self.hash, &line[..space]),
                    Oid::from_hex(compat, &line[space + 1..]),
                ) else {
                    continue;
                };
                maps.add(storage, compat_oid);
            }
        }
        maps
    }

    fn read_loose_at(&self, path: &Path, oid: &Oid) -> Result<(ObjectKind, Vec<u8>), ReadFailure> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(ReadFailure::missing());
            }
            Err(error) => {
                return Err(ReadFailure::corrupt(vec![format!("unable to read {}: {error}", path.display()).into_bytes()]));
            }
        };
        let hex = oid.to_string().into_bytes();
        if bytes.is_empty() {
            return Err(ReadFailure::corrupt(vec![format!("object file {} is empty", path.display()).into_bytes()]));
        }
        let mut reader = zlib::Reader::new(&bytes[..]);
        let mut header = [0u8; 32];
        let mut filled = 0usize;
        while filled < header.len() && !header[..filled].contains(&0) {
            match reader.read(&mut header[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(error) => {
                    return Err(ReadFailure::corrupt(vec![
                        inflate_diagnostic(&error),
                        prefixed(b"unable to unpack ", &hex, b" header"),
                    ]));
                }
            }
        }
        let Some(nul) = header[..filled].iter().position(|&byte| byte == 0) else {
            return Err(ReadFailure::corrupt(vec![
                prefixed(b"header for ", &hex, b" too long, exceeds 32 bytes"),
            ]));
        };
        let head = &header[..nul];
        let Some(space) = head.iter().position(|&byte| byte == b' ') else {
            return Err(ReadFailure::corrupt(vec![prefixed(b"unable to parse ", &hex, b" header")]));
        };
        let Some(kind) = ObjectKind::from_name(&head[..space]) else {
            return Err(ReadFailure::invalid_type());
        };
        let Some(size) = parse_decimal(&head[space + 1..]) else {
            return Err(ReadFailure::corrupt(vec![prefixed(b"unable to parse ", &hex, b" header")]));
        };
        let mut data = header[nul + 1..filled].to_vec();
        if let Err(error) = reader.read_to_end(&mut data) {
            return Err(ReadFailure::corrupt(vec![
                inflate_diagnostic(&error),
                prefixed(b"corrupt loose object '", &hex, b"'"),
            ]));
        }
        if usize::try_from(size).ok() != Some(data.len()) {
            return Err(ReadFailure::corrupt(vec![prefixed(b"corrupt loose object '", &hex, b"'")]));
        }
        Ok((kind, data))
    }

    fn read_pack_at(
        &self,
        pack_path: &Path,
        index: &PackIndex,
        offset: u64,
    ) -> Result<(ObjectKind, Vec<u8>, Oid), ReadFailure> {
        let file = File::open(pack_path)
            .map_err(|error| ReadFailure::corrupt(vec![format!("unable to open pack: {error}").into_bytes()]))?;
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let reader = PackReader { store: self, file, len, index, hash: self.hash };
        reader.read_entry(offset, 0)
    }
}

fn error_message(error: &crate::Error) -> Vec<u8> {
    match error {
        crate::Error::Fatal(text) | crate::Error::Failed { message: text, .. } => text.clone(),
        crate::Error::Unsupported(text) => text.clone(),
        other => format!("{other:?}").into_bytes(),
    }
}

fn prefixed(prefix: &[u8], middle: &[u8], suffix: &[u8]) -> Vec<u8> {
    let mut out = prefix.to_vec();
    out.extend_from_slice(middle);
    out.extend_from_slice(suffix);
    out
}

fn alternates_of(dir: &Path, depth: usize) -> Vec<(PathBuf, usize)> {
    let Ok(data) = fs::read(dir.join("info").join("alternates")) else { return Vec::new() };
    let mut alternates = Vec::new();
    for raw in data.split(|&byte| byte == b'\n') {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let path = PathBuf::from(OsStr::from_bytes(line));
        let path = if path.is_absolute() { path } else { dir.join(path) };
        alternates.push((path, depth + 1));
    }
    alternates
}

fn pack_indexes(objects_dir: &Path) -> Vec<PathBuf> {
    let mut indexes: Vec<PathBuf> = Vec::new();
    let Ok(entries) = fs::read_dir(objects_dir.join("pack")) else { return indexes };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension() == Some(OsStr::new("idx")) {
            indexes.push(path);
        }
    }
    indexes.sort();
    indexes
}

pub fn loose_path(objects_dir: &Path, oid: &Oid) -> PathBuf {
    let hex = oid.to_string();
    let (prefix, rest) = hex.split_at(2);
    objects_dir.join(prefix).join(rest)
}

fn parse_decimal(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut value: u64 = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        if !byte.is_ascii_digit() {
            return None;
        }
        if index == 0 && byte == b'0' && bytes.len() > 1 {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u64::from(byte - b'0'))?;
    }
    Some(value)
}

fn inflate_diagnostic(error: &std::io::Error) -> Vec<u8> {
    let text = error.to_string();
    let mapped = match text.as_str() {
        "need dictionary" => "needs dictionary",
        "data error" => "data stream error",
        "stream error" => "stream consistency error",
        "insufficient memory" => "out of memory",
        "incompatible version" => "wrong version",
        other => other,
    };
    format!("inflate: {mapped} ({text})").into_bytes()
}

struct RangeReader<'a> {
    file: &'a File,
    pos: u64,
    end: u64,
}

impl std::io::Read for RangeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.end {
            return Ok(0);
        }
        let want = usize::try_from((self.end - self.pos).min(buf.len() as u64)).unwrap_or(buf.len());
        let read = self.file.read_at(&mut buf[..want], self.pos)?;
        self.pos += read as u64;
        if read == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(read)
    }
}

struct PackReader<'a> {
    store: &'a ObjectStore,
    file: File,
    len: u64,
    index: &'a PackIndex,
    hash: HashKind,
}

impl PackReader<'_> {
    fn byte_at(&self, pos: &mut u64) -> Result<u8, ReadFailure> {
        if *pos >= self.len {
            return Err(ReadFailure::corrupt(vec![b"unexpected end of pack".to_vec()]));
        }
        let mut byte = [0u8; 1];
        self.file
            .read_exact_at(&mut byte, *pos)
            .map_err(|_| ReadFailure::corrupt(vec![b"unexpected end of pack".to_vec()]))?;
        *pos += 1;
        Ok(byte[0])
    }

    fn bytes_at(&self, pos: &mut u64, len: usize) -> Result<Vec<u8>, ReadFailure> {
        let mut buf = vec![0u8; len];
        if *pos + len as u64 > self.len {
            return Err(ReadFailure::corrupt(vec![b"unexpected end of pack".to_vec()]));
        }
        self.file
            .read_exact_at(&mut buf, *pos)
            .map_err(|_| ReadFailure::corrupt(vec![b"unexpected end of pack".to_vec()]))?;
        *pos += len as u64;
        Ok(buf)
    }

    fn inflate_from(&self, start: u64) -> Result<Vec<u8>, ReadFailure> {
        let range = RangeReader { file: &self.file, pos: start, end: self.len };
        let mut reader = zlib::Reader::new(BufReader::new(range));
        let mut out = Vec::new();
        reader
            .read_to_end(&mut out)
            .map_err(|error| ReadFailure::corrupt(vec![inflate_diagnostic(&error)]))?;
        Ok(out)
    }

    fn read_entry(&self, offset: u64, depth: usize) -> Result<(ObjectKind, Vec<u8>, Oid), ReadFailure> {
        if depth > 512 {
            return Err(ReadFailure::corrupt(vec![b"delta chain too deep".to_vec()]));
        }
        let mut pos = offset;
        let first = self.byte_at(&mut pos)?;
        let type_num = (first >> 4) & 7;
        let mut size = u64::from(first & 15);
        let mut shift = 4u32;
        let mut byte = first;
        while byte & 0x80 != 0 {
            byte = self.byte_at(&mut pos)?;
            if shift >= 64 {
                return Err(ReadFailure::corrupt(vec![b"bad pack entry size".to_vec()]));
            }
            size |= u64::from(byte & 0x7f) << shift;
            shift += 7;
        }
        let mut base_oid = Oid::null(self.hash);
        let mut base_offset = None;
        match type_num {
            1..=4 => {}
            6 => {
                let mut c = self.byte_at(&mut pos)?;
                let mut distance = u64::from(c & 0x7f);
                while c & 0x80 != 0 {
                    c = self.byte_at(&mut pos)?;
                    distance = distance
                        .checked_add(1)
                        .and_then(|value| value.checked_mul(128))
                        .and_then(|value| value.checked_add(u64::from(c & 0x7f)))
                        .ok_or_else(|| ReadFailure::corrupt(vec![b"bad delta base offset".to_vec()]))?;
                }
                if distance == 0 || distance > offset {
                    return Err(ReadFailure::corrupt(vec![b"bad delta base offset".to_vec()]));
                }
                let at = offset - distance;
                base_offset = Some(at);
                base_oid = self.index.oid_at_offset(at).unwrap_or_else(|| Oid::null(self.hash));
            }
            7 => {
                let raw = self.bytes_at(&mut pos, self.hash.raw_len())?;
                base_oid = Oid::from_raw(self.hash, &raw)
                    .ok_or_else(|| ReadFailure::corrupt(vec![b"bad delta base id".to_vec()]))?;
            }
            _ => return Err(ReadFailure::corrupt(vec![b"unknown pack object type".to_vec()])),
        }
        let inflated = self.inflate_from(pos)?;
        let kind = match type_num {
            1 => ObjectKind::Commit,
            2 => ObjectKind::Tree,
            3 => ObjectKind::Blob,
            4 => ObjectKind::Tag,
            _ => {
                let (base_kind, base_data) = if let Some(at) = base_offset {
                    let (kind, data, _) = self.read_entry(at, depth + 1)?;
                    (kind, data)
                } else if let Some(at) = self.index.lookup(&base_oid) {
                    let (kind, data, _) = self.read_entry(at, depth + 1)?;
                    (kind, data)
                } else {
                    let base = self.store.lookup(&base_oid)?;
                    (base.kind, base.data)
                };
                let data = apply_delta(&base_data, &inflated)?;
                return Ok((base_kind, data, base_oid));
            }
        };
        if inflated.len() as u64 != size {
            return Err(ReadFailure::corrupt(vec![b"pack object size mismatch".to_vec()]));
        }
        Ok((kind, inflated, base_oid))
    }
}

fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, ReadFailure> {
    let bad = || ReadFailure::corrupt(vec![b"failed to apply delta".to_vec()]);
    let mut at = 0usize;
    let base_size = delta_varint(delta, &mut at).ok_or_else(bad)?;
    let target_size = delta_varint(delta, &mut at).ok_or_else(bad)?;
    if base_size != base.len() as u64 {
        return Err(bad());
    }
    let target = usize::try_from(target_size).map_err(|_| bad())?;
    let mut out = Vec::with_capacity(target.min(1 << 24));
    while at < delta.len() {
        let op = delta[at];
        at += 1;
        if op & 0x80 != 0 {
            let mut offset = 0u64;
            let mut size = 0u64;
            for i in 0..4 {
                if op & (1 << i) != 0 {
                    let byte = *delta.get(at).ok_or_else(bad)?;
                    at += 1;
                    offset |= u64::from(byte) << (8 * i);
                }
            }
            for i in 0..3 {
                if op & (1 << (4 + i)) != 0 {
                    let byte = *delta.get(at).ok_or_else(bad)?;
                    at += 1;
                    size |= u64::from(byte) << (8 * i);
                }
            }
            if size == 0 {
                size = 0x10000;
            }
            let start = usize::try_from(offset).map_err(|_| bad())?;
            let length = usize::try_from(size).map_err(|_| bad())?;
            let end = start.checked_add(length).ok_or_else(bad)?;
            let slice = base.get(start..end).ok_or_else(bad)?;
            out.extend_from_slice(slice);
        } else if op != 0 {
            let length = usize::from(op);
            let end = at.checked_add(length).ok_or_else(bad)?;
            let slice = delta.get(at..end).ok_or_else(bad)?;
            at = end;
            out.extend_from_slice(slice);
        } else {
            return Err(bad());
        }
    }
    if out.len() != target {
        return Err(bad());
    }
    Ok(out)
}

fn delta_varint(data: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

/// Formatting helper used by `cat-file -p <tree>` callers.
pub fn entry_type(entry: &tree::TreeEntry) -> &'static str {
    tree::mode_type(entry.mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_copies_and_inserts() {
        let base = b"hello world";
        let mut delta = vec![11, 11, 0x80 | 0x10, 6, 5];
        delta.extend_from_slice(b"there");
        let out = apply_delta(base, &delta).unwrap();
        assert_eq!(out, b"hello there");
    }

    #[test]
    fn loose_header_accepts_minimal_objects() {
        assert_eq!(parse_decimal(b"12"), Some(12));
        assert_eq!(parse_decimal(b"0"), Some(0));
        assert_eq!(parse_decimal(b"010"), None);
        assert_eq!(parse_decimal(b"x"), None);
    }
}
