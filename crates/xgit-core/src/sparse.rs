//! Sparse checkout: patterns, worktree updates and the sparse index.
//!
//! Ported from upstream Git `sparse-index.c`, `builtin/sparse-checkout.c` and the sparse
//! parts of `dir.c`, `unpack-trees.c`, `read-cache.c` and `worktree.c`.

mod config;
mod pattern;
mod update;

pub use config::{
    ConfigFile, SparseMode, config_error, disable_sparse_index_config, enable_sparse_index_config,
    ensure_worktree_config, set_config, set_worktree_config, sparse_checkout_file, update_modes,
};
pub(crate) use pattern::Match;
pub use pattern::PatternList;
pub(crate) use update::ignore_case;
pub use update::{
    CleanOptions, SparseSettings, UpdateOptions, UpdateOutcome, clean_directories,
    update_working_directory, write_patterns_and_update,
};

/// Clears upstream's `give_advice_on_expansion` for this process, as `sparse-checkout
/// disable` does.
pub fn suppress_expansion_advice() {
    crate::index::sparse::suppress_expansion_advice();
}
