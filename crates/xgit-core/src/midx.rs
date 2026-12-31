//! Multi-pack-index files: reading, verifying, writing, expiring and compacting.
//!
//! Ported from upstream Git `midx.c`, `midx-write.c`, `chunk-format.c` and
//! `Documentation/technical/multi-pack-index.adoc`.

mod file;
mod verify;
mod write;

use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::Error;

pub use file::{
    Layer, MultiPackIndex, layer_for_object, load_from_chain_file, load_multi_pack_index,
    load_multi_pack_index_at, load_multi_pack_index_at_with, load_root_or_chain, open_layer,
    parse_layer, read_chain_hashes,
};
pub use verify::{verify, verify_at, verify_layer};
pub use write::{
    CompactOptions, ExpireOptions, RepackOptions, WriteOptions, compact, expire, repack, write,
};

/// Which optional chunks of a multi-pack-index to read.
#[derive(Clone, Copy, Debug)]
pub struct ReadFlags {
    /// Read the `RIDX` reverse-index chunk. Tests turn this off to exercise `.rev` files.
    pub revindex: bool,
    /// Read the `BTMP` bitmapped-packs chunk.
    pub bitmapped_packs: bool,
}

impl ReadFlags {
    pub const ALL: Self = Self { revindex: true, bitmapped_packs: true };
}

impl Default for ReadFlags {
    fn default() -> Self {
        Self::ALL
    }
}

/// Whether a multi-pack-index can provide the reverse index its bitmap needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevindexState {
    /// A reverse-index chunk of the right size, or a `.rev` sidecar, is present.
    Usable,
    /// No reverse index is available.
    Missing,
    /// The reverse-index chunk's length does not match the object count.
    WrongSize,
}

pub const MIDX_SIGNATURE: u32 = 0x4d49_4458;
pub const MIDX_VERSION_V1: u8 = 1;
pub const MIDX_VERSION_V2: u8 = 2;
pub const MIDX_BYTE_FILE_VERSION: usize = 4;
pub const MIDX_BYTE_HASH_VERSION: usize = 5;
pub const MIDX_BYTE_NUM_CHUNKS: usize = 6;
pub const MIDX_BYTE_NUM_PACKS: usize = 8;
pub const MIDX_HEADER_SIZE: usize = 12;

pub const MIDX_CHUNK_ALIGNMENT: usize = 4;
pub const MIDX_CHUNKID_PACKNAMES: u32 = 0x504e_414d;
pub const MIDX_CHUNKID_BITMAPPEDPACKS: u32 = 0x4254_4d50;
pub const MIDX_CHUNKID_OIDFANOUT: u32 = 0x4f49_4446;
pub const MIDX_CHUNKID_OIDLOOKUP: u32 = 0x4f49_444c;
pub const MIDX_CHUNKID_OBJECTOFFSETS: u32 = 0x4f4f_4646;
pub const MIDX_CHUNKID_LARGEOFFSETS: u32 = 0x4c4f_4646;
pub const MIDX_CHUNKID_REVINDEX: u32 = 0x5249_4458;
pub const MIDX_CHUNKID_BASE: u32 = 0x4241_5345;
pub const MIDX_CHUNK_OFFSET_WIDTH: usize = 8;
pub const MIDX_LARGE_OFFSET_NEEDED: u32 = 0x8000_0000;
pub const MIDX_CHUNK_FANOUT_SIZE: usize = 4 * 256;
pub const MIDX_CHUNK_LARGE_OFFSET_WIDTH: usize = 8;

pub fn oid_version(hash: HashKind) -> u8 {
    match hash {
        HashKind::Sha1 => 1,
        HashKind::Sha256 => 2,
    }
}

pub fn midx_filename(objects_dir: &Path) -> PathBuf {
    objects_dir.join("pack").join("multi-pack-index")
}

pub fn midx_chain_dirname(objects_dir: &Path) -> PathBuf {
    objects_dir.join("pack").join("multi-pack-index.d")
}

pub fn midx_chain_filename(objects_dir: &Path) -> PathBuf {
    midx_chain_dirname(objects_dir).join("multi-pack-index-chain")
}

pub fn midx_filename_ext(objects_dir: &Path, hash: &Oid, ext: &str) -> PathBuf {
    let name = format!("multi-pack-index-{}.{}", hash, ext);
    objects_dir.join("pack").join(name)
}

pub fn midx_sidecar_path(objects_dir: &Path, checksum: &Oid, has_chain: bool, ext: &str) -> PathBuf {
    if has_chain {
        split_midx_filename_ext(objects_dir, checksum, ext)
    } else {
        midx_filename_ext(objects_dir, checksum, ext)
    }
}

pub fn split_midx_filename_ext(objects_dir: &Path, hash: &Oid, ext: &str) -> PathBuf {
    let name = format!("multi-pack-index-{}.{}", hash, ext);
    midx_chain_dirname(objects_dir).join(name)
}

/// The repository state a multi-pack-index command works in, beyond the object directory.
pub struct Context<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub hash: HashKind,
    pub objects_dir: PathBuf,
    pub notices: &'a Notices,
}

pub fn checksum_valid(hash: HashKind, data: &[u8]) -> bool {
    let raw = hash.raw_len();
    if data.len() < raw {
        return false;
    }
    let (body, trailer) = data.split_at(data.len() - raw);
    let mut hasher = hash.hasher();
    hasher.update(body);
    hasher.finish().ok().is_some_and(|oid| trailer == oid.as_raw())
}

/// Upstream `cmp_idx_or_pack_name`: matches "foo.idx" against "foo.pack" or "foo.idx".
pub fn cmp_idx_or_pack_name(idx_or_pack_name: &[u8], idx_name: &[u8]) -> std::cmp::Ordering {
    let mut a = idx_or_pack_name;
    let mut b = idx_name;
    while !b.is_empty() && !a.is_empty() && b[0] == a[0] {
        a = &a[1..];
        b = &b[1..];
    }
    if b == b"idx" && a == b"pack" {
        return std::cmp::Ordering::Equal;
    }
    a.cmp(b)
}

pub(crate) fn be32(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

pub(crate) fn be64(data: &[u8], at: usize) -> Option<u64> {
    let bytes = data.get(at..at + 8)?;
    Some(u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

pub(crate) fn unsupported_version(version: i64) -> Error {
    Error::fatal(format!("unknown MIDX version: {version}"))
}
