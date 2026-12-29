//! Reading pack and multi-pack bitmap indexes.
//!
//! Ported from upstream Git `pack-bitmap.c`, `pack-revindex.c` and `ewah/ewah_io.c`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::midx::{self, MultiPackIndex, ReadFlags};
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::packidx::PackIndex;
use crate::repository::Repository;
use crate::tree;
use crate::{Error, Result};

use super::ewah::Words;

const BITMAP_MAGIC: [u8; 4] = *b"BITM";
const BITMAP_VERSION: u16 = 1;
const BITMAP_OPT_FULL_DAG: u16 = 0x1;
const BITMAP_OPT_HASH_CACHE: u16 = 0x4;
const BITMAP_OPT_LOOKUP_TABLE: u16 = 0x10;
const BITMAP_LOOKUP_TABLE_TRIPLET_WIDTH: usize = 16;
const MAX_XOR_OFFSET: usize = 160;
const RIDX_SIGNATURE: [u8; 4] = *b"RIDX";

#[derive(Debug)]
pub struct BitmapEntry {
    pub commit_pos: u32,
    pub xor_offset: u8,
    pub flags: u8,
    pub bit_size: u32,
    pub bitmap: Words,
}

#[derive(Debug)]
pub enum BitmapSource {
    Pack { pack_path: PathBuf, index: PackIndex },
    Midx { objects_dir: PathBuf, midx: MultiPackIndex, revindex: Vec<u32> },
}

#[derive(Debug)]
pub struct BitmapIndex {
    pub source: BitmapSource,
    pub version: u16,
    pub options: u16,
    pub entry_count: u32,
    pub checksum: Oid,
    pub commits: Words,
    pub trees: Words,
    pub blobs: Words,
    pub tags: Words,
    pub entries: Vec<BitmapEntry>,
    pub entries_by_oid: HashMap<Oid, usize>,
    pub objects_by_pos: Vec<Oid>,
    pub positions: HashMap<Oid, u32>,
    pub table_lookup: bool,
}

impl BitmapIndex {
    pub fn len(&self) -> u32 {
        self.objects_by_pos.len() as u32
    }

    pub fn is_empty(&self) -> bool {
        self.objects_by_pos.is_empty()
    }

    pub fn object_oid(&self, position: u32) -> Option<Oid> {
        self.objects_by_pos.get(position as usize).copied()
    }

    pub fn object_position(&self, oid: &Oid) -> Option<u32> {
        self.positions.get(oid).copied()
    }

    pub fn object_kind_at(&self, position: u32) -> Option<ObjectKind> {
        let pos = position as usize;
        let mut found = None;
        for (words, kind) in [
            (&self.commits, ObjectKind::Commit),
            (&self.trees, ObjectKind::Tree),
            (&self.blobs, ObjectKind::Blob),
            (&self.tags, ObjectKind::Tag),
        ] {
            if words.get(pos) {
                if found.is_some() {
                    return None;
                }
                found = Some(kind);
            }
        }
        found
    }

    pub fn entry_for_commit(&self, oid: &Oid) -> Option<&BitmapEntry> {
        let at = self.entries_by_oid.get(oid)?;
        self.entries.get(*at)
    }

    /// The pack a single-pack reuse may copy wholesale, as upstream `midx_preferred_pack`
    /// or the pack carrying a pack bitmap selects it.
    pub fn reuse_pack_path(&self) -> Option<PathBuf> {
        match &self.source {
            BitmapSource::Pack { pack_path, .. } => Some(pack_path.clone()),
            BitmapSource::Midx { objects_dir, midx, revindex } => {
                let first = *revindex.first()?;
                let pack_id = midx.object_pack_id(first).ok().flatten()?;
                let name = midx.pack_name(pack_id)?;
                Some(pack_path_from_name(objects_dir, name))
            }
        }
    }

    pub fn located_midx_checksum(&self) -> Option<Oid> {
        match &self.source {
            BitmapSource::Midx { midx, .. } => midx.tip().map(|layer| layer.checksum),
            BitmapSource::Pack { .. } => None,
        }
    }

    pub fn located_pack_path(&self) -> Option<&Path> {
        match &self.source {
            BitmapSource::Pack { pack_path, .. } => Some(pack_path),
            BitmapSource::Midx { .. } => None,
        }
    }
}

