use std::fs;
use std::path::{Path, PathBuf};

use crate::error::errno_text;
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

use super::{
    MIDX_BYTE_FILE_VERSION, MIDX_BYTE_HASH_VERSION, MIDX_BYTE_NUM_CHUNKS, MIDX_BYTE_NUM_PACKS,
    MIDX_CHUNKID_BITMAPPEDPACKS, MIDX_CHUNKID_LARGEOFFSETS, MIDX_CHUNKID_OBJECTOFFSETS,
    MIDX_CHUNKID_OIDFANOUT, MIDX_CHUNKID_OIDLOOKUP, MIDX_CHUNKID_PACKNAMES,
    MIDX_CHUNKID_REVINDEX, MIDX_CHUNK_ALIGNMENT, MIDX_CHUNK_FANOUT_SIZE,
    MIDX_CHUNK_LARGE_OFFSET_WIDTH, MIDX_CHUNK_OFFSET_WIDTH, MIDX_HEADER_SIZE,
    MIDX_LARGE_OFFSET_NEEDED, MIDX_SIGNATURE, MIDX_VERSION_V1, MIDX_VERSION_V2, cmp_idx_or_pack_name,
    midx_chain_filename, midx_filename, oid_version, split_midx_filename_ext, ReadFlags,
};

#[derive(Clone, Debug)]
pub struct Layer {
    pub data: Vec<u8>,
    pub checksum: Oid,
    pub version: u8,
    pub num_chunks: u8,
    pub num_packs: u32,
    pub num_objects: u32,
    pub pack_names: Vec<Vec<u8>>,
    oid_fanout: usize,
    oid_lookup: usize,
    object_offsets: usize,
    large_offsets: Option<(usize, usize)>,
    revindex: Option<(usize, usize)>,
    btmp: Option<(usize, usize)>,
    pub num_objects_in_base: u32,
    pub num_packs_in_base: u32,
    pub path: PathBuf,
    pub from_chain: bool,
}

#[derive(Clone, Copy, Debug)]
struct Chunk {
    id: u32,
    offset: usize,
    size: usize,
}

fn chunk_range(chunks: &[Chunk], id: u32) -> Option<(usize, usize)> {
    chunks.iter().find(|chunk| chunk.id == id).map(|chunk| (chunk.offset, chunk.size))
}

impl Layer {
    pub fn fanout(&self, bucket: usize) -> Option<u32> {
        super::be32(&self.data, self.oid_fanout + 4 * bucket)
    }

    pub fn oid_at(&self, pos: u32) -> Option<Oid> {
        if pos >= self.num_objects {
            return None;
        }
        let raw = self.checksum.kind().raw_len();
        let at = self.oid_lookup + raw * pos as usize;
        Oid::from_raw(self.checksum.kind(), self.data.get(at..at + raw)?)
    }

    pub fn pack_int_id_at(&self, pos: u32) -> Result<Option<u32>> {
        if pos >= self.num_objects {
            return Ok(None);
        }
        let at = self.object_offsets + MIDX_CHUNK_OFFSET_WIDTH * pos as usize;
        let Some(id) = super::be32(&self.data, at) else { return Ok(None) };
        if id >= self.num_packs {
            return Err(Error::fatal(format!("bad pack-int-id: {id} ({} total packs)", self.num_packs)));
        }
        Ok(Some(id))
    }

    pub fn offset_at(&self, pos: u32) -> Result<Option<u64>> {
        if pos >= self.num_objects {
            return Ok(None);
        }
        let at = self.object_offsets + MIDX_CHUNK_OFFSET_WIDTH * pos as usize + 4;
        let Some(mut offset32) = super::be32(&self.data, at) else { return Ok(None) };
        if let Some((start, size)) = self.large_offsets
            && offset32 & MIDX_LARGE_OFFSET_NEEDED != 0
        {
            offset32 ^= MIDX_LARGE_OFFSET_NEEDED;
            let entries = size / MIDX_CHUNK_LARGE_OFFSET_WIDTH;
            if offset32 as usize >= entries {
                return Err(Error::fatal("multi-pack-index large offset out of bounds"));
            }
            let value = super::be64(&self.data, start + MIDX_CHUNK_LARGE_OFFSET_WIDTH * offset32 as usize)
                .ok_or_else(|| Error::fatal("multi-pack-index large offset out of bounds"))?;
            return Ok(Some(value));
        }
        Ok(Some(u64::from(offset32)))
    }

