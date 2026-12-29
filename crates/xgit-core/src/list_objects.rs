//! Walking from commits to trees and blobs, with object filters. Ported from upstream
//! `list-objects.c`, `list-objects-filter.c` and `list-objects-filter-options.c`.

use std::collections::{HashMap, HashSet};

use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::pathspec::{Interesting, Pathspec};
use crate::tree::{self, Mode};
use crate::{Error, Result};

use crate::revwalk::{Pending, RevCommit, Revision, NOT_USER_GIVEN, SEEN, SHOWN, UNINTERESTING};

const LOFS_COMMIT: u8 = 0;
const LOFS_TAG: u8 = 1;
const LOFS_BEGIN_TREE: u8 = 2;
const LOFS_END_TREE: u8 = 3;
const LOFS_BLOB: u8 = 4;

const LOFR_ZERO: u8 = 0;
const LOFR_MARK_SEEN: u8 = 1 << 0;
const LOFR_DO_SHOW: u8 = 1 << 1;
const LOFR_SKIP_TREE: u8 = 1 << 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterOptions {
    BlobNone,
    BlobLimit(u64),
    TreeDepth(u64),
    SparseOid(Vec<u8>),
    ObjectType(ObjectKind),
    Combine(Vec<FilterOptions>),
}

#[derive(Default)]
struct OmitSet {
    order: Vec<Oid>,
    present: HashSet<Oid>,
}

impl OmitSet {
    fn insert(&mut self, oid: Oid) {
        if self.present.insert(oid) {
            self.order.push(oid);
        }
    }
    fn remove(&mut self, oid: &Oid) {
        if self.present.remove(oid) {
            self.order.retain(|other| other != oid);
        }
    }
}

struct SparsePattern {
    pattern: Vec<u8>,
    negative: bool,
    directory_only: bool,
    anchored: bool,
}

struct SparseState {
    patterns: Vec<SparsePattern>,
    frames: Vec<SparseFrame>,
    shown_trees: HashSet<Oid>,
}

#[derive(Clone, Copy)]
struct SparseFrame {
    default_match: bool,
    child_prov_omit: bool,
}

fn parse_sparse_patterns(data: &[u8]) -> Vec<SparsePattern> {
    let mut patterns = Vec::new();
    for line in data.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        let mut text = line;
        let negative = text.first() == Some(&b'!');
        if negative {
            text = &text[1..];
        }
        let anchored = text.first() == Some(&b'/');
        if anchored {
            text = &text[1..];
        }
        let directory_only = text.last() == Some(&b'/');
        if directory_only {
            text = &text[..text.len() - 1];
        }
        if text.is_empty() {
            continue;
        }
        patterns.push(SparsePattern {
            pattern: text.to_vec(),
            negative,
            directory_only,
            anchored,
        });
    }
    patterns
}

fn sparse_wildmatch(pattern: &[u8], text: &[u8]) -> bool {
    crate::wildmatch::matches(pattern, text, crate::wildmatch::Flags::default())
}

fn sparse_matches(patterns: &[SparsePattern], path: &[u8], is_dir: bool) -> Option<bool> {
    let mut decided: Option<bool> = None;
    let basename = path.rsplit(|&byte| byte == b'/').next().unwrap_or(path);
    for rule in patterns {
        if rule.directory_only && !is_dir && !path.starts_with(rule.pattern.as_slice()) {
            continue;
        }
        let matched = if rule.pattern.contains(&b'/') || rule.anchored {
            if rule.directory_only {
                path == rule.pattern.as_slice()
                    || path.starts_with(rule.pattern.as_slice())
                        && path.get(rule.pattern.len()) == Some(&b'/')
                    || sparse_wildmatch(&rule.pattern, path)
            } else {
                sparse_wildmatch(&rule.pattern, path)
            }
        } else if rule.directory_only {
            basename == rule.pattern.as_slice() || path == rule.pattern.as_slice()
        } else {
            basename == rule.pattern.as_slice() || sparse_wildmatch(&rule.pattern, basename)
        };
        if !matched {
            continue;
        }
        decided = Some(!rule.negative);
    }
    decided
}

enum NodeState {
    BlobNone,
    BlobLimit(u64),
    TreeDepth { seen_at_depth: HashMap<Oid, u64>, current_depth: u64, exclude_depth: u64 },
    Sparse(SparseState),
    ObjectType(ObjectKind),
    Combine(Vec<SubFilter>),
}