fn pack_path_from_name(objects_dir: &Path, name: &[u8]) -> PathBuf {
    let mut bytes = name.to_vec();
    if let Some(stem) = bytes.strip_suffix(b".idx") {
        bytes = stem.to_vec();
    } else if let Some(stem) = bytes.strip_suffix(b".pack") {
        bytes = stem.to_vec();
    }
    bytes.extend_from_slice(b".pack");
    objects_dir.join("pack").join(std::ffi::OsStr::from_bytes(&bytes))
}

fn read_be32(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_revindex_file(path: &Path, hash: HashKind, count: u32, notices: &Notices) -> Option<Vec<u32>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            notices.error(format!("failed to read {}: {}", path.display(), error));
            return None;
        }
    };
    let raw = hash.raw_len();
    let expected = 12usize.checked_add(count as usize * 4)?.checked_add(2 * raw)?;
    if data.len() < 12 + 2 * raw {
        notices.error(format!("reverse-index file {} is too small", path.display()));
        return None;
    }
    if data.len() != expected {
        notices.error(format!("reverse-index file {} is corrupt", path.display()));
        return None;
    }
    if data.get(..4) != Some(RIDX_SIGNATURE.as_slice()) {
        notices.error(format!("reverse-index file {} has unknown signature", path.display()));
        return None;
    }
    if read_be32(&data, 4) != Some(1) {
        notices.error(format!("reverse-index file {} has unsupported version", path.display()));
        return None;
    }
    let hash_id = read_be32(&data, 8)?;
    if hash_id != 1 && hash_id != 2 {
        notices.error(format!("reverse-index file {} has unsupported hash id", path.display()));
        return None;
    }
    let mut values = Vec::with_capacity(count as usize);
    for index in 0..count as usize {
        values.push(read_be32(&data, 12 + index * 4)?);
    }
    Some(values)
}

struct Header {
    version: u16,
    options: u16,
    entry_count: u32,
    checksum: Oid,
    size: usize,
}

fn parse_header(
    data: &[u8],
    hash: HashKind,
    object_count: u32,
    notices: &Notices,
) -> Option<Header> {
    let raw = hash.raw_len();
    let size = 12 + raw;
    if data.len() < size + raw {
        notices.error("corrupted bitmap index (too small)");
        return None;
    }
    if data.get(..4) != Some(BITMAP_MAGIC.as_slice()) {
        notices.error("corrupted bitmap index file (wrong header)");
        return None;
    }
    let version = u16::from_be_bytes([data[4], data[5]]);
    if version != BITMAP_VERSION {
        notices.error(format!("unsupported version '{version}' for bitmap index file"));
        return None;
    }
    let options = u16::from_be_bytes([data[6], data[7]]);
    if options & BITMAP_OPT_FULL_DAG == 0 {
        notices.error("unsupported options for bitmap index file (Git requires BITMAP_OPT_FULL_DAG)");
        return None;
    }
    let entry_count = read_be32(data, 8)?;
    let body = data.len().checked_sub(raw)?.checked_sub(size)?;
    let cache_size = if options & BITMAP_OPT_HASH_CACHE != 0 {
        let cache_size = (object_count as usize).checked_mul(4)?;
        if cache_size > body {
            notices.error("corrupted bitmap index file (too short to fit hash cache)");
            return None;
        }
        cache_size
    } else {
        0
    };
    if options & BITMAP_OPT_LOOKUP_TABLE != 0 {
        let table_size = (entry_count as usize).checked_mul(BITMAP_LOOKUP_TABLE_TRIPLET_WIDTH)?;
        if table_size > body.checked_sub(cache_size)? {
            notices.error("corrupted bitmap index file (too short to fit lookup table)");
            return None;
        }
    }
    let checksum = Oid::from_raw(hash, data.get(12..12 + raw)?)?;
    Some(Header { version, options, entry_count, checksum, size })
}

fn read_words(data: &[u8], at: &mut usize, notices: &Notices) -> Option<Words> {
    match Words::decode_checked(data, at) {
        Ok(words) => Some(words),
        Err(message) => {
            notices.error(message);
            None
        }
    }
}

