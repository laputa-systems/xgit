//! Existing packs of the object database, with the metadata pack-objects consults.

use std::collections::HashMap;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::packidx::PackIndex;
use crate::pack::{self, EntryKind};
use crate::zlib;
use crate::{Error, Result};

const MTIMES_SIGNATURE: u32 = 0x4d54_4d45;
const MTIMES_HEADER: usize = 12;

pub struct PackInfo {
    pub name: Vec<u8>,
    pub path: PathBuf,
    pub index: PackIndex,
    pub local: bool,
    pub mtime: u32,
    pub keep: bool,
    pub promisor: bool,
    pub cruft: bool,
    pub mtimes: Option<Vec<u32>>,
    pub offset_order: Vec<(u64, u32)>,
    /// Excluded from the pack without closing reachability over it.
    pub keep_in_core: bool,
    pub keep_in_core_open: bool,
}

impl PackInfo {
    pub fn holds(&self, oid: &Oid) -> Option<u32> {
        self.index.find(oid)
    }

    pub fn oid_at(&self, position: u32) -> Option<Oid> {
        self.index.oid(position)
    }

    pub fn mtime_at(&self, position: u32) -> u32 {
        self.mtimes
            .as_ref()
            .and_then(|times| times.get(position as usize).copied())
            .unwrap_or(self.mtime)
    }

    /// Whether the entry at `position` matches the CRC-32 its version 2 index records.
    pub fn crc_matches(&self, position: u32) -> Result<bool> {
        let Some(expected) = self.index.crc32(position) else { return Ok(true) };
        let offset = self.index.offset(position)?;
        let end = match self.index.offset_after(offset)? {
            Some(next) => next,
            None => self.pack_end(self.index.hash())?,
        };
        let file = fs::File::open(&self.path)
            .map_err(|error| Error::io("cannot open", &self.path, &error))?;
        let mut chunk = vec![0u8; 64 * 1024];
        let mut crc = 0u32;
        let mut at = offset;
        while at < end {
            let wanted = usize::try_from(end - at).unwrap_or(usize::MAX).min(chunk.len());
            let count = file
                .read_at(&mut chunk[..wanted], at)
                .map_err(|error| Error::io("cannot read", &self.path, &error))?;
            if count == 0 {
                return Err(Error::fatal("unexpected end of pack file"));
            }
            crc = pack::crc32(crc, &chunk[..count]);
            at += count as u64;
        }
        Ok(crc == expected)
    }

    /// Reads the stored entry of `oid` in this pack: its kind header and the inflated
    /// delta bytes when it is a delta.
    pub fn read_delta(
        &self,
        oid: &Oid,
        hash: HashKind,
    ) -> Result<Option<(EntryKind, u64, Vec<u8>)>> {
        let Some(position) = self.index.find(oid) else { return Ok(None) };
        let offset = self.index.offset(position)?;
        let end = match self.index.offset_after(offset)? {
            Some(next) => next,
            None => self.pack_end(hash)?,
        };
        let file = fs::File::open(&self.path)
            .map_err(|error| Error::io("cannot open", &self.path, &error))?;
        let header_len = (64 + hash.raw_len() as u64).min(end.saturating_sub(offset));
        let mut header = vec![0u8; usize::try_from(header_len).unwrap_or(0)];
        read_exact_at(&file, &mut header, offset, &self.path)?;
        let entry = pack::parse_entry(&header, offset, hash)?;
        if matches!(entry.kind, EntryKind::Object(_)) {
            return Ok(None);
        }
        let section = FileSection { file: &file, position: entry.data, end };
        let mut reader = zlib::Reader::new(std::io::BufReader::new(section));
        let mut delta = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut delta)
            .map_err(|error| Error::fatal(format!("cannot read delta of {oid}: {error}")))?;
        Ok(Some((entry.kind, entry.size, delta)))
    }

    fn pack_end(&self, hash: HashKind) -> Result<u64> {
        let size = fs::metadata(&self.path)
            .map_err(|error| Error::io("cannot stat", &self.path, &error))?
            .len();
        size.checked_sub(hash.raw_len() as u64)
            .ok_or_else(|| Error::fatal(format!("pack {} is too short", self.path.display())))
    }
}

fn read_exact_at(file: &fs::File, buffer: &mut [u8], offset: u64, path: &Path) -> Result<()> {
    let mut done = 0usize;
    while done < buffer.len() {
        let count = file
            .read_at(&mut buffer[done..], offset + done as u64)
            .map_err(|error| Error::io("cannot read", path, &error))?;
        if count == 0 {
            return Err(Error::fatal("unexpected end of pack file"));
        }
        done += count;
    }
    Ok(())
}

struct FileSection<'a> {
    file: &'a fs::File,
    position: u64,
    end: u64,
}

