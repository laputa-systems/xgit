//! The bytes of the checkout--worker protocol: the item a parent sends and the result a
//! worker returns, in the layout upstream's C structures have in memory.
//!
//! Ported from upstream `parallel-checkout.h`, `parallel-checkout.c` and
//! `builtin/checkout--worker.c`.

use std::fs::Metadata;
use std::mem::{offset_of, size_of};
use std::os::unix::fs::MetadataExt as _;

use crate::error::message;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

use super::{CrlfAction, Item, PcItemStatus};

#[repr(C)]
struct ObjectIdLayout {
    hash: [u8; 32],
    algo: u32,
}

#[repr(C)]
struct FixedLayout {
    id: usize,
    oid: ObjectIdLayout,
    ce_mode: u32,
    crlf_action: u32,
    ident: i32,
    working_tree_encoding_len: usize,
    name_len: usize,
}

#[repr(C)]
struct ResultLayout {
    id: usize,
    status: u32,
    st: libc::stat,
}

const FIXED_SIZE: usize = size_of::<FixedLayout>();
const ID_OFFSET: usize = offset_of!(FixedLayout, id);
const HASH_OFFSET: usize = offset_of!(FixedLayout, oid) + offset_of!(ObjectIdLayout, hash);
const ALGO_OFFSET: usize = offset_of!(FixedLayout, oid) + offset_of!(ObjectIdLayout, algo);
const CE_MODE_OFFSET: usize = offset_of!(FixedLayout, ce_mode);
const CRLF_ACTION_OFFSET: usize = offset_of!(FixedLayout, crlf_action);
const IDENT_OFFSET: usize = offset_of!(FixedLayout, ident);
const ENCODING_LEN_OFFSET: usize = offset_of!(FixedLayout, working_tree_encoding_len);
const NAME_LEN_OFFSET: usize = offset_of!(FixedLayout, name_len);

/// The bytes of a result before its `struct stat`; upstream `PC_ITEM_RESULT_BASE_SIZE`.
pub const RESULT_BASE_SIZE: usize = offset_of!(ResultLayout, st);
/// The bytes of a written item's result, including its `struct stat`.
pub const RESULT_SIZE: usize = size_of::<ResultLayout>();
/// The bytes of `struct stat` in the result.
pub const STAT_SIZE: usize = size_of::<libc::stat>();

fn bytes<const N: usize>(data: &[u8], offset: usize, what: &str) -> Result<[u8; N]> {
    data.get(offset..offset + N)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| Error::fatal(message([&"BUG: " as _, &what as _])))
}

fn corrupt() -> Error {
    Error::fatal("BUG: checkout worker received corrupted item")
}

/// Reads one `struct pc_item_fixed_portion` and the two strings after it. Upstream
/// `packet_to_pc_item`.
pub fn parse_item(data: &[u8], fallback_hash: HashKind) -> Result<Item> {
    if data.len() < FIXED_SIZE {
        return Err(Error::fatal(format!(
            "BUG: checkout worker received too short item (got {}B, exp {}B)",
            data.len(),
            FIXED_SIZE
        )));
    }
    let id = usize::from_ne_bytes(bytes(data, ID_OFFSET, "checkout worker item id")?);
    let hash = bytes::<32>(data, HASH_OFFSET, "checkout worker item oid")?;
    let algo = u32::from_ne_bytes(bytes(data, ALGO_OFFSET, "checkout worker item oid algorithm")?);
    let kind = match algo {
        1 => HashKind::Sha1,
        2 => HashKind::Sha256,
        _ => fallback_hash,
    };
    let oid = Oid::from_raw(kind, &hash[..kind.raw_len()]).ok_or_else(corrupt)?;
    let ce_mode = u32::from_ne_bytes(bytes(data, CE_MODE_OFFSET, "checkout worker item mode")?);
    let crlf_action = CrlfAction::from_wire(u32::from_ne_bytes(bytes(
        data,
        CRLF_ACTION_OFFSET,
        "checkout worker crlf action",
    )?))
    .ok_or_else(corrupt)?;
    let ident = i32::from_ne_bytes(bytes(data, IDENT_OFFSET, "checkout worker ident")?) != 0;
    let encoding_len = usize::from_ne_bytes(bytes(data, ENCODING_LEN_OFFSET, "checkout worker encoding length")?);
    let name_len = usize::from_ne_bytes(bytes(data, NAME_LEN_OFFSET, "checkout worker name length")?);
    let total = FIXED_SIZE.checked_add(encoding_len).and_then(|end| end.checked_add(name_len));
    if total != Some(data.len()) {
        return Err(corrupt());
    }
    let variant = &data[FIXED_SIZE..];
    let (encoding, name) = variant.split_at(encoding_len);
    Ok(Item {
        id,
        oid,
        ce_mode,
        crlf_action,
        ident,
        working_tree_encoding: (encoding_len > 0).then(|| encoding.to_vec()),
        name: name.to_vec(),
        status: PcItemStatus::Pending,
        stat: None,
    })
}