fn build_pack_positions(index: &PackIndex) -> Result<(Vec<Oid>, HashMap<Oid, u32>)> {
    let entries = index.by_offset()?;
    let mut objects = Vec::with_capacity(entries.len());
    let mut positions = HashMap::with_capacity(entries.len());
    for (position, &(_, index_pos)) in entries.iter().enumerate() {
        let oid = index
            .oid(index_pos)
            .ok_or_else(|| Error::fatal("pack index object position is out of range"))?;
        objects.push(oid);
        positions.insert(oid, position as u32);
    }
    Ok((objects, positions))
}

fn build_midx_positions(
    objects_dir: &Path,
    midx: &MultiPackIndex,
    revindex: &[u32],
    notices: &Notices,
) -> Option<(Vec<Oid>, HashMap<Oid, u32>)> {
    let _ = objects_dir;
    let mut objects = Vec::with_capacity(revindex.len());
    let mut positions = HashMap::with_capacity(revindex.len());
    for (position, &value) in revindex.iter().enumerate() {
        let Some(oid) = midx.object_oid(value) else {
            notices.error(format!("corrupt ewah bitmap: commit index {value} out of range"));
            return None;
        };
        objects.push(oid);
        positions.insert(oid, position as u32);
    }
    Some((objects, positions))
}

#[allow(clippy::too_many_arguments)]
fn parse_body(
    data: Vec<u8>,
    header: Header,
    hash: HashKind,
    source: BitmapSource,
    objects_by_pos: Vec<Oid>,
    positions: HashMap<Oid, u32>,
    notices: &Notices,
) -> Option<BitmapIndex> {
    let mut at = header.size;
    let Some(commits) = read_words(&data, &mut at, notices) else { return None };
    let Some(trees) = read_words(&data, &mut at, notices) else { return None };
    let Some(blobs) = read_words(&data, &mut at, notices) else { return None };
    let Some(tags) = read_words(&data, &mut at, notices) else { return None };
    let raw = hash.raw_len();
    let data_end = data.len().checked_sub(raw)?;
    let table_lookup = header.options & BITMAP_OPT_LOOKUP_TABLE != 0;
    let mut entries: Vec<BitmapEntry> = Vec::with_capacity(header.entry_count as usize);
    let mut entries_by_oid: HashMap<Oid, usize> = HashMap::new();
    for index in 0..header.entry_count as usize {
        if at + 6 > data_end {
            notices.error(format!("corrupt ewah bitmap: truncated header for entry {index}"));
            return None;
        }
        let commit_pos = read_be32(&data, at)?;
        let xor_offset = data[at + 4];
        let flags = data[at + 5];
        at += 6;
        let bit_size = read_be32(&data, at)?;
        let Some(stored) = read_words(&data, &mut at, notices) else { return None };
        let bitmap = if xor_offset != 0 {
            let offset = xor_offset as usize;
            if offset > MAX_XOR_OFFSET || offset > index {
                notices.error("corrupted bitmap pack index");
                return None;
            }
            stored.xor(&entries[index - offset].bitmap)
        } else {
            stored
        };
        let oid = match &source {
            BitmapSource::Pack { index: pack, .. } => pack.oid(commit_pos),
            BitmapSource::Midx { midx, .. } => midx.object_oid(commit_pos),
        };
        let Some(oid) = oid else {
            notices.error(format!("corrupt ewah bitmap: commit index {commit_pos} out of range"));
            return None;
        };
        if entries_by_oid.insert(oid, entries.len()).is_some() {
            notices.error(format!("duplicate entry in bitmap index: '{oid}'"));
            return None;
        }
        entries.push(BitmapEntry { commit_pos, xor_offset, flags, bit_size, bitmap });
    }
    Some(BitmapIndex {
        source,
        version: header.version,
        options: header.options,
        entry_count: header.entry_count,
        checksum: header.checksum,
        commits,
        trees,
        blobs,
        tags,
        entries,
        entries_by_oid,
        objects_by_pos,
        positions,
        table_lookup,
    })
}