    pub fn revindex_chunk(&self) -> Option<(usize, usize)> {
        self.revindex
    }

    pub fn revindex_first(&self) -> Option<u32> {
        let (start, size) = self.revindex?;
        if size < 4 {
            return None;
        }
        super::be32(&self.data, start)
    }

    pub fn contains_oid(&self, oid: &Oid) -> bool {
        self.find_in_layer(oid).is_some()
    }

    pub fn btmp_chunk(&self) -> Option<(usize, usize)> {
        self.btmp
    }

    pub fn btmp_values(&self, local_pack_id: u32) -> Option<(u32, u32)> {
        let (start, size) = self.btmp?;
        if (local_pack_id as usize + 1) * 8 > size {
            return None;
        }
        let at = start + local_pack_id as usize * 8;
        Some((super::be32(&self.data, at)?, super::be32(&self.data, at + 4)?))
    }

    pub(crate) fn find_in_layer(&self, oid: &Oid) -> Option<u32> {
        let raw = oid.as_raw();
        let bucket = usize::from(raw[0]);
        let mut low = bucket.checked_sub(1).and_then(|b| self.fanout(b)).unwrap_or(0) as usize;
        let mut high = self.fanout(bucket)? as usize;
        while low < high {
            let middle = low + (high - low) / 2;
            let here = self.oid_at(middle as u32)?;
            match here.as_raw().cmp(raw) {
                std::cmp::Ordering::Less => low = middle + 1,
                _ => high = middle,
            }
        }
        (low < self.num_objects as usize && self.oid_at(low as u32)?.as_raw() == raw)
            .then_some(low as u32)
    }
}

#[derive(Clone, Debug)]
pub struct MultiPackIndex {
    /// Oldest layer first; a standalone MIDX has one layer.
    pub layers: Vec<Layer>,
    pub hash: HashKind,
    pub has_chain: bool,
}

impl MultiPackIndex {
    pub fn tip(&self) -> Option<&Layer> {
        self.layers.last()
    }

    pub fn num_objects(&self) -> u32 {
        self.layers.iter().map(|layer| layer.num_objects).sum()
    }

    pub fn num_packs(&self) -> u32 {
        self.layers.iter().map(|layer| layer.num_packs).sum()
    }

    pub fn find_oid(&self, oid: &Oid) -> Option<u32> {
        for layer in self.layers.iter().rev() {
            if let Some(local) = layer.find_in_layer(oid) {
                return Some(layer.num_objects_in_base + local);
            }
        }
        None
    }

    pub fn contains_oid(&self, oid: &Oid) -> bool {
        self.find_oid(oid).is_some()
    }

    pub fn object_oid(&self, global: u32) -> Option<Oid> {
        let mut pos = global;
        let layer = layer_for_object(self, &mut pos);
        layer.oid_at(pos)
    }

    pub fn object_pack_id(&self, global: u32) -> Result<Option<u32>> {
        let mut pos = global;
        let layer = layer_for_object(self, &mut pos);
        Ok(layer.pack_int_id_at(pos)?.map(|id| layer.num_packs_in_base + id))
    }

    pub fn object_offset(&self, global: u32) -> Result<Option<u64>> {
        let mut pos = global;
        let layer = layer_for_object(self, &mut pos);
        layer.offset_at(pos)
    }

    pub fn pack_name(&self, global_pack_id: u32) -> Option<&[u8]> {
        for layer in &self.layers {
            if global_pack_id >= layer.num_packs_in_base
                && global_pack_id < layer.num_packs_in_base + layer.num_packs
            {
                return layer
                    .pack_names
                    .get((global_pack_id - layer.num_packs_in_base) as usize)
                    .map(Vec::as_slice);
            }
        }
        None
    }

