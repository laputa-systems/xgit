//! Writing pack indexes and reverse indexes, or checking files against what would be
//! written.

use crate::error::message;
use crate::oid::{HashKind, Oid};
use crate::pack::HashFile;
use crate::{Error, Result};

use super::{LARGE_OFFSET, MAGIC, Version};

const REVERSE_MAGIC: [u8; 4] = *b"RIDX";
const REVERSE_VERSION: u32 = 1;

/// What an index records about one packed object. Upstream `struct pack_idx_entry`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packed {
    pub oid: Oid,
    pub offset: u64,
    /// Of the entry as it is stored, header included.
    pub crc32: u32,
}

/// Whether one id may name several entries of a pack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Duplicates {
    Allow,
    Refuse,
}

/// Upstream `struct pack_idx_option`.
#[derive(Clone, Debug)]
pub struct IndexOptions {
    /// A pack with offsets that need 64 bits always gets version 2.
    pub version: Version,
    /// The largest offset that the 32-bit table may hold.
    pub small_limit: u32,
    /// Sorted offsets that go to the 64-bit table although they are small, to reproduce an
    /// index that has them there.
    pub anomalies: Vec<u32>,
    pub duplicates: Duplicates,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            version: Version::Two,
            small_limit: LARGE_OFFSET - 1,
            anomalies: Vec::new(),
            duplicates: Duplicates::Allow,
        }
    }
}

impl IndexOptions {
    /// The offset if the 32-bit table holds it.
    fn small(&self, offset: u64) -> Option<u32> {
        let small = u32::try_from(offset).ok().filter(|small| small & LARGE_OFFSET == 0)?;
        (small <= self.small_limit && self.anomalies.binary_search(&small).is_err()).then_some(small)
    }
}

/// The objects of one finished pack, ready to be written as its index files.
#[derive(Clone, Debug)]
pub struct Contents {
    /// In id order.
    entries: Vec<Packed>,
    count: u32,
    pack: Oid,
}

impl Contents {
    /// `pack` is the checksum that the pack ends with.
    pub fn new(mut entries: Vec<Packed>, pack: Oid) -> Result<Self> {
        let count = u32::try_from(entries.len()).map_err(|_| Error::fatal("too many objects for a pack index"))?;
        entries.sort_by(|a, b| a.oid.as_raw().cmp(b.oid.as_raw()));
        Ok(Self { entries, count, pack })
    }

    /// Writes everything but the trailing checksum of the index itself. Upstream
    /// `write_idx_file`.
    pub fn write_index(&self, file: &mut HashFile, options: &IndexOptions) -> Result<()> {
        let last = self.entries.iter().map(|entry| entry.offset).max().unwrap_or(0);
        let version = if options.small(last).is_none() { Version::Two } else { options.version };
        if version == Version::Two {
            file.update(&MAGIC)?;
            file.update(&version.number().to_be_bytes())?;
        }
        self.write_fanout(file)?;
        let mut previous = None;
        for entry in &self.entries {
            if version == Version::One {
                let small = u32::try_from(entry.offset).map_err(|_| Error::fatal("pack offset exceeds index version 1"))?;
                file.update(&small.to_be_bytes())?;
            }
            file.update(entry.oid.as_raw())?;
            if options.duplicates == Duplicates::Refuse && previous == Some(entry.oid) {
                let id = entry.oid.to_string();
                return Err(Error::Fatal(message([&"The same object " as _, &id as _, &" appears twice in the pack" as _])));
            }
            previous = Some(entry.oid);
        }
        if version == Version::Two {
            for entry in &self.entries {
                file.update(&entry.crc32.to_be_bytes())?;
            }
            let mut large = 0_u32;
            for entry in &self.entries {
                let field = options.small(entry.offset).unwrap_or_else(|| {
                    large += 1;
                    LARGE_OFFSET | (large - 1)
                });
                file.update(&field.to_be_bytes())?;
            }
            for entry in &self.entries {
                if options.small(entry.offset).is_none() {
                    file.update(&entry.offset.to_be_bytes())?;
                }
            }
        }
        file.update(self.pack.as_raw())
    }

    fn write_fanout(&self, file: &mut HashFile) -> Result<()> {
        let mut total = 0_u32;
        let mut rest = self.entries.iter().peekable();
        for bucket in 0..=u8::MAX {
            while rest.next_if(|entry| entry.oid.as_raw()[0] == bucket).is_some() {
                total += 1;
            }
            file.update(&total.to_be_bytes())?;
        }
        Ok(())
    }

