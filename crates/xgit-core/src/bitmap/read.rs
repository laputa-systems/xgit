//! Reading pack and multi-pack bitmap indexes.
//!
//! Ported from upstream Git `pack-bitmap.c`, `pack-revindex.c` and `ewah/ewah_io.c`.

use std::collections::{BinaryHeap, HashMap, HashSet};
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
const BITMAP_OPT_PSEUDO_MERGES: u16 = 0x20;
const BITMAP_LOOKUP_TABLE_TRIPLET_WIDTH: usize = 16;
const MAX_XOR_OFFSET: usize = 160;
const RIDX_SIGNATURE: [u8; 4] = *b"RIDX";

/// One pack in the bitmapped-packs chunk of a multi-pack-index.
#[derive(Debug)]
pub(crate) struct BitmappedPack {
    pub(crate) pack_id: u32,
    pub(crate) name: Vec<u8>,
    pub(crate) path: PathBuf,
    pub(crate) bitmap_pos: u32,
    pub(crate) bitmap_nr: u32,
}

#[derive(Debug)]
pub struct BitmapEntry {
    pub commit_pos: u32,
    pub xor_offset: u8,
    pub flags: u8,
    pub bit_size: u32,
    pub bitmap: Words,
}

/// One pseudo-merge stored in the bitmap file.
#[derive(Debug)]
pub struct PseudoMerge {
    /// Offset of the pseudo-merge's commits bitmap in the `.bitmap` file.
    pub at: u64,
    /// Bitmap of the commits this pseudo-merge joins.
    pub commits: Words,
    /// Bitmap of the objects reachable from those commits.
    pub bitmap: Words,
}

/// Where a commit's pseudo-merges live in the pseudo-merge section.
#[derive(Debug)]
pub enum PseudoCommitTarget {
    /// The offset of the single pseudo-merge containing the commit.
    Single(u64),
    /// The offsets of every pseudo-merge containing the commit.
    Extended(Vec<u64>),
}

/// One entry of the pseudo-merge lookup table, ordered by commit bit position.
#[derive(Debug)]
pub struct PseudoCommitEntry {
    pub commit_pos: u32,
    pub target: PseudoCommitTarget,
}

#[derive(Debug)]
pub enum BitmapSource {
    Pack { pack_path: PathBuf, index: PackIndex },
    Midx { objects_dir: PathBuf, midx: MultiPackIndex, revindex: Vec<u32> },
}

#[derive(Debug)]
pub struct BitmapIndex {
    pub source: BitmapSource,
    /// The bitmap index of the MIDX layer preceding this one, when this
    /// index belongs to an incremental MIDX chain.
    base: Option<Box<BitmapIndex>>,
    /// Global bitmap position of this layer's first object in the chain.
    num_objects_in_base: u32,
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
    pub pseudo_merges: Vec<PseudoMerge>,
    pub pseudo_commits: Vec<PseudoCommitEntry>,
}

impl BitmapIndex {
    /// Total number of objects covered by this layer and its base layers.
    pub(crate) fn object_count(&self) -> u32 {
        self.num_objects_in_base + self.objects_by_pos.len() as u32
    }

    pub fn len(&self) -> u32 {
        self.object_count()
    }

    pub fn is_empty(&self) -> bool {
        self.object_count() == 0
    }

    fn total_entry_count(&self) -> u32 {
        self.entry_count + self.base.as_deref().map_or(0, BitmapIndex::total_entry_count)
    }

    pub fn object_oid(&self, position: u32) -> Option<Oid> {
        if position < self.num_objects_in_base {
            return self.base.as_deref()?.object_oid(position);
        }
        self.objects_by_pos.get((position - self.num_objects_in_base) as usize).copied()
    }

    pub fn object_position(&self, oid: &Oid) -> Option<u32> {
        self.positions
            .get(oid)
            .copied()
            .or_else(|| self.base.as_deref().and_then(|base| base.object_position(oid)))
    }

    fn layer_for_position(&self, position: u32) -> Option<&BitmapIndex> {
        if position < self.num_objects_in_base {
            return self.base.as_deref()?.layer_for_position(position);
        }
        (position < self.object_count()).then_some(self)
    }

