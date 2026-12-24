//! Pack index files (`.idx` v1 and v2): object ids and their offsets in a pack.
//!
//! Adapted from upstream Git `packfile.c` and `pack-write.c`.

use std::fs;
use std::path::Path;

use crate::error::message;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

/// One parsed pack index. Entries stay in id order; offsets are also indexed in pack order.
pub struct PackIndex {
    entries: Vec<(Oid, u64)>,
    by_offset: Vec<(u64, Oid)>,
}

impl PackIndex {
    pub fn load(path: &Path, hash: HashKind) -> Result<Self> {
        let data = fs::read(path).map_err(|error| Error::io("unable to read pack index", path, &error))?;
        let bad = |detail: &str| {
            Error::Fatal(message([
                &"index file " as &dyn crate::error::AsBytes,
                &path as &dyn crate::error::AsBytes,
                &" is corrupt: " as _,
                &detail as _,
            ]))
        };
        let raw = hash.raw_len();
        let version = if data.starts_with(b"\xfftOc") {
            if data.len() < 8 {
                return Err(bad("too short"));
            }
            u32::from_be_bytes([data[4], data[5], data[6], data[7]])
        } else {
            1
        };
        let (oids, offsets): (Vec<Oid>, Vec<u64>) = if version == 1 {
            if data.len() < 1024 {
                return Err(bad("too short"));
            }
            let mut previous = 0u32;
            for i in 0..256 {
                let at = i * 4;
                let value = be32(&data[at..at + 4]);
                if value < previous {
                    return Err(bad("non-monotonic fanout"));
                }
                previous = value;
            }
            let n = previous as usize;
            let start = 1024usize;
            let need = start + n.saturating_mul(raw + 4) + 2 * raw;
            if data.len() < need {
                return Err(bad("truncated entries"));
            }
            let mut oids = Vec::with_capacity(n);
            let mut offsets = Vec::with_capacity(n);
            for i in 0..n {
                let at = start + i * (raw + 4);
                let offset = be32(&data[at..at + 4]) as u64;
                let oid = Oid::from_raw(hash, &data[at + 4..at + 4 + raw]).ok_or_else(|| bad("bad object id"))?;
                oids.push(oid);
                offsets.push(offset);
            }
            (oids, offsets)
        } else if version == 2 {
            if data.len() < 8 + 1024 {
                return Err(bad("too short"));
            }
            let mut previous = 0u32;
            for i in 0..256 {
                let at = 8 + i * 4;
                let value = be32(&data[at..at + 4]);
                if value < previous {
                    return Err(bad("non-monotonic fanout"));
                }
                previous = value;
            }
            let n = previous as usize;
            let names_at = 8 + 1024;
            let offsets_at = names_at + n.saturating_mul(raw) + n.saturating_mul(4);
            let large_at = offsets_at + n.saturating_mul(4);
            if data.len() < large_at + 2 * raw {
                return Err(bad("truncated entries"));
            }
            let mut oids = Vec::with_capacity(n);
            let mut offsets = Vec::with_capacity(n);
            for i in 0..n {
                let oid = Oid::from_raw(hash, &data[names_at + i * raw..names_at + (i + 1) * raw])
                    .ok_or_else(|| bad("bad object id"))?;
                let at = offsets_at + i * 4;
                let low = be32(&data[at..at + 4]);
                let offset = if low & 0x8000_0000 != 0 {
                    let index = (low & 0x7fff_ffff) as usize;
                    let at = large_at + index * 8;
                    if data.len() < at + 8 {
                        return Err(bad("large offset out of range"));
                    }
                    be64(&data[at..at + 8])
                } else {
                    low as u64
                };
                oids.push(oid);
                offsets.push(offset);
            }
            (oids, offsets)
        } else {
            return Err(bad("unsupported version"));
        };
        let entries: Vec<(Oid, u64)> = oids.into_iter().zip(offsets).collect();
        let mut by_offset: Vec<(u64, Oid)> = entries.iter().map(|&(oid, offset)| (offset, oid)).collect();
        by_offset.sort_by_key(|&(offset, _)| offset);
        Ok(Self { entries, by_offset })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (Oid, u64)> + '_ {
        self.entries.iter().copied()
    }

