//! Sparse reachability: mark only paths that differ across the uninteresting boundary.

use std::collections::{HashMap, HashSet};

use crate::list_objects::TraversalSink;
use crate::odb::{Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::revwalk::{Revision, SHOWN, UNINTERESTING};
use crate::tree;
use crate::{Error, Result};

fn flags(revision: &Revision<'_>, oid: &Oid) -> u32 {
    revision.flags_of(oid)
}

fn mark_sparse_groups(
    revision: &mut Revision<'_>,
    odb: &Odb,
    hash: HashKind,
    trees: &HashSet<Oid>,
) -> Result<()> {
    let mut has_interesting = false;
    let mut has_uninteresting = false;
    for oid in trees {
        if flags(revision, oid) & UNINTERESTING != 0 {
            has_uninteresting = true;
        } else {
            has_interesting = true;
        }
        if has_interesting && has_uninteresting {
            break;
        }
    }
    if !has_uninteresting || !has_interesting {
        return Ok(());
    }
    let mut children: HashMap<Vec<u8>, HashSet<Oid>> = HashMap::new();
    for oid in trees {
        let uninteresting = flags(revision, oid) & UNINTERESTING != 0;
        let object = match odb.read(oid) {
            Ok(Some(object)) => object,
            Ok(None) => continue,
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        if object.kind != crate::object::ObjectKind::Tree {
            continue;
        }
        for entry in tree::entries(&object.data, hash) {
            let entry = entry?;
            match entry.mode {
                tree::Mode::DIRECTORY => {
                    children.entry(entry.name.to_vec()).or_default().insert(entry.oid);
                    if uninteresting {
                        revision.set_object_flags(entry.oid, UNINTERESTING);
                    }
                }
                tree::Mode::GITLINK => {}
                _ => {
                    if uninteresting {
                        revision.set_object_flags(entry.oid, UNINTERESTING);
                    }
                }
            }
        }
    }
    for group in children.values() {
        mark_sparse_groups(revision, odb, hash, group)?;
    }
    Ok(())
}

/// Marks the parent trees of `commit` uninteresting, and names an uninteresting parent as an
/// edge for a thin pack. Upstream `add_edge_parents`.
fn add_edge_parents(
    revision: &mut Revision<'_>,
    commit: &Oid,
    sink: &mut dyn TraversalSink,
    trees: &mut HashSet<Oid>,
) -> Result<()> {
    for parent in revision.parents_of(commit) {
        let Some(tree) = revision.tree_of(&parent) else { continue };
        trees.insert(tree);
        if flags(revision, &parent) & UNINTERESTING == 0 {
            continue;
        }
        revision.set_object_flags(tree, UNINTERESTING);
        if revision.options().edge_hint && flags(revision, &parent) & SHOWN == 0 {
            revision.set_commit_flags(parent, SHOWN);
            sink.show_edge(parent)?;
        }
    }
    Ok(())
}

/// Upstream `mark_edges_uninteresting` with `sparse=1`.
///
/// `uninteresting_roots` are commits that were given as uninteresting on the revision input.
/// `Revision::prepare` drops them from the prepared list, while upstream `revs->commits`
/// still holds them, so their trees must be marked here too.
pub fn mark_edges_sparse(
    revision: &mut Revision<'_>,
    sink: &mut dyn TraversalSink,
    odb: &Odb,
    hash: HashKind,
    uninteresting_roots: &[Oid],
) -> Result<()> {
    let commits = revision.prepared_commits().to_vec();
    let mut trees: HashSet<Oid> = HashSet::new();
    for commit in &commits {
        let uninteresting = flags(revision, commit) & UNINTERESTING != 0;
        if let Some(tree) = revision.tree_of(commit) {
            if uninteresting {
                revision.set_object_flags(tree, UNINTERESTING);
            }
            trees.insert(tree);
        }
        add_edge_parents(revision, commit, sink, &mut trees)?;
        if uninteresting && revision.options().edge_hint_aggressive && flags(revision, commit) & SHOWN == 0 {
            revision.set_commit_flags(*commit, SHOWN);
            sink.show_edge(*commit)?;
        }
    }
    for oid in uninteresting_roots {
        if let Some(tree) = revision.tree_of(oid) {
            revision.set_object_flags(tree, UNINTERESTING);
            trees.insert(tree);
        }
        add_edge_parents(revision, oid, sink, &mut trees)?;
        if revision.options().edge_hint_aggressive && flags(revision, oid) & SHOWN == 0 {
            revision.set_commit_flags(*oid, SHOWN);
            sink.show_edge(*oid)?;
        }
    }
    mark_sparse_groups(revision, odb, hash, &trees)
}