fn open_midx_bitmap(
    objects_dir: &Path,
    repository: &Repository,
    notices: &Notices,
    flags: ReadFlags,
    hash: HashKind,
) -> Result<Option<BitmapIndex>> {
    let Some(midx) = midx::load_multi_pack_index_at_with(
        objects_dir,
        objects_dir,
        hash,
        notices,
        flags,
    )?
    else {
        return Ok(None);
    };
    if midx.layers.len() > 1 {
        return Ok(None);
    }
    let Some(tip) = midx.tip() else { return Ok(None) };
    let checksum = tip.checksum;
    let num_objects = tip.num_objects;
    let has_chain = midx.has_chain;
    let path = midx::midx_sidecar_path(objects_dir, &checksum, has_chain, "bitmap");
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            notices.warning(format!("cannot open '{}': {error}", path.display()));
            return Ok(None);
        }
    };
    let Some(header) = parse_header(&data, hash, num_objects, notices) else { return Ok(None) };
    if header.checksum != checksum {
        notices.error("checksum doesn't match in MIDX and bitmap");
        return Ok(None);
    }

    let chunk_values = tip.revindex_chunk().and_then(|(start, size)| {
        if size != num_objects as usize * 4 {
            notices.error("multi-pack-index reverse-index chunk is the wrong size");
            return None;
        }
        let mut values = Vec::with_capacity(num_objects as usize);
        for index in 0..num_objects as usize {
            values.push(read_be32(&tip.data, start + index * 4)?);
        }
        Some(values)
    });
    let (source_label, revindex) = if let Some(values) = chunk_values {
        ("midx", values)
    } else {
        trace2_source(repository, b"rev");
        let rev_path = midx::midx_sidecar_path(objects_dir, &checksum, has_chain, "rev");
        let Some(values) = read_revindex_file(&rev_path, hash, num_objects, notices) else {
            notices.warning("multi-pack bitmap is missing required reverse index");
            return Ok(None);
        };
        ("rev", values)
    };
    if source_label == "midx" {
        trace2_source(repository, b"midx");
    }
    let Some((objects_by_pos, positions)) =
        build_midx_positions(objects_dir, &midx, &revindex, notices)
    else {
        return Ok(None);
    };
    let source = BitmapSource::Midx {
        objects_dir: objects_dir.to_path_buf(),
        midx,
        revindex,
    };
    Ok(parse_body(data, header, hash, source, objects_by_pos, positions, notices))
}

fn trace2_source(repository: &Repository, source: &[u8]) {
    crate::trace2::data(
        "load_midx_revindex",
        Some(crate::trace2::RepositoryId::of(repository)),
        "source",
        source,
    );
}

fn open_pack_bitmap_dir(
    objects_dir: &Path,
    repository: &Repository,
    hash: HashKind,
    found_before: bool,
    notices: &Notices,
) -> Result<Option<BitmapIndex>> {
    let pack_dir = objects_dir.join("pack");
    let entries = match fs::read_dir(&pack_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io("unable to open object pack directory", &pack_dir, &error)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if bytes.starts_with(b"multi-pack-index-") || !bytes.ends_with(b".bitmap") {
            continue;
        }
        names.push(bytes.to_vec());
    }
    names.sort();
    let trace = crate::trace2::enabled();
    let repository_id = crate::trace2::RepositoryId::of(repository);
    let mut found: Option<BitmapIndex> = None;
    for name in names {
        if (found_before || found.is_some()) && !trace {
            break;
        }
        let stem = &name[..name.len() - b".bitmap".len()];
        let mut idx_name = stem.to_vec();
        idx_name.extend_from_slice(b".idx");
        let idx_path = pack_dir.join(std::ffi::OsStr::from_bytes(&idx_name));
        if !idx_path.is_file() {
            continue;
        }
        let mut pack_name = stem.to_vec();
        pack_name.extend_from_slice(b".pack");
        let pack_path = pack_dir.join(std::ffi::OsStr::from_bytes(&pack_name));
        if !pack_path.is_file() {
            continue;
        }
        let bitmap_path = pack_dir.join(std::ffi::OsStr::from_bytes(&name));
        if found_before || found.is_some() {
            if bitmap_path.is_file() {
                crate::trace2::data(
                    "bitmap",
                    Some(repository_id),
                    "ignoring extra bitmap file",
                    pack_path.as_os_str().as_bytes(),
                );
            }
            continue;
        }
        let data = match fs::read(&bitmap_path) {
            Ok(data) => data,
            Err(error) => {
                notices.warning(format!("cannot open '{}': {error}", bitmap_path.display()));
                continue;
            }
        };
        let index = match PackIndex::open(&idx_path, hash) {
            Ok(index) => index,
            Err(error) => {
                let _ = error;
                notices.warning(format!("cannot open '{}'", idx_path.display()));
                continue;
            }
        };
        let Some(header) = parse_header(&data, hash, index.len(), notices) else { continue };
        if index.pack_checksum() != Some(header.checksum) {
            notices.error("checksum doesn't match in pack index and bitmap");
            continue;
        }
        crate::trace2::data(
            "bitmap",
            Some(repository_id),
            "opened bitmap file",
            pack_path.as_os_str().as_bytes(),
        );
        let (objects_by_pos, positions) = build_pack_positions(&index)?;
        let source = BitmapSource::Pack { pack_path, index };
        let Some(parsed) = parse_body(data, header, hash, source, objects_by_pos, positions, notices)
        else {
            return Ok(None);
        };
        found = Some(parsed);
    }
    Ok(found)
}