impl std::io::Read for FileSection<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::os::unix::fs::FileExt as _;
        let left = usize::try_from(self.end - self.position).unwrap_or(usize::MAX);
        let wanted = out.len().min(left);
        let count = self.file.read_at(&mut out[..wanted], self.position)?;
        self.position += count as u64;
        Ok(count)
    }
}

pub struct Packs {
    pub list: Vec<PackInfo>,
    pub by_name: HashMap<Vec<u8>, usize>,
}

impl Packs {
    pub fn load(odb: &Odb) -> Result<Self> {
        let hash = odb.hash();
        let mut directories = vec![(odb.directory().0.to_path_buf(), true)];
        for directory in odb.alternates() {
            directories.push((directory, false));
        }
        let mut list = Vec::new();
        for (directory, local) in directories {
            load_directory(&directory, local, hash, &mut list)?;
        }
        let mut by_name = HashMap::new();
        for (at, pack) in list.iter().enumerate() {
            by_name.insert(pack.name.clone(), at);
        }
        Ok(Self { list, by_name })
    }

    pub fn find(&self, oid: &Oid) -> Vec<usize> {
        self.list
            .iter()
            .enumerate()
            .filter_map(|(at, pack)| pack.holds(oid).map(|_| at))
            .collect()
    }

    pub fn iter_pack_order(&self, at: usize) -> impl Iterator<Item = (Oid, u32)> + '_ {
        let pack = &self.list[at];
        pack.offset_order.iter().filter_map(move |&(_, position)| Some((pack.oid_at(position)?, position)))
    }

    pub fn pack_order_objects(&self, at: usize) -> Vec<(Oid, u32)> {
        self.iter_pack_order(at).collect()
    }
}

fn sorted_pack_paths(directory: &Path) -> Result<Vec<PathBuf>> {
    let pack_dir = directory.join("pack");
    let entries = match fs::read_dir(&pack_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io("unable to read", &pack_dir, &error)),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| Error::io("unable to read", &pack_dir, &error))?;
        let path = entry.path();
        if !entry.file_name().as_bytes().ends_with(b".pack") {
            continue;
        }
        if path.with_extension("idx").is_file() {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

pub(crate) fn kept_pack_indices(odb: &Odb, flags: u32) -> Result<Vec<PackIndex>> {
    if flags & crate::revwalk::KEPT_PACK_ON_DISK == 0 {
        return Ok(Vec::new());
    }
    let hash = odb.hash();
    let mut directories = vec![odb.directory().0.to_path_buf()];
    directories.extend(odb.alternates());
    let mut indices = Vec::new();
    for directory in &directories {
        for path in sorted_pack_paths(directory)? {
            if path.with_extension("keep").is_file() {
                indices.push(PackIndex::open(&path.with_extension("idx"), hash)?);
            }
        }
    }
    Ok(indices)
}

fn load_directory(directory: &Path, local: bool, hash: HashKind, list: &mut Vec<PackInfo>) -> Result<()> {
    for path in sorted_pack_paths(directory)? {
        let Some(name) = path.file_name() else { continue };
        let name = name.as_bytes().to_vec();
        let index = PackIndex::open(&path.with_extension("idx"), hash)?;
        let offset_order = index.by_offset()?.to_vec();
        let mtime = fs::metadata(&path)
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| u32::try_from(since.as_secs()).unwrap_or(u32::MAX));
        let mtimes_path = path.with_extension("mtimes");
        let cruft = mtimes_path.is_file();
        let mtimes = if cruft { read_mtimes(&mtimes_path, &index, hash) } else { None };
        list.push(PackInfo {
            name,
            keep: path.with_extension("keep").is_file(),
            promisor: path.with_extension("promisor").is_file(),
            path,
            index,
            local,
            mtime,
            cruft,
            mtimes,
            offset_order,
            keep_in_core: false,
            keep_in_core_open: false,
        });
    }
    Ok(())
}

fn read_mtimes(path: &Path, index: &PackIndex, hash: HashKind) -> Option<Vec<u32>> {
    let data = fs::read(path).ok()?;
    if data.len() < MTIMES_HEADER {
        return None;
    }
    let word = |at: usize| -> u32 {
        data.get(at..at + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map_or(0, u32::from_be_bytes)
    };
    if word(0) != MTIMES_SIGNATURE || word(4) != 1 {
        return None;
    }
    let hash_id = word(8);
    let expected_hash = match hash {
        HashKind::Sha1 => 1,
        HashKind::Sha256 => 2,
    };
    if hash_id != expected_hash {
        return None;
    }
    let count = index.len() as usize;
    let end = MTIMES_HEADER.checked_add(count.checked_mul(4)?)?;
    if data.len() != end.checked_add(2 * hash.raw_len())? {
        return None;
    }
    Some((0..count).map(|at| word(MTIMES_HEADER + at * 4)).collect())
}

pub fn loose_object_mtime(path: &Path) -> Option<u32> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata.mtime();
    Some(u32::try_from(modified).unwrap_or(if modified < 0 { 0 } else { u32::MAX }))
}
