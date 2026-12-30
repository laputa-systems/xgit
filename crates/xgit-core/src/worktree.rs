//! Linked worktrees: their administrative files, listing, pruning, locking, moving, removing,
//! repairing and creating them.
//!
//! Ported from upstream `worktree.c` and `builtin/worktree.c`.

mod add;
mod display;
mod fs;
mod linking;
mod list;
mod manage;
mod ops;
mod repair;

pub use add::{add, AddArgs, AddOptions};
pub use display::{display_width, quote_path, write_name_quoted};
pub use fs::{
    file_exists, is_directory, is_git_directory, read_gitfile_gently, read_gitfile_raw, real_path,
    real_path_die, remove_recursively, sanitize_refname_component, worktree_basename,
};
pub use list::{
    Worktree, find_by_path, find_worktree, get_worktrees, linked_path, prune_reason,
    should_prune_worktree, worktree_refs,
};
pub use manage::{move_worktree, remove_worktree};
pub use repair::{repair, repair_worktrees_after_gitdir_move};
pub use ops::{
    ListOptions, PruneOptions, delete_git_dir, delete_worktrees_dir_if_empty, list, lock, main_path,
    prune, unlock,
};
