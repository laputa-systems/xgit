//! Walking from commits to trees and blobs, with object filters. Ported from upstream
//! `list-objects.c`, `list-objects-filter.c` and `list-objects-filter-options.c`.

use std::collections::{HashMap, HashSet};

use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::pathspec::Interesting;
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

const RESERVED_NON_WS: &[u8] = b"~`!@#$^&*()[]{}\\;'\",<>?";

fn parse_ulong(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut value: u64 = 0;
    let mut position = 0usize;
    while position < bytes.len() && bytes[position].is_ascii_digit() {
        value = value.checked_mul(10)?.checked_add(u64::from(bytes[position] - b'0'))?;
        position += 1;
    }
    if position == 0 {
        return None;
    }
    if position < bytes.len() {
        let suffix = bytes[position].to_ascii_lowercase();
        let multiplier = match suffix {
            b'k' => 1024u64,
            b'm' => 1024 * 1024,
            b'g' => 1024 * 1024 * 1024,
            _ => return None,
        };
        position += 1;
        if position != bytes.len() {
            return None;
        }
        value = value.checked_mul(multiplier)?;
    }
    Some(value)
}

fn percent_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut at = 0usize;
    while at < input.len() {
        if input[at] == b'%' && at + 2 < input.len() {
            let high = (input[at + 1] as char).to_digit(16);
            let low = (input[at + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                out.push((high * 16 + low) as u8);
                at += 3;
                continue;
            }
        }
        out.push(input[at]);
        at += 1;
    }
    out
}

fn has_reserved_character(spec: &[u8]) -> Option<u8> {
    spec.iter()
        .copied()
        .find(|byte| *byte <= b' ' || RESERVED_NON_WS.contains(byte))
}

fn parse_gently(raw: &[u8]) -> std::result::Result<FilterOptions, Vec<u8>> {
    let invalid = || [b"invalid filter-spec '".as_slice(), raw, b"'"].concat();
    if raw == b"auto" {
        return Err(b"'auto' filter not supported by this command".to_vec());
    }
    if raw == b"blob:none" {
        return Ok(FilterOptions::BlobNone);
    }
    if let Some(value) = raw.strip_prefix(b"blob:limit=") {
        if let Some(limit) = parse_ulong(value) {
            return Ok(FilterOptions::BlobLimit(limit));
        }
    } else if let Some(value) = raw.strip_prefix(b"tree:") {
        return match parse_ulong(value) {
            Some(depth) => Ok(FilterOptions::TreeDepth(depth)),
            None => Err(b"expected 'tree:<depth>'".to_vec()),
        };
    } else if let Some(value) = raw.strip_prefix(b"sparse:oid=") {
        return Ok(FilterOptions::SparseOid(value.to_vec()));
    } else if raw.starts_with(b"sparse:path=") {
        return Err(b"sparse:path filters support has been dropped".to_vec());
    } else if let Some(value) = raw.strip_prefix(b"object:type=") {
        return match ObjectKind::from_name(value) {
            Some(kind) => Ok(FilterOptions::ObjectType(kind)),
            None => Err([
                b"'".as_slice(),
                value,
                b"' for 'object:type=<type>' is not a valid object type",
            ]
            .concat()),
        };
    } else if let Some(rest) = raw.strip_prefix(b"combine:") {
        if rest.is_empty() {
            return Err(b"expected something after combine:".to_vec());
        }
        let mut subs = Vec::new();
        for part in rest.split(|&byte| byte == b'+') {
            if part.is_empty() {
                continue;
            }
            if let Some(bad) = has_reserved_character(part) {
                return Err(format!("must escape char in sub-filter-spec: '{}'", bad as char).into_bytes());
            }
            let decoded = percent_decode(part);
            subs.push(parse_gently(&decoded)?);
        }
        return Ok(FilterOptions::Combine(subs));
    }
    Err(invalid())
}

