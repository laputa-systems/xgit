//! Unpacking trees into the index and merging trees into the current index.
//!
//! Ported from upstream Git `unpack-trees.c` and `unpack-trees.h`.

use crate::index::{AddOptions, Entry, Index, Settings, Stage};
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::tree::{self, Mode};
use crate::{Error, Result};

/// Upstream `MAX_UNPACK_TREES`.
pub const MAX_UNPACK_TREES: usize = 8;

/// Upstream `enum unpack_trees_reset_type`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reset {
    #[default]
    None,
    ProtectUntracked,
    OverwriteUntracked,
}

/// How one and two tree merges are chosen. Upstream `opts.fn`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Merge {
    #[default]
    None,
    OneWay,
    Bind,
    TwoWay,
    ThreeWay,
}

/// Upstream `struct unpack_trees_options`, with the fields the read-tree and porcelain
/// callers set.
#[derive(Clone, Debug)]
pub struct UnpackOptions {
    pub merge: bool,
    pub update: bool,
    pub preserve_ignored: bool,
    pub clone: bool,
    pub index_only: bool,
    pub trivial_merges_only: bool,
    pub verbose_update: bool,
    pub aggressive: bool,
    pub skip_unmerged: bool,
    pub initial_checkout: bool,
    pub diff_index_cached: bool,
    pub skip_sparse_checkout: bool,
    pub quiet: bool,
    pub exiting_early: bool,
    pub dry_run: bool,
    pub skip_cache_tree_update: bool,
    pub reset: Reset,
    pub prefix: Option<Vec<u8>>,
    pub head_idx: i32,
    pub kind: Merge,
}

impl Default for UnpackOptions {
    fn default() -> Self {
        Self {
            merge: false,
            update: false,
            preserve_ignored: false,
            clone: false,
            index_only: false,
            trivial_merges_only: false,
            verbose_update: false,
            aggressive: false,
            skip_unmerged: false,
            initial_checkout: false,
            diff_index_cached: false,
            skip_sparse_checkout: false,
            quiet: false,
            exiting_early: false,
            dry_run: false,
            skip_cache_tree_update: false,
            reset: Reset::None,
            prefix: None,
            head_idx: -1,
            kind: Merge::None,
        }
    }
}

/// One entry of a tree object, with its full path from the root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeItem {
    pub path: Vec<u8>,
    pub mode: Mode,
    pub oid: Oid,
}

/// Reads a tree object recursively into entries, in tree order, with `prefix` prepended.
pub fn flatten_tree(odb: &Odb, tree_oid: Oid, prefix: &[u8]) -> Result<Vec<TreeItem>> {
    let mut out = Vec::new();
    let mut path = prefix.to_vec();
    flatten_at(odb, tree_oid, &mut path, &mut out)?;
    Ok(out)
}

fn flatten_at(odb: &Odb, tree_oid: Oid, path: &mut Vec<u8>, out: &mut Vec<TreeItem>) -> Result<()> {
    let Some(object) = odb.read(&tree_oid)? else {
        return Err(Error::failed(format!("Could not read {tree_oid}")));
    };
    if object.kind != ObjectKind::Tree {
        return Err(Error::failed(format!("Object {tree_oid} not a tree")));
    }
    for entry in tree::entries(&object.data, odb.hash()) {
        let entry = entry?;
        let base = path.len();
        path.extend_from_slice(entry.name);
        if entry.mode.is_directory() {
            path.push(b'/');
            flatten_at(odb, entry.oid, path, out)?;
        } else {
            out.push(TreeItem { path: path.clone(), mode: entry.mode, oid: entry.oid });
        }
        path.truncate(base);
    }
    Ok(())
}

/// Adds a single tree entry to the index, replacing conflicting entries like upstream's
/// non-merge traversal.
pub fn add_tree_item(index: &mut Index, item: &TreeItem, settings: &Settings) -> Result<()> {
    let entry = Entry::new(item.path.clone(), Stage::Merged, item.mode, item.oid);
    index.add(entry, AddOptions { add: true, replace: true }, settings)?;
    Ok(())
}

/// Empties the entries of an index, keeping its format and extensions not invalidated by the
/// change.
pub fn clear_index(index: &mut Index) -> Result<()> {
    let mut paths: Vec<Vec<u8>> = Vec::new();
    for entry in index.entries() {
        if paths.last().map(Vec::as_slice) != Some(entry.path.as_slice()) {
            paths.push(entry.path.clone());
        }
    }
    for path in paths {
        index.remove(&path)?;
    }
    Ok(())
}

/// Upstream `unpack_trees`. The first slice implements reading trees into the index; merge
/// rules are added below as they are ported.
pub fn unpack_trees(
    odb: &Odb,
    index: &mut Index,
    trees: &[Oid],
    options: &UnpackOptions,
    settings: &Settings,
) -> Result<()> {
    if trees.len() > MAX_UNPACK_TREES {
        return Err(Error::fatal(format!("I cannot read more than {MAX_UNPACK_TREES} trees")));
    }
    if !options.merge {
        clear_index(index)?;
        for &tree in trees {
            for item in flatten_tree(odb, tree, options.prefix.as_deref().unwrap_or_default())? {
                add_tree_item(index, &item, settings)?;
            }
        }
        return Ok(());
    }
    match options.kind {
        Merge::Bind => {
            for &tree in trees {
                for item in flatten_tree(odb, tree, options.prefix.as_deref().unwrap_or_default())? {
                    add_tree_item(index, &item, settings)?;
                }
            }
            Ok(())
        }
        Merge::OneWay => {
            clear_index(index)?;
            for &tree in trees {
                for item in flatten_tree(odb, tree, b"")? {
                    add_tree_item(index, &item, settings)?;
                }
            }
            Ok(())
        }
        Merge::TwoWay | Merge::ThreeWay => {
            Err(Error::unsupported("merging trees with read-tree"))
        }
        Merge::None => Ok(()),
    }
}
