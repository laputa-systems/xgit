//! Pack index files, versions 1 and 2: which objects a pack holds and where.
//!
//! The tables are read in place. Every access is bounds-checked, so a corrupt index gives
//! an error or no entry, never a wrong read.

mod write;

use std::cell::OnceCell;
use std::fmt;
use std::fs;
use std::io::Read;
use std::ops::Range;
use std::path::Path;

use crate::error::message;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

#[doc(inline)]
pub use write::{Contents, Duplicates, IndexOptions, Packed};

const MAGIC: [u8; 4] = *b"\xfftOc";
const FANOUT: usize = 256 * 4;
const V2_HEADER: usize = 8;
const LARGE_OFFSET: u32 = 1 << 31;

/// The first hex digits of an object id: one digit up to a full id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OidPrefix {
    low: Oid,
    digits: usize,
}

impl OidPrefix {
    /// Returns None unless hex holds one to a full id's number of hex digits.
    pub fn from_hex(kind: HashKind, hex: &[u8]) -> Option<Self> {
        if hex.is_empty() || hex.len() > kind.hex_len() {
            return None;
        }
        let mut padded = hex.to_vec();
        padded.resize(kind.hex_len(), b'0');
        Some(Self { low: Oid::from_hex(kind, &padded)?, digits: hex.len() })
    }

    /// The first digits hex digits of oid. More digits than the id has mean all of them.
    pub fn of(oid: &Oid, digits: usize) -> Self {
        let digits = digits.clamp(1, oid.kind().hex_len());
        let mut raw = oid.as_raw().to_vec();
        for (at, byte) in raw.iter_mut().enumerate() {
            match digits.saturating_sub(at * 2) {
                0 => *byte = 0,
                1 => *byte &= 0xf0,
                _ => {}
            }
        }
        Self { low: Oid::from_raw(oid.kind(), &raw).unwrap_or(*oid), digits }
    }

    /// The smallest id with this prefix.
    pub fn low(&self) -> &Oid {
        &self.low
    }

    /// How many hex digits the prefix has.
    pub fn digits(&self) -> usize {
        self.digits
    }

    pub fn matches(&self, oid: &Oid) -> bool {
        oid.kind() == self.low.kind() && common_digits(oid, &self.low) >= self.digits
    }
}

/// How many leading hex digits two ids share.
pub fn common_digits(a: &Oid, b: &Oid) -> usize {
    let (a, b) = (a.as_raw(), b.as_raw());
    match a.iter().zip(b).position(|(a, b)| a != b) {
        Some(at) => at * 2 + usize::from(a[at] >> 4 == b[at] >> 4),
        None => a.len().min(b.len()) * 2,
    }
}

/// The layout of an index file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Version {
    One,
    Two,
}

impl Version {
    pub fn number(self) -> u32 {
        match self {
            Self::One => 1,
            Self::Two => 2,
        }
    }
}

/// One pack index. Positions run from 0 in id order.
pub struct PackIndex {
    data: Vec<u8>,
    hash: HashKind,
    version: Version,
    count: u32,
    /// The path as messages show it.
    name: Vec<u8>,
    by_offset: OnceCell<Vec<(u64, u32)>>,
}

impl fmt::Debug for PackIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.name.escape_ascii().to_string();
        f.debug_struct("PackIndex").field("name", &name).field("len", &self.count).finish_non_exhaustive()
    }
}

impl PackIndex {
    pub fn open(path: &Path, hash: HashKind) -> Result<Self> {
        let data = fs::read(path).map_err(|e| Error::io("unable to read pack index", path, &e))?;
        Self::parse(path, data, hash)
    }