pub fn parse_filter(existing: &mut Option<FilterOptions>, raw: &[u8]) -> Result<()> {
    let parsed = parse_gently(raw).map_err(Error::Fatal)?;
    *existing = Some(match existing.take() {
        None => parsed,
        Some(FilterOptions::Combine(mut parts)) => match parsed {
            FilterOptions::Combine(more) => {
                parts.extend(more);
                FilterOptions::Combine(parts)
            }
            other => {
                parts.push(other);
                FilterOptions::Combine(parts)
            }
        },
        Some(old) => match parsed {
            FilterOptions::Combine(mut more) => {
                let mut parts = vec![old];
                parts.append(&mut more);
                FilterOptions::Combine(parts)
            }
            other => FilterOptions::Combine(vec![old, other]),
        },
    });
    Ok(())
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
                    return Err(Error::Fatal(
                        b"unable to parse sparse filter data".to_vec(),
                    ));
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

    fn process_tree(&mut self, oid: Oid, base: &mut Vec<u8>, name: &[u8]) -> Result<()> {
        if !self.revision.options().tree_objects {
            return Ok(());
        }
        let flags = self.revision.flags_of(&oid);
        if flags & (UNINTERESTING | SEEN) != 0 {
            return Ok(());
        }
        if self.depth > self.revision.max_tree_depth()? {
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
                return Ok(());
            }
            if !self.revision.options().do_not_die_on_missing_objects {
                return Err(Error::Fatal(format!("bad tree object {oid}").into_bytes()));
            }
        }
        let base_len = base.len();
        base.extend_from_slice(name);
        let pathname = base.clone();
        let mut result = self.filter_situation(LOFS_BEGIN_TREE, oid, ObjectKind::Tree, &pathname, name)?;
        if result & LOFR_MARK_SEEN != 0 {
            self.revision.set_object_flags(oid, SEEN);
        }
        if result & LOFR_DO_SHOW != 0 {
            self.show_object(oid, ObjectKind::Tree, &pathname)?;
        }
        if !base.is_empty() {
            base.push(b'/');
        }
        if result & LOFR_SKIP_TREE != 0 {
            let shown = base.clone();
            self.sink.trace_skip_tree(&shown)?;
        } else if parsed
            && let Some(object) = object.as_ref()
        {
            let data = object.data.clone();
            self.process_tree_contents(oid, &data, base)?;
        }
        let filename = &base[base_len..];
        result = self.filter_situation(LOFS_END_TREE, oid, ObjectKind::Tree, &pathname, filename)?;
        if result & LOFR_MARK_SEEN != 0 {
            self.revision.set_object_flags(oid, SEEN);
        }
        if result & LOFR_DO_SHOW != 0 {
            self.show_object(oid, ObjectKind::Tree, &pathname)?;
        }
        base.truncate(base_len);
        Ok(())
    }

    fn process_tree_contents(&mut self, tree_oid: Oid, data: &[u8], base: &mut Vec<u8>) -> Result<()> {
        let pathspec = self.revision.prune_data().clone();
        let mut match_all = pathspec.items.is_empty();
        let hash = tree_oid.kind();
        for entry in tree::entries(data, hash) {
            let entry = entry?;
            if !match_all {
                match pathspec.tree_entry_interesting(entry.name, entry.mode, base) {
                    Interesting::AllEntriesNotInteresting => break,
                    Interesting::EntryNotInteresting => continue,
                    Interesting::AllEntriesInteresting => match_all = true,
                    Interesting::EntryInteresting => {}
                }
            }
            let seen = self.revision.flags_of(&entry.oid) & (SEEN | UNINTERESTING) != 0;
            if seen {
                let kind = match self.seen_kinds.get(&entry.oid) {
                    Some(kind) => *kind,
                    None => {
                        let kind = match self.revision.odb().info(&entry.oid) {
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
                            entry.name.to_vec()
                        } else {
                            [base.as_slice(), b"/", entry.name].concat()
                        };
                        let what = if expected == ObjectKind::Tree {
                            b"tree mode, but is not a tree".as_slice()
                        } else {
                            b"blob mode, but is not a blob".as_slice()
                        };
                        let mut text = b"entry '".to_vec();
                        text.extend_from_slice(&name);
                        text.extend_from_slice(b"' in tree ");
                        text.extend_from_slice(tree_oid.to_string().as_bytes());
                        text.extend_from_slice(b" has ");
                        text.extend_from_slice(what);
                        return Err(Error::Fatal(text));
                    }
                }
            }
            match entry.mode {
                Mode::DIRECTORY => {
                    self.revision.set_object_flags(entry.oid, NOT_USER_GIVEN);
                    self.depth += 1;
                    self.process_tree(entry.oid, base, entry.name)?;
                    self.depth -= 1;
                }
                Mode::GITLINK => {}
                _ => {
                    self.revision.set_object_flags(entry.oid, NOT_USER_GIVEN);
                    let mut blob_base = base.clone();
                    self.process_blob(entry.oid, &mut blob_base, entry.name)?;
                }
            }
        }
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
