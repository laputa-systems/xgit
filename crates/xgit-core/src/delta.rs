//! Creating pack deltas, as upstream `diff-delta.c`.
//!
//! The rolling-hash catalog is ported from Grit `pack_roll_delta.rs` and
//! `roll_hash_tables.rs` (MIT, Copyright (c) 2026 the Grit project contributors).

mod encode;
mod format;
mod roll_tables;

pub use format::{MIN_COPY, WINDOW};

/// A base buffer indexed for encoding many targets against it.
pub struct DeltaIndex {
    inner: encode::BaseMatchCatalog,
}

impl DeltaIndex {
    pub fn new(base: &[u8]) -> Self {
        Self { inner: encode::BaseMatchCatalog::build(base) }
    }

    pub fn from_shared(base: std::sync::Arc<[u8]>) -> Self {
        Self { inner: encode::BaseMatchCatalog::build_shared(base) }
    }

    /// Encodes `target` as a delta against the indexed base. With a non-zero `max_size`,
    /// returns `None` when the delta would be larger than that.
    pub fn encode(&self, target: &[u8], max_size: usize) -> Option<Vec<u8>> {
        self.inner.encode(target, max_size)
    }

    pub fn index_stride(&self) -> usize {
        format::WINDOW
    }
}

/// Encodes a delta from `base` to `target`.
pub fn encode_delta(base: &[u8], target: &[u8], max_size: usize) -> Option<Vec<u8>> {
    DeltaIndex::new(base).encode(target, max_size)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::apply_delta;

    fn roundtrip(base: &[u8], target: &[u8], max_size: usize) {
        let delta = DeltaIndex::new(base).encode(target, max_size).expect("delta");
        assert_eq!(apply_delta(base, &delta).unwrap(), target);
    }

    #[test]
    fn delta_roundtrips_edits_and_small_copies() {
        let base = b"the quick brown fox jumps over the lazy dog\n".repeat(100);
        let mut target = base.clone();
        target[1000] = b'X';
        target.extend_from_slice(b"tail");
        roundtrip(&base, &target, 0);
        roundtrip(b"abcdefghijklmnopqrstuvwxyz", b"0123456789abcdefghijklmnopqrstuvwxyz", 0);
        roundtrip(b"unchanged", b"unchanged", 0);
    }

    #[test]
    fn max_size_bounds_the_result() {
        let base = vec![0u8; 10_000];
        let target = vec![1u8; 10_000];
        assert!(encode_delta(&base, &target, 50).is_none());
        let mut edited = base.clone();
        edited[100] = 2;
        let delta = encode_delta(&base, &edited, 1000).expect("small delta");
        assert!(delta.len() <= 1000);
        assert_eq!(apply_delta(&base, &delta).unwrap(), edited);
    }

    #[test]
    fn large_edited_copy_deltas_compactly() {
        let mut base = vec![0u8; 256 * 1024];
        for (at, byte) in base.iter_mut().enumerate() {
            *byte = (at % 251) as u8;
        }
        let mut target = base.clone();
        target[100_000..110_000].fill(7);
        target.extend_from_slice(&[9u8; 4096]);
        let delta = encode_delta(&base, &target, target.len() / 2).expect("delta");
        assert!(delta.len() < 20_000, "delta is {} bytes", delta.len());
        assert_eq!(apply_delta(&base, &delta).unwrap(), target);
    }
}