    pub fn layer_index(&self, checksum: &str) -> Option<usize> {
        self.layers.iter().position(|layer| layer.checksum.to_string() == checksum)
    }

    /// Whether the tip layer carries a bitmapped-packs chunk.
    pub(crate) fn btmp_chunk_present(&self) -> bool {
        self.tip().is_some_and(|layer| layer.btmp_chunk().is_some())
    }

    /// The `(bitmap_pos, bitmap_nr)` of a pack in the multi-pack bitmap order.
    pub(crate) fn pack_btmp(&self, global_pack_id: u32) -> Option<(u32, u32)> {
        for layer in &self.layers {
            if global_pack_id >= layer.num_packs_in_base
                && global_pack_id < layer.num_packs_in_base + layer.num_packs
            {
                return layer.btmp_values(global_pack_id - layer.num_packs_in_base);
            }
        }
        None
    }

    pub fn contains_pack(&self, idx_or_pack_name: &[u8]) -> bool {
        self.layers.iter().any(|layer| {
            layer
                .pack_names
                .iter()
                .any(|name| cmp_idx_or_pack_name(idx_or_pack_name, name).is_eq())
        })
    }

    /// Whether this index can supply the reverse index a multi-pack bitmap requires.
    pub fn revindex_state(&self, objects_dir: &Path) -> super::RevindexState {
        let tip = self.tip();
        let num_objects = self.num_objects() as usize;
        if let Some((_, size)) = tip.and_then(Layer::revindex_chunk) {
            if size != num_objects * 4 {
                return super::RevindexState::WrongSize;
            }
            return super::RevindexState::Usable;
        }
        let Some(tip) = tip else { return super::RevindexState::Missing };
        let sidecar = if self.has_chain {
            split_midx_filename_ext(objects_dir, &tip.checksum, "rev")
        } else {
            super::midx_filename_ext(objects_dir, &tip.checksum, "rev")
        };
        if sidecar.is_file() {
            super::RevindexState::Usable
        } else {
            super::RevindexState::Missing
        }
    }
}

pub fn layer_for_object<'a>(midx: &'a MultiPackIndex, pos: &mut u32) -> &'a Layer {
    let mut index = midx.layers.len() - 1;
    while *pos < midx.layers[index].num_objects_in_base {
        index -= 1;
    }
    let layer = &midx.layers[index];
    *pos -= layer.num_objects_in_base;
    layer
}

fn parse_toc(
    data: &[u8],
    toc_offset: usize,
    toc_length: usize,
    alignment: usize,
    raw: usize,
    notices: &Notices,
) -> Option<Vec<Chunk>> {
    if data.len() < raw {
        return None;
    }
    let end_limit = data.len() - raw;
    let mut at = toc_offset;
    let mut chunks = Vec::with_capacity(toc_length);
    for _ in 0..toc_length {
        if at + 12 > data.len() {
            notices.error("chunk lookup table is truncated");
            return None;
        }
        let id = super::be32(data, at)?;
        let offset = super::be64(data, at + 4)?;
        if id == 0 {
            notices.error("terminating chunk id appears earlier than expected");
            return None;
        }
        if offset % alignment as u64 != 0 {
            notices.error(format!("chunk id {id:x} not {alignment}-byte aligned"));
            return None;
        }
        let next = match super::be64(data, at + 16) {
            Some(next) => next,
            None => {
                notices.error("chunk lookup table is truncated");
                return None;
            }
        };
        if next < offset || next > end_limit as u64 {
            notices.error(format!("improper chunk offset(s) {offset:x} and {next:x}"));
            return None;
        }
        if chunks.iter().any(|chunk: &Chunk| chunk.id == id) {
            notices.error(format!("duplicate chunk ID {id:x} found"));
            return None;
        }
        chunks.push(Chunk { id, offset: offset as usize, size: (next - offset) as usize });
        at += 12;
    }
    let Some(id) = super::be32(data, at) else {
        notices.error("chunk lookup table is truncated");
        return None;
    };
    if id != 0 {
        notices.error(format!("final chunk has non-zero id {id:x}"));
        return None;
    }
    Some(chunks)
}