struct SubFilter {
    instance: FilterInstance,
    seen: HashSet<Oid>,
    skip_tree: Option<Oid>,
    is_skipping_tree: bool,
}

struct FilterInstance {
    state: NodeState,
    omits: OmitSet,
    collect_omits: bool,
}

impl FilterInstance {
    fn new(options: &FilterOptions, rev: &Revision<'_>, collect_omits: bool) -> Result<Self> {
        let state = match options {
            FilterOptions::BlobNone => NodeState::BlobNone,
            FilterOptions::BlobLimit(limit) => NodeState::BlobLimit(*limit),
            FilterOptions::TreeDepth(depth) => NodeState::TreeDepth {
                seen_at_depth: HashMap::new(),
                current_depth: 0,
                exclude_depth: *depth,
            },
            FilterOptions::ObjectType(kind) => NodeState::ObjectType(*kind),
            FilterOptions::SparseOid(name) => {
                let oid = match rev.resolve(name, crate::object_name::Hint::Blob)? {
                    crate::object_name::Answer::Found(named) => named.oid,
                    _ => {
                        return Err(Error::Fatal([
                            b"unable to access sparse blob in '".as_slice(),
                            name,
                            b"'",
                        ]
                        .concat()))
                    }
                };
                let object = match rev.odb().read(&oid) {
                    Ok(Some(object)) => object,
                    Ok(None) => {
                        return Err(Error::Fatal([
                            b"unable to access sparse blob in '".as_slice(),
                            name,
                            b"'",
                        ]
                        .concat()))
                    }
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                if object.kind != ObjectKind::Blob {
                    let mut text = b"unable to parse sparse filter data in ".to_vec();
                    text.extend_from_slice(oid.to_string().as_bytes());
                    return Err(Error::Fatal(text));
                }
                let patterns = parse_sparse_patterns(&object.data);
                NodeState::Sparse(SparseState {
                    patterns,
                    frames: vec![SparseFrame { default_match: false, child_prov_omit: false }],
                    shown_trees: HashSet::new(),
                })
            }
            FilterOptions::Combine(parts) => {
                let mut subs = Vec::new();
                for part in parts {
                    subs.push(SubFilter {
                        instance: FilterInstance::new(part, rev, collect_omits)?,
                        seen: HashSet::new(),
                        skip_tree: None,
                        is_skipping_tree: false,
                    });
                }
                NodeState::Combine(subs)
            }
        };
        Ok(Self { state, omits: OmitSet::default(), collect_omits })
    }

    fn finalize(&mut self) {
        if let NodeState::Combine(subs) = &mut self.state {
            for sub in subs.iter_mut() {
                sub.instance.finalize();
                for &oid in &sub.instance.omits.order {
                    if self.collect_omits && self.omits.present.insert(oid) {
                        self.omits.order.push(oid);
                    }
                }
            }
        }
    }

    fn filter_object(
        &mut self,
        rev: &Revision<'_>,
        situation: u8,
        oid: Oid,
        _kind: ObjectKind,
        pathname: &[u8],
        filename: &[u8],
    ) -> Result<u8> {
        let collect = self.collect_omits;
        match &mut self.state {
            NodeState::BlobNone => match situation {
                LOFS_TAG | LOFS_COMMIT | LOFS_BEGIN_TREE => Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW),
                LOFS_END_TREE => Ok(LOFR_ZERO),
                LOFS_BLOB => {
                    if collect {
                        self.omits.insert(oid);
                    }
                    Ok(LOFR_MARK_SEEN)
                }
                _ => Ok(LOFR_ZERO),
            },
            NodeState::BlobLimit(max_bytes) => match situation {
                LOFS_TAG | LOFS_COMMIT | LOFS_BEGIN_TREE => Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW),
                LOFS_END_TREE => Ok(LOFR_ZERO),
                LOFS_BLOB => {
                    let include = match rev.odb().info(&oid) {
                        Ok(Some(info)) if info.kind == ObjectKind::Blob => info.size < *max_bytes,
                        _ => true,
                    };
                    if include {
                        if collect {
                            self.omits.remove(&oid);
                        }
                        Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW)
                    } else {
                        if collect {
                            self.omits.insert(oid);
                        }
                        Ok(LOFR_MARK_SEEN)
                    }
                }
                _ => Ok(LOFR_ZERO),
            },
            NodeState::ObjectType(wanted) => match situation {
                LOFS_TAG => {
                    if *wanted == ObjectKind::Tag { Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW) } else { Ok(LOFR_MARK_SEEN) }
                }
                LOFS_COMMIT => {
                    if *wanted == ObjectKind::Commit {
                        Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW)
                    } else {
                        Ok(LOFR_MARK_SEEN)
                    }
                }
                LOFS_BEGIN_TREE => {
                    if matches!(wanted, ObjectKind::Commit | ObjectKind::Tag) {
                        Ok(LOFR_SKIP_TREE)
                    } else if *wanted == ObjectKind::Tree {
                        Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW)
                    } else {
                        Ok(LOFR_MARK_SEEN)
                    }
                }
                LOFS_BLOB => {
                    if *wanted == ObjectKind::Blob {
                        Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW)
                    } else {
                        Ok(LOFR_MARK_SEEN)
                    }
                }
                _ => Ok(LOFR_ZERO),
            },
            NodeState::TreeDepth { seen_at_depth, current_depth, exclude_depth } => {
                let include_it = *current_depth < *exclude_depth;
                match situation {
                    LOFS_TAG | LOFS_COMMIT => Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW),
                    LOFS_END_TREE => {
                        *current_depth = current_depth.saturating_sub(1);
                        Ok(LOFR_ZERO)
                    }
                    LOFS_BLOB => {
                        if collect {
                            if include_it {
                                self.omits.remove(&oid);
                            } else {
                                self.omits.insert(oid);
                            }
                        }
                        if include_it { Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW) } else { Ok(LOFR_ZERO) }
                    }
                    LOFS_BEGIN_TREE => {
                        let already_seen = seen_at_depth
                            .get(&oid)
                            .is_some_and(|depth| *current_depth >= *depth);
                        let result = if already_seen {
                            LOFR_SKIP_TREE
                        } else {
                            let been_omitted = if collect {
                                if include_it {
                                    self.omits.present.contains(&oid)
                                } else {
                                    let had = self.omits.present.contains(&oid);
                                    self.omits.insert(oid);
                                    had
                                }
                            } else {
                                false
                            };
                            if include_it {
                                if collect {
                                    self.omits.remove(&oid);
                                }
                                LOFR_DO_SHOW
                            } else if collect && !been_omitted {
                                LOFR_ZERO
                            } else {
                                LOFR_SKIP_TREE
                            }
                        };
                        if !already_seen {
                            seen_at_depth.insert(oid, *current_depth);
                        }
                        *current_depth += 1;
                        Ok(result)
                    }
                    _ => Ok(LOFR_ZERO),
                }
            }
            NodeState::Sparse(state) => {
                match situation {
                    LOFS_TAG | LOFS_COMMIT => Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW),
                    LOFS_BEGIN_TREE => {
                        let matched = sparse_matches(&state.patterns, pathname, true)
                            .unwrap_or_else(|| state.frames.last().is_some_and(|frame| frame.default_match));
                        state.frames.push(SparseFrame { default_match: matched, child_prov_omit: false });
                        if state.shown_trees.contains(&oid) {
                            return Ok(LOFR_ZERO);
                        }
                        state.shown_trees.insert(oid);
                        Ok(LOFR_DO_SHOW)
                    }
                    LOFS_END_TREE => {
                        let frame = state.frames.pop().unwrap_or(SparseFrame {
                            default_match: false,
                            child_prov_omit: false,
                        });
                        if let Some(parent) = state.frames.last_mut() {
                            parent.child_prov_omit |= frame.child_prov_omit;
                        }
                        if !frame.child_prov_omit { Ok(LOFR_MARK_SEEN) } else { Ok(LOFR_ZERO) }
                    }
                    LOFS_BLOB => {
                        let frame = state.frames.last().copied().unwrap_or(SparseFrame {
                            default_match: false,
                            child_prov_omit: false,
                        });
                        let matched = sparse_matches(&state.patterns, pathname, false)
                            .unwrap_or(frame.default_match);
                        if matched {
                            if collect {
                                self.omits.remove(&oid);
                            }
                            Ok(LOFR_MARK_SEEN | LOFR_DO_SHOW)
                        } else {
                            if collect {
                                self.omits.insert(oid);
                            }
                            if let Some(current) = state.frames.last_mut() {
                                current.child_prov_omit = true;
                            }
                            Ok(LOFR_ZERO)
                        }
                    }
                    _ => Ok(LOFR_ZERO),
                }
            }
            NodeState::Combine(subs) => {
                let mut combined = LOFR_DO_SHOW | LOFR_MARK_SEEN | LOFR_SKIP_TREE;
                for sub in subs.iter_mut() {
                    let result = if sub.is_skipping_tree {
                        if situation == LOFS_END_TREE && sub.skip_tree == Some(oid) {
                            sub.is_skipping_tree = false;
                            LOFR_ZERO
                        } else {
                            LOFR_ZERO
                        }
                    } else if sub.seen.contains(&oid) {
                        LOFR_ZERO
                    } else {
                        let result = sub.instance.filter_object(
                            rev,
                            situation,
                            oid,
                            _kind,
                            pathname,
                            filename,
                        )?;
                        if result & LOFR_MARK_SEEN != 0 {
                            sub.seen.insert(oid);
                        }
                        if result & LOFR_SKIP_TREE != 0 {
                            sub.is_skipping_tree = true;
                            sub.skip_tree = Some(oid);
                        }
                        result
                    };
                    if result & LOFR_DO_SHOW == 0 {
                        combined &= !LOFR_DO_SHOW;
                    }
                    if result & LOFR_MARK_SEEN == 0 {
                        combined &= !LOFR_MARK_SEEN;
                    }
                    if !sub.is_skipping_tree {
                        combined &= !LOFR_SKIP_TREE;
                    }
                    let _ = filename;
                }
                Ok(combined)
            }
        }
    }
}