    /// Checks the header, the fan-out table and the file size. The trailing checksum is
    /// left to fsck and verify-pack, as upstream does.
    pub fn parse(path: &Path, data: Vec<u8>, hash: HashKind) -> Result<Self> {
        let fail = |parts: [&str; 2]| Error::failed(message([&parts[0] as _, &path as _, &parts[1] as _]));
        let trailer = 2 * hash.raw_len();
        if data.len() < FANOUT + trailer {
            return Err(fail(["index file ", " is too small"]));
        }
        let version = if data.starts_with(&MAGIC) {
            match read_u32(&data, 4) {
                Some(2) => Version::Two,
                number => {
                    let number = number.unwrap_or_default();
                    let text = format!(
                        " is version {number} and is not supported by this binary \
                         (try upgrading GIT to a newer version)"
                    );
                    return Err(fail(["index file ", &text]));
                }
            }
        } else {
            Version::One
        };
        let mut index =
            Self { data, hash, version, count: 0, name: message([&path as _]), by_offset: OnceCell::new() };
        let mut previous = 0;
        for bucket in 0..256 {
            let total = index.fanout(bucket).ok_or_else(|| fail(["index file ", " is too small"]))?;
            if total < previous {
                return Err(fail(["non-monotonic index ", ""]));
            }
            previous = total;
        }
        index.count = previous;

        let count = u64::from(previous);
        let raw = hash.raw_len() as u64;
        let size = index.data.len() as u64;
        match version {
            Version::One if size != (FANOUT + trailer) as u64 + count * (raw + 4) => {
                Err(fail(["wrong index v1 file size in ", ""]))
            }
            Version::Two => {
                let least = (V2_HEADER + FANOUT + trailer) as u64 + count * (raw + 4 + 4);
                let most = least + count.saturating_sub(1) * 8;
                if size < least || size > most {
                    return Err(fail(["wrong index v2 file size in ", ""]));
                }
                Ok(index)
            }
            Version::One => Ok(index),
        }
    }

    pub fn hash(&self) -> HashKind {
        self.hash
    }

    pub fn version(&self) -> Version {
        self.version
    }

    /// The offsets, sorted, that a 64-bit field holds although 32 bits were enough.
    pub fn anomalous_offsets(&self) -> Result<Vec<u32>> {
        let mut found = Vec::new();
        if self.version == Version::One {
            return Ok(found);
        }
        let table = V2_HEADER + FANOUT + self.count as usize * (self.hash.raw_len() + 4);
        for position in 0..self.count {
            if read_u32(&self.data, table + position as usize * 4).is_some_and(|field| field & LARGE_OFFSET != 0)
                && let Ok(small) = u32::try_from(self.offset(position)?)
            {
                found.push(small);
            }
        }
        found.sort_unstable();
        Ok(found)
    }

