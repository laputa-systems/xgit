//! Walking objects by path for `pack-objects --path-walk`. Ported from upstream
//! `path-walk.c` and `get_object_list_path_walk`.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::list_filter::FilterOptions;
use crate::list_objects::{self, TraversalSink};
use crate::object::ObjectKind;
use crate::object_name::Answer;
use crate::odb::{ReadError, Tag};
use crate::oid::Oid;
use crate::revwalk::{RevCommit, Revision, UNINTERESTING};
use crate::sparse::PatternList;
use crate::tree;
use crate::{Error, Result};

use super::{BitmapWrite, Missing, PackWrite, sparse};

struct PathList {
    kind: ObjectKind,
    oids: Vec<Oid>,
    maybe_interesting: bool,
}

fn kind_rank(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Tag => 0,
        ObjectKind::Blob => 1,
        _ => 2,
    }
}

struct EdgeSink {
    commits: Vec<Oid>,
}

impl TraversalSink for EdgeSink {
    fn show_commit(&mut self, _commit: &RevCommit) -> Result<()> {
        Ok(())
    }

    fn show_object(&mut self, _oid: Oid, _kind: ObjectKind, _path: &[u8]) -> Result<()> {
        Ok(())
    }

    fn show_edge(&mut self, oid: Oid) -> Result<()> {
        self.commits.push(oid);
        Ok(())
    }

    fn trace_skip_tree(&mut self, _path: &[u8]) -> Result<()> {
        Ok(())
    }
}

type Paths = HashMap<Vec<u8>, PathList>;
type Stack = BTreeSet<(u8, Vec<u8>)>;

fn push_path(stack: &mut Stack, queued: &mut HashSet<Vec<u8>>, path: &[u8], kind: ObjectKind) {
    if queued.insert(path.to_vec()) {
        stack.insert((kind_rank(kind), path.to_vec()));
    }
}

fn add_path(
    paths: &mut Paths,
    stack: &mut Stack,
    queued: &mut HashSet<Vec<u8>>,
    path: &[u8],
    kind: ObjectKind,
    oid: Oid,
    interesting: bool,
) {
    let list = paths.entry(path.to_vec()).or_insert_with(|| PathList {
        kind,
        oids: Vec::new(),
        maybe_interesting: false,
    });
    list.maybe_interesting |= interesting;
    list.oids.push(oid);
    push_path(stack, queued, path, kind);
}

struct WalkSettings {
    commits: bool,
    trees: bool,
    blobs: bool,
    tags: bool,
    strict_types: bool,
    blob_limit: u64,
    sparse: Option<PatternList>,
}

impl Default for WalkSettings {
    fn default() -> Self {
        Self {
            commits: true,
            trees: true,
            blobs: true,
            tags: true,
            strict_types: false,
            blob_limit: 0,
            sparse: None,
        }
    }
}

impl WalkSettings {
    fn path_allowed(&self, path: &[u8], kind: ObjectKind) -> bool {
        let direct = path.first() == Some(&b'/');
        if direct && !self.strict_types {
            return true;
        }
        match kind {
            ObjectKind::Commit => self.commits,
            ObjectKind::Tree => self.trees,
            ObjectKind::Blob => self.blobs,
            ObjectKind::Tag => self.tags,
        }
    }

    fn sparse_excludes_blob(&self, path: &[u8]) -> bool {
        self.sparse
            .as_ref()
            .is_some_and(|patterns| !patterns.path_in_sparse_checkout(path))
    }
}

