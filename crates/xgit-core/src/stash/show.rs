//! Tree views used by `git stash show`.

use crate::error::message;
use crate::loose;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::repository::Repository;
use crate::{Error, Result};

use super::{flatten_tree, write_tree_from_entries};

/// Upstream `stash_worktree_untracked_merge`: the worktree and untracked trees combined,
/// rejecting paths that appear in both.
pub fn combined_untracked_tree(
    repository: &Repository,
    odb: &Odb,
    writer: &loose::Writer<'_>,
    w_tree: &Oid,
    u_tree: &Oid,
) -> Result<Oid> {
    let mut entries = flatten_tree(odb, w_tree)?;
    for (path, value) in flatten_tree(odb, u_tree)? {
        if entries.contains_key(&path) {
            let mut text = b"worktree and untracked commit have duplicate entries: ".to_vec();
            text.extend_from_slice(&path);
            return Err(Error::Fatal(message([&text as _])));
        }
        entries.insert(path, value);
    }
    write_tree_from_entries(repository, odb, writer, &entries)
}

/// The empty tree object id in the repository's hash.
pub fn empty_tree(odb: &Odb) -> Result<Oid> {
    crate::object::hash_object(odb.hash(), crate::object::ObjectKind::Tree, b"")
}
