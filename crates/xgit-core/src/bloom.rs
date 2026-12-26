//! Changed-path Bloom filters for commit-graph files.
//!
//! Ported from upstream Git `bloom.c`.

mod filter;

pub use filter::{
    add_key_to_filter, bloom_filter_contains, bloom_filter_contains_vec, bloom_key_fill,
    bloom_keyvec_new, compute_filter, test_bloom_murmur3_seeded, tree_has_high_bit_paths, BloomFilter,
    BloomFilterRef, BloomFilterSettings, BloomKey, BloomKeyVec, Computed,
};

/// The header at the start of the Bloom data chunk.
pub const BLOOM_DATA_CHUNK_HEADER_SIZE: usize = 3 * 4;
pub const DEFAULT_BLOOM_MAX_CHANGES: u32 = 512;