fn required_chunk_error(name: &str) -> Error {
    Error::fatal(format!("multi-pack-index required {name} chunk missing or corrupted"))
}

pub fn parse_layer(
    data: Vec<u8>,
    path: PathBuf,
    hash: HashKind,
    notices: &Notices,
    from_chain: bool,
) -> Result<Option<Layer>> {
    parse_layer_at(data, path.clone(), path, hash, notices, from_chain, ReadFlags::ALL)
}

fn parse_layer_at(
    data: Vec<u8>,
    path: PathBuf,
    display: PathBuf,
    hash: HashKind,
    notices: &Notices,
    from_chain: bool,
    flags: ReadFlags,
) -> Result<Option<Layer>> {
    let raw = hash.raw_len();
    if data.len() < MIDX_HEADER_SIZE + raw {
        notices.error(format!("multi-pack-index file {} is too small", display.display()));
        return Ok(None);
    }
    let signature = super::be32(&data, 0).unwrap_or(0);
    if signature != MIDX_SIGNATURE {
        return Err(Error::fatal(format!(
            "multi-pack-index signature 0x{signature:08x} does not match signature 0x{MIDX_SIGNATURE:08x}"
        )));
    }
    let version = data[MIDX_BYTE_FILE_VERSION];
    if version != MIDX_VERSION_V1 && version != MIDX_VERSION_V2 {
        return Err(Error::fatal(format!("multi-pack-index version {version} not recognized")));
    }
    let hash_version = data[MIDX_BYTE_HASH_VERSION];
    let expected = oid_version(hash);
    if hash_version != expected {
        notices.error(format!(
            "multi-pack-index hash version {hash_version} does not match version {expected}"
        ));
        return Ok(None);
    }
    let num_chunks = data[MIDX_BYTE_NUM_CHUNKS];
    let num_packs = super::be32(&data, MIDX_BYTE_NUM_PACKS).unwrap_or(0);
    let Some(chunks) = parse_toc(
        &data,
        MIDX_HEADER_SIZE,
        usize::from(num_chunks),
        MIDX_CHUNK_ALIGNMENT,
        raw,
        notices,
    ) else {
        return Ok(None);
    };

    let Some((pack_names_start, pack_names_size)) = chunk_range(&chunks, MIDX_CHUNKID_PACKNAMES) else {
        return Err(required_chunk_error("pack-name"));
    };
    let mut pack_names = Vec::with_capacity(num_packs as usize);
    let mut cursor = 0usize;
    let pack_names_blob = &data[pack_names_start..pack_names_start + pack_names_size];
    for _ in 0..num_packs {
        let Some(end) = pack_names_blob[cursor..].iter().position(|&byte| byte == 0) else {
            return Err(Error::fatal("multi-pack-index pack-name chunk is too short"));
        };
        pack_names.push(pack_names_blob[cursor..cursor + end].to_vec());
        cursor += end + 1;
    }
    if version == MIDX_VERSION_V1 {
        for index in 1..pack_names.len() {
            if pack_names[index] <= pack_names[index - 1] {
                let previous = String::from_utf8_lossy(&pack_names[index - 1]);
                let current = String::from_utf8_lossy(&pack_names[index]);
                return Err(Error::fatal(format!(
                    "multi-pack-index pack names out of order: '{previous}' before '{current}'"
                )));
            }
        }
    }

    let Some((fanout_start, fanout_size)) = chunk_range(&chunks, MIDX_CHUNKID_OIDFANOUT) else {
        return Err(required_chunk_error("OID fanout"));
    };
    if fanout_size != MIDX_CHUNK_FANOUT_SIZE {
        notices.error("multi-pack-index OID fanout is of the wrong size");
        return Err(required_chunk_error("OID fanout"));
    }
    for bucket in 0..255 {
        let one = super::be32(&data, fanout_start + bucket * 4).unwrap_or(0);
        let two = super::be32(&data, fanout_start + (bucket + 1) * 4).unwrap_or(0);
        if one > two {
            notices.error(format!(
                "oid fanout out of order: fanout[{bucket}] = {one:x} > {two:x} = fanout[{}]",
                bucket + 1
            ));
            return Err(required_chunk_error("OID fanout"));
        }
    }
    let num_objects = super::be32(&data, fanout_start + 255 * 4).unwrap_or(0);

    let Some((oid_lookup, oid_lookup_size)) = chunk_range(&chunks, MIDX_CHUNKID_OIDLOOKUP) else {
        return Err(required_chunk_error("OID lookup"));
    };
    if oid_lookup_size != raw * num_objects as usize {
        notices.error("multi-pack-index OID lookup chunk is the wrong size");
        return Err(required_chunk_error("OID lookup"));
    }
    let Some((object_offsets, object_offsets_size)) = chunk_range(&chunks, MIDX_CHUNKID_OBJECTOFFSETS)
    else {
        return Err(required_chunk_error("object offsets"));
    };
    if object_offsets_size != MIDX_CHUNK_OFFSET_WIDTH * num_objects as usize {
        notices.error("multi-pack-index object offset chunk is the wrong size");
        return Err(required_chunk_error("object offsets"));
    }

    let checksum = Oid::from_raw(hash, &data[data.len() - raw..])
        .ok_or_else(|| Error::fatal("multi-pack-index checksum has the wrong length"))?;
    let large_offsets = chunk_range(&chunks, MIDX_CHUNKID_LARGEOFFSETS);
    if let Some((_, size)) = large_offsets {
        let entries = size / MIDX_CHUNK_LARGE_OFFSET_WIDTH;
        for pos in 0..num_objects {
            let at = object_offsets + MIDX_CHUNK_OFFSET_WIDTH * pos as usize + 4;
            let Some(offset32) = super::be32(&data, at) else { break };
            if offset32 & MIDX_LARGE_OFFSET_NEEDED != 0
                && (offset32 ^ MIDX_LARGE_OFFSET_NEEDED) as usize >= entries
            {
                return Err(Error::fatal("multi-pack-index large offset out of bounds"));
            }
        }
    }
    Ok(Some(Layer {
        data,
        checksum,
        version,
        num_chunks,
        num_packs,
        num_objects,
        pack_names,
        oid_fanout: fanout_start,
        oid_lookup,
        object_offsets,
        large_offsets,
        revindex: flags.revindex.then(|| chunk_range(&chunks, MIDX_CHUNKID_REVINDEX)).flatten(),
        btmp: flags.bitmapped_packs.then(|| chunk_range(&chunks, MIDX_CHUNKID_BITMAPPEDPACKS)).flatten(),
        num_objects_in_base: 0,
        num_packs_in_base: 0,
        path,
        from_chain,
    }))
}