    /// Writes everything but the trailing checksum of the file itself: the index positions of
    /// all objects in pack order. Upstream `write_rev_file`.
    pub fn write_reverse(&self, file: &mut HashFile) -> Result<()> {
        file.update(&REVERSE_MAGIC)?;
        file.update(&REVERSE_VERSION.to_be_bytes())?;
        file.update(&hash_number(self.pack.kind()).to_be_bytes())?;
        let mut order: Vec<(u64, u32)> =
            (0..self.count).zip(&self.entries).map(|(position, entry)| (entry.offset, position)).collect();
        order.sort_unstable();
        for (_, position) in order {
            file.update(&position.to_be_bytes())?;
        }
        file.update(self.pack.as_raw())
    }
}

/// How file formats number the hash functions. Upstream `oid_version`.
fn hash_number(hash: HashKind) -> u32 {
    match hash {
        HashKind::Sha1 => 1,
        HashKind::Sha256 => 2,
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::path::Path;

    use super::*;
    use crate::odb::tests::Scratch;
    use crate::pack::Trailer;
    use crate::packidx::PackIndex;
    use crate::packidx::tests::{build, id};

    fn written(put: impl FnOnce(&mut HashFile) -> Result<()>, hash: HashKind) -> Result<Vec<u8>> {
        let scratch = Scratch::new("idx-write");
        let path = scratch.path().join("f");
        let mut file = HashFile::write(File::create(&path).unwrap(), Path::new("f"), hash);
        put(&mut file)?;
        file.finish(Trailer::Append)?;
        Ok(fs::read(path).unwrap())
    }

    fn contents(hash: HashKind, offsets: &[u64]) -> (Contents, Vec<(Oid, u64)>, Oid) {
        let located: Vec<(Oid, u64)> =
            offsets.iter().zip([0xff, 3, 0, 0xab, 4]).map(|(offset, first)| (id(hash, &[first]), *offset)).collect();
        let entries = located.iter().map(|(oid, offset)| Packed { oid: *oid, offset: *offset, crc32: 7 }).collect();
        let pack = id(hash, &[5]);
        (Contents::new(entries, pack).unwrap(), located, pack)
    }

    #[test]
    fn both_versions_match_the_documented_layout() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let (contents, located, pack) = contents(hash, &[12, 7000, 90, 400]);
            for (version, number) in [(Version::One, 1), (Version::Two, 2)] {
                let options = IndexOptions { version, ..IndexOptions::default() };
                let data = written(|file| contents.write_index(file, &options), hash).unwrap();
                assert_eq!(data, build(hash, number, &located, &pack));
            }
        }
    }

    #[test]
    fn offsets_move_to_the_64_bit_table_when_needed_or_asked() {
        let hash = HashKind::Sha1;
        let (contents, located, pack) = contents(hash, &[12, 1 << 40, 1 << 31, 400]);
        let options = IndexOptions { version: Version::One, ..IndexOptions::default() };
        let data = written(|file| contents.write_index(file, &options), hash).unwrap();
        assert_eq!(data, build(hash, 2, &located, &pack));

        let limited = IndexOptions { small_limit: 100, ..IndexOptions::default() };
        let data = written(|file| contents.write_index(file, &limited), hash).unwrap();
        let index = PackIndex::parse(Path::new("p.idx"), data.clone(), hash).unwrap();
        assert_eq!(index.anomalous_offsets(), Ok(vec![400, 1 << 31]));
        for (oid, offset) in &located {
            assert_eq!(index.offset(index.find(oid).unwrap()), Ok(*offset));
        }
        let repeated = IndexOptions { anomalies: vec![400], ..IndexOptions::default() };
        assert_eq!(written(|file| contents.write_index(file, &repeated), hash).unwrap(), data);
    }

    #[test]
    fn duplicates_are_refused_only_on_request() {
        let hash = HashKind::Sha1;
        let twice = |offset| Packed { oid: id(hash, &[1]), offset, crc32: 0 };
        let contents = Contents::new(vec![twice(12), twice(50)], id(hash, &[5])).unwrap();
        assert!(written(|file| contents.write_index(file, &IndexOptions::default()), hash).is_ok());
        let strict = IndexOptions { duplicates: Duplicates::Refuse, ..IndexOptions::default() };
        let text = format!("The same object {} appears twice in the pack", id(hash, &[1]));
        assert_eq!(written(|file| contents.write_index(file, &strict), hash), Err(Error::fatal(text)));
    }

    #[test]
    fn the_reverse_index_lists_positions_in_pack_order() {
        for (hash, number) in [(HashKind::Sha1, 1), (HashKind::Sha256, 2)] {
            let (contents, _, pack) = contents(hash, &[12, 7000, 90, 400]);
            let data = written(|file| contents.write_reverse(file), hash).unwrap();
            let words = [1, number, 3, 0, 2, 1_u32].map(u32::to_be_bytes).concat();
            assert_eq!(data[..data.len() - hash.raw_len()], [b"RIDX", &words[..], pack.as_raw()].concat());
        }
    }
}
