//! `git backfill`: download the missing blobs of a partial clone in batches, grouped by
//! the path they appear at. Ported from upstream `builtin/backfill.c` and `path-walk.c`.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::environment::Environment;
use crate::list_filter::{self, FilterOptions};
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::pathspec::Pathspec;
use crate::promisor::SparsePatterns;
use crate::repository::Repository;
use crate::revwalk::{Revision, BOTTOM, UNINTERESTING};
use crate::trace2::{self, RepositoryId};
use crate::{Error, Result};

/// Options of `git backfill` that the command line has already parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackfillOptions {
    pub min_batch_size: u64,
    pub sparse: bool,
    pub include_edges: bool,
    pub filter: Option<FilterOptions>,
}

/// Which object types the walk reports.
struct WalkSettings {
    blobs: bool,
}

fn apply_filter(settings: &mut WalkSettings, filter: &FilterOptions) -> Result<()> {
    match filter {
        FilterOptions::BlobNone => settings.blobs = false,
        FilterOptions::BlobLimit(limit) => {
            if *limit != 0 {
                return Err(Error::unsupported("a blob size limit combined with another filter"));
            }
            settings.blobs = false;
        }
        FilterOptions::TreeDepth(depth) => {
            if *depth != 0 {
                return Err(Error::fatal("cannot backfill with these filter options"));
            }
            settings.blobs = false;
        }
        FilterOptions::ObjectType(kind) => {
            settings.blobs &= *kind == ObjectKind::Blob;
        }
        FilterOptions::SparseOid(_) => return Err(Error::unsupported("--filter=sparse:oid")),
        FilterOptions::Combine(parts) => {
            for part in parts {
                apply_filter(settings, part)?;
            }
        }
    }
    Ok(())
}

/// One path's objects, in the order they were first seen.
struct PathList {
    kind: ObjectKind,
    oids: Vec<Oid>,
}

/// The order paths are visited in: tags first, then blobs, then trees, paths within one type
/// in byte order. Upstream `compare_by_type`.
fn rank(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Tag => 0,
        ObjectKind::Blob => 1,
        _ => 2,
    }
}

struct Walk<'a> {
    odb: &'a Odb,
    min_batch_size: u64,
    blobs: bool,
    patterns: Option<SparsePatterns>,
    pathspec: Pathspec,
    paths: HashMap<Vec<u8>, PathList>,
    seen: HashSet<Oid>,
    queued: HashSet<Vec<u8>>,
    stack: BTreeSet<(u8, Vec<u8>)>,
    batch: Vec<Oid>,
}

impl<'a> Walk<'a> {
    fn add(&mut self, path: &[u8], kind: ObjectKind, oid: Oid) {
        self.paths
            .entry(path.to_vec())
            .or_insert_with(|| PathList { kind, oids: Vec::new() })
            .oids
            .push(oid);
    }

    fn push(&mut self, path: Vec<u8>, kind: ObjectKind) {
        if self.queued.insert(path.clone()) {
            self.stack.insert((rank(kind), path));
        }
    }