/// Opens the bitmap index a repository carries, preferring the multi-pack index bitmap.
pub fn open_bitmap(odb: &Odb, repository: &Repository) -> Result<Option<BitmapIndex>> {
    let hash = odb.hash();
    let flags = odb.midx_read_flags();
    let mut directories = vec![odb.directory().0.to_path_buf()];
    directories.extend(odb.alternates());
    let use_midx = repository.config.flag("core.multipackindex")?.unwrap_or(true);
    let trace = crate::trace2::enabled();
    let mut found: Option<BitmapIndex> = None;
    for directory in &directories {
        if found.is_some() && !trace {
            break;
        }
        if found.is_none()
            && use_midx
            && let Some(index) = open_midx_bitmap(directory, repository, odb.notices(), flags, hash)?
        {
            found = Some(index);
        }
        let already = found.is_some();
        if let Some(index) =
            open_pack_bitmap_dir(directory, repository, hash, already, odb.notices())?
            && found.is_none()
        {
            found = Some(index);
        }
    }
    Ok(found)
}

pub struct BitmapWalkSummary {
    pub version: u16,
    pub entry_count: u32,
    pub table_lookup: bool,
    pub total_entries: u32,
    pub commit: Oid,
    pub bit_size: u32,
    pub checksum: u32,
    pub located_midx: Option<Oid>,
    pub located_pack: Option<PathBuf>,
}

