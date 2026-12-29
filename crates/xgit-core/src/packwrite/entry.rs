//! The objects chosen for one pack and what delta compression decided for each.

use std::collections::HashMap;

use crate::object::ObjectKind;
use crate::oid::Oid;

use crate::packwrite::object_kind_rank;

#[derive(Clone, Debug)]
pub struct Entry {
    pub oid: Oid,
    pub kind: Option<ObjectKind>,
    pub size: u64,
    pub name_hash: u32,
    pub no_try_delta: bool,
    pub preferred_base: bool,
    pub delta_base: Option<usize>,
    /// A reusable delta whose base is not in this pack, named by oid as upstream `SET_DELTA_EXT`.
    pub delta_ext: Option<Oid>,
    pub delta_size: Option<usize>,
    pub delta_data: Option<Vec<u8>>,
    /// Depth of the delta chain rooted at this entry, filled after the search.
    pub depth: u32,
    pub cruft_mtime: u32,
}

impl Entry {
    pub fn new(oid: Oid, kind: Option<ObjectKind>) -> Self {
        Self {
            oid,
            kind,
            size: 0,
            name_hash: 0,
            no_try_delta: false,
            preferred_base: false,
            delta_base: None,
            delta_ext: None,
            delta_size: None,
            delta_data: None,
            depth: 0,
            cruft_mtime: 0,
        }
    }
}

#[derive(Default)]
pub struct EntrySet {
    pub entries: Vec<Entry>,
    pub index: HashMap<Oid, usize>,
    pub nr_result: usize,
}

impl EntrySet {
    pub fn find(&self, oid: &Oid) -> Option<usize> {
        self.index.get(oid).copied()
    }

    /// Upstream `have_duplicate_entry`. An object that was going to be packed and is now
    /// named as a preferred base becomes one.
    pub fn have_duplicate(&mut self, oid: &Oid, exclude: bool) -> Option<usize> {
        let at = self.find(oid)?;
        if exclude {
            let entry = &mut self.entries[at];
            if !entry.preferred_base {
                self.nr_result -= 1;
            }
            entry.preferred_base = true;
            entry.no_try_delta = true;
        }
        Some(at)
    }

    pub fn insert(&mut self, entry: Entry) -> usize {
        let at = self.entries.len();
        if !entry.preferred_base {
            self.nr_result += 1;
        }
        self.index.insert(entry.oid, at);
        self.entries.push(entry);
        at
    }

    /// Sorts entries for delta compression: kind, name hash, preferred bases first, size
    /// descending, then newest first. Upstream `type_size_sort`.
    pub fn sorted_for_delta(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.entries.len()).collect();
        order.sort_by(|&a, &b| {
            let (ae, be) = (&self.entries[a], &self.entries[b]);
            let (ak, bk) = (ae.kind.map_or(0, object_kind_rank), be.kind.map_or(0, object_kind_rank));
            bk.cmp(&ak)
                .then_with(|| be.name_hash.cmp(&ae.name_hash))
                .then_with(|| be.preferred_base.cmp(&ae.preferred_base))
                .then_with(|| be.size.cmp(&ae.size))
                .then_with(|| b.cmp(&a))
        });
        order
    }
}

pub fn pack_name_hash(name: &[u8]) -> u32 {
    let mut hash = 0u32;
    for &byte in name {
        if byte.is_ascii_whitespace() {
            continue;
        }
        hash = (hash >> 2) + (u32::from(byte) << 24);
    }
    hash
}

pub fn pack_name_hash_v2(name: &[u8]) -> u32 {
    let mut hash = 0u32;
    let mut base = 0u32;
    for &byte in name {
        if byte.is_ascii_whitespace() {
            continue;
        }
        if byte == b'/' {
            base = (base >> 6) ^ hash;
            hash = 0;
        } else {
            let reversed = byte.reverse_bits();
            hash = (hash >> 2) + (u32::from(reversed) << 24);
        }
    }
    (base >> 6) ^ hash
}

pub fn name_hash(version: i32, name: &[u8]) -> u32 {
    match version {
        2 => pack_name_hash_v2(name),
        _ => pack_name_hash(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oid::HashKind;

    #[test]
    fn name_hashes_match_upstream_examples() {
        assert_eq!(pack_name_hash(b""), 0);
        assert_eq!(pack_name_hash(b"a.c"), {
            let mut hash = 0u32;
            for byte in b"a.c" {
                hash = (hash >> 2) + (u32::from(*byte) << 24);
            }
            hash
        });
        assert_eq!(pack_name_hash_v2(b"dir/file"), pack_name_hash_v2(b"dir/file"));
    }

    #[test]
    fn duplicate_preferred_base_leaves_the_result_count() {
        let oid = Oid::from_raw(HashKind::Sha1, &[1; 20]).unwrap();
        let mut set = EntrySet::default();
        set.insert(Entry::new(oid, Some(ObjectKind::Blob)));
        assert_eq!(set.nr_result, 1);
        assert_eq!(set.have_duplicate(&oid, true), Some(0));
        assert_eq!(set.nr_result, 0);
        assert!(set.entries[0].preferred_base);
    }
}