    pub fn object_kind_at(&self, position: u32) -> Option<ObjectKind> {
        let layer = self.layer_for_position(position)?;
        let mut found = None;
        for (words, kind) in [
            (&layer.commits, ObjectKind::Commit),
            (&layer.trees, ObjectKind::Tree),
            (&layer.blobs, ObjectKind::Blob),
            (&layer.tags, ObjectKind::Tag),
        ] {
            if words.get(position as usize) {
                if found.is_some() {
                    return None;
                }
                found = Some(kind);
            }
        }
        found
    }

    fn find_entry_for_commit(&self, oid: &Oid) -> Option<(&BitmapEntry, &BitmapIndex)> {
        if let Some(at) = self.entries_by_oid.get(oid)
            && let Some(entry) = self.entries.get(*at)
        {
            return Some((entry, self));
        }
        self.base.as_deref()?.find_entry_for_commit(oid)
    }

    pub fn entry_for_commit(&self, oid: &Oid) -> Option<&BitmapEntry> {
        self.find_entry_for_commit(oid).map(|(entry, _)| entry)
    }

    fn oldest_layer(&self) -> &BitmapIndex {
        let mut layer = self;
        while let Some(base) = layer.base.as_deref() {
            layer = base;
        }
        layer
    }

    /// The MIDX reverse index of every layer, oldest first, mapping global
    /// bitmap position to global MIDX object position.
    pub(crate) fn midx_revindex_flat(&self) -> Option<Vec<u32>> {
        let mut layers = Vec::new();
        let mut current = Some(self);
        while let Some(layer) = current {
            layers.push(layer);
            current = layer.base.as_deref();
        }
        layers.reverse();
        let mut values = Vec::new();
        for layer in layers {
            match &layer.source {
                BitmapSource::Midx { revindex, .. } => values.extend_from_slice(revindex),
                BitmapSource::Pack { .. } => return None,
            }
        }
        Some(values)
    }

    /// The pack a single-pack reuse may copy wholesale, as upstream `midx_preferred_pack`
    /// or the pack carrying a pack bitmap selects it.
    pub fn reuse_pack_path(&self) -> Option<PathBuf> {
        match &self.source {
            BitmapSource::Pack { pack_path, .. } => Some(pack_path.clone()),
            BitmapSource::Midx { .. } => {
                let oldest = self.oldest_layer();
                let BitmapSource::Midx { objects_dir, midx, revindex } = &oldest.source else {
                    return None;
                };
                let first = *revindex.first()?;
                let pack_id = midx.object_pack_id(first).ok().flatten()?;
                let name = midx.pack_name(pack_id)?;
                Some(pack_path_from_name(objects_dir, name))
            }
        }
    }

    /// The preferred pack of a multi-pack bitmap, as upstream `midx_preferred_pack`.
    pub(crate) fn midx_preferred_pack_id(&self) -> Option<u32> {
        match &self.source {
            BitmapSource::Pack { .. } => None,
            BitmapSource::Midx { .. } => {
                let oldest = self.oldest_layer();
                let BitmapSource::Midx { midx, revindex, .. } = &oldest.source else {
                    return None;
                };
                let first = *revindex.first()?;
                midx.object_pack_id(first).ok().flatten()
            }
        }
    }

    /// Every pack of a multi-pack bitmap in the BTMP chunk; None for a pack bitmap or a MIDX without it.
    pub(crate) fn midx_bitmapped_packs(&self) -> Option<Vec<BitmappedPack>> {
        let BitmapSource::Midx { objects_dir, midx, .. } = &self.source else {
            return None;
        };
        if !midx.btmp_chunk_present() {
            return None;
        }
        let mut packs = Vec::new();
        for pack_id in 0..midx.num_packs() {
            let name = midx.pack_name(pack_id)?.to_vec();
            let (bitmap_pos, bitmap_nr) = midx.pack_btmp(pack_id)?;
            let path = pack_path_from_name(objects_dir, &name);
            packs.push(BitmappedPack { pack_id, name, path, bitmap_pos, bitmap_nr });
        }
        Some(packs)
    }