impl PackWrite<'_> {
    fn apply_walk_filter(
        &mut self,
        filter: &FilterOptions,
        revision: &Revision<'_>,
        settings: &mut WalkSettings,
    ) -> Result<bool> {
        match filter {
            FilterOptions::BlobNone => settings.blobs = false,
            FilterOptions::BlobLimit(limit) => {
                if *limit == 0 {
                    settings.blobs = false;
                } else if settings.blob_limit == 0 || *limit < settings.blob_limit {
                    settings.blob_limit = *limit;
                }
            }
            FilterOptions::TreeDepth(depth) => {
                if *depth != 0 {
                    return Ok(false);
                }
                settings.trees = false;
                settings.blobs = false;
            }
            FilterOptions::ObjectType(kind) => {
                settings.commits &= *kind == ObjectKind::Commit;
                settings.tags &= *kind == ObjectKind::Tag;
                settings.trees &= *kind == ObjectKind::Tree;
                settings.blobs &= *kind == ObjectKind::Blob;
                settings.strict_types = true;
            }
            FilterOptions::SparseOid(name) => {
                if settings.sparse.is_some() {
                    self.warn("sparse filter cannot be combined with existing sparse patterns");
                    return Ok(false);
                }
                let Answer::Found(named) = revision.resolve(name, crate::object_name::Hint::Blob)? else {
                    return Ok(false);
                };
                let object = match self.odb.read(&named.oid) {
                    Ok(Some(object)) => object,
                    Ok(None) => return Ok(false),
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                if object.kind != ObjectKind::Blob {
                    return Ok(false);
                }
                let mut patterns = PatternList::new(true);
                let notices = self.odb.notices();
                for line in object.data.split(|&byte| byte == b'\n') {
                    let line = line.strip_suffix(b"\r").unwrap_or(line);
                    if line.is_empty() || line[0] == b'#' {
                        continue;
                    }
                    patterns.add_pattern(line, notices);
                }
                if !patterns.use_cone_patterns() {
                    self.warn("sparse filter is not cone-mode compatible");
                    return Ok(false);
                }
                settings.sparse = Some(patterns);
            }
            FilterOptions::Combine(parts) => {
                for part in parts {
                    if !self.apply_walk_filter(part, revision, settings)? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    fn path_skip_missing(&self, oid: &Oid) -> Result<bool> {
        let exists = self.odb.exists(oid).map_err(Error::from)?;
        if exists {
            return Ok(false);
        }
        match self.options.missing {
            Missing::AllowAny => Ok(true),
            Missing::AllowPromisor => crate::promisor::is_promisor_object(self.odb, oid),
            Missing::Error => Ok(self.options.exclude_promisor_best_effort),
        }
    }

    fn path_in_promisor_pack(&self, oid: &Oid) -> bool {
        self.packs.list.iter().any(|pack| pack.promisor && pack.holds(oid).is_some())
    }

    fn path_walk_add(
        &mut self,
        revision: &Revision<'_>,
        path: &[u8],
        kind: ObjectKind,
        oids: &[Oid],
        commits: &HashMap<Oid, (Oid, Vec<Oid>)>,
    ) -> Result<()> {
        let start = self.entries.entries.len();
        let thin = self.options.thin;
        let exclude_promisor = self.options.exclude_promisor_objects
            || self.options.exclude_promisor_best_effort;
        for &oid in oids {
            if self.path_skip_missing(&oid)? {
                continue;
            }
            if exclude_promisor && self.path_in_promisor_pack(&oid) {
                continue;
            }
            let exclude = revision.flags_of(&oid) & UNINTERESTING != 0;
            if exclude && !thin {
                continue;
            }
            self.add_object_entry(oid, Some(kind), path, exclude)?;
            match kind {
                ObjectKind::Commit => {
                    if self.write_bitmap_index != BitmapWrite::No {
                        self.bitmap_commits.push(oid);
                    }
                    if !exclude
                        && self.islands.is_some()
                        && let Some((tree, parents)) = commits.get(&oid)
                    {
                        self.propagate_island_marks(&oid, tree, parents);
                    }
                }
                ObjectKind::Tree => {
                    if self.islands.is_some() {
                        self.record_tree_depth(&oid, path);
                    }
                }
                _ => {}
            }
        }
        let end = self.entries.entries.len();
        if end > start && self.options.window > 0 {
            self.regions.push((start, end - start));
        }
        Ok(())
    }

    fn path_walk_tree(
        &mut self,
        revision: &Revision<'_>,
        paths: &mut Paths,
        stack: &mut Stack,
        queued: &mut HashSet<Vec<u8>>,
        seen: &mut HashSet<Oid>,
        settings: &WalkSettings,
        base: &[u8],
        oid: &Oid,
    ) -> Result<()> {
        let object = match self.odb.read(oid) {
            Ok(Some(object)) if object.kind == ObjectKind::Tree => object,
            Ok(Some(_)) => return Err(Error::fatal(format!("bad tree object {oid}").into_bytes())),
            Ok(None) => {
                return Err(Error::fatal(format!("failed to walk children of tree {oid}: not found").into_bytes()));
            }
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        let hash = self.hash;
        let mut path = base.to_vec();
        let base_len = path.len();
        for entry in tree::entries(&object.data, hash) {
            let entry = entry?;
            if entry.mode == tree::Mode::GITLINK {
                continue;
            }
            let kind = entry.mode.object_kind();
            if kind == ObjectKind::Blob && !settings.blobs {
                continue;
            }
            path.truncate(base_len);
            path.extend_from_slice(entry.name);
            if kind == ObjectKind::Tree {
                path.push(b'/');
            }
            if seen.contains(&entry.oid) {
                if kind == ObjectKind::Tree
                    && settings.sparse.is_some()
                    && !paths.contains_key(path.as_slice())
                    && !settings.sparse_excludes_blob(&path)
                {
                    let interesting = revision.flags_of(&entry.oid) & UNINTERESTING == 0;
                    add_path(paths, stack, queued, &path, kind, entry.oid, interesting);
                }
                continue;
            }
            if kind == ObjectKind::Blob && settings.sparse_excludes_blob(&path) {
                continue;
            }
            seen.insert(entry.oid);
            let interesting = revision.flags_of(&entry.oid) & UNINTERESTING == 0;
            add_path(paths, stack, queued, &path, kind, entry.oid, interesting);
        }
        Ok(())
    }

    fn path_walk_visit(
        &mut self,
        revision: &Revision<'_>,
        paths: &mut Paths,
        stack: &mut Stack,
        queued: &mut HashSet<Vec<u8>>,
        seen: &mut HashSet<Oid>,
        settings: &WalkSettings,
        commits: &HashMap<Oid, (Oid, Vec<Oid>)>,
        path: &[u8],
    ) -> Result<()> {
        queued.remove(path);
        let Some(list) = paths.remove(path) else { return Ok(()) };
        if list.oids.is_empty() {
            return Ok(());
        }
        if self.options.sparse {
            let mut interesting = list.maybe_interesting;
            if interesting {
                interesting = false;
                for oid in &list.oids {
                    match list.kind {
                        ObjectKind::Tree | ObjectKind::Blob => {
                            if revision.flags_of(oid) & UNINTERESTING == 0 {
                                interesting = true;
                                break;
                            }
                        }
                        _ => {
                            interesting = true;
                            break;
                        }
                    }
                }
            }
            if !interesting {
                return Ok(());
            }
        }
        let direct = path.first() == Some(&b'/');
        if settings.path_allowed(path, list.kind) {
            if list.kind == ObjectKind::Blob && settings.blob_limit != 0 && !direct {
                let limit = settings.blob_limit;
                let mut kept = Vec::new();
                for oid in &list.oids {
                    let keep = match self.odb.info(oid) {
                        Ok(Some(info)) => info.kind != ObjectKind::Blob || info.size < limit,
                        Ok(None) => true,
                        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                        Err(ReadError::Failed(error)) => return Err(error),
                    };
                    if keep {
                        kept.push(*oid);
                    }
                }
                if !kept.is_empty() {
                    self.path_walk_add(revision, path, list.kind, &kept, commits)?;
                }
            } else {
                self.path_walk_add(revision, path, list.kind, &list.oids, commits)?;
            }
        }
        if list.kind == ObjectKind::Tree && (!direct || settings.trees) {
            let expand: &[u8] = if path == b"/tagged-trees" { b"" } else { path };
            for oid in &list.oids {
                self.path_walk_tree(revision, paths, stack, queued, seen, settings, expand, oid)?;
            }
        }
        Ok(())
    }

    fn path_walk_pending(
        &mut self,
        revision: &mut Revision<'_>,
        paths: &mut Paths,
        stack: &mut Stack,
        queued: &mut HashSet<Vec<u8>>,
        seen: &mut HashSet<Oid>,
    ) -> Result<()> {
        let pending = revision.object_pending().to_vec();
        let mut tags = Vec::new();
        let mut tagged_blobs = Vec::new();
        let mut tagged_trees = Vec::new();
        for item in pending {
            if item.kind == ObjectKind::Commit {
                continue;
            }
            let mut oid = item.oid;
            let mut kind = item.kind;
            loop {
                if kind != ObjectKind::Tag {
                    break;
                }
                if !seen.insert(oid) {
                    break;
                }
                tags.push(oid);
                let object = match self.odb.read(&oid) {
                    Ok(Some(object)) => object,
                    Ok(None) => break,
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                let Some(tag) = Tag::parse(&oid, &object.data)? else { break };
                oid = tag.target;
                kind = tag.kind;
            }
            if kind == ObjectKind::Tag || !seen.insert(oid) {
                continue;
            }
            match kind {
                ObjectKind::Tree => {
                    match &item.path {
                        Some(path) if !path.is_empty() => {
                            let mut full = path.clone();
                            full.push(b'/');
                            add_path(paths, stack, queued, &full, kind, oid, true);
                        }
                        Some(_) => add_path(paths, stack, queued, b"", kind, oid, true),
                        None => tagged_trees.push(oid),
                    }
                }
                ObjectKind::Blob => match &item.path {
                    Some(path) => add_path(paths, stack, queued, path, kind, oid, true),
                    None => tagged_blobs.push(oid),
                },
                _ => {}
            }
        }
        self.path_walk_pending_list(paths, stack, queued, b"/tags", ObjectKind::Tag, &tags);
        self.path_walk_pending_list(paths, stack, queued, b"/tagged-blobs", ObjectKind::Blob, &tagged_blobs);
        self.path_walk_pending_list(paths, stack, queued, b"/tagged-trees", ObjectKind::Tree, &tagged_trees);
        Ok(())
    }

    fn path_walk_pending_list(
        &self,
        paths: &mut Paths,
        stack: &mut Stack,
        queued: &mut HashSet<Vec<u8>>,
        path: &[u8],
        kind: ObjectKind,
        oids: &[Oid],
    ) {
        if oids.is_empty() {
            return;
        }
        paths.insert(
            path.to_vec(),
            PathList { kind, oids: oids.to_vec(), maybe_interesting: true },
        );
        push_path(stack, queued, path, kind);
    }
}

impl PackWrite<'_> {
    pub(super) fn path_walk_revisions(
        &mut self,
        revision: &mut Revision<'_>,
        uninteresting_roots: &[Oid],
    ) -> Result<bool> {
        let repo_id = crate::trace2::RepositoryId::of(self.repository);
        let outer = crate::trace2::Region::new("pack-objects", "path-walk", Some(repo_id));
        crate::trace2::region_enter(&outer);
        let result = self.path_walk_inner(revision, uninteresting_roots, repo_id);
        crate::trace2::region_leave(&outer);
        result
    }

    fn path_walk_inner(
        &mut self,
        revision: &mut Revision<'_>,
        uninteresting_roots: &[Oid],
        repo_id: crate::trace2::RepositoryId,
    ) -> Result<bool> {
        let mut settings = WalkSettings::default();
        if let Some(filter) = self.options.filter.clone()
            && !self.apply_walk_filter(&filter, revision, &mut settings)?
        {
            self.warn("failed to pack objects via path-walk");
            return Ok(false);
        }
        let mut paths = Paths::new();
        let mut stack = Stack::new();
        let mut queued = HashSet::new();
        let mut seen = HashSet::new();
        paths.insert(
            Vec::new(),
            PathList { kind: ObjectKind::Tree, oids: Vec::new(), maybe_interesting: true },
        );
        push_path(&mut stack, &mut queued, b"", ObjectKind::Tree);

        let mut edges = EdgeSink { commits: Vec::new() };
        let (odb, hash) = (self.odb, self.hash);
        if self.options.sparse {
            sparse::mark_edges_sparse(revision, &mut edges, odb, hash, uninteresting_roots)?;
        } else {
            list_objects::mark_edges_uninteresting(revision, &mut edges)?;
        }
        for commit in edges.commits {
            let Some(tree) = revision.tree_of(&commit) else { continue };
            if seen.insert(tree)
                && let Some(root) = paths.get_mut(b"".as_slice())
            {
                root.oids.push(tree);
            }
        }

        let commit_region = crate::trace2::Region::new("path-walk", "commit-walk", Some(repo_id));
        crate::trace2::region_enter(&commit_region);
        self.path_walk_pending(revision, &mut paths, &mut stack, &mut queued, &mut seen)?;
        let mut commits = Vec::new();
        let mut commit_infos: HashMap<Oid, (Oid, Vec<Oid>)> = HashMap::new();
        let mut commits_nr = 0u64;
        while let Some(commit) = revision.next_commit()? {
            commits_nr += 1;
            commits.push(commit.oid);
            commit_infos.insert(commit.oid, (commit.tree, commit.parents.clone()));
            if seen.insert(commit.tree)
                && let Some(root) = paths.get_mut(b"".as_slice())
            {
                root.oids.push(commit.tree);
            }
        }
        crate::trace2::data_integer("path-walk", Some(repo_id), "commits", commits_nr as i64);
        crate::trace2::region_leave(&commit_region);

        let path_region = crate::trace2::Region::new("path-walk", "path-walk", Some(repo_id));
        crate::trace2::region_enter(&path_region);
        if settings.commits && !commits.is_empty() {
            self.path_walk_add(revision, b"", ObjectKind::Commit, &commits, &commit_infos)?;
        }
        let mut paths_nr = 0u64;
        while let Some((_, path)) = stack.pop_first() {
            paths_nr += 1;
            self.path_walk_visit(
                revision,
                &mut paths,
                &mut stack,
                &mut queued,
                &mut seen,
                &settings,
                &commit_infos,
                &path,
            )?;
        }
        if !paths.is_empty() {
            let remaining: Vec<Vec<u8>> = paths.keys().cloned().collect();
            for path in remaining {
                let kind = paths.get(path.as_slice()).map_or(ObjectKind::Tree, |list| list.kind);
                push_path(&mut stack, &mut queued, &path, kind);
            }
            while let Some((_, path)) = stack.pop_first() {
                paths_nr += 1;
                self.path_walk_visit(
                    revision,
                    &mut paths,
                    &mut stack,
                    &mut queued,
                    &mut seen,
                    &settings,
                    &commit_infos,
                    &path,
                )?;
            }
        }
        crate::trace2::data_integer("path-walk", Some(repo_id), "paths", paths_nr as i64);
        crate::trace2::region_leave(&path_region);
        Ok(true)
    }
}
