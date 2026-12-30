//! The bytes of the checkout--worker protocol: the item a parent sends and the result a
//! worker returns, in the layout upstream's C structures have in memory.
//!
//! Ported from upstream `parallel-checkout.h`, `parallel-checkout.c` and
//! `builtin/checkout--worker.c`.

use std::fs::Metadata;
use std::mem::{offset_of, size_of};
use std::os::unix::fs::MetadataExt as _;

use crate::error::message;
use crate::index::Stat;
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
pub fn parse_item(data: &[u8]) -> Result<Item> {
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
        _ => return Err(corrupt()),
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

/// The fixed bytes before the two strings of an item, for the size check in
/// `is_eligible_for_parallel_checkout`.
pub(super) fn fixed_size() -> usize {
    FIXED_SIZE
}

/// Writes one item as upstream `send_one_item` sends it. `name` and the encoding are the two
/// strings after the fixed portion.
pub(super) fn encode_item(item: &Item) -> Vec<u8> {
    let encoding: &[u8] = item.working_tree_encoding.as_deref().unwrap_or_default();
    let mut out = vec![0; FIXED_SIZE + encoding.len() + item.name.len()];
    put(&mut out, ID_OFFSET, size_of::<usize>(), item.id as u64);
    let hash = item.oid.as_raw();
    out[HASH_OFFSET..HASH_OFFSET + hash.len()].copy_from_slice(hash);
    let algo = match item.oid.kind() {
        HashKind::Sha1 => 1,
        HashKind::Sha256 => 2,
    };
    put(&mut out, ALGO_OFFSET, 4, algo);
    put(&mut out, CE_MODE_OFFSET, 4, item.ce_mode as u64);
    put(&mut out, CRLF_ACTION_OFFSET, 4, item.crlf_action.wire() as u64);
    put(&mut out, IDENT_OFFSET, 4, u64::from(item.ident));
    put(&mut out, ENCODING_LEN_OFFSET, size_of::<usize>(), encoding.len() as u64);
    put(&mut out, NAME_LEN_OFFSET, size_of::<usize>(), item.name.len() as u64);
    let strings = &mut out[FIXED_SIZE..];
    strings[..encoding.len()].copy_from_slice(encoding);
    strings[encoding.len()..].copy_from_slice(&item.name);
    out
}

fn take(bytes: &[u8], offset: usize, width: usize, what: &str) -> Result<u64> {
    let Some(field) = bytes.get(offset..offset + width) else {
        return Err(Error::fatal(message([&"BUG: " as _, &what as _])));
    };
    let mut raw = [0_u8; 8];
    if cfg!(target_endian = "little") {
        raw[..width].copy_from_slice(field);
    } else {
        raw[8 - width..].copy_from_slice(field);
    }
    Ok(u64::from_ne_bytes(raw))
}

/// Reads the `struct stat` a worker sent back into the fields the index keeps. Upstream
/// `parse_and_save_result` copies the structure; the parent and worker share its layout.
pub(super) fn decode_stat(bytes: &[u8]) -> Result<Stat> {
    if bytes.len() != STAT_SIZE {
        return Err(Error::fatal("BUG: checkout worker result has the wrong stat size"));
    }
    let get = |offset: usize, width: usize, what: &str| take(bytes, offset, width, what);
    let size = get(offset_of!(libc::stat, st_size), size_of::<libc::off_t>(), "stat size")?;
    Ok(Stat {
        changed: (
            get(offset_of!(libc::stat, st_ctime), size_of::<libc::time_t>(), "stat ctime")? as u32,
            get(offset_of!(libc::stat, st_ctime_nsec), size_of::<libc::c_long>(), "stat ctime nsec")? as u32,
        ),
        modified: (
            get(offset_of!(libc::stat, st_mtime), size_of::<libc::time_t>(), "stat mtime")? as u32,
            get(offset_of!(libc::stat, st_mtime_nsec), size_of::<libc::c_long>(), "stat mtime nsec")? as u32,
        ),
        device: get(offset_of!(libc::stat, st_dev), size_of::<libc::dev_t>(), "stat dev")? as u32,
        inode: get(offset_of!(libc::stat, st_ino), size_of::<libc::ino_t>(), "stat ino")? as u32,
        user: get(offset_of!(libc::stat, st_uid), size_of::<libc::uid_t>(), "stat uid")? as u32,
        group: get(offset_of!(libc::stat, st_gid), size_of::<libc::gid_t>(), "stat gid")? as u32,
        size: match size as u32 {
            0 if size != 0 => 0x8000_0000,
            size => size,
        },
    })
}

/// Reads one result packet. Upstream `parse_and_save_result`.
pub(super) fn decode_result(data: &[u8]) -> Result<(usize, PcItemStatus, Option<Stat>)> {
    if data.len() < RESULT_BASE_SIZE {
        return Err(Error::fatal(format!(
            "BUG: too short result from checkout worker (got {}B, exp >={}B)",
            data.len(),
            RESULT_BASE_SIZE
        )));
    }
    let id = usize::from_ne_bytes(bytes(data, offset_of!(ResultLayout, id), "checkout worker result id")?);
    let status = match u32::from_ne_bytes(bytes(data, offset_of!(ResultLayout, status), "checkout worker result status")?) {
        1 => PcItemStatus::Written,
        2 => PcItemStatus::Collided,
        3 => PcItemStatus::Failed,
        _ => return Err(Error::fatal("BUG: checkout worker result has an unknown status")),
    };
    let stat = if status == PcItemStatus::Written {
        if data.len() != RESULT_SIZE {
            return Err(Error::fatal(format!(
                "BUG: wrong result size from checkout worker (got {}B, exp {}B)",
                data.len(),
                RESULT_SIZE
            )));
        }
        Some(decode_stat(&data[RESULT_BASE_SIZE..])?)
    } else {
        if data.len() != RESULT_BASE_SIZE {
            return Err(Error::fatal(format!(
                "BUG: wrong result size from checkout worker (got {}B, exp {}B)",
                data.len(),
                RESULT_BASE_SIZE
            )));
        }
        None
    };
    Ok((id, status, stat))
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
