use std::collections::BTreeSet;

use crate::diff::{self, Options as DiffOptions};
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::tree;
use crate::{Error, Result};

use super::DEFAULT_BLOOM_MAX_CHANGES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BloomFilterSettings {
    pub hash_version: u32,
    pub num_hashes: u32,
    pub bits_per_entry: u32,
    pub max_changed_paths: u32,
}

impl Default for BloomFilterSettings {
    fn default() -> Self {
        Self {
            hash_version: 1,
            num_hashes: 7,
            bits_per_entry: 10,
            max_changed_paths: DEFAULT_BLOOM_MAX_CHANGES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BloomFilter {
    pub data: Vec<u8>,
    pub len: usize,
    pub version: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BloomFilterRef<'a> {
    pub data: &'a [u8],
    pub len: usize,
    pub version: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BloomKey {
    pub hashes: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BloomKeyVec {
    pub keys: Vec<BloomKey>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Computed {
    pub not_computed: bool,
    pub computed: bool,
    pub trunc_large: bool,
    pub trunc_empty: bool,
    pub upgraded: bool,
}

impl Computed {
    pub const NOT_COMPUTED: Self = Self { not_computed: true, ..Self::empty() };
    pub const COMPUTED: Self = Self { computed: true, ..Self::empty() };
    pub const TRUNC_LARGE: Self = Self { trunc_large: true, ..Self::empty() };
    pub const TRUNC_EMPTY: Self = Self { trunc_empty: true, ..Self::empty() };
    pub const UPGRADED: Self = Self { upgraded: true, ..Self::empty() };

    const fn empty() -> Self {
        Self { not_computed: false, computed: false, trunc_large: false, trunc_empty: false, upgraded: false }
    }

    pub fn contains(self, flag: Self) -> bool {
        (self.not_computed && flag.not_computed)
            || (self.computed && flag.computed)
            || (self.trunc_large && flag.trunc_large)
            || (self.trunc_empty && flag.trunc_empty)
            || (self.upgraded && flag.upgraded)
    }

    pub fn insert(&mut self, flag: Self) {
        self.not_computed |= flag.not_computed;
        self.computed |= flag.computed;
        self.trunc_large |= flag.trunc_large;
        self.trunc_empty |= flag.trunc_empty;
        self.upgraded |= flag.upgraded;
    }
}

fn rotate_left(value: u32, count: i32) -> u32 {
    value.rotate_left((count & 31) as u32)
}

fn murmur3_seeded_v2(mut seed: u32, data: &[u8]) -> u32 {
    const C1: u32 = 0xcc9e2d51;
    const C2: u32 = 0x1b873593;
    const R1: i32 = 15;
    const R2: i32 = 13;
    const M: u32 = 5;
    const N: u32 = 0xe6546b64;
    let len4 = data.len() / 4;
    for i in 0..len4 {
        let k = u32::from_le_bytes([data[4 * i], data[4 * i + 1], data[4 * i + 2], data[4 * i + 3]]);
        let k = rotate_left(k.wrapping_mul(C1), R1).wrapping_mul(C2);
        seed ^= k;
        seed = rotate_left(seed, R2).wrapping_mul(M).wrapping_add(N);
    }
    let tail = &data[len4 * 4..];
    let mut k1 = 0_u32;
    match tail.len() & 3 {
        3 => {
            k1 ^= u32::from(tail[2]) << 16;
            k1 ^= u32::from(tail[1]) << 8;
            k1 ^= u32::from(tail[0]);
            k1 = rotate_left(k1.wrapping_mul(C1), R1).wrapping_mul(C2);
            seed ^= k1;
        }
        2 => {
            k1 ^= u32::from(tail[1]) << 8;
            k1 ^= u32::from(tail[0]);
            k1 = rotate_left(k1.wrapping_mul(C1), R1).wrapping_mul(C2);
            seed ^= k1;
        }
        1 => {
            k1 ^= u32::from(tail[0]);
            k1 = rotate_left(k1.wrapping_mul(C1), R1).wrapping_mul(C2);
            seed ^= k1;
        }
        _ => {}
    }
    seed ^= data.len() as u32;
    seed ^= seed >> 16;
    seed = seed.wrapping_mul(0x85ebca6b);
    seed ^= seed >> 13;
    seed = seed.wrapping_mul(0xc2b2ae35);
    seed ^= seed >> 16;
    seed
}

fn signed_byte(byte: u8) -> u32 {
    (byte as i8 as i32) as u32
}

fn murmur3_seeded_v1(mut seed: u32, data: &[u8]) -> u32 {
    const C1: u32 = 0xcc9e2d51;
    const C2: u32 = 0x1b873593;
    const R1: i32 = 15;
    const R2: i32 = 13;
    const M: u32 = 5;
    const N: u32 = 0xe6546b64;
    let len4 = data.len() / 4;
    for i in 0..len4 {
        let byte1 = signed_byte(data[4 * i]);
        let byte2 = signed_byte(data[4 * i + 1]) << 8;
        let byte3 = signed_byte(data[4 * i + 2]) << 16;
        let byte4 = signed_byte(data[4 * i + 3]) << 24;
        let k = (byte1 | byte2 | byte3 | byte4).wrapping_mul(C1);
        let k = rotate_left(k, R1).wrapping_mul(C2);
        seed ^= k;
        seed = rotate_left(seed, R2).wrapping_mul(M).wrapping_add(N);
    }
    let tail = &data[len4 * 4..];
    let mut k1 = 0_u32;
    match tail.len() & 3 {
        3 => {
            k1 ^= signed_byte(tail[2]) << 16;
            k1 ^= signed_byte(tail[1]) << 8;
            k1 ^= signed_byte(tail[0]);
            k1 = rotate_left(k1.wrapping_mul(C1), R1).wrapping_mul(C2);
            seed ^= k1;
        }
        2 => {
            k1 ^= signed_byte(tail[1]) << 8;
            k1 ^= signed_byte(tail[0]);
            k1 = rotate_left(k1.wrapping_mul(C1), R1).wrapping_mul(C2);
            seed ^= k1;
        }
        1 => {
            k1 ^= signed_byte(tail[0]);
            k1 = rotate_left(k1.wrapping_mul(C1), R1).wrapping_mul(C2);
            seed ^= k1;
        }
        _ => {}
    }
    seed ^= data.len() as u32;
    seed ^= seed >> 16;
    seed = seed.wrapping_mul(0x85ebca6b);
    seed ^= seed >> 13;
    seed = seed.wrapping_mul(0xc2b2ae35);
    seed ^= seed >> 16;
    seed
}

pub fn test_bloom_murmur3_seeded(seed: u32, data: &[u8], version: u32) -> u32 {
    match version {
        2 => murmur3_seeded_v2(seed, data),
        1 => murmur3_seeded_v1(seed, data),
        _ => 0,
    }
}

pub fn bloom_key_fill(key: &mut BloomKey, data: &[u8], settings: &BloomFilterSettings) {
    const SEED0: u32 = 0x293ae76f;
    const SEED1: u32 = 0x7e646e2c;
    let (hash0, hash1) = if settings.hash_version == 2 {
        (murmur3_seeded_v2(SEED0, data), murmur3_seeded_v2(SEED1, data))
    } else {
        (murmur3_seeded_v1(SEED0, data), murmur3_seeded_v1(SEED1, data))
    };
    key.hashes = (0..settings.num_hashes)
        .map(|i| hash0.wrapping_add(i.wrapping_mul(hash1)))
        .collect();
}

impl BloomKey {
    pub fn new(data: &[u8], settings: &BloomFilterSettings) -> Self {
        let mut key = Self { hashes: Vec::new() };
        bloom_key_fill(&mut key, data, settings);
        key
    }
}

pub fn bloom_keyvec_new(path: &[u8], settings: &BloomFilterSettings) -> BloomKeyVec {
    let nr = 1 + path.iter().filter(|&&byte| byte == b'/').count();
    let mut keys = Vec::with_capacity(nr);
    keys.push(BloomKey::new(path, settings));
    let mut at = path.len();
    while at > 0 {
        at -= 1;
        if path[at] == b'/' {
            keys.push(BloomKey::new(&path[..at], settings));
        }
    }
    BloomKeyVec { keys }
}

pub fn add_key_to_filter(key: &BloomKey, data: &mut [u8], settings: &BloomFilterSettings) {
    let mod_ = (data.len() as u64) * 8;
    if mod_ == 0 {
        return;
    }
    for &hash in key.hashes.iter().take(settings.num_hashes as usize) {
        let hash_mod = u64::from(hash) % mod_;
        let block = (hash_mod / 8) as usize;
        let bit = 1_u8 << (hash_mod & 7);
        if let Some(byte) = data.get_mut(block) {
            *byte |= bit;
        }
    }
}

pub fn bloom_filter_contains(filter: &BloomFilterRef<'_>, key: &BloomKey, settings: &BloomFilterSettings) -> Option<bool> {
    let mod_ = (filter.len as u64) * 8;
    if mod_ == 0 {
        return None;
    }
    for &hash in key.hashes.iter().take(settings.num_hashes as usize) {
        let hash_mod = u64::from(hash) % mod_;
        let block = (hash_mod / 8) as usize;
        let bit = 1_u8 << (hash_mod & 7);
        if filter.data.get(block).is_none_or(|&byte| byte & bit == 0) {
            return Some(false);
        }
    }
    Some(true)
}

pub fn bloom_filter_contains_vec(
    filter: &BloomFilterRef<'_>,
    vec: &BloomKeyVec,
    settings: &BloomFilterSettings,
) -> Option<bool> {
    for key in &vec.keys {
        match bloom_filter_contains(filter, key, settings) {
            Some(true) => {}
            other => return other,
        }
    }
    Some(true)
}

pub fn compute_filter(
    odb: &Odb,
    old_tree: Option<Oid>,
    new_tree: Oid,
    settings: &BloomFilterSettings,
) -> Result<(BloomFilter, Computed)> {
    let mut diffopt = DiffOptions::new();
    diffopt.recursive = true;
    diffopt.detect_rename = 0;
    let mut pairs = Vec::new();
    diff::diff_trees(odb, &mut pairs, old_tree, Some(new_tree), b"", &mut diffopt, diff::DEFAULT_MAX_TREE_DEPTH)?;
    let mut computed = Computed::COMPUTED;
    if pairs.len() > settings.max_changed_paths as usize {
        computed.insert(Computed::TRUNC_LARGE);
        return Ok((truncated_large(settings.hash_version), computed));
    }
    let mut pathmap = BTreeSet::new();
    for pair in &pairs {
        let path = &pair.two.path;
        let mut end = path.len();
        loop {
            pathmap.insert(path[..end].to_vec());
            match path[..end].iter().rposition(|&byte| byte == b'/') {
                Some(slash) => end = slash,
                None => break,
            }
        }
    }
    if pathmap.len() > settings.max_changed_paths as usize {
        computed.insert(Computed::TRUNC_LARGE);
        return Ok((truncated_large(settings.hash_version), computed));
    }
    let mut len = (pathmap.len() as u64 * u64::from(settings.bits_per_entry)).div_ceil(8);
    if len == 0 {
        computed.insert(Computed::TRUNC_EMPTY);
        len = 1;
    }
    let mut data = vec![0_u8; len as usize];
    for path in &pathmap {
        let key = BloomKey::new(path, settings);
        add_key_to_filter(&key, &mut data, settings);
    }
    Ok((BloomFilter { data, len: len as usize, version: settings.hash_version }, computed))
}

fn truncated_large(version: u32) -> BloomFilter {
    BloomFilter { data: vec![0xff], len: 1, version }
}

pub fn tree_has_high_bit_paths(odb: &Odb, tree_oid: &Oid) -> bool {
    let mut visited = BTreeSet::new();
    let mut high = false;
    if has_high_bit(odb, tree_oid, &mut visited, &mut high).is_err() {
        return true;
    }
    high
}

fn has_high_bit(odb: &Odb, tree_oid: &Oid, visited: &mut BTreeSet<Oid>, high: &mut bool) -> Result<()> {
    if *high || !visited.insert(*tree_oid) {
        return Ok(());
    }
    let Some((_root, object)) = odb.read_peeled(tree_oid, ObjectKind::Tree).map_err(odb_error)? else {
        return Err(Error::fatal(format!("unable to read tree ({tree_oid})")));
    };
    if object.kind != ObjectKind::Tree {
        return Err(Error::fatal(format!("object {tree_oid} is not a tree")));
    }
    for entry in tree::entries(&object.data, odb.hash()) {
        let entry = entry?;
        if entry.name.iter().any(|&byte| byte & 0x80 != 0) {
            *high = true;
            return Ok(());
        }
        if entry.mode.is_directory() {
            has_high_bit(odb, &entry.oid, visited, high)?;
            if *high {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn odb_error(error: crate::odb::ReadError) -> Error {
    match error {
        crate::odb::ReadError::Corrupt(text) => Error::Fatal(text),
        crate::odb::ReadError::Failed(error) => error,
    }
}