pub trait TraversalSink {
    fn show_commit(&mut self, commit: &RevCommit) -> Result<()>;
    fn show_object(&mut self, oid: Oid, kind: ObjectKind, path: &[u8]) -> Result<()>;
    fn show_edge(&mut self, oid: Oid) -> Result<()>;
    fn trace_skip_tree(&mut self, path: &[u8]) -> Result<()>;
}

struct Traversal<'r, 'a> {
    revision: &'r mut Revision<'a>,
    sink: &'r mut dyn TraversalSink,
    filter: Option<FilterInstance>,
    depth: i64,
    /// The kind of each object already queried for a seen tree entry, so a shared tree
    /// does not cost a pack lookup per entry per commit.
    seen_kinds: HashMap<Oid, Option<ObjectKind>>,
}

/// Upstream `traverse_commit_list_filtered`.
pub fn traverse_commit_list_filtered(
    revision: &mut Revision<'_>,
    sink: &mut dyn TraversalSink,
    collect_omitted: bool,
) -> Result<Vec<Oid>> {
    let filter_options = revision.options().filter.clone();
    let filter = match &filter_options {
        Some(options) => Some(FilterInstance::new(options, revision, collect_omitted)?),
        None => None,
    };
    let mut traversal = Traversal { revision, sink, filter, depth: 0, seen_kinds: HashMap::new() };
    let mut commit_pending: Vec<Pending> = Vec::new();
    let in_order = traversal.revision.options().tree_blobs_in_commit_order;
    let tree_objects = traversal.revision.options().tree_objects;
    let do_not_die_missing = traversal.revision.options().do_not_die_on_missing_objects;
    while let Some(commit) = traversal.revision.next_commit()? {
        let result = traversal.filter_situation(LOFS_COMMIT, commit.oid, ObjectKind::Commit, b"", b"")?;
        if tree_objects && !(do_not_die_missing && traversal.revision.is_missing(&commit.oid)) {
            if commit.present {
                match traversal.revision.odb().info(&commit.tree) {
                    Ok(Some(info)) if info.kind != ObjectKind::Tree => {
                        return Err(Error::Fatal(
                            format!(
                                "object {} is a {}, not a tree",
                                commit.tree,
                                info.kind.name()
                            )
                            .into_bytes(),
                        ));
                    }
                    Ok(_) => {}
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                }
                traversal.revision.set_object_flags(commit.tree, NOT_USER_GIVEN);
                commit_pending.push(Pending {
                    oid: commit.tree,
                    kind: ObjectKind::Tree,
                    name: Vec::new(),
                    path: None,
                    mode: None,
                });
            } else {
                return Err(Error::Fatal(format!(
                    "unable to load root tree for commit {}",
                    commit.oid
                ).into_bytes()));
            }
        }
        if result & LOFR_MARK_SEEN != 0 {
            traversal.revision.set_commit_flags(commit.oid, SEEN);
        }
        if result & LOFR_DO_SHOW != 0 {
            traversal.sink.show_commit(&commit)?;
        }
        if in_order {
            let pending = std::mem::take(&mut commit_pending);
            traversal.traverse_pending(pending)?;
        }
    }
    let pending = std::mem::take(&mut commit_pending);
    traversal.traverse_pending(pending)?;
    let omitted = if let Some(filter) = &mut traversal.filter {
        filter.finalize();
        filter.omits.order.clone()
    } else {
        Vec::new()
    };
    Ok(omitted)
}