fn put(bytes: &mut [u8], offset: usize, width: usize, value: u64) {
    let raw = value.to_ne_bytes();
    let start = if cfg!(target_endian = "little") { 0 } else { raw.len() - width };
    if let Some(destination) = bytes.get_mut(offset..offset + width) {
        destination.copy_from_slice(&raw[start..start + width]);
    }
}

/// Writes `meta` as the C `struct stat` the parent process reads. The two processes run on the
/// same machine, so the fields have the layout of the C library's own structure.
pub fn encode_stat(meta: &Metadata) -> Vec<u8> {
    let mut bytes = vec![0; STAT_SIZE];
    put(&mut bytes, offset_of!(libc::stat, st_dev), size_of::<libc::dev_t>(), meta.dev());
    put(&mut bytes, offset_of!(libc::stat, st_ino), size_of::<libc::ino_t>(), meta.ino());
    put(&mut bytes, offset_of!(libc::stat, st_mode), size_of::<libc::mode_t>(), meta.mode() as u64);
    put(&mut bytes, offset_of!(libc::stat, st_nlink), size_of::<libc::nlink_t>(), meta.nlink());
    put(&mut bytes, offset_of!(libc::stat, st_uid), size_of::<libc::uid_t>(), meta.uid() as u64);
    put(&mut bytes, offset_of!(libc::stat, st_gid), size_of::<libc::gid_t>(), meta.gid() as u64);
    put(&mut bytes, offset_of!(libc::stat, st_rdev), size_of::<libc::dev_t>(), meta.rdev());
    put(&mut bytes, offset_of!(libc::stat, st_size), size_of::<libc::off_t>(), meta.size());
    put(&mut bytes, offset_of!(libc::stat, st_blocks), size_of::<libc::blkcnt_t>(), meta.blocks());
    put(&mut bytes, offset_of!(libc::stat, st_blksize), size_of::<libc::blksize_t>(), meta.blksize());
    put(&mut bytes, offset_of!(libc::stat, st_atime), size_of::<libc::time_t>(), meta.atime() as u64);
    put(&mut bytes, offset_of!(libc::stat, st_atime_nsec), size_of::<libc::c_long>(), meta.atime_nsec() as u64);
    put(&mut bytes, offset_of!(libc::stat, st_mtime), size_of::<libc::time_t>(), meta.mtime() as u64);
    put(&mut bytes, offset_of!(libc::stat, st_mtime_nsec), size_of::<libc::c_long>(), meta.mtime_nsec() as u64);
    put(&mut bytes, offset_of!(libc::stat, st_ctime), size_of::<libc::time_t>(), meta.ctime() as u64);
    put(&mut bytes, offset_of!(libc::stat, st_ctime_nsec), size_of::<libc::c_long>(), meta.ctime_nsec() as u64);
    #[cfg(target_os = "macos")]
    if let Ok(created) = meta.created()
        && let Ok(duration) = created.duration_since(std::time::UNIX_EPOCH)
    {
        put(&mut bytes, offset_of!(libc::stat, st_birthtime), size_of::<libc::time_t>(), duration.as_secs());
        put(
            &mut bytes,
            offset_of!(libc::stat, st_birthtime_nsec),
            size_of::<libc::c_long>(),
            u64::from(duration.subsec_nanos()),
        );
    }
    bytes
}

/// The payload of one result packet. A written entry carries its stat data after the base
/// fields; any other status stops at their end. Upstream `report_result`.
pub fn result_payload(id: usize, status: PcItemStatus, stat: Option<&[u8]>) -> Result<Vec<u8>> {
    let size = if status == PcItemStatus::Written { RESULT_SIZE } else { RESULT_BASE_SIZE };
    let mut out = vec![0; size];
    put(&mut out, offset_of!(ResultLayout, id), size_of::<usize>(), id as u64);
    put(&mut out, offset_of!(ResultLayout, status), 4, status as u64);
    if status == PcItemStatus::Written {
        let stat = stat.ok_or_else(|| Error::fatal("checkout worker result has no stat data"))?;
        if stat.len() != STAT_SIZE {
            return Err(Error::fatal("checkout worker result has the wrong stat size"));
        }
        out[RESULT_BASE_SIZE..].copy_from_slice(stat);
    }
    Ok(out)
}