    pub fn lookup(&self, oid: &Oid) -> Option<u64> {
        self.entries
            .binary_search_by(|(entry, _)| entry.as_raw().cmp(oid.as_raw()))
            .ok()
            .map(|index| self.entries[index].1)
    }

    pub fn oid_at_offset(&self, offset: u64) -> Option<Oid> {
        self.by_offset
            .binary_search_by_key(&offset, |&(at, _)| at)
            .ok()
            .map(|index| self.by_offset[index].1)
    }

    /// Bytes this entry occupies in the pack: from its offset to the next entry, or to the
    /// trailing checksum for the last one. Upstream `packed_object_info` reports the same.
    pub fn disk_size(&self, offset: u64, pack_len: u64, hash: HashKind) -> u64 {
        let next = self.by_offset.partition_point(|&(at, _)| at <= offset);
        let end = self
            .by_offset
            .get(next)
            .map_or_else(|| pack_len.saturating_sub(hash.raw_len() as u64), |&(at, _)| at);
        end.saturating_sub(offset)
    }

    /// Collects ids whose lowercase hex begins with `prefix` (already lowercase).
    pub fn collect_prefix(&self, prefix: &[u8], out: &mut Vec<Oid>) {
        for &(oid, _) in &self.entries {
            if hex_starts_with(&oid, prefix) {
                out.push(oid);
            }
        }
    }
}

pub fn hex_starts_with(oid: &Oid, prefix: &[u8]) -> bool {
    let hex = oid.to_string().into_bytes();
    hex.starts_with(prefix)
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn be64(bytes: &[u8]) -> u64 {
    u64::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_be_bytes());
    }

    fn v2_index(_hash: HashKind, objects: &[(Oid, u32)]) -> Vec<u8> {
        let mut objects = objects.to_vec();
        objects.sort_by(|a, b| a.0.as_raw().cmp(b.0.as_raw()));
        let mut out = b"\xfftOc".to_vec();
        put(&mut out, 2);
        for bucket in 0..256u32 {
            let count = objects.iter().filter(|(oid, _)| u32::from(oid.as_raw()[0]) <= bucket).count() as u32;
            put(&mut out, count);
        }
        for (oid, _) in &objects {
            out.extend_from_slice(oid.as_raw());
        }
        for _ in &objects {
            put(&mut out, 0);
        }
        for (_, offset) in &objects {
            put(&mut out, *offset);
        }
        out.extend_from_slice(&[0u8; 40]);
        out
    }

    #[test]
    fn looks_up_ids_and_reports_offsets_in_pack_order() {
        let directory = std::env::temp_dir().join(format!("xgit-packidx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("test.idx");
        let a = Oid::from_hex(HashKind::Sha1, b"1000000000000000000000000000000000000000").unwrap();
        let b = Oid::from_hex(HashKind::Sha1, b"2000000000000000000000000000000000000000").unwrap();
        fs::write(&path, v2_index(HashKind::Sha1, &[(b, 100), (a, 30)])).unwrap();
        let index = PackIndex::load(&path, HashKind::Sha1).unwrap();
        assert_eq!(index.len(), 2);
        assert_eq!(index.lookup(&a), Some(30));
        assert_eq!(index.lookup(&b), Some(100));
        assert_eq!(index.oid_at_offset(100), Some(b));
        assert_eq!(index.disk_size(30, 200, HashKind::Sha1), 70);
        assert_eq!(index.disk_size(100, 200, HashKind::Sha1), 80);
        let mut found = Vec::new();
        index.collect_prefix(b"10", &mut found);
        assert_eq!(found, vec![a]);
        let _ = fs::remove_dir_all(&directory);
    }
}