pub fn open_layer(
    path: &Path,
    hash: HashKind,
    notices: &Notices,
    from_chain: bool,
) -> Result<Option<Layer>> {
    open_layer_at(path, path, hash, notices, from_chain, ReadFlags::ALL)
}

fn open_layer_at(
    path: &Path,
    display: &Path,
    hash: HashKind,
    notices: &Notices,
    from_chain: bool,
    flags: ReadFlags,
) -> Result<Option<Layer>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            notices.error(format!(
                "failed to read {}: {}",
                display.display(),
                errno_text(&error)
            ));
            return Ok(None);
        }
    };
    parse_layer_at(data, path.to_path_buf(), display.to_path_buf(), hash, notices, from_chain, flags)
}

pub fn read_chain_hashes(objects_dir: &Path, hash: HashKind) -> Result<Vec<Oid>> {
    let path = midx_chain_filename(objects_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io("failed to read", &path, &error)),
    };
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut hashes = Vec::new();
    for line in bytes.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let Some(oid) = Oid::from_hex(hash, line) else {
            return Err(Error::fatal("invalid multi-pack-index chain"));
        };
        hashes.push(oid);
    }
    Ok(hashes)
}

pub fn load_from_chain_file(
    objects_dir: &Path,
    hash: HashKind,
    notices: &Notices,
) -> Result<Option<MultiPackIndex>> {
    load_from_chain_file_at(objects_dir, objects_dir, hash, notices, ReadFlags::ALL)
}