fn object_info(odb: &Odb, oid: &Oid) -> Result<crate::odb::Info> {
    match odb.info(oid) {
        Ok(Some(info)) => Ok(info),
        Ok(None) => Err(Error::fatal(format!("unable to parse object {oid}"))),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

fn read_object(odb: &Odb, oid: &Oid) -> Result<crate::odb::Object> {
    match odb.read(oid) {
        Ok(Some(object)) => Ok(object),
        Ok(None) => Err(Error::fatal(format!("unable to parse object {oid}"))),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

fn collect_reachable(odb: &Odb, root: Oid) -> Result<Vec<(Oid, ObjectKind)>> {
    let hash = odb.hash();
    let mut reachable: Vec<(Oid, ObjectKind)> = Vec::new();
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut commits = vec![root];
    while let Some(oid) = commits.pop() {
        if !seen.insert(oid) {
            continue;
        }
        let commit = match odb.commit(&oid) {
            Ok(Some(commit)) => commit,
            Ok(None) => return Err(Error::fatal(format!("unable to parse commit {oid}"))),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        reachable.push((oid, ObjectKind::Commit));
        for parent in commit.parents.iter().rev() {
            if !seen.contains(parent) {
                commits.push(*parent);
            }
        }
        let mut trees = vec![commit.tree];
        while let Some(tree_oid) = trees.pop() {
            if !seen.insert(tree_oid) {
                continue;
            }
            reachable.push((tree_oid, ObjectKind::Tree));
            let object = read_object(odb, &tree_oid)?;
            if object.kind != ObjectKind::Tree {
                return Err(Error::fatal(format!(
                    "object '{tree_oid}': real type '{}', expected: 'tree'",
                    object.kind.name()
                )));
            }
            for entry in tree::entries(&object.data, hash) {
                let entry = entry?;
                if entry.mode == tree::Mode::GITLINK {
                    continue;
                }
                if entry.mode.is_directory() {
                    if !seen.contains(&entry.oid) {
                        trees.push(entry.oid);
                    }
                } else if seen.insert(entry.oid) {
                    let info = object_info(odb, &entry.oid)?;
                    if info.kind != ObjectKind::Blob {
                        return Err(Error::fatal(format!(
                            "object '{}': real type '{}', expected: 'blob'",
                            entry.oid,
                            info.kind.name()
                        )));
                    }
                    reachable.push((entry.oid, ObjectKind::Blob));
                }
            }
        }
    }
    Ok(reachable)
}

fn type_bitmap(bitmap: &BitmapIndex, position: usize) -> Result<ObjectKind> {
    let mut found = None;
    let mut count = 0usize;
    for (words, kind) in [
        (&bitmap.commits, ObjectKind::Commit),
        (&bitmap.trees, ObjectKind::Tree),
        (&bitmap.blobs, ObjectKind::Blob),
        (&bitmap.tags, ObjectKind::Tag),
    ] {
        if words.get(position) {
            found = Some(kind);
            count += 1;
        }
    }
    if count == 0 {
        return Err(Error::fatal(format!(
            "object '{}' not found in type bitmaps",
            bitmap.object_oid(position as u32).unwrap_or_else(|| Oid::null(bitmap.checksum.kind()))
        )));
    }
    if count > 1 {
        return Err(Error::fatal(format!(
            "object '{}' does not have a unique type",
            bitmap.object_oid(position as u32).unwrap_or_else(|| Oid::null(bitmap.checksum.kind()))
        )));
    }
    Ok(found.unwrap_or(ObjectKind::Commit))
}

/// Verifies the bitmap stored for `root` against the objects reachable from it, as
/// upstream `test_bitmap_walk`.
pub fn test_bitmap_walk(
    bitmap: &BitmapIndex,
    odb: &Odb,
    root: Oid,
) -> Result<BitmapWalkSummary> {
    let Some(entry) = bitmap.entry_for_commit(&root) else {
        return Err(Error::fatal(format!("commit '{root}' doesn't have an indexed bitmap")));
    };
    let reachable = collect_reachable(odb, root)?;
    let mut expected = Words::new();
    for (oid, kind) in &reachable {
        let Some(position) = bitmap.object_position(oid) else {
            return Err(Error::fatal(format!("object not in bitmap: '{oid}'")));
        };
        let bitmap_kind = type_bitmap(bitmap, position as usize)?;
        if bitmap_kind != *kind {
            return Err(Error::fatal(format!(
                "object '{oid}': real type '{}', expected: '{}'",
                kind.name(),
                bitmap_kind.name()
            )));
        }
        expected.set(position as usize);
    }
    if !entry.bitmap.equals(&expected) {
        return Err(Error::fatal("mismatch in bitmap results"));
    }
    let mut crc = entry.bit_size;
    for &word in entry.bitmap.raw_words() {
        for byte in word.to_le_bytes() {
            crc = crc.wrapping_shl(5).wrapping_sub(crc).wrapping_add(u32::from(byte));
        }
    }
    Ok(BitmapWalkSummary {
        version: bitmap.version,
        entry_count: bitmap.entry_count,
        table_lookup: bitmap.table_lookup,
        total_entries: bitmap.entry_count,
        commit: root,
        bit_size: entry.bit_size,
        checksum: crc,
        located_midx: bitmap.located_midx_checksum(),
        located_pack: bitmap.located_pack_path().map(|path| path.to_path_buf()),
    })
}

/// A bitmap walk over a repository's bitmap roots, with the counters trace2 reports.
#[derive(Debug)]
pub struct BitmapRootWalk {
    bitmap: BitmapIndex,
    haves: Words,
    hits: usize,
    misses: usize,
    roots_with_bitmap: usize,
    roots_without_bitmap: usize,
}

impl BitmapRootWalk {
    /// Whether the haves bitmap covers `oid`, as upstream `bitmap_has_oid_in_uninteresting`.
    pub fn haves_contain(&self, oid: &Oid) -> bool {
        self.bitmap
            .object_position(oid)
            .is_some_and(|position| self.haves.get(position as usize))
    }

    /// Reports the walk's counts to trace2 under the `bitmap` category.
    pub fn trace(&self, repository: &Repository) {
        let repository = Some(crate::trace2::RepositoryId::of(repository));
        for (key, value) in [
            ("pseudo_merges_satisfied", 0i64),
            ("pseudo_merges_cascades", 0),
            ("bitmap/hits", self.hits as i64),
            ("bitmap/misses", self.misses as i64),
            ("bitmap/roots_with_bitmap", self.roots_with_bitmap as i64),
            ("bitmap/roots_without_bitmap", self.roots_without_bitmap as i64),
        ] {
            crate::trace2::data_integer("bitmap", repository, key, value);
        }
    }
}

fn root_commit(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
    match odb.info(oid) {
        Ok(Some(info)) if info.kind == ObjectKind::Commit => Ok(Some(*oid)),
        Ok(Some(info)) if info.kind == ObjectKind::Tag => match odb.peel_tags(oid) {
            Ok(Some((peeled, object))) if object.kind == ObjectKind::Commit => Ok(Some(peeled)),
            Ok(_) => Ok(None),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        },
        Ok(_) => Ok(None),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

struct RootCounters {
    hits: usize,
    misses: usize,
    roots_with_bitmap: usize,
    roots_without_bitmap: usize,
}

fn find_root_objects(
    bitmap: &BitmapIndex,
    odb: &Odb,
    roots: &[Oid],
    counters: &mut RootCounters,
) -> Result<Words> {
    let mut base = Words::new();
    let mut initialized = false;
    let mut not_mapped: Vec<Oid> = Vec::new();
    for root in roots {
        let commit = root_commit(odb, root)?;
        let check = commit.unwrap_or(*root);
        if initialized
            && bitmap
                .object_position(&check)
                .is_some_and(|position| base.get(position as usize))
        {
            continue;
        }
        if let Some(commit) = commit {
            if let Some(entry) = bitmap.entry_for_commit(&commit) {
                if !initialized {
                    base = Words::new();
                    initialized = true;
                }
                base.or(&entry.bitmap);
                counters.hits += 1;
                continue;
            }
            counters.misses += 1;
        }
        not_mapped.push(check);
    }
    for root in not_mapped {
        let covered = initialized
            && bitmap
                .object_position(&root)
                .is_some_and(|position| base.get(position as usize));
        if covered {
            counters.roots_with_bitmap += 1;
        } else {
            counters.roots_without_bitmap += 1;
        }
    }
    Ok(base)
}

/// Computes the bitmap roots of a walk, as upstream `prepare_bitmap_walk` does before it
/// enumerates objects. `None` means the walk falls back to the normal traversal.
///
/// # Errors
///
/// Returns an error when reading the object database or the bitmap file fails.
pub fn walk_bitmap_roots(
    odb: &Odb,
    repository: &Repository,
    wants: &[Oid],
    haves: &[Oid],
    boundary: bool,
) -> Result<Option<BitmapRootWalk>> {
    let Some(bitmap) = open_bitmap(odb, repository)? else { return Ok(None) };
    if !boundary && !haves.is_empty() {
        let mut in_bitmapped_pack = false;
        for root in haves {
            let Some(commit) = root_commit(odb, root)? else { continue };
            if bitmap.object_position(&commit).is_some() {
                in_bitmapped_pack = true;
                break;
            }
        }
        if !in_bitmapped_pack {
            return Ok(None);
        }
    }
    let mut counters = RootCounters {
        hits: 0,
        misses: 0,
        roots_with_bitmap: 0,
        roots_without_bitmap: 0,
    };
    let haves_words = find_root_objects(&bitmap, odb, haves, &mut counters)?;
    let _wants = find_root_objects(&bitmap, odb, wants, &mut counters)?;
    Ok(Some(BitmapRootWalk {
        bitmap,
        haves: haves_words,
        hits: counters.hits,
        misses: counters.misses,
        roots_with_bitmap: counters.roots_with_bitmap,
        roots_without_bitmap: counters.roots_without_bitmap,
    }))
}