struct OwnedEntry {
    mode: Mode,
    name: Vec<u8>,
    oid: Oid,
}

struct TreeFrame {
    oid: Oid,
    depth: i64,
    base_len: usize,
    items: Vec<Option<Result<OwnedEntry>>>,
    next: usize,
    pathspec: Option<Pathspec>,
    match_all: bool,
}

impl Traversal<'_, '_> {
    fn show_object(&mut self, oid: Oid, kind: ObjectKind, path: &[u8]) -> Result<()> {
        if self.revision.options().unpacked {
            match self.revision.odb().packed(&oid) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            }
        }
        self.sink.show_object(oid, kind, path)
    }

    fn filter_situation(
        &mut self,
        situation: u8,
        oid: Oid,
        kind: ObjectKind,
        pathname: &[u8],
        filename: &[u8],
    ) -> Result<u8> {
        let flags = self.revision.flags_of(&oid);
        let active = self.filter.is_some() && flags & NOT_USER_GIVEN != 0;
        let Some(filter) = self.filter.as_mut() else {
            return Ok(if situation == LOFS_END_TREE {
                LOFR_ZERO
            } else {
                LOFR_MARK_SEEN | LOFR_DO_SHOW
            });
        };
        if !active {
            return Ok(if situation == LOFS_END_TREE {
                LOFR_ZERO
            } else {
                LOFR_MARK_SEEN | LOFR_DO_SHOW
            });
        }
        filter.filter_object(self.revision, situation, oid, kind, pathname, filename)
    }

    fn traverse_pending(&mut self, pending: Vec<Pending>) -> Result<()> {
        let mut all = std::mem::take(self.revision.object_pending_mut());
        if !pending.is_empty() {
            all.extend(pending);
        }
        let mut base = Vec::new();
        for entry in all {
            let flags = self.revision.flags_of(&entry.oid);
            if flags & (UNINTERESTING | SEEN) != 0 {
                continue;
            }
            match entry.kind {
                ObjectKind::Tag => {
                    let result = self.filter_situation(LOFS_TAG, entry.oid, ObjectKind::Tag, b"", b"")?;
                    if result & LOFR_MARK_SEEN != 0 {
                        self.revision.set_object_flags(entry.oid, SEEN);
                    }
                    if result & LOFR_DO_SHOW != 0 {
                        self.show_object(entry.oid, ObjectKind::Tag, &entry.name)?;
                    }
                }
                ObjectKind::Tree => {
                    self.depth = 0;
                    let path = entry.path.unwrap_or_default();
                    self.process_tree(entry.oid, &mut base, &path)?;
                }
                ObjectKind::Blob => {
                    let path = entry.path.unwrap_or_default();
                    self.process_blob(entry.oid, &mut base, &path)?;
                }
                ObjectKind::Commit => {}
            }
        }
        Ok(())
    }

    fn process_blob(&mut self, oid: Oid, base: &mut Vec<u8>, name: &[u8]) -> Result<()> {
        if !self.revision.options().blob_objects {
            return Ok(());
        }
        let flags = self.revision.flags_of(&oid);
        if flags & (UNINTERESTING | SEEN) != 0 {
            return Ok(());
        }
        if self.revision.options().exclude_promisor_objects {
            let odb = self.revision.odb();
            let exists = match odb.exists(&oid) {
                Ok(exists) => exists,
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            if !exists && crate::promisor::is_promisor_object(odb, &oid)? {
                return Ok(());
            }
        }
        let path_len = base.len();
        base.extend_from_slice(name);
        let path = base.clone();
        let result = self.filter_situation(LOFS_BLOB, oid, ObjectKind::Blob, &path, name)?;
        if result & LOFR_MARK_SEEN != 0 {
            self.revision.set_object_flags(oid, SEEN);
        }
        if result & LOFR_DO_SHOW != 0 {
            self.show_object(oid, ObjectKind::Blob, &path)?;
        }
        base.truncate(path_len);
        Ok(())
    }

    fn open_tree(
        &mut self,
        oid: Oid,
        base: &mut Vec<u8>,
        name: &[u8],
        depth: i64,
    ) -> Result<Option<TreeFrame>> {
        if !self.revision.options().tree_objects {
            return Ok(None);
        }
        let flags = self.revision.flags_of(&oid);
        if flags & (UNINTERESTING | SEEN) != 0 {
            return Ok(None);
        }
        if depth > self.revision.max_tree_depth()? {
            return Err(Error::Fatal(b"exceeded maximum allowed tree depth".to_vec()));
        }
        let object = match self.revision.odb().read(&oid) {
            Ok(object) => object,
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        let parsed = object.as_ref().is_some_and(|object| object.kind == ObjectKind::Tree);
        if !parsed {
            if self.revision.options().ignore_missing_links {
                return Ok(None);
            }
            if self.revision.options().exclude_promisor_objects
                && crate::promisor::is_promisor_object(self.revision.odb(), &oid)?
            {
                return Ok(None);
            }
            if !self.revision.options().do_not_die_on_missing_objects {
                return Err(Error::Fatal(format!("bad tree object {oid}").into_bytes()));
            }
        }
        let base_len = base.len();
        base.extend_from_slice(name);
        let begin = self.filter_situation(LOFS_BEGIN_TREE, oid, ObjectKind::Tree, base, name)?;
        if begin & LOFR_MARK_SEEN != 0 {
            self.revision.set_object_flags(oid, SEEN);
        }
        if begin & LOFR_DO_SHOW != 0 {
            self.show_object(oid, ObjectKind::Tree, base)?;
        }
        if !base.is_empty() {
            base.push(b'/');
        }
        let mut items = Vec::new();
        let mut pathspec = None;
        let mut match_all = false;
        if begin & LOFR_SKIP_TREE != 0 {
            self.sink.trace_skip_tree(base)?;
        } else if parsed && let Some(object) = object.as_ref() {
            pathspec = Some(self.revision.prune_data().clone());
            match_all = self.revision.prune_data().items.is_empty();
            for entry in tree::entries(&object.data, oid.kind()) {
                items.push(Some(entry.map(|entry| OwnedEntry {
                    mode: entry.mode,
                    name: entry.name.to_vec(),
                    oid: entry.oid,
                })));
            }
        }
        Ok(Some(TreeFrame {
            oid,
            depth,
            base_len,
            items,
            next: 0,
            pathspec,
            match_all,
        }))
    }

    fn process_tree(&mut self, oid: Oid, base: &mut Vec<u8>, name: &[u8]) -> Result<()> {
        let start_depth = self.depth;
        let mut stack: Vec<TreeFrame> = Vec::new();
        if let Some(frame) = self.open_tree(oid, base, name, start_depth)? {
            stack.push(frame);
        }
        while let Some(mut frame) = stack.pop() {
            self.depth = frame.depth;
            let mut child = None;
            loop {
                let next = frame.next;
                let Some(slot) = frame.items.get_mut(next) else { break };
                frame.next = next + 1;
                let item = match slot.take() {
                    Some(item) => item,
                    None => continue,
                };
                let entry = match item {
                    Ok(entry) => entry,
                    Err(error) => return Err(error),
                };
                if let Some(pathspec) = frame.pathspec.as_ref() {
                    if !frame.match_all {
                        match pathspec.tree_entry_interesting(&entry.name, entry.mode, base) {
                            Interesting::AllEntriesNotInteresting => break,
                            Interesting::EntryNotInteresting => continue,
                            Interesting::AllEntriesInteresting => frame.match_all = true,
                            Interesting::EntryInteresting => {}
                        }
                    }
                }
                let seen = self.revision.flags_of(&entry.oid) & (SEEN | UNINTERESTING) != 0;
                if seen {
                    let kind = match self.seen_kinds.get(&entry.oid) {
                        Some(kind) => *kind,
                        None => {
                            let kind = match self.revision.odb().info_without_lazy_fetch(&entry.oid) {
                                Ok(info) => info.map(|info| info.kind),
                                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                                Err(ReadError::Failed(error)) => return Err(error),
                            };
                            self.seen_kinds.insert(entry.oid, kind);
                            kind
                        }
                    };
                    if let Some(kind) = kind {
                        let expected = if entry.mode == Mode::DIRECTORY {
                            ObjectKind::Tree
                        } else {
                            entry.mode.object_kind()
                        };
                        if kind != expected && entry.mode != Mode::GITLINK {
                            let name = if base.is_empty() {
                                entry.name.clone()
                            } else {
                                [base.as_slice(), b"/", &entry.name].concat()
                            };
                            let what = if expected == ObjectKind::Tree {
                                b"tree mode, but is not a tree".as_slice()
                            } else {
                                b"blob mode, but is not a blob".as_slice()
                            };
                            let mut text = b"entry '".to_vec();
                            text.extend_from_slice(&name);
                            text.extend_from_slice(b"' in tree ");
                            text.extend_from_slice(frame.oid.to_string().as_bytes());
                            text.extend_from_slice(b" has ");
                            text.extend_from_slice(what);
                            return Err(Error::Fatal(text));
                        }
                    }
                }
                match entry.mode {
                    Mode::DIRECTORY => {
                        self.revision.set_object_flags(entry.oid, NOT_USER_GIVEN);
                        let child_depth = frame.depth + 1;
                        if let Some(opened) = self.open_tree(entry.oid, base, &entry.name, child_depth)? {
                            child = Some(opened);
                            break;
                        }
                    }
                    Mode::GITLINK => {}
                    _ => {
                        self.revision.set_object_flags(entry.oid, NOT_USER_GIVEN);
                        let mut blob_base = base.clone();
                        self.process_blob(entry.oid, &mut blob_base, &entry.name)?;
                    }
                }
            }
            if let Some(child) = child {
                stack.push(frame);
                stack.push(child);
                continue;
            }
            let pathname_end = if base.is_empty() { 0 } else { base.len() - 1 };
            let result = self.filter_situation(
                LOFS_END_TREE,
                frame.oid,
                ObjectKind::Tree,
                &base[..pathname_end],
                &base[frame.base_len..],
            )?;
            if result & LOFR_MARK_SEEN != 0 {
                self.revision.set_object_flags(frame.oid, SEEN);
            }
            if result & LOFR_DO_SHOW != 0 {
                self.show_object(frame.oid, ObjectKind::Tree, &base[..pathname_end])?;
            }
            base.truncate(frame.base_len);
        }
        self.depth = start_depth;
        Ok(())
    }
}

/// Upstream `mark_edges_uninteresting`.
pub fn mark_edges_uninteresting(revision: &mut Revision<'_>, sink: &mut dyn TraversalSink) -> Result<()> {
    let commits = revision.prepared_commits().to_vec();
    let edge_hint = revision.options().edge_hint;
    let aggressive = revision.options().edge_hint_aggressive;
    for commit in commits {
        let flags = revision.flags_of(&commit);
        if flags & UNINTERESTING != 0 {
            if let Some(tree) = revision.tree_of(&commit) {
                revision.mark_tree_uninteresting_public(tree)?;
            }
            if aggressive && flags & SHOWN == 0 {
                revision.set_commit_flags(commit, SHOWN);
                sink.show_edge(commit)?;
            }
            continue;
        }
        let parents = revision.parents_of(&commit);
        for parent in parents {
            let parent_flags = revision.flags_of(&parent);
            let Some(tree) = revision.tree_of(&parent) else { continue };
            if parent_flags & UNINTERESTING == 0 {
                continue;
            }
            revision.mark_tree_uninteresting_public(tree)?;
            if edge_hint && parent_flags & SHOWN == 0 {
                revision.set_commit_flags(parent, SHOWN);
                sink.show_edge(parent)?;
            }
        }
    }
    Ok(())
}