fn load_from_chain_file_at(
    objects_dir: &Path,
    display_dir: &Path,
    hash: HashKind,
    notices: &Notices,
    flags: ReadFlags,
) -> Result<Option<MultiPackIndex>> {
    let chain_path = midx_chain_filename(objects_dir);
    let display_chain = midx_chain_filename(display_dir);
    let bytes = match fs::read(&chain_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            notices.error(format!("failed to read {}: {}", display_chain.display(), errno_text(&error)));
            return Ok(None);
        }
    };
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() < hash.hex_len() {
        notices.warning("multi-pack-index chain file too small");
        return Ok(None);
    }
    let mut layers: Vec<Layer> = Vec::new();
    let mut objects_in_base = 0u32;
    let mut packs_in_base = 0u32;
    let mut valid = true;
    for raw_line in bytes.split(|&byte| byte == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            continue;
        }
        let Some(oid) = Oid::from_hex(hash, line) else {
            notices.warning(format!(
                "invalid multi-pack-index chain: line '{}' not a hash",
                String::from_utf8_lossy(line)
            ));
            valid = false;
            break;
        };
        let path = split_midx_filename_ext(objects_dir, &oid, "midx");
        let display = split_midx_filename_ext(display_dir, &oid, "midx");
        let mut layer = match open_layer_at(&path, &display, hash, notices, true, flags)? {
            Some(layer) => layer,
            None => {
                valid = false;
                break;
            }
        };
        let Some(next_objects) = objects_in_base.checked_add(layer.num_objects) else {
            notices.warning("object count in base MIDX too high");
            valid = false;
            break;
        };
        let Some(next_packs) = packs_in_base.checked_add(layer.num_packs) else {
            notices.warning("pack count in base MIDX too high");
            valid = false;
            break;
        };
        layer.num_objects_in_base = objects_in_base;
        layer.num_packs_in_base = packs_in_base;
        objects_in_base = next_objects;
        packs_in_base = next_packs;
        layers.push(layer);
    }
    if !valid {
        notices.warning("unable to find all multi-pack index files");
    }
    if layers.is_empty() {
        return Ok(None);
    }
    Ok(Some(MultiPackIndex { layers, hash, has_chain: true }))
}

pub fn load_multi_pack_index(
    objects_dir: &Path,
    hash: HashKind,
    notices: &Notices,
) -> Result<Option<MultiPackIndex>> {
    load_multi_pack_index_at(objects_dir, objects_dir, hash, notices)
}

/// Loads the multi-pack-index in `objects_dir`, naming files relative to `display_dir` in
/// diagnostics.
pub fn load_multi_pack_index_at(
    objects_dir: &Path,
    display_dir: &Path,
    hash: HashKind,
    notices: &Notices,
) -> Result<Option<MultiPackIndex>> {
    load_multi_pack_index_at_with(objects_dir, display_dir, hash, notices, ReadFlags::ALL)
}

pub fn load_multi_pack_index_at_with(
    objects_dir: &Path,
    display_dir: &Path,
    hash: HashKind,
    notices: &Notices,
    flags: ReadFlags,
) -> Result<Option<MultiPackIndex>> {
    let root = midx_filename(objects_dir);
    let display_root = midx_filename(display_dir);
    if let Some(layer) = open_layer_at(&root, &display_root, hash, notices, false, flags)? {
        return Ok(Some(MultiPackIndex { layers: vec![layer], hash, has_chain: false }));
    }
    load_from_chain_file_at(objects_dir, display_dir, hash, notices, flags)
}

pub fn load_root_or_chain(
    objects_dir: &Path,
    hash: HashKind,
    notices: &Notices,
) -> Result<Option<MultiPackIndex>> {
    load_multi_pack_index(objects_dir, hash, notices)
}