    fn read_tree(&self, oid: &Oid) -> Result<crate::odb::Object> {
        match self.odb.read(oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Tree => Ok(object),
            Ok(Some(_)) => Err(Error::fatal(format!("bad tree object {oid}").into_bytes())),
            Ok(None) => Err(Error::fatal(format!("failed to walk children of tree {oid}: not found").into_bytes())),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn add_tree_entries(&mut self, base: &[u8], oid: &Oid) -> Result<()> {
        let tree = self.read_tree(oid)?;
        let hash = self.odb.hash();
        let mut path = base.to_vec();
        let base_len = path.len();
        for entry in crate::tree::entries(&tree.data, hash) {
            let entry = entry?;
            let kind = entry.mode.object_kind();
            if kind == ObjectKind::Commit {
                continue;
            }
            if !self.blobs && kind == ObjectKind::Blob {
                continue;
            }
            path.truncate(base_len);
            path.extend_from_slice(entry.name);
            if kind == ObjectKind::Tree {
                path.push(b'/');
            }
            if self.seen.contains(&entry.oid) {
                continue;
            }
            if let Some(patterns) = &self.patterns
                && patterns.excluded(&path, kind == ObjectKind::Tree)
            {
                continue;
            }
            self.seen.insert(entry.oid);
            self.add(&path, kind, entry.oid);
            self.push(path.clone(), kind);
        }
        Ok(())
    }

    fn fill_missing_blobs(&mut self, oids: &[Oid]) -> Result<()> {
        for oid in oids {
            if !self.odb.exists(oid).map_err(Error::from)? {
                self.batch.push(*oid);
            }
        }
        if self.batch.len() as u64 >= self.min_batch_size {
            self.download_batch()?;
        }
        Ok(())
    }

    fn download_batch(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let oids = std::mem::take(&mut self.batch);
        self.odb.fetch_promised(&oids)
    }

    fn walk_path(&mut self, path: &[u8]) -> Result<()> {
        self.queued.remove(path);
        let Some(list) = self.paths.remove(path) else { return Ok(()) };
        if list.oids.is_empty() {
            return Ok(());
        }
        match list.kind {
            ObjectKind::Blob => {
                let matched = self.pathspec.items.is_empty()
                    || self.pathspec.match_pathspec(path, 0, None, false).is_matched();
                if self.blobs && matched {
                    self.fill_missing_blobs(&list.oids)?;
                }
            }
            ObjectKind::Tree => {
                let base = path.to_vec();
                for oid in &list.oids {
                    self.add_tree_entries(&base, oid)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn run(&mut self) -> Result<u64> {
        let mut paths_nr = 0u64;
        while let Some((_, path)) = self.stack.pop_first() {
            paths_nr += 1;
            self.walk_path(&path)?;
        }
        self.download_batch()?;
        Ok(paths_nr)
    }
}

/// Downloads the missing blobs reachable from `revision`'s commits, in batches of at least
/// `min_batch_size`, grouping the blobs of one path together. Upstream `cmd_backfill`.
pub fn backfill(
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    revision: &mut Revision<'_>,
    options: &BackfillOptions,
) -> Result<()> {
    let mut settings = WalkSettings { blobs: true };
    if let Some(filter) = &options.filter {
        if !list_filter::path_walk_compatible(&Some(filter.clone())) {
            return Err(Error::fatal("cannot backfill with these filter options"));
        }
        if let FilterOptions::BlobLimit(limit) = filter
            && *limit != 0
        {
            return Err(Error::fatal("cannot backfill with blob size limits"));
        }
        apply_filter(&mut settings, filter)?;
    }
    let patterns = if options.sparse {
        let sparse = crate::sparse::SparseSettings::from_config(repository, environment)?;
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        let path = crate::sparse::sparse_checkout_file(repository);
        match crate::sparse::PatternList::from_file(
            &path,
            sparse.core_sparse_checkout_cone,
            ignore_case,
            odb.notices(),
        )? {
            Some(patterns) => Some(SparsePatterns::new(patterns)),
            None => {
                return Err(Error::Failed { message: b"problem loading sparse-checkout".to_vec(), status: 1 })
            }
        }
    } else {
        None
    };
    let repo_id = RepositoryId::of(repository);
    if !revision.has_pending() && revision.object_pending().is_empty() {
        if !revision.add_revision_arg(b"HEAD", 0)? {
            return Err(Error::fatal("bad default revision 'HEAD'"));
        }
    }
    revision.options_mut().edge_hint = options.include_edges;
    revision.options_mut().blob_objects = true;
    revision.options_mut().tree_objects = true;
    let region = trace2::Region::new("path-walk", "commit-walk", Some(repo_id));
    trace2::region_enter(&region);
    revision.prepare()?;
    revision.options_mut().blob_objects = settings.blobs;
    revision.options_mut().tree_objects = false;
    let mut commits_nr = 0u64;
    let mut commit_trees: Vec<Oid> = Vec::new();
    let mut parents: Vec<Oid> = Vec::new();
    while let Some(commit) = revision.next_commit()? {
        commits_nr += 1;
        commit_trees.push(commit.tree);
        parents.extend_from_slice(&commit.parents);
    }
    let mut edge_trees: Vec<Oid> = Vec::new();
    if options.include_edges {
        let max_age = revision.options().max_age;
        let mut evaluated = HashSet::new();
        for parent in parents {
            if !evaluated.insert(parent) {
                continue;
            }
            let flags = revision.flags_of(&parent);
            if flags & UNINTERESTING == 0 {
                continue;
            }
            if flags & BOTTOM == 0 && max_age != -1 {
                continue;
            }
            if let Some(tree) = revision.tree_of(&parent) {
                edge_trees.push(tree);
            }
        }
    }
    trace2::data_integer("path-walk", Some(repo_id), "commits", commits_nr as i64);
    trace2::region_leave(&region);
    let region = trace2::Region::new("path-walk", "path-walk", Some(repo_id));
    trace2::region_enter(&region);
    let mut walk = Walk {
        odb,
        min_batch_size: options.min_batch_size.max(1),
        blobs: settings.blobs,
        patterns,
        pathspec: revision.prune_data().clone(),
        paths: HashMap::new(),
        seen: HashSet::new(),
        queued: HashSet::new(),
        stack: BTreeSet::new(),
        batch: Vec::new(),
    };
    for tree in edge_trees.into_iter().chain(commit_trees) {
        if walk.seen.insert(tree) {
            walk.add(b"", ObjectKind::Tree, tree);
        }
    }
    walk.push(b"".to_vec(), ObjectKind::Tree);
    let paths_nr = walk.run()?;
    trace2::data_integer("path-walk", Some(repo_id), "paths", paths_nr as i64);
    trace2::region_leave(&region);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blob_filter_turns_the_walk_to_blobs_only() {
        let mut settings = WalkSettings { blobs: true };
        apply_filter(&mut settings, &FilterOptions::BlobNone).unwrap();
        assert!(!settings.blobs);
    }

    #[test]
    fn a_tree_filter_only_leaves_trees_on() {
        let mut settings = WalkSettings { blobs: true };
        apply_filter(&mut settings, &FilterOptions::TreeDepth(1)).unwrap_err();
        apply_filter(&mut settings, &FilterOptions::TreeDepth(0)).unwrap();
        assert!(!settings.blobs);
        let mut settings = WalkSettings { blobs: true };
        apply_filter(&mut settings, &FilterOptions::ObjectType(ObjectKind::Tree)).unwrap();
        assert!(!settings.blobs);
    }

    #[test]
    fn paths_are_visited_blobs_before_trees() {
        assert!(rank(ObjectKind::Tag) < rank(ObjectKind::Blob));
        assert!(rank(ObjectKind::Blob) < rank(ObjectKind::Tree));
    }
}
