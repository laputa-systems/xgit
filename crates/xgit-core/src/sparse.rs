//! Sparse checkout: patterns, worktree updates and the sparse index.
//!
//! Ported from upstream Git `sparse-index.c`, `builtin/sparse-checkout.c` and the sparse
//! parts of `dir.c`, `unpack-trees.c`, `read-cache.c` and `worktree.c`.

mod config;
mod convert;
mod pattern;
mod update;

pub use config::{
    ConfigFile, config_error, disable_sparse_index_config, enable_sparse_index_config,
    ensure_worktree_config, set_worktree_config, sparse_checkout_file,
};
pub use pattern::PatternList;
pub use update::{
    CleanOptions, SparseSettings, UpdateOptions, UpdateOutcome, clean_directories,
    clear_skip_worktree_from_present_files, update_working_directory,
};
