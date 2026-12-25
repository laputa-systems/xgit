//! Change counting with hashed spans, ported from upstream `diffcore-delta.c`.

use std::collections::BTreeMap;

use crate::xdiff;

const HASHBASE: u64 = 107_927;

pub fn is_binary(data: &[u8]) -> bool {
    xdiff::is_binary(data)
}

fn hash_chars(data: &[u8], is_text: bool) -> BTreeMap<u32, u64> {
    let mut table: BTreeMap<u32, u64> = BTreeMap::new();
    let mut accum1: u32 = 0;
    let mut accum2: u32 = 0;
    let mut n: u32 = 0;
    let mut at = 0usize;
    while at < data.len() {
        let c = data[at];
        at += 1;
        let old_1 = accum1;
        if is_text && c == b'\r' && at < data.len() && data[at] == b'\n' {
            continue;
        }
        accum1 = (accum1 << 7) ^ (accum2 >> 25);
        accum2 = (accum2 << 7) ^ (old_1 >> 25);
        accum1 = accum1.wrapping_add(u32::from(c));
        n += 1;
        if n < 64 && c != b'\n' {
            continue;
        }
        let hashval = ((u64::from(accum1) + u64::from(accum2) * 0x61) % HASHBASE) as u32;
        *table.entry(hashval).or_insert(0) += u64::from(n);
        n = 0;
        accum1 = 0;
        accum2 = 0;
    }
    if n > 0 {
        let hashval = ((u64::from(accum1) + u64::from(accum2) * 0x61) % HASHBASE) as u32;
        *table.entry(hashval).or_insert(0) += u64::from(n);
    }
    table
}

/// Upstream `diffcore_count_changes`: bytes copied from source and bytes added.
pub fn count_changes(src: &[u8], dst: &[u8]) -> (u64, u64) {
    let src_table = hash_chars(src, !is_binary(src));
    let dst_table = hash_chars(dst, !is_binary(dst));
    let mut src_copied: u64 = 0;
    let mut literal_added: u64 = 0;
    let dst_entries: Vec<(u32, u64)> = dst_table.iter().map(|(&key, &count)| (key, count)).collect();
    let src_entries: Vec<(u32, u64)> = src_table.iter().map(|(&key, &count)| (key, count)).collect();
    let mut di = 0usize;
    for (hash, src_cnt) in src_entries {
        while di < dst_entries.len() && dst_entries[di].0 < hash {
            literal_added += dst_entries[di].1;
            di += 1;
        }
        let mut dst_cnt = 0u64;
        if di < dst_entries.len() && dst_entries[di].0 == hash {
            dst_cnt = dst_entries[di].1;
            di += 1;
        }
        if src_cnt < dst_cnt {
            literal_added += dst_cnt - src_cnt;
            src_copied += src_cnt;
        } else {
            src_copied += dst_cnt;
        }
    }
    while di < dst_entries.len() {
        literal_added += dst_entries[di].1;
        di += 1;
    }
    (src_copied, literal_added)
}