    /// How many objects the pack holds.
    pub fn len(&self) -> u32 {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The id at position, in id order.
    pub fn oid(&self, position: u32) -> Option<Oid> {
        if position >= self.count {
            return None;
        }
        let (position, raw) = (position as usize, self.hash.raw_len());
        let start = match self.version {
            Version::One => FANOUT + position * (raw + 4) + 4,
            Version::Two => V2_HEADER + FANOUT + position * raw,
        };
        Oid::from_raw(self.hash, self.data.get(start..start + raw)?)
    }

    /// Where the entry at position starts in the pack. A 64-bit offset that the file does
    /// not contain is an error.
    pub fn offset(&self, position: u32) -> Result<u64> {
        let missing = || Error::fatal(format!("pack index position {position} is out of range"));
        if position >= self.count {
            return Err(missing());
        }
        let (at, raw, count) = (position as usize, self.hash.raw_len(), self.count as usize);
        if self.version == Version::One {
            return read_u32(&self.data, FANOUT + at * (raw + 4)).map(u64::from).ok_or_else(missing);
        }
        let small = V2_HEADER + FANOUT + count * (raw + 4);
        let offset = read_u32(&self.data, small + at * 4).ok_or_else(missing)?;
        if offset & LARGE_OFFSET == 0 {
            return Ok(u64::from(offset));
        }
        let start = small + count * 4 + (offset & !LARGE_OFFSET) as usize * 8;
        let end = self.data.len() - 2 * raw;
        match self.data[..end].get(start..).and_then(|rest| rest.first_chunk::<8>()) {
            Some(bytes) => Ok(u64::from_be_bytes(*bytes)),
            None => Err(Error::Fatal(message([
                &"offset beyond end of pack index for " as _,
                &self.name as _,
                &" (truncated index?)" as _,
            ]))),
        }
    }

    /// The position of the entry that starts at `offset` in the pack.
    pub fn position_at(&self, offset: u64) -> Result<Option<u32>> {
        let entries = self.by_offset()?;
        Ok(entries.binary_search_by_key(&offset, |entry| entry.0).ok().map(|at| entries[at].1))
    }

    /// The next entry's offset after `offset`, or None for the last entry.
    pub fn offset_after(&self, offset: u64) -> Result<Option<u64>> {
        let entries = self.by_offset()?;
        Ok(entries.get(entries.partition_point(|entry| entry.0 <= offset)).map(|entry| entry.0))
    }

    /// Every entry's offset and position, in pack order. Upstream calls it the reverse index.
    pub fn by_offset(&self) -> Result<&[(u64, u32)]> {
        if let Some(entries) = self.by_offset.get() {
            return Ok(entries);
        }
        let entries: Result<Vec<_>> = (0..self.count).map(|at| Ok((self.offset(at)?, at))).collect();
        let mut entries = entries?;
        entries.sort_unstable();
        Ok(self.by_offset.get_or_init(|| entries))
    }

    /// The CRC-32 of the packed entry at position. Version 1 does not record it.
    pub fn crc32(&self, position: u32) -> Option<u32> {
        if self.version == Version::One || position >= self.count {
            return None;
        }
        let table = V2_HEADER + FANOUT + self.count as usize * self.hash.raw_len();
        read_u32(&self.data, table + position as usize * 4)
    }

    /// The position of oid, if the pack holds it.
    pub fn find(&self, oid: &Oid) -> Option<u32> {
        let position = self.lower_bound(oid);
        (self.oid(position)? == *oid).then_some(position)
    }

    /// The positions of every id that starts with prefix.
    pub fn with_prefix(&self, prefix: &OidPrefix) -> Range<u32> {
        let start = self.lower_bound(prefix.low());
        let mut end = start;
        while self.oid(end).is_some_and(|oid| prefix.matches(&oid)) {
            end += 1;
        }
        start..end
    }

    /// The first position whose id is not below oid.
    pub fn lower_bound(&self, oid: &Oid) -> u32 {
        let first = usize::from(oid.as_raw()[0]);
        let mut low = first.checked_sub(1).and_then(|bucket| self.fanout(bucket)).unwrap_or(0);
        let mut high = self.fanout(first).unwrap_or(self.count);
        while low < high {
            let middle = low + (high - low) / 2;
            match self.oid(middle) {
                Some(found) if found.as_raw() < oid.as_raw() => low = middle + 1,
                _ => high = middle,
            }
        }
        low
    }

    /// The checksum that the matching pack file ends with.
    pub fn pack_checksum(&self) -> Option<Oid> {
        let raw = self.hash.raw_len();
        let start = self.data.len().checked_sub(2 * raw)?;
        Oid::from_raw(self.hash, &self.data[start..start + raw])
    }

    fn fanout(&self, bucket: usize) -> Option<u32> {
        let start = if self.version == Version::Two { V2_HEADER } else { 0 };
        read_u32(&self.data, start + bucket * 4)
    }
}

/// One pack index row as `git show-index` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShowIndexEntry {
    /// Byte offset of the object in its pack.
    pub offset: u64,
    /// The object id.
    pub oid: Oid,
    /// The CRC-32 of the packed entry; `None` for version 1.
    pub crc32: Option<u32>,
}

/// Reads a pack index from `input` and reports each row in index order, with the
/// reading rules and failures of `git show-index`. Version 1 has offsets and ids;
/// version 2 adds CRCs and 64-bit offsets.
pub fn show_index(
    input: &mut dyn Read,
    hash: HashKind,
    mut report: impl FnMut(&ShowIndexEntry) -> Result<()>,
) -> Result<()> {
    let mut header = [0u8; 8];
    if !read_exact(input, &mut header) {
        return Err(Error::fatal("unable to read header"));
    }
    let mut fanout = [0u8; FANOUT];
    let version = if header[..4] == MAGIC {
        let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        if version != 2 {
            return Err(Error::fatal("unknown index version"));
        }
        if !read_exact(input, &mut fanout) {
            return Err(Error::fatal("unable to read index"));
        }
        2
    } else {
        fanout[..8].copy_from_slice(&header);
        if !read_exact(input, &mut fanout[8..]) {
            return Err(Error::fatal("unable to read index"));
        }
        1
    };
    let mut count = 0_u32;
    for bucket in fanout.as_chunks::<4>().0 {
        let total = u32::from_be_bytes(*bucket);
        if total < count {
            return Err(Error::fatal("corrupt index file"));
        }
        count = total;
    }
    let raw = hash.raw_len();
    if version == 1 {
        let mut record = [0u8; 4 + 32];
        for position in 0..count {
            if !read_exact(input, &mut record[..4 + raw]) {
                return Err(Error::fatal(format!("unable to read entry {position}/{count}")));
            }
            let offset = u64::from(u32::from_be_bytes([record[0], record[1], record[2], record[3]]));
            let oid = raw_oid(hash, &record[4..4 + raw])?;
            report(&ShowIndexEntry { offset, oid, crc32: None })?;
        }
        return Ok(());
    }
    let mut oids = Vec::new();
    for position in 0..count {
        let mut raw = [0u8; 32];
        if !read_exact(input, &mut raw[..hash.raw_len()]) {
            return Err(Error::fatal(format!("unable to read sha1 {position}/{count}")));
        }
        oids.push(raw_oid(hash, &raw[..hash.raw_len()])?);
    }
    let mut crcs = Vec::new();
    for position in 0..count {
        let mut bytes = [0u8; 4];
        if !read_exact(input, &mut bytes) {
            return Err(Error::fatal(format!("unable to read crc {position}/{count}")));
        }
        crcs.push(u32::from_be_bytes(bytes));
    }
    let mut offsets = Vec::new();
    for position in 0..count {
        let mut bytes = [0u8; 4];
        if !read_exact(input, &mut bytes) {
            return Err(Error::fatal(format!("unable to read 32b offset {position}/{count}")));
        }
        offsets.push(u32::from_be_bytes(bytes));
    }
    let mut off64_nr = 0_u32;
    for ((oid, crc), &off) in oids.iter().zip(&crcs).zip(&offsets) {
        let offset = if off & LARGE_OFFSET == 0 {
            u64::from(off)
        } else {
            if off & !LARGE_OFFSET != off64_nr {
                return Err(Error::fatal("inconsistent 64b offset index"));
            }
            let mut bytes = [0u8; 8];
            if !read_exact(input, &mut bytes) {
                return Err(Error::fatal(format!("unable to read 64b offset {off64_nr}")));
            }
            off64_nr = off64_nr.wrapping_add(1);
            u64::from_be_bytes(bytes)
        };
        report(&ShowIndexEntry { offset, oid: *oid, crc32: Some(*crc) })?;
    }
    Ok(())
}