    pub fn located_midx_checksum(&self) -> Option<Oid> {
        match &self.source {
            BitmapSource::Midx { .. } => Some(self.checksum),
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

fn read_be64(data: &[u8], at: usize) -> Option<u64> {
    let bytes = data.get(at..at + 8)?;
    Some(u64::from_be_bytes(bytes.try_into().ok()?))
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
    midx: &MultiPackIndex,
    revindex: &[u32],
    base_objects: u32,
    notices: &Notices,
) -> Option<(Vec<Oid>, HashMap<Oid, u32>)> {
    let mut objects = Vec::with_capacity(revindex.len());
    let mut positions = HashMap::with_capacity(revindex.len());
    for (position, &value) in revindex.iter().enumerate() {
        let Some(oid) = midx.object_oid(value) else {
            notices.error(format!("corrupt ewah bitmap: commit index {value} out of range"));
            return None;
        };
        objects.push(oid);
        positions.insert(oid, base_objects + position as u32);
    }
    Some((objects, positions))
}

#[allow(clippy::too_many_arguments)]
fn parse_pseudo_merges(
    data: &[u8],
    index_end: usize,
    body_start: usize,
    notices: &Notices,
) -> Option<(Vec<PseudoMerge>, Vec<PseudoCommitEntry>)> {
    if 8 > index_end.checked_sub(body_start)? {
        notices.error("corrupted bitmap index file (too short to fit pseudo-merge table header)");
        return None;
    }
    let table_size = usize::try_from(read_be64(data, index_end - 8)?).ok()?;
    if table_size > index_end - body_start {
        notices.error("corrupted bitmap index file (too short to fit pseudo-merge table)");
        return None;
    }
    let start = index_end - table_size;
    if table_size < 24 {
        notices.error("corrupted bitmap index file, pseudo-merge table too short");
        return None;
    }
    let nr = read_be32(data, index_end - 24)?;
    let commits_nr = read_be32(data, index_end - 20)?;
    let lookup_offset = usize::try_from(read_be64(data, index_end - 16)?).ok()?;
    let positions_size = (nr as usize).checked_mul(8)?.checked_add(24)?;
    if positions_size > table_size {
        notices.error("corrupted bitmap index file, pseudo-merge table too short");
        return None;
    }
    let positions_at = index_end - 24 - nr as usize * 8;
    let mut offsets = Vec::with_capacity(nr as usize);
    for index in 0..nr as usize {
        offsets.push(read_be64(data, positions_at + index * 8)?);
    }
    let mut merges = Vec::with_capacity(offsets.len());
    for at in offsets {
        let mut cursor = usize::try_from(at).ok()?;
        let commits = match Words::decode_checked(data, &mut cursor) {
            Ok(words) => words,
            Err(text) => {
                notices.error(text);
                return None;
            }
        };
        let bitmap = match Words::decode_checked(data, &mut cursor) {
            Ok(words) => words,
            Err(text) => {
                notices.error(text);
                return None;
            }
        };
        merges.push(PseudoMerge { at, commits, bitmap });
    }
    let commits_start = start.checked_add(lookup_offset)?;
    let lookup_bytes = (commits_nr as usize).checked_mul(12)?;
    if commits_start.checked_add(lookup_bytes)?.checked_sub(start)? > table_size {
        notices.error("corrupted bitmap index file, pseudo-merge table too short");
        return None;
    }
    let mut lookup = Vec::with_capacity(commits_nr as usize);
    for index in 0..commits_nr as usize {
        let at = commits_start + index * 12;
        let commit_pos = read_be32(data, at)?;
        let raw_offset = read_be64(data, at + 4)?;
        let target = if raw_offset & (1u64 << 63) != 0 {
            let ext_at = usize::try_from(raw_offset & !(1u64 << 63)).ok()?;
            if ext_at >= data.len() {
                notices.error(format!(
                    "extended pseudo-merge read out-of-bounds ({ext_at} >= {})",
                    data.len()
                ));
                return None;
            }
            if ext_at + 4 >= data.len() {
                notices.error(format!(
                    "extended pseudo-merge entry is too short ({} >= {})",
                    ext_at + 4,
                    data.len()
                ));
                return None;
            }
            let count = read_be32(data, ext_at)? as usize;
            let mut offsets = Vec::with_capacity(count);
            for slot in 0..count {
                let ofs = read_be64(data, ext_at + 4 + slot * 8)?;
                if usize::try_from(ofs).is_ok_and(|ofs| ofs < data.len()) {
                    offsets.push(ofs);
                } else {
                    notices.error(format!(
                        "out-of-bounds read: ({ofs} >= {})",
                        data.len()
                    ));
                    return None;
                }
            }
            PseudoCommitTarget::Extended(offsets)
        } else {
            PseudoCommitTarget::Single(raw_offset)
        };
        lookup.push(PseudoCommitEntry { commit_pos, target });
    }
    Some((merges, lookup))
}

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
    let mut index_end = data_end;
    if header.options & BITMAP_OPT_HASH_CACHE != 0 {
        let cache_size = objects_by_pos.len().checked_mul(4)?;
        if cache_size > index_end.checked_sub(header.size)? {
            notices.error("corrupted bitmap index file (too short to fit hash cache)");
            return None;
        }
        index_end -= cache_size;
    }
    if table_lookup {
        let table_size = (header.entry_count as usize).checked_mul(BITMAP_LOOKUP_TABLE_TRIPLET_WIDTH)?;
        if table_size > index_end.checked_sub(header.size)? {
            notices.error("corrupted bitmap index file (too short to fit lookup table)");
            return None;
        }
        index_end -= table_size;
    }
    let (pseudo_merges, pseudo_commits) = if header.options & BITMAP_OPT_PSEUDO_MERGES != 0 {
        parse_pseudo_merges(&data, index_end, header.size, notices)?
    } else {
        (Vec::new(), Vec::new())
    };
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
        base: None,
        num_objects_in_base: 0,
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
        pseudo_merges,
        pseudo_commits,
    })
}

