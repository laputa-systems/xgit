//! Reading just enough of `.git/index` to answer `git cat-file :<path>` and
//! `:<stage>:<path>` lookups.
//!
//! Adapted from upstream Git `read-cache.c` (`do_read_index` and `create_from_disk`).

use std::fs;
use std::path::Path;

use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

pub struct Entry {
    pub mode: u32,
    pub oid: Oid,
    pub name: Vec<u8>,
    pub stage: u8,
}

/// Returns the entry at `stage` whose path is exactly `name`.
pub fn lookup(path: &Path, hash: HashKind, name: &[u8], stage: u8) -> Result<Option<(Oid, u32)>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io("unable to read index", path, &error)),
    };
    let bad = |what: &str| Error::io("unable to read index", path, &std::io::Error::other(what));
    if data.len() < 12 + hash.raw_len() {
        return Err(bad("index file smaller than expected"));
    }
    if &data[..4] != b"DIRC" {
        return Err(bad("bad index signature"));
    }
    let version = be32(&data[4..8]);
    if !(2..=4).contains(&version) {
        return Err(bad("unsupported index version"));
    }
    let count = be32(&data[8..12]) as usize;
    let raw = hash.raw_len();
    let mut at = 12usize;
    let mut previous = Vec::new();
    for _ in 0..count {
        if at + 40 + raw + 2 > data.len() {
            return Err(bad("truncated index entry"));
        }
        let mode = be32(&data[at + 24..at + 28]);
        let oid = Oid::from_raw(hash, &data[at + 40..at + 40 + raw]).ok_or_else(|| bad("bad index oid"))?;
        let flags_at = at + 40 + raw;
        let flags = u16::from_be_bytes([data[flags_at], data[flags_at + 1]]);
        let mut name_at = flags_at + 2;
        if flags & 0x4000 != 0 {
            if name_at + 2 > data.len() {
                return Err(bad("truncated extended flags"));
            }
            name_at += 2;
        }
        let declared = (flags & 0x0fff) as usize;
        let entry_name: Vec<u8>;
        if version == 4 {
            let (strip, suffix_at) = decode_varint(&data[name_at..]).ok_or_else(|| bad("bad name varint"))?;
            let suffix_start = name_at + suffix_at;
            let suffix_end = data[suffix_start..]
                .iter()
                .position(|&byte| byte == 0)
                .map(|len| suffix_start + len)
                .ok_or_else(|| bad("unterminated v4 name"))?;
            if strip > previous.len() {
                return Err(bad("v4 name strip too large"));
            }
            let mut full = previous[..previous.len() - strip].to_vec();
            full.extend_from_slice(&data[suffix_start..suffix_end]);
            at = suffix_end + 1;
            previous.clone_from(&full);
            entry_name = full;
            let _ = declared;
        } else {
            let name_start = name_at;
            let mut name_len = declared;
            if name_len == 0x0fff {
                name_len = data[name_start..]
                    .iter()
                    .position(|&byte| byte == 0)
                    .ok_or_else(|| bad("unterminated index name"))?;
            }
            let name_end = name_start + name_len;
            if name_end > data.len() {
                return Err(bad("truncated index name"));
            }
            entry_name = data[name_start..name_end].to_vec();
            let header = name_at - at;
            let total = (header + name_len + 8) & !7;
            at += total;
            previous.clone_from(&entry_name);
        }
        if entry_name == name && stage_of(flags) == stage {
            return Ok(Some((oid, mode)));
        }
    }
    Ok(None)
}

fn stage_of(flags: u16) -> u8 {
    ((flags >> 12) & 0x3) as u8
}

fn decode_varint(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut c = *bytes.first()?;
    let mut value = u64::from(c & 127);
    let mut at = 1usize;
    while c & 128 != 0 {
        value = value.checked_add(1)?;
        if value >> 57 != 0 {
            return None;
        }
        c = *bytes.get(at)?;
        at += 1;
        value = (value << 7) + u64::from(c & 127);
    }
    usize::try_from(value).ok().map(|value| (value, at))
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_round_trip_small_values() {
        assert_eq!(decode_varint(&[0]), Some((0, 1)));
        assert_eq!(decode_varint(&[127]), Some((127, 1)));
        assert_eq!(decode_varint(&[128, 0]), Some((128, 2)));
    }
}
