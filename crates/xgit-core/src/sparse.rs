//! Sparse checkout: patterns, worktree updates and the sparse index.
//!
//! Ported from upstream Git `sparse-index.c`, `builtin/sparse-checkout.c` and the sparse
//! parts of `dir.c`, `unpack-trees.c`, `read-cache.c` and `worktree.c`.

mod config;
mod convert;
mod pattern;
mod update;

pub use config::{
    config_error, ensure_worktree_config, set_sparse_index_config, set_worktree_config, sparse_checkout_file,
};
pub use convert::{expand_index, write_index};
pub use pattern::{Match, PatternList};
pub use update::{
    SparseSettings, clean_directories, clean_tracked_sparse_directories,
    clear_skip_worktree_from_present_files, patterns_from_repository, sparse_directories,
    update_working_directory,
};