fn read_exact(input: &mut dyn Read, buffer: &mut [u8]) -> bool {
    input.read_exact(buffer).is_ok()
}

fn raw_oid(hash: HashKind, raw: &[u8]) -> Result<Oid> {
    Oid::from_raw(hash, raw).ok_or_else(|| Error::fatal("pack index object id has the wrong length"))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..)?.first_chunk::<4>().map(|bytes| u32::from_be_bytes(*bytes))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Serializes a version 1 or 2 index. The caller gives entries in any order.
    pub(crate) fn build(hash: HashKind, version: u32, entries: &[(Oid, u64)], pack: &Oid) -> Vec<u8> {
        let mut entries = entries.to_vec();
        entries.sort_by(|a, b| a.0.as_raw().cmp(b.0.as_raw()));
        let mut out = Vec::new();
        if version == 2 {
            out.extend_from_slice(&MAGIC);
            out.extend_from_slice(&2_u32.to_be_bytes());
        }
        for bucket in 0..=255_u8 {
            let total = entries.iter().filter(|(oid, _)| oid.as_raw()[0] <= bucket).count();
            out.extend_from_slice(&u32::try_from(total).unwrap().to_be_bytes());
        }
        if version == 1 {
            for (oid, offset) in &entries {
                out.extend_from_slice(&u32::try_from(*offset).unwrap().to_be_bytes());
                out.extend_from_slice(oid.as_raw());
            }
        } else {
            entries.iter().for_each(|(oid, _)| out.extend_from_slice(oid.as_raw()));
            entries.iter().for_each(|_| out.extend_from_slice(&7_u32.to_be_bytes()));
            let mut large = Vec::new();
            for (_, offset) in &entries {
                let small = match u32::try_from(*offset) {
                    Ok(small) if small & LARGE_OFFSET == 0 => small,
                    _ => {
                        large.push(*offset);
                        LARGE_OFFSET | u32::try_from(large.len() - 1).unwrap()
                    }
                };
                out.extend_from_slice(&small.to_be_bytes());
            }
            large.iter().for_each(|offset| out.extend_from_slice(&offset.to_be_bytes()));
        }
        out.extend_from_slice(pack.as_raw());
        let mut hasher = hash.hasher();
        hasher.update(&out);
        out.extend_from_slice(hasher.finish().unwrap().as_raw());
        out
    }

    pub(crate) fn id(hash: HashKind, start: &[u8]) -> Oid {
        let mut raw = start.to_vec();
        raw.resize(hash.raw_len(), 9);
        Oid::from_raw(hash, &raw).unwrap()
    }

    fn parse(data: Vec<u8>, hash: HashKind) -> Result<PackIndex> {
        PackIndex::parse(Path::new("p.idx"), data, hash)
    }

    #[test]
    fn both_versions_and_hashes_find_ids_offsets_and_prefixes() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let ids = [id(hash, &[0, 1]), id(hash, &[0xab, 0xc1]), id(hash, &[0xab, 0xc2]), id(hash, &[0xff])];
            let entries: Vec<_> = ids.iter().zip([12, 400, 90, 7000]).map(|(oid, at)| (*oid, at)).collect();
            for version in [1, 2] {
                let index = parse(build(hash, version, &entries, &id(hash, &[5])), hash).unwrap();
                assert_eq!(index.len(), 4);
                for (oid, offset) in &entries {
                    let position = index.find(oid).unwrap();
                    assert_eq!(index.oid(position), Some(*oid));
                    assert_eq!(index.offset(position), Ok(*offset));
                    assert_eq!(index.position_at(*offset), Ok(Some(position)));
                    assert_eq!(index.crc32(position), (version == 2).then_some(7));
                }
                assert_eq!(index.find(&id(hash, &[0xab, 0xc3])), None);
                assert_eq!(index.offset_after(12), Ok(Some(90)));
                assert_eq!(index.offset_after(7000), Ok(None));
                assert_eq!(index.position_at(13), Ok(None));
                assert_eq!(index.oid(4), None);
                assert!(index.offset(4).is_err());
                let found = |hex: &[u8]| index.with_prefix(&OidPrefix::from_hex(hash, hex).unwrap());
                assert_eq!(found(b"abc"), 1..3);
                assert_eq!(found(b"abc2"), 2..3);
                assert_eq!(found(b"abd"), 3..3);
                assert_eq!(found(b"f"), 3..4);
                assert_eq!(index.pack_checksum(), Some(id(hash, &[5])));
            }
        }
    }

    #[test]
    fn large_offsets_are_followed_and_checked() {
        let hash = HashKind::Sha1;
        let entries = [(id(hash, &[1]), 12), (id(hash, &[2]), 1 << 40)];
        let data = build(hash, 2, &entries, &id(hash, &[5]));
        assert_eq!(parse(data.clone(), hash).unwrap().offset(1), Ok(1 << 40));
        let mut bad = data;
        let at = V2_HEADER + FANOUT + 2 * (20 + 4) + 4;
        bad[at..at + 4].copy_from_slice(&(LARGE_OFFSET | 9).to_be_bytes());
        let error = parse(bad, hash).unwrap().offset(1).unwrap_err();
        assert_eq!(error, Error::fatal("offset beyond end of pack index for p.idx (truncated index?)"));
    }

    #[test]
    fn damaged_files_are_refused() {
        let hash = HashKind::Sha1;
        let entries = [(id(hash, &[1]), 12), (id(hash, &[2]), 40)];
        let failure = |data: Vec<u8>| match parse(data, hash) {
            Err(Error::Failed { message, .. }) => String::from_utf8(message).unwrap(),
            _ => panic!("the index was accepted"),
        };
        for version in [1, 2] {
            let data = build(hash, version, &entries, &id(hash, &[5]));
            for length in 0..data.len() {
                failure(data[..length].to_vec());
            }
            let mut long = data.clone();
            long.extend_from_slice(&[0; 16]);
            assert_eq!(failure(long), format!("wrong index v{version} file size in p.idx"));
            let mut unordered = data;
            let bucket = if version == 2 { V2_HEADER } else { 0 } + 4 * 4;
            unordered[bucket] = 1;
            assert_eq!(failure(unordered), "non-monotonic index p.idx");
        }
        let mut newer = build(hash, 2, &entries, &id(hash, &[5]));
        newer[7] = 3;
        assert!(failure(newer).starts_with("index file p.idx is version 3 and is not supported"));
        assert_eq!(failure(vec![0; 10]), "index file p.idx is too small");
    }

    #[test]
    fn prefixes_match_whole_and_half_bytes() {
        let oid = id(HashKind::Sha1, &[0x12, 0x34]);
        assert!(OidPrefix::from_hex(HashKind::Sha1, b"123").unwrap().matches(&oid));
        assert!(!OidPrefix::from_hex(HashKind::Sha1, b"124").unwrap().matches(&oid));
        assert_eq!(OidPrefix::of(&oid, 3), OidPrefix::from_hex(HashKind::Sha1, b"123").unwrap());
        assert_eq!(OidPrefix::from_hex(HashKind::Sha1, b""), None);
        assert_eq!(OidPrefix::from_hex(HashKind::Sha1, b"xyz"), None);
        assert_eq!(common_digits(&oid, &id(HashKind::Sha1, &[0x12, 0x35])), 3);
    }

    fn shown(data: &[u8], hash: HashKind) -> (Vec<ShowIndexEntry>, Result<()>) {
        let mut rows = Vec::new();
        let mut input = data;
        let result = show_index(&mut input, hash, |entry| {
            rows.push(*entry);
            Ok(())
        });
        (rows, result)
    }

    fn refusal(result: Result<()>) -> String {
        match result {
            Err(Error::Fatal(message)) => String::from_utf8(message).unwrap(),
            other => panic!("unexpected result {other:?}"),
        }
    }

    #[test]
    fn show_index_reads_both_versions_and_both_hashes() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let entries = [(id(hash, &[0x30]), 12), (id(hash, &[0x20]), 400), (id(hash, &[0xff]), 7000)];
            for version in [1, 2] {
                let data = build(hash, version, &entries, &id(hash, &[5]));
                let (rows, result) = shown(&data, hash);
                assert_eq!(result, Ok(()));
                let mut sorted = entries.to_vec();
                sorted.sort_by(|a, b| a.0.as_raw().cmp(b.0.as_raw()));
                let expected: Vec<_> = sorted
                    .iter()
                    .map(|(oid, offset)| ShowIndexEntry {
                        offset: *offset,
                        oid: *oid,
                        crc32: (version == 2).then_some(7),
                    })
                    .collect();
                assert_eq!(rows, expected);
                let mut extra = data.clone();
                extra.extend_from_slice(&[0xff; 9]);
                assert_eq!(shown(&extra, hash).1, Ok(()));
            }
            for version in [1, 2] {
                let data = build(hash, version, &[], &id(hash, &[5]));
                assert_eq!(shown(&data, hash), (Vec::new(), Ok(())));
            }
        }
    }

    #[test]
    fn show_index_reports_upstream_read_failures() {
        let hash = HashKind::Sha1;
        let raw = hash.raw_len();
        let entries = [(id(hash, &[0x10]), 12), (id(hash, &[0x20]), 40)];
        for version in [1, 2] {
            let data = build(hash, version, &entries, &id(hash, &[5]));
            assert_eq!(refusal(shown(b"", hash).1), "unable to read header");
            assert_eq!(refusal(shown(&data[..7], hash).1), "unable to read header");
            assert_eq!(refusal(shown(&data[..8], hash).1), "unable to read index");
            let mut unordered = data.clone();
            let bucket = if version == 1 { 0 } else { V2_HEADER };
            unordered[bucket..bucket + 4].copy_from_slice(&5_u32.to_be_bytes());
            assert_eq!(refusal(shown(&unordered, hash).1), "corrupt index file");
        }
        let mut newer = build(hash, 2, &entries, &id(hash, &[5]));
        newer[7] = 3;
        assert_eq!(refusal(shown(&newer, hash).1), "unknown index version");
        let one = build(hash, 1, &entries, &id(hash, &[5]));
        assert_eq!(refusal(shown(&one[..FANOUT + 10], hash).1), "unable to read entry 0/2");
        let (rows, result) = shown(&one[..FANOUT + 4 + raw + 3], hash);
        assert_eq!(rows.len(), 1);
        assert_eq!(refusal(result), "unable to read entry 1/2");

        let two = build(hash, 2, &entries, &id(hash, &[5]));
        let table = V2_HEADER + FANOUT;
        assert_eq!(refusal(shown(&two[..table + raw + 5], hash).1), "unable to read sha1 1/2");
        assert_eq!(
            refusal(shown(&two[..table + 2 * raw + 4], hash).1),
            "unable to read crc 1/2"
        );
        assert_eq!(
            refusal(shown(&two[..table + 2 * raw + 8 + 3], hash).1),
            "unable to read 32b offset 0/2"
        );

        let large = [(id(hash, &[0x10]), 12), (id(hash, &[0x20]), 1 << 40)];
        let big = build(hash, 2, &large, &id(hash, &[5]));
        let large_at = table + 2 * (raw + 4 + 4);
        let (rows, result) = shown(&big[..large_at + 3], hash);
        assert_eq!(rows.len(), 1);
        assert_eq!(refusal(result), "unable to read 64b offset 0");
        let mut inconsistent = big;
        let slots = table + 2 * raw + 2 * 4;
        inconsistent[slots + 4..slots + 8].copy_from_slice(&(LARGE_OFFSET | 1).to_be_bytes());
        assert_eq!(refusal(shown(&inconsistent, hash).1), "inconsistent 64b offset index");
    }
}