fn open_midx_bitmap_layer(
    objects_dir: &Path,
    repository: &Repository,
    notices: &Notices,
    hash: HashKind,
    midx: &MultiPackIndex,
    layer_index: usize,
) -> Result<Option<BitmapIndex>> {
    let Some(layer) = midx.layers.get(layer_index) else { return Ok(None) };
    let checksum = layer.checksum;
    let num_objects = layer.num_objects;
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

    let chunk_values = layer.revindex_chunk().and_then(|(start, size)| {
        if size != num_objects as usize * 4 {
            notices.error("multi-pack-index reverse-index chunk is the wrong size");
            return None;
        }
        let mut values = Vec::with_capacity(num_objects as usize);
        for index in 0..num_objects as usize {
            values.push(read_be32(&layer.data, start + index * 4)?);
        }
        Some(values)
    });
    let revindex = if let Some(values) = chunk_values {
        trace2_source(repository, b"midx");
        values
    } else {
        trace2_source(repository, b"rev");
        let rev_path = midx::midx_sidecar_path(objects_dir, &checksum, has_chain, "rev");
        let Some(values) = read_revindex_file(&rev_path, hash, num_objects, notices) else {
            notices.warning("multi-pack bitmap is missing required reverse index");
            return Ok(None);
        };
        values
    };
    for pack_id in 0..layer.num_packs_in_base + layer.num_packs {
        let Some(name) = midx.pack_name(pack_id) else { continue };
        let idx_path = objects_dir.join("pack").join(std::ffi::OsStr::from_bytes(name));
        let pack_path = pack_path_from_name(objects_dir, name);
        if !idx_path.is_file() || !pack_path.is_file() {
            let mut text = b"could not open pack ".to_vec();
            text.extend_from_slice(name);
            notices.warning(text);
            return Ok(None);
        }
    }
    let Some((objects_by_pos, positions)) =
        build_midx_positions(midx, &revindex, layer.num_objects_in_base, notices)
    else {
        return Ok(None);
    };
    let source = BitmapSource::Midx {
        objects_dir: objects_dir.to_path_buf(),
        midx: midx.clone(),
        revindex,
    };
    let Some(mut parsed) = parse_body(data, header, hash, source, objects_by_pos, positions, notices)
    else {
        return Ok(None);
    };
    parsed.num_objects_in_base = layer.num_objects_in_base;
    if layer_index > 0 {
        let Some(base) = open_midx_bitmap_layer(
            objects_dir,
            repository,
            notices,
            hash,
            midx,
            layer_index - 1,
        )?
        else {
            notices.warning("could not open bitmap for base MIDX");
            return Ok(None);
        };
        parsed.base = Some(Box::new(base));
    }
    Ok(Some(parsed))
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
    let Some(tip_index) = midx.layers.len().checked_sub(1) else { return Ok(None) };
    open_midx_bitmap_layer(
        objects_dir,
        repository,
        notices,
        hash,
        &midx,
        tip_index,
    )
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
    let mut layer = bitmap;
    let pos = position as u32;
    while pos < layer.num_objects_in_base {
        layer = layer.base.as_deref().ok_or_else(|| {
            Error::fatal(format!(
                "object '{}' not found in type bitmaps",
                bitmap.object_oid(pos).unwrap_or_else(|| Oid::null(bitmap.checksum.kind()))
            ))
        })?;
    }
    let mut found = None;
    let mut count = 0usize;
    for (words, kind) in [
        (&layer.commits, ObjectKind::Commit),
        (&layer.trees, ObjectKind::Tree),
        (&layer.blobs, ObjectKind::Blob),
        (&layer.tags, ObjectKind::Tag),
    ] {
        if words.get(position) {
            found = Some(kind);
            count += 1;
        }
    }
    if count == 0 {
        return Err(Error::fatal(format!(
            "object '{}' not found in type bitmaps",
            bitmap.object_oid(pos).unwrap_or_else(|| Oid::null(bitmap.checksum.kind()))
        )));
    }
    if count > 1 {
        return Err(Error::fatal(format!(
            "object '{}' does not have a unique type",
            bitmap.object_oid(pos).unwrap_or_else(|| Oid::null(bitmap.checksum.kind()))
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
    let Some((entry, found)) = bitmap.find_entry_for_commit(&root) else {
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
        total_entries: bitmap.total_entry_count(),
        commit: root,
        bit_size: entry.bit_size,
        checksum: crc,
        located_midx: found.located_midx_checksum(),
        located_pack: found.located_pack_path().map(|path| path.to_path_buf()),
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

/// Counters upstream `prepare_bitmap_walk` reports to trace2.
#[derive(Debug, Default)]
pub struct BitmapWalkCounters {
    pub hits: i64,
    pub misses: i64,
    pub roots_with_bitmap: i64,
    pub roots_without_bitmap: i64,
    pub pseudo_merges_satisfied: i64,
    pub pseudo_merges_cascades: i64,
}

impl BitmapWalkCounters {
    /// Reports every counter under the `bitmap` trace2 category.
    pub fn trace(&self, repository: &Repository) {
        let repository = Some(crate::trace2::RepositoryId::of(repository));
        for (key, value) in [
            ("pseudo_merges_satisfied", self.pseudo_merges_satisfied),
            ("pseudo_merges_cascades", self.pseudo_merges_cascades),
            ("bitmap/hits", self.hits),
            ("bitmap/misses", self.misses),
            ("bitmap/roots_with_bitmap", self.roots_with_bitmap),
            ("bitmap/roots_without_bitmap", self.roots_without_bitmap),
        ] {
            crate::trace2::data_integer("bitmap", repository, key, value);
        }
    }
}

struct PseudoWalk<'a> {
    bitmap: &'a BitmapIndex,
    odb: &'a Odb,
    satisfied: Vec<bool>,
    positions: HashMap<Oid, u32>,
    counters: BitmapWalkCounters,
}

impl<'a> PseudoWalk<'a> {
    fn new(bitmap: &'a BitmapIndex, odb: &'a Odb) -> Self {
        Self {
            bitmap,
            odb,
            satisfied: vec![false; bitmap.pseudo_merges.len()],
            positions: HashMap::new(),
            counters: BitmapWalkCounters::default(),
        }
    }

    fn kind(&self, oid: &Oid) -> Result<Option<ObjectKind>> {
        match self.odb.info(oid) {
            Ok(Some(info)) => Ok(Some(info.kind)),
            Ok(None) => Ok(None),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn commit_of(&self, oid: &Oid) -> Result<Option<crate::odb::Commit>> {
        let mut current = *oid;
        match self.kind(&current)? {
            Some(ObjectKind::Commit) => {}
            Some(ObjectKind::Tag) => match self.odb.peel_tags(&current) {
                Ok(Some((peeled, object))) if object.kind == ObjectKind::Commit => current = peeled,
                Ok(_) => return Ok(None),
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            },
            _ => return Ok(None),
        }
        match self.odb.commit(&current) {
            Ok(commit) => Ok(commit),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn ensure_position(&mut self, oid: &Oid) -> u32 {
        if let Some(position) = self.bitmap.object_position(oid) {
            return position;
        }
        if let Some(&position) = self.positions.get(oid) {
            return position;
        }
        let position = self.bitmap.object_count() + self.positions.len() as u32;
        self.positions.insert(*oid, position);
        position
    }

    fn walk_contains(&self, base: &Words, oid: &Oid) -> bool {
        self.bitmap
            .object_position(oid)
            .is_some_and(|position| base.get(position as usize))
    }

    fn unsatisfy_all(&mut self) {
        self.satisfied.fill(false);
    }

    fn merge_index_at(&self, offset: u64) -> Option<usize> {
        self.bitmap
            .pseudo_merges
            .binary_search_by_key(&offset, |merge| merge.at)
            .ok()
    }

    fn apply_merge(&mut self, index: usize, result: &mut Words) -> bool {
        if self.satisfied[index] {
            return false;
        }
        let merge = &self.bitmap.pseudo_merges[index];
        if !merge.commits.is_subset_of(result) {
            return false;
        }
        let bitmap = merge.bitmap.clone();
        result.or(&bitmap);
        self.satisfied[index] = true;
        true
    }

    fn cascade(&mut self, result: &mut Words, mut roots: Option<&mut Words>) -> i64 {
        let mut any = true;
        let mut satisfied = 0i64;
        while any {
            any = false;
            for index in 0..self.bitmap.pseudo_merges.len() {
                if self.satisfied[index] {
                    continue;
                }
                let subset = match &roots {
                    Some(roots) => self.bitmap.pseudo_merges[index].commits.is_subset_of(roots),
                    None => self.bitmap.pseudo_merges[index].commits.is_subset_of(result),
                };
                if !subset {
                    continue;
                }
                let bitmap = self.bitmap.pseudo_merges[index].bitmap.clone();
                result.or(&bitmap);
                if let Some(roots) = roots.as_deref_mut() {
                    roots.or(&bitmap);
                }
                self.satisfied[index] = true;
                any = true;
                satisfied += 1;
            }
        }
        satisfied
    }

    fn apply_for_commit(&mut self, result: &mut Words, commit_pos: u32) -> i64 {
        let Ok(at) = self
            .bitmap
            .pseudo_commits
            .binary_search_by_key(&commit_pos, |entry| entry.commit_pos)
        else {
            return 0;
        };
        let targets: Vec<u64> = match &self.bitmap.pseudo_commits[at].target {
            PseudoCommitTarget::Single(offset) => vec![*offset],
            PseudoCommitTarget::Extended(offsets) => offsets.clone(),
        };
        let mut satisfied = 0i64;
        for offset in targets {
            let Some(index) = self.merge_index_at(offset) else { continue };
            if self.apply_merge(index, result) {
                satisfied += 1;
            }
        }
        if satisfied > 0 {
            self.cascade(result, None);
        }
        satisfied
    }

    fn should_include(
        &mut self,
        result: &mut Words,
        oid: &Oid,
        seen: Option<&Words>,
    ) -> bool {
        let position = self.ensure_position(oid);
        if let Some(seen) = seen
            && seen.get(position as usize)
        {
            return false;
        }
        if result.get(position as usize) {
            return false;
        }
        if let Some(entry) = self.bitmap.entry_for_commit(oid) {
            let bitmap = entry.bitmap.clone();
            self.counters.hits += 1;
            result.or(&bitmap);
            return false;
        }
        self.counters.misses += 1;
        result.set(position as usize);
        let satisfied = self.apply_for_commit(result, position);
        if satisfied != 0 {
            self.counters.pseudo_merges_satisfied += satisfied;
            return false;
        }
        true
    }

    fn fill_in(&mut self, result: &mut Words, pending: &[Oid], seen: Option<&Words>) -> Result<()> {
        let mut heap: BinaryHeap<(i64, Oid)> = BinaryHeap::new();
        let mut queued: HashSet<Oid> = HashSet::new();
        let mut blocked: HashSet<Oid> = HashSet::new();
        for oid in pending {
            let commit = self.commit_of(oid)?;
            let Some(commit) = commit else { continue };
            let mut key = *oid;
            match self.kind(oid)? {
                Some(ObjectKind::Commit) => {}
                Some(ObjectKind::Tag) => {
                    match self.odb.peel_tags(oid) {
                        Ok(Some((peeled, _))) => key = peeled,
                        Ok(None) => continue,
                        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                        Err(ReadError::Failed(error)) => return Err(error),
                    }
                }
                _ => continue,
            }
            if queued.insert(key) {
                heap.push((commit.date, key));
            }
        }
        while let Some((_, oid)) = heap.pop() {
            let commit = self.commit_of(&oid)?;
            let Some(commit) = commit else { continue };
            if !self.should_include(result, &oid, seen) {
                for parent in &commit.parents {
                    blocked.insert(*parent);
                }
                continue;
            }
            for parent in &commit.parents {
                if blocked.contains(parent) {
                    continue;
                }
                if !queued.insert(*parent) {
                    continue;
                }
                if let Some(parent_commit) = self.commit_of(parent)? {
                    heap.push((parent_commit.date, *parent));
                }
            }
        }
        Ok(())
    }

    fn find_objects(&mut self, roots: &[Oid], seen: Option<&Words>) -> Result<Words> {
        self.unsatisfy_all();
        let mut base: Option<Words> = None;
        if !self.bitmap.pseudo_merges.is_empty() {
            let mut roots_bitmap = Words::new();
            for oid in roots {
                if let Some(position) = self.bitmap.object_position(oid) {
                    roots_bitmap.set(position as usize);
                }
            }
            let mut base_words = Words::new();
            let satisfied = self.cascade(&mut base_words, Some(&mut roots_bitmap));
            if satisfied > 0 {
                self.counters.pseudo_merges_cascades += 1;
                self.counters.pseudo_merges_satisfied += satisfied;
            }
            base = Some(base_words);
        }
        let mut existing_bitmaps = false;
        let mut not_mapped: Vec<Oid> = Vec::new();
        for oid in roots {
            if let Some(base_words) = &base
                && let Some(position) = self.bitmap.object_position(oid)
                && base_words.get(position as usize)
            {
                continue;
            }
            if self.kind(oid)? == Some(ObjectKind::Commit) {
                if let Some(entry) = self.bitmap.entry_for_commit(oid) {
                    let bitmap = entry.bitmap.clone();
                    self.counters.hits += 1;
                    let base_words = base.get_or_insert_with(Words::new);
                    base_words.or(&bitmap);
                    existing_bitmaps = true;
                    continue;
                }
            }
            not_mapped.push(*oid);
        }
        if not_mapped.is_empty() {
            return Ok(base.unwrap_or_default());
        }
        if existing_bitmaps {
            let base_words = base.get_or_insert_with(Words::new);
            let satisfied = self.cascade(base_words, None);
            if satisfied > 0 {
                self.counters.pseudo_merges_cascades += 1;
                self.counters.pseudo_merges_satisfied += satisfied;
            }
        }
        let mut pending: Vec<Oid> = Vec::new();
        for oid in &not_mapped {
            let covered = match (&base, self.bitmap.object_position(oid)) {
                (Some(base_words), Some(position)) => base_words.get(position as usize),
                _ => false,
            };
            if covered {
                self.counters.roots_with_bitmap += 1;
            } else {
                self.counters.roots_without_bitmap += 1;
                pending.push(*oid);
            }
        }
        let mut result = base.unwrap_or_default();
        if !pending.is_empty() {
            self.fill_in(&mut result, &pending, seen)?;
        }
        Ok(result)
    }

    fn find_boundary_objects(&mut self, roots: &[Oid]) -> Result<Words> {
        let mut base = Words::new();
        if !self.bitmap.pseudo_merges.is_empty() {
            let mut roots_bitmap = Words::new();
            for oid in roots {
                if let Some(position) = self.bitmap.object_position(oid) {
                    roots_bitmap.set(position as usize);
                }
            }
            let satisfied = self.cascade(&mut base, Some(&mut roots_bitmap));
            if satisfied > 0 {
                self.counters.pseudo_merges_cascades += 1;
                self.counters.pseudo_merges_satisfied += satisfied;
            }
        }
        let mut any_missing = false;
        let mut existing_bitmaps = false;
        for oid in roots {
            if self.kind(oid)? != Some(ObjectKind::Commit) {
                continue;
            }
            if self.walk_contains(&base, oid) {
                continue;
            }
            if let Some(entry) = self.bitmap.entry_for_commit(oid) {
                let bitmap = entry.bitmap.clone();
                self.counters.hits += 1;
                base.or(&bitmap);
                existing_bitmaps = true;
                continue;
            }
            self.counters.misses += 1;
            any_missing = true;
        }
        if !any_missing {
            return Ok(base);
        }
        if existing_bitmaps {
            let satisfied = self.cascade(&mut base, None);
            if satisfied > 0 {
                self.counters.pseudo_merges_cascades += 1;
                self.counters.pseudo_merges_satisfied += satisfied;
            }
        }
        Ok(base)
    }
}

fn split_roots(
    odb: &Odb,
    pending: &[(Oid, bool)],
) -> Result<Option<(Vec<Oid>, Vec<Oid>)>> {
    let mut wants: Vec<Oid> = Vec::new();
    let mut haves: Vec<Oid> = Vec::new();
    for &(oid, uninteresting) in pending {
        let mut current = oid;
        let flag = uninteresting;
        loop {
            let kind = match odb.info(&current) {
                Ok(Some(info)) => info.kind,
                Ok(None) => return Ok(None),
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            if flag {
                haves.push(current);
            } else {
                wants.push(current);
            }
            if kind != ObjectKind::Tag {
                break;
            }
            let object = match odb.read(&current) {
                Ok(Some(object)) => object,
                Ok(None) => return Ok(None),
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            let Some(tag) = crate::odb::Tag::parse(&current, &object.data)? else {
                return Ok(None);
            };
            current = tag.target;
        }
    }
    wants.reverse();
    haves.reverse();
    Ok(Some((wants, haves)))
}

/// Walks the bitmap index the way upstream `prepare_bitmap_walk` does, counting the bitmap and
/// pseudo-merge events trace2 reports, without changing the revision output.
///
/// `pending` holds the revision's pending objects in the order they were added, paired with
/// whether they are marked uninteresting. Returns `None` when the walk would not use bitmaps.
///
/// # Errors
///
/// Returns an error when reading an object or the bitmap fails.
pub fn bitmap_walk_counters(
    odb: &Odb,
    bitmap: &BitmapIndex,
    pending: &[(Oid, bool)],
    boundary: bool,
) -> Result<Option<BitmapWalkCounters>> {
    let Some((wants, haves)) = split_roots(odb, pending)? else { return Ok(None) };
    if !boundary && !haves.is_empty() {
        let mut in_bitmapped_pack = false;
        for oid in &haves {
            if bitmap.object_position(oid).is_some() {
                in_bitmapped_pack = true;
                break;
            }
        }
        if !in_bitmapped_pack {
            return Ok(None);
        }
    }
    if wants.is_empty() {
        return Ok(None);
    }
    let mut walk = PseudoWalk::new(bitmap, odb);
    let haves_bitmap = if haves.is_empty() {
        None
    } else if boundary {
        Some(walk.find_boundary_objects(&haves)?)
    } else {
        Some(walk.find_objects(&haves, None)?)
    };
    let _wants_bitmap = walk.find_objects(&wants, haves_bitmap.as_ref())?;
    Ok(Some(walk.counters))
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
