//! The `TREE` extension of the index and writing trees from the index.
//!
//! A cache tree remembers, for each directory the index holds, how many entries it covers and
//! the tree object they make. The index keeps it in the `TREE` extension; `git write-tree`
//! rebuilds whatever part of it is stale, writes the missing tree objects and answers with the
//! root tree.

use std::cmp::Ordering;

use crate::environment::Environment;
use crate::error::message;
use crate::index::{Entry, Index, Stage};
use crate::loose;
use crate::object::{self, ObjectKind};
use crate::odb::{Notice, Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::tree::{self, Mode};
use crate::{Error, Result};

/// The signature of the index extension that holds a cache tree.
pub const EXTENSION: [u8; 4] = *b"TREE";

/// The `WRITE_TREE_*` flags that change how a cache tree is updated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriteFlags {
    /// Do not check that the objects of the entries exist. Upstream `WRITE_TREE_MISSING_OK`.
    pub missing_ok: bool,
    /// Ignore the cache tree in the index. Upstream `WRITE_TREE_IGNORE_CACHE_TREE`.
    pub ignore_cache_tree: bool,
    /// Compute the tree ids without writing any tree.
    pub dry_run: bool,
    /// Do not report a tree that cannot be written.
    pub silent: bool,
    /// Use the trees that are in the object database without rebuilding them.
    pub repair: bool,
}

/// Which tree was written or why none was, for the codes upstream returns to its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Upstream `0`: the id of the tree.
    Tree(Oid),
    /// Upstream `WRITE_TREE_UNMERGED_INDEX`: unmerged entries, a file and a directory of the
    /// same name, or an object that is missing or cannot be written. The notices say which.
    UnmergedIndex,
    /// Upstream `WRITE_TREE_PREFIX_ERROR`: the prefix names no directory of the tree.
    PrefixNotFound,
}

/// A directory of the cache tree. Upstream `struct cache_tree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheTree {
    /// How many index entries the directory covers, or negative when it is stale. Upstream
    /// `entry_count`.
    entry_count: i32,
    /// The tree of the directory, or the null id when none is known.
    oid: Oid,
    /// The subdirectories, in upstream's name order: by length, then by bytes.
    children: Vec<Subtree>,
}

/// One subdirectory of a cache tree. Upstream `struct cache_tree_sub`.
#[derive(Clone, Debug)]
struct Subtree {
    name: Vec<u8>,
    tree: CacheTree,
    /// How many entries an update consumed for this subtree. Upstream `count`.
    count: usize,
    /// Whether the update in progress still needs this subtree. Upstream `used`.
    used: bool,
}

// The count and the mark serve one update only and are not part of a cache tree.
impl PartialEq for Subtree {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.tree == other.tree
    }
}

impl Eq for Subtree {}

/// Upstream `subtree_name_cmp`: shorter names first, then by bytes.
fn compare_names(one: &[u8], two: &[u8]) -> Ordering {
    one.len().cmp(&two.len()).then_with(|| one.cmp(two))
}

impl CacheTree {
    /// A stale tree with no subdirectories. Upstream `cache_tree`.
    pub fn empty(hash: HashKind) -> Self {
        Self { entry_count: -1, oid: Oid::null(hash), children: Vec::new() }
    }

    pub fn entry_count(&self) -> i32 {
        self.entry_count
    }

    pub fn oid(&self) -> Oid {
        self.oid
    }

    /// The subdirectories, in the order the `TREE` extension stores them.
    pub fn children(&self) -> impl Iterator<Item = (&[u8], &CacheTree)> {
        self.children.iter().map(|subtree| (subtree.name.as_slice(), &subtree.tree))
    }

    /// Reads a `TREE` extension. `None` when its content is not a cache tree. Upstream
    /// `cache_tree_read`, which reads the whole tree only.
    pub fn read(data: &[u8], hash: HashKind) -> Result<Option<Self>> {
        if data.first() != Some(&0) {
            return Ok(None);
        }
        let mut input = Input { data, hash };
        input.read_one()
    }

    /// Appends the content of the `TREE` extension that holds this tree. Upstream
    /// `cache_tree_write`.
    pub fn write(&self, out: &mut Vec<u8>) -> Result<()> {
        self.write_one(out, b"")
    }

    fn write_one(&self, out: &mut Vec<u8>, name: &[u8]) -> Result<()> {
        out.extend_from_slice(name);
        out.push(0);
        out.extend_from_slice(format!("{} {}\n", self.entry_count, self.children.len()).as_bytes());
        if self.entry_count >= 0 {
            out.extend_from_slice(self.oid.as_raw());
        }
        for pair in self.children.windows(2) {
            if compare_names(&pair[1].name, &pair[0].name) != Ordering::Greater {
                return Err(Error::fatal("fatal - unsorted cache subtree"));
            }
        }
        for child in &self.children {
            child.tree.write_one(out, &child.name)?;
        }
        Ok(())
    }

    /// Where a subdirectory with `name` is, or belongs. Upstream `cache_tree_subtree_pos`.
    fn subtree_pos(&self, name: &[u8]) -> std::result::Result<usize, usize> {
        self.children.binary_search_by(|child| compare_names(&child.name, name))
    }

    fn subtree(&self, name: &[u8]) -> Option<&Subtree> {
        self.children.get(self.subtree_pos(name).ok()?)
    }

    fn find_or_create(&mut self, name: &[u8]) -> &mut Subtree {
        match self.subtree_pos(name) {
            Ok(at) => &mut self.children[at],
            Err(at) => {
                self.children.insert(
                    at,
                    Subtree { name: name.to_vec(), tree: CacheTree::empty(self.oid.kind()), count: 0, used: false },
                );
                &mut self.children[at]
            }
        }
    }

    /// The tree of the directory `path` names, with slashes separating its parts. Upstream
    /// `cache_tree_find`.
    pub fn find(&self, path: &[u8]) -> Option<&CacheTree> {
        let mut tree = self;
        let mut path = path;
        while !path.is_empty() {
            let slash = path.iter().position(|&byte| byte == b'/').unwrap_or(path.len());
            let child = tree.subtree(&path[..slash])?;
            tree = &child.tree;
            path = &path[slash..];
            while path.first() == Some(&b'/') {
                path = &path[1..];
            }
        }
        Some(tree)
    }

    /// Makes every directory on the way to `path` stale and forgets the subdirectory named by
    /// its last part. Upstream `do_invalidate_path`, whose result only says that a tree was
    /// there.
    pub fn invalidate_path(&mut self, path: &[u8]) {
        let slash = path.iter().position(|&byte| byte == b'/');
        let namelen = slash.unwrap_or(path.len());
        self.entry_count = -1;
        match slash {
            None => {
                if let Ok(at) = self.subtree_pos(path) {
                    self.children.remove(at);
                }
            }
            Some(slash) => {
                if let Ok(at) = self.subtree_pos(&path[..namelen]) {
                    self.children[at].tree.invalidate_path(&path[slash + 1..]);
                }
            }
        }
    }

    /// Upstream `cache_tree_matches_traversal` and `index_pos_by_traverse_info`: when the
    /// subtree at `path` has a positive count and names `oid`, the first index entry under
    /// `path/` and how many entries that subtree covers. `None` when they do not match or the
    /// index has no entries there.
    pub fn matched_entries(&self, path: &[u8], oid: &Oid, entries: &[Entry]) -> Option<(usize, usize)> {
        let node = self.find(path)?;
        let count = node.entry_count();
        if count <= 0 || node.oid() != *oid {
            return None;
        }
        let mut lookup = path.to_vec();
        lookup.push(b'/');
        let pos = entries
            .binary_search_by(|ce| (ce.path.as_slice(), ce.stage).cmp(&(lookup.as_slice(), Stage::Merged)))
            .unwrap_or_else(|at| at);
        let valid = pos < entries.len()
            && entries[pos].path.starts_with(&lookup)
            && !(pos > 0 && entries[pos - 1].path.starts_with(&lookup));
        valid.then_some((pos, count as usize))
    }

    /// Whether this tree and every subtree of it have their object in the database. Upstream
    /// `cache_tree_fully_valid`.
    pub fn fully_valid(&self, odb: &Odb) -> Result<bool> {
        if self.entry_count < 0 || !contains_or_fetch(odb, &self.oid)? {
            return Ok(false);
        }
        for child in &self.children {
            if !child.tree.fully_valid(odb)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Rebuilds this tree from the entries of `index`, writing missing tree objects through
    /// `writer`. Upstream `cache_tree_update`. `Ok(false)` is upstream's negative result: the
    /// notices explain why no tree was made.
    pub fn update(
        &mut self,
        index: &Index,
        odb: &Odb,
        writer: &loose::Writer<'_>,
        flags: WriteFlags,
    ) -> Result<bool> {
        if flags.dry_run && flags.repair {
            return Err(Error::unsupported("updating a cache tree with dry_run and repair together"));
        }
        if !verify_cache(index, flags.silent, odb.notices()) {
            return Ok(false);
        }
        if !flags.missing_ok && odb.has_promisor_remote() {
            prefetch_entries(odb, index)?;
        }
        let hash = odb.hash();
        let empty_tree = object::hash_object(hash, ObjectKind::Tree, b"")?;
        let own_transaction = !writer.transaction_pending() && !flags.repair;
        if own_transaction {
            writer.begin_transaction()?;
        }
        let context = Update { odb, writer, flags, hash, empty_tree, notices: odb.notices() };
        let mut skipped = 0_i64;
        let consumed = update_one(&context, self, index.entries(), b"", 0, &mut skipped);
        let consumed = match consumed {
            Ok(consumed) => {
                if own_transaction {
                    writer.commit_transaction()?;
                }
                consumed
            }
            Err(error) => {
                if own_transaction {
                    writer.abort_transaction();
                }
                return Err(error);
            }
        };
        Ok(matches!(consumed, Consumed::Entries(_)))
    }
}

/// Upstream `cache_tree_read` and `read_one`: the bytes left to read and the hash to read ids in.
struct Input<'a> {
    data: &'a [u8],
    hash: HashKind,
}

impl Input<'_> {
    fn read_one(&mut self) -> Result<Option<CacheTree>> {
        let Some(end) = self.data.iter().position(|&byte| byte == 0) else { return Ok(None) };
        self.data = &self.data[end + 1..];
        let mut tree = CacheTree::empty(self.hash);
        let Some(entry_count) = self.int() else { return Ok(None) };
        tree.entry_count = entry_count;
        if self.data.first() != Some(&b' ') {
            return Ok(None);
        }
        self.data = &self.data[1..];
        let Some(subtree_count) = self.int() else { return Ok(None) };
        if self.data.first() != Some(&b'\n') {
            return Ok(None);
        }
        self.data = &self.data[1..];
        if tree.entry_count >= 0 {
            let Some(raw) = self.data.get(..self.hash.raw_len()) else { return Ok(None) };
            let Some(oid) = Oid::from_raw(self.hash, raw) else { return Ok(None) };
            tree.oid = oid;
            self.data = &self.data[self.hash.raw_len()..];
        }
        let Ok(subtree_count) = usize::try_from(subtree_count) else { return Ok(None) };
        for _ in 0..subtree_count {
            let Some(end) = self.data.iter().position(|&byte| byte == 0) else { return Ok(None) };
            let name = self.data[..end].to_vec();
            let Some(subtree) = self.read_one()? else { return Ok(None) };
            match tree.subtree_pos(&name) {
                Ok(at) => tree.children[at].tree = subtree,
                Err(at) => tree.children.insert(
                    at,
                    Subtree { name, tree: subtree, count: 0, used: false },
                ),
            }
        }
        if subtree_count != tree.children.len() {
            return Err(Error::fatal("cache-tree: internal error"));
        }
        Ok(Some(tree))
    }

    /// Upstream `parse_int`: any number of minus signs, then decimal digits.
    fn int(&mut self) -> Option<i32> {
        let start = self.data;
        let mut negative = false;
        let mut at = 0;
        while start.get(at) == Some(&b'-') {
            negative = !negative;
            at += 1;
        }
        let mut value = 0_i64;
        while let Some(&byte) = start.get(at) {
            if !byte.is_ascii_digit() {
                break;
            }
            value = value
                .checked_mul(10)
                .and_then(|value| value.checked_add(i64::from(byte - b'0')))?;
            at += 1;
        }
        if at == 0 {
            return None;
        }
        let value = if negative { -value } else { value };
        self.data = &start[at..];
        i32::try_from(value).ok()
    }
}

/// Fetches, in one request, the objects of the entries whose existence `CacheTree::update` will
/// check. Upstream `prefetch_cache_entries(istate, must_check_existence, repo)`.
fn prefetch_entries(odb: &Odb, index: &Index) -> Result<()> {
    let mut to_fetch: Vec<Oid> = Vec::new();
    for entry in index.entries() {
        if entry.mode == Mode::GITLINK || entry.skip_worktree {
            continue;
        }
        if matches!(odb.info_without_lazy_fetch(&entry.oid), Ok(Some(_))) {
            continue;
        }
        to_fetch.push(entry.oid);
    }
    if !to_fetch.is_empty() {
        odb.fetch_promised(&to_fetch)?;
    }
    Ok(())
}

/// Whether `oid` is in the object database without asking a promisor remote for it. Upstream
/// `odb_has_object` with `ODB_HAS_OBJECT_RECHECK_PACKED`.
fn contains(odb: &Odb, oid: &Oid) -> Result<bool> {
    odb.exists(oid).map_err(Error::from)
}

/// Whether `oid` is in the object database, fetching it from a promisor remote if it is not.
/// Upstream `odb_has_object` with `ODB_HAS_OBJECT_RECHECK_PACKED | ODB_HAS_OBJECT_FETCH_PROMISOR`.
fn contains_or_fetch(odb: &Odb, oid: &Oid) -> Result<bool> {
    Ok(odb.info(oid).map_err(Error::from)?.is_some())
}

/// Upstream `verify_cache`, whose result is whether the index may become a tree. A `false` comes
/// with its lines already in `notices`.
fn verify_cache(index: &Index, silent: bool, notices: &Notices) -> bool {
    let entries = index.entries();
    let mut funny = 0_u32;
    for entry in entries {
        if entry.stage != Stage::Merged {
            if silent {
                return false;
            }
            funny += 1;
            if funny > 10 {
                notices.push(Notice::Plain(b"...".to_vec()));
                break;
            }
            let text = message([
                &entry.path as _,
                &": unmerged (" as _,
                &entry.oid.to_string() as _,
                &")" as _,
            ]);
            notices.push(Notice::Plain(text));
        }
    }
    if funny != 0 {
        return false;
    }
    let mut funny = 0_u32;
    for pair in entries.windows(2) {
        let (this, next) = (&pair[0], &pair[1]);
        if let Some(conflict) = find_df_conflict(entries, this, next) {
            funny += 1;
            if funny > 10 {
                notices.push(Notice::Plain(b"...".to_vec()));
                break;
            }
            notices.push(Notice::Plain(message([
                &"You have both " as _,
                &this.path as _,
                &" and " as _,
                &conflict as _,
            ])));
        }
    }
    funny == 0
}

/// The `path/...` name that `this` and `next` conflict on, when `this` is a file and entries
/// below `this/` exist. Upstream `find_df_conflict`.
fn find_df_conflict<'a>(entries: &'a [Entry], this: &'a Entry, next: &'a Entry) -> Option<&'a [u8]> {
    let this_len = this.path.len();
    if this_len >= next.path.len() {
        return None;
    }
    let after = next.path[this_len];
    if after > b'/' || next.path.get(..this_len) != Some(this.path.as_slice()) {
        return None;
    }
    if after == b'/' {
        return Some(&next.path);
    }
    let mut probe = this.path.clone();
    probe.push(b'/');
    let at = entries.partition_point(|entry| entry.path.as_slice() < probe.as_slice());
    let other = entries.get(at)?;
    let below = other.path.len() > this_len
        && other.path[this_len] == b'/'
        && other.path.get(..this_len) == Some(this.path.as_slice());
    below.then_some(&other.path)
}

/// What `update_one` did: how many entries of its region it used, or upstream's negative result.
enum Consumed {
    Entries(usize),
    Failed,
}

struct Update<'a, 'w> {
    odb: &'a Odb,
    writer: &'a loose::Writer<'w>,
    flags: WriteFlags,
    hash: HashKind,
    empty_tree: Oid,
    notices: &'a Notices,
}

/// Upstream `update_one`. Returns the number of entries of `entries` at this directory level.
fn update_one(
    context: &Update<'_, '_>,
    tree: &mut CacheTree,
    entries: &[Entry],
    base: &[u8],
    baselen: usize,
    skipped: &mut i64,
) -> Result<Consumed> {
    *skipped = 0;
    if let Some(first) = entries.first()
        && first.mode == Mode::DIRECTORY
        && first.path.len() == baselen
        && base.get(..baselen) == Some(first.path.as_slice())
    {
        tree.entry_count = 1;
        tree.oid = first.oid;
        return Ok(Consumed::Entries(1));
    }
    if tree.entry_count >= 0 && contains_or_fetch(context.odb, &tree.oid)? {
        return Ok(Consumed::Entries(tree.entry_count as usize));
    }
    for child in &mut tree.children {
        child.used = false;
    }

    let mut at = 0_usize;
    while at < entries.len() {
        let entry = &entries[at];
        let path = entry.path.as_slice();
        if path.len() <= baselen || base.get(..baselen) != Some(&path[..baselen]) {
            break;
        }
        let rest = &path[baselen..];
        let Some(slash) = rest.iter().position(|&byte| byte == b'/') else {
            at += 1;
            continue;
        };
        let child = tree.find_or_create(&rest[..slash]);
        let mut sub_skipped = 0_i64;
        let consumed = update_one(
            context,
            &mut child.tree,
            &entries[at..],
            path,
            baselen + slash + 1,
            &mut sub_skipped,
        )?;
        match consumed {
            Consumed::Failed => return Ok(Consumed::Failed),
            Consumed::Entries(count) => {
                if count == 0 {
                    return Err(Error::fatal("index cache-tree records empty sub-tree"));
                }
                at = at.saturating_add(count);
                child.count = count;
                *skipped += sub_skipped;
                child.used = true;
            }
        }
    }
    tree.children.retain(|child| child.used);

    let mut buffer = Vec::new();
    let mut at = 0_usize;
    let mut to_invalidate = false;
    while at < entries.len() {
        let entry = &entries[at];
        let path = entry.path.as_slice();
        if path.len() <= baselen || base.get(..baselen) != Some(&path[..baselen]) {
            break;
        }
        let rest = &path[baselen..];
        let mut expected_missing = false;
        let mut contains_ita = false;
        let (oid, mode, entlen, has_subtree) = match rest.iter().position(|&byte| byte == b'/') {
            Some(slash) => {
                let Some(child) = tree.subtree(&rest[..slash]) else {
                    let name = &rest[..slash];
                    return Err(Error::Fatal(message([
                        &"cache-tree.c: '" as _,
                        &name as _,
                        &"' in '" as _,
                        &path as _,
                        &"' not found" as _,
                    ])));
                };
                at = at.saturating_add(child.count);
                contains_ita = child.tree.entry_count < 0;
                if contains_ita {
                    to_invalidate = true;
                    expected_missing = true;
                }
                (child.tree.oid, Mode::DIRECTORY, slash, true)
            }
            None => {
                let entlen = path.len() - baselen;
                at += 1;
                (entry.oid, entry.mode, entlen, false)
            }
        };
        // Upstream `ce_missing_ok`: a promisor remote covers an entry skipped in the worktree.
        let missing_ok = mode == Mode::GITLINK
            || context.flags.missing_ok
            || context.odb.has_promisor_remote() && entry.skip_worktree;
        let present = if oid.is_null() {
            false
        } else {
            missing_ok || contains_or_fetch(context.odb, &oid)?
        };
        if !present {
            if expected_missing {
                return Ok(Consumed::Failed);
            }
            let named = &path[..entlen + baselen];
            let mode_text = format!("{:06o}", mode.bits());
            context.notices.error(message([
                &"invalid object " as _,
                &mode_text as _,
                &" " as _,
                &oid.to_string() as _,
                &" for '" as _,
                &named as _,
                &"'" as _,
            ]));
            return Ok(Consumed::Failed);
        }
        if !has_subtree && entry.intent_to_add {
            to_invalidate = true;
            continue;
        }
        if contains_ita && oid == context.empty_tree {
            continue;
        }
        buffer.extend_from_slice(format!("{:o}", mode.bits()).as_bytes());
        buffer.push(b' ');
        buffer.extend_from_slice(&path[baselen..baselen + entlen]);
        buffer.push(0);
        buffer.extend_from_slice(oid.as_raw());
    }

    if context.flags.repair {
        let oid = object::hash_object(context.hash, ObjectKind::Tree, &buffer)?;
        if contains(context.odb, &oid)? {
            tree.oid = oid;
        } else {
            to_invalidate = true;
        }
    } else if context.flags.dry_run {
        tree.oid = object::hash_object(context.hash, ObjectKind::Tree, &buffer)?;
    } else {
        match write_object(context, &buffer)? {
            Some(oid) => tree.oid = oid,
            None => return Ok(Consumed::Failed),
        }
    }
    let count = at as i64 - *skipped;
    tree.entry_count = if to_invalidate { -1 } else { i32::try_from(count).unwrap_or(i32::MAX) };
    Ok(Consumed::Entries(at))
}

/// Stores one tree through `writer`, returning its id, or `None` when the store refused and the
/// reason went to the notices. Upstream `odb_write_object_ext`, including its silent mode.
fn write_object(context: &Update<'_, '_>, data: &[u8]) -> Result<Option<Oid>> {
    let kept = if context.flags.silent { Some(context.notices.take()) } else { None };
    let written = context.writer.write(ObjectKind::Tree, data, || Error::Status(1));
    if let Some(kept) = kept {
        let _ = context.notices.take();
        for notice in kept {
            context.notices.push(notice);
        }
    }
    match written {
        Ok(oid) => Ok(Some(oid)),
        Err(Error::Status(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Upstream `write_index_as_tree`: the tree of `index`, or of the directory `prefix` names.
///
/// The cache tree in the `TREE` extension is used while every tree it holds exists, and rebuilt
/// from the entries of `index` otherwise, which changes `index`; whether to write it back is up
/// to the caller. Missing tree objects are written through `writer`.
pub fn write_tree(
    index: &mut Index,
    odb: &Odb,
    writer: &loose::Writer<'_>,
    flags: WriteFlags,
    prefix: Option<&[u8]>,
) -> Result<Answer> {
    let hash = odb.hash();
    let stored = index.extension(EXTENSION).filter(|_| !flags.ignore_cache_tree);
    let stored = stored.map(|content| CacheTree::read(content, hash)).transpose()?.flatten();
    let mut root = stored.unwrap_or_else(|| CacheTree::empty(hash));
    let was_valid = root.fully_valid(odb)?;
    if !was_valid && !root.update(index, odb, writer, flags)? {
        return Ok(Answer::UnmergedIndex);
    }
    let oid = match prefix {
        None => root.oid,
        Some(prefix) => match root.find(prefix) {
            Some(found) => found.oid,
            None => return Ok(Answer::PrefixNotFound),
        },
    };
    if !was_valid {
        let mut data = Vec::new();
        root.write(&mut data)?;
        index.set_cache_tree(data);
    }
    Ok(Answer::Tree(oid))
}

/// Upstream `prime_cache_tree`: replaces the cache tree of `index` with one read from the tree
/// object `tree`. The index entries must be the contents of that tree.
///
/// # Errors
///
/// Fails when the tree or one of its subtrees cannot be read or is not a tree, or when the
/// cache tree cannot be written.
pub fn prime_cache_tree(index: &mut Index, odb: &Odb, tree: &Oid) -> Result<()> {
    let hash = odb.hash();
    let mut root = CacheTree::empty(hash);
    let mut tree_path = Vec::new();
    prime_one(&mut root, odb, tree, &mut tree_path, index)?;
    let mut data = Vec::new();
    root.write(&mut data)?;
    index.set_cache_tree(data);
    Ok(())
}

/// Upstream `prime_cache_tree_rec`. A directory entry that the sparse index keeps as one entry
/// counts as one entry and keeps the tree id of the subtree.
fn prime_one(
    tree: &mut CacheTree,
    odb: &Odb,
    oid: &Oid,
    tree_path: &mut Vec<u8>,
    index: &Index,
) -> Result<()> {
    tree.oid = *oid;
    let Some(object) = odb.read(oid)? else {
        return Err(Error::Status(128));
    };
    if object.kind != ObjectKind::Tree {
        return Err(Error::Status(128));
    }
    let hash = odb.hash();
    let sparse = index.is_sparse();
    let base_len = tree_path.len();
    let mut count = 0_i64;
    for entry in tree::entries(&object.data, hash) {
        let entry = entry?;
        if !entry.mode.is_directory() {
            count += 1;
            continue;
        }
        tree_path.truncate(base_len);
        if sparse {
            tree_path.extend_from_slice(entry.name);
            tree_path.push(b'/');
        }
        let mut child = CacheTree::empty(hash);
        if sparse && index_entry_exists(index, tree_path) {
            child.oid = entry.oid;
            child.entry_count = 1;
        } else {
            prime_one(&mut child, odb, &entry.oid, tree_path, index)?;
        }
        count += i64::from(child.entry_count);
        tree.find_or_create(entry.name).tree = child;
    }
    tree_path.truncate(base_len);
    tree.entry_count = i32::try_from(count).unwrap_or(i32::MAX);
    Ok(())
}

/// Upstream `index_entry_exists`: whether the index has an entry exactly at `path`.
fn index_entry_exists(index: &Index, path: &[u8]) -> bool {
    index
        .entries()
        .binary_search_by(|entry| (entry.path.as_slice(), entry.stage).cmp(&(path, Stage::Merged)))
        .is_ok()
}

/// Upstream `cache_tree_verify`: checks the cache tree in the `TREE` extension against the index
/// entries. `false` means verification failed and the reason is already in the notices.
///
/// # Errors
///
/// Fails when the extension cannot be read, an object replacement cannot be resolved, or the
/// index cannot be expanded from sparse directories.
pub fn verify(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
) -> Result<bool> {
    let hash = odb.hash();
    let mut restarted = false;
    loop {
        let tree = match index.extension(EXTENSION) {
            Some(data) => CacheTree::read(data, hash)?,
            None => None,
        };
        let Some(tree) = tree else { return Ok(true) };
        let mut path = Vec::new();
        match verify_one(&tree, index, odb, &mut path)? {
            Verified::Ok => return Ok(true),
            Verified::Failed => return Ok(false),
            Verified::Restart => {
                if restarted {
                    return Err(Error::fatal("ensure_full_index() called twice while verifying cache tree"));
                }
                restarted = true;
                crate::index::ensure_full_index(index, repository, environment, odb)?;
            }
        }
    }
}

enum Verified {
    Ok,
    Failed,
    Restart,
}

enum Position {
    Found(usize),
    Absent(usize),
    Restart,
}

/// Upstream `index_name_pos` with `EXPAND_SPARSE`: the position of `path` at stage 0, or where
/// it belongs, reporting when a sparse directory above it must be expanded first.
fn index_position(index: &Index, path: &[u8]) -> Position {
    let entries = index.entries();
    match entries.binary_search_by(|entry| (entry.path.as_slice(), entry.stage).cmp(&(path, Stage::Merged))) {
        Ok(pos) => Position::Found(pos),
        Err(pos) => {
            if index.is_sparse()
                && let Some(before) = pos.checked_sub(1).map(|at| &entries[at])
                && before.mode.is_directory()
                && before.path.len() < path.len()
                && path.starts_with(&before.path)
            {
                return Position::Restart;
            }
            Position::Absent(pos)
        }
    }
}

/// Upstream `verify_one`. Recursively checks the children first, then this directory.
fn verify_one(tree: &CacheTree, index: &Index, odb: &Odb, path: &mut Vec<u8>) -> Result<Verified> {
    let base_len = path.len();
    for (name, child) in tree.children() {
        path.extend_from_slice(name);
        path.push(b'/');
        match verify_one(child, index, odb, path)? {
            Verified::Ok => path.truncate(base_len),
            other => {
                path.truncate(base_len);
                return Ok(other);
            }
        }
    }
    if tree.entry_count < 0 || odb.replacement(&tree.oid)? != tree.oid {
        return Ok(Verified::Ok);
    }
    let pos = if path.is_empty() {
        0
    } else {
        match index_position(index, path) {
            Position::Found(pos) => {
                let entry = &index.entries()[pos];
                if !entry.mode.is_directory() {
                    odb.notices().error(message([
                        &"directory '" as _,
                        &&path[..] as _,
                        &"' is present in index, but not sparse" as _,
                    ]));
                    return Ok(Verified::Failed);
                }
                return Ok(Verified::Ok);
            }
            Position::Absent(pos) => pos,
            Position::Restart => return Ok(Verified::Restart),
        }
    };
    let entries = index.entries();
    if i64::from(tree.entry_count) + pos as i64 > entries.len() as i64 {
        odb.notices().error("corrupted cache-tree has entries not present in index");
        return Ok(Verified::Failed);
    }
    let mut buffer = Vec::new();
    let mut i = 0_usize;
    let count = tree.entry_count as usize;
    while i < count {
        let entry = &entries[pos + i];
        if entry.stage != Stage::Merged || entry.intent_to_add {
            let flags = ((entry.stage as u32) << 12) | if entry.intent_to_add { 1 << 29 } else { 0 };
            odb.notices().error(message([
                &entry.path as _,
                &format!(" with flags 0x{flags:x} should not be in cache-tree") as _,
            ]));
            return Ok(Verified::Failed);
        }
        let Some(name) = entry.path.strip_prefix(path.as_slice()) else {
            odb.notices().error("corrupted cache-tree has entries not present in index");
            return Ok(Verified::Failed);
        };
        let (oid, mode, len) = match name.iter().position(|&byte| byte == b'/') {
            Some(slash) => {
                let Some(sub) = tree.subtree(&name[..slash]) else {
                    odb.notices().error(message([&"bad subtree '" as _, &&name[..slash] as _, &"'" as _]));
                    return Ok(Verified::Failed);
                };
                if sub.tree.entry_count < 0 {
                    odb.notices().error(message([&"bad subtree '" as _, &&name[..slash] as _, &"'" as _]));
                    return Ok(Verified::Failed);
                }
                i = i.saturating_add(sub.tree.entry_count as usize);
                (sub.tree.oid, Mode::DIRECTORY, slash)
            }
            None => {
                i += 1;
                (entry.oid, entry.mode, name.len())
            }
        };
        buffer.extend_from_slice(format!("{:o}", mode.bits()).as_bytes());
        buffer.push(b' ');
        buffer.extend_from_slice(&name[..len]);
        buffer.push(0);
        buffer.extend_from_slice(oid.as_raw());
    }
    let expected = object::hash_object(odb.hash(), ObjectKind::Tree, &buffer)?;
    if expected != tree.oid {
        odb.notices().error(message([
            &"cache-tree for path " as _,
            &&path[..] as _,
            &" does not match. Expected " as _,
            &expected.to_string() as _,
            &" got " as _,
            &tree.oid.to_string() as _,
        ]));
        return Ok(Verified::Failed);
    }
    Ok(Verified::Ok)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::index::{AddOptions, Settings};

    use crate::odb::tests::Fixture;

    fn index_with(fixture: &Fixture, entries: &[(&[u8], Mode, Oid)]) -> Index {
        let mut index = Index::empty(fixture.hash());
        let settings = Settings::from_config(&fixture.repository.config).unwrap();
        for (path, mode, oid) in entries {
            let entry = Entry::new(path.to_vec(), Stage::Merged, *mode, *oid);
            index.add(entry, AddOptions { add: true, replace: true }, &settings).unwrap();
        }
        index
    }

    /// An index the entries of which no command would accept: stages and file/directory
    /// conflicts can be written to the file by hand, and reading them back keeps them.
    fn raw_index(hash: HashKind, entries: &[(&[u8], Stage, Mode, Oid)]) -> Index {
        let mut data = b"DIRC".to_vec();
        data.extend_from_slice(&2_u32.to_be_bytes());
        data.extend_from_slice(&u32::try_from(entries.len()).unwrap().to_be_bytes());
        for (path, stage, mode, oid) in entries {
            let start = data.len();
            for _ in 0..6 {
                data.extend_from_slice(&0_u32.to_be_bytes());
            }
            data.extend_from_slice(&u32::from(mode.bits()).to_be_bytes());
            for _ in 0..3 {
                data.extend_from_slice(&0_u32.to_be_bytes());
            }
            data.extend_from_slice(oid.as_raw());
            let flags = u16::try_from(path.len()).unwrap() | ((*stage as u16) << 12);
            data.extend_from_slice(&flags.to_be_bytes());
            data.extend_from_slice(path);
            data.push(0);
            while (data.len() - start) % 8 != 0 {
                data.push(0);
            }
        }
        let mut hasher = hash.hasher();
        hasher.update(&data);
        let checksum = hasher.finish().unwrap();
        data.extend_from_slice(checksum.as_raw());
        Index::parse(Path::new("index"), &data, hash, &Notices::default()).unwrap()
    }

    fn texts(odb: &Odb) -> Vec<u8> {
        let mut out = Vec::new();
        odb.notices().write_to(&mut out).unwrap();
        out
    }

    /// The id of the tree with these entries, without writing it: `Fixture::put` cannot
    /// overwrite a tree the command already wrote, whose file is read-only.
    fn tree_oid(hash: HashKind, entries: &[(&str, &str, Oid)]) -> Oid {
        let mut data = Vec::new();
        for (mode, name, oid) in entries {
            data.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            data.extend_from_slice(oid.as_raw());
        }
        object::hash_object(hash, ObjectKind::Tree, &data).unwrap()
    }

    #[test]
    fn a_tree_and_its_directories_are_built_from_the_index() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let fixture = Fixture::new("cache-tree-build", hash);
            let a = fixture.put(ObjectKind::Blob, b"a");
            let b = fixture.put(ObjectKind::Blob, b"b");
            let c = fixture.put(ObjectKind::Blob, b"c");
            let odb = fixture.odb();
            let writer = loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
            let mut index = index_with(
                &fixture,
                &[
                    (b"a", Mode::FILE, a),
                    (b"dir/b", Mode::EXECUTABLE, b),
                    (b"dir/sub/c", Mode::SYMLINK, c),
                ],
            );
            let answer = write_tree(&mut index, &odb, &writer, WriteFlags::default(), None).unwrap();
            let Answer::Tree(root) = answer else { panic!("no tree: {answer:?}") };
            let sub = tree_oid(hash, &[("120000", "c", c)]);
            let dir = tree_oid(hash, &[("100755", "b", b), ("40000", "sub", sub)]);
            let expected = tree_oid(hash, &[("100644", "a", a), ("40000", "dir", dir)]);
            assert_eq!(root, expected);

            let found = write_tree(&mut index, &odb, &writer, WriteFlags::default(), Some(b"dir")).unwrap();
            assert_eq!(found, Answer::Tree(dir));
            let found = write_tree(&mut index, &odb, &writer, WriteFlags::default(), Some(b"dir/sub/")).unwrap();
            assert_eq!(found, Answer::Tree(sub));
            let missing = write_tree(&mut index, &odb, &writer, WriteFlags::default(), Some(b"nope/")).unwrap();
            assert_eq!(missing, Answer::PrefixNotFound);
            let empty = write_tree(&mut index, &odb, &writer, WriteFlags::default(), Some(b"")).unwrap();
            assert_eq!(empty, Answer::Tree(root));
            assert!(texts(&odb).is_empty());
        }
    }

    #[test]
    fn unmerged_entries_and_path_conflicts_are_reported() {
        let fixture = Fixture::new("cache-tree-conflict", HashKind::Sha1);
        let blob = fixture.put(ObjectKind::Blob, b"x");
        let odb = fixture.odb();
        let writer = loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();

        let mut index = raw_index(HashKind::Sha1, &[(b"f", Stage::Ours, Mode::FILE, blob)]);
        let answer = write_tree(&mut index, &odb, &writer, WriteFlags::default(), None).unwrap();
        assert_eq!(answer, Answer::UnmergedIndex);
        assert_eq!(texts(&odb), format!("f: unmerged ({blob})\n").into_bytes());

        let mut index = raw_index(
            HashKind::Sha1,
            &[
                (b"docs", Stage::Merged, Mode::GITLINK, blob),
                (b"docs-internal/x", Stage::Merged, Mode::FILE, blob),
                (b"docs/requirements.txt", Stage::Merged, Mode::FILE, blob),
            ],
        );
        let answer = write_tree(&mut index, &odb, &writer, WriteFlags::default(), None).unwrap();
        assert_eq!(answer, Answer::UnmergedIndex);
        assert_eq!(texts(&odb), b"You have both docs and docs/requirements.txt\n".to_vec());
    }

    #[test]
    fn a_missing_object_fails_unless_missing_is_allowed() {
        let fixture = Fixture::new("cache-tree-missing", HashKind::Sha1);
        let blob = fixture.put(ObjectKind::Blob, b"x");
        let missing = object::hash_object(HashKind::Sha1, ObjectKind::Blob, b"absent").unwrap();
        let odb = fixture.odb();
        let writer = loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
        let mut index = index_with(&fixture, &[(b"a", Mode::FILE, blob), (b"gone", Mode::FILE, missing)]);
        let answer = write_tree(&mut index, &odb, &writer, WriteFlags::default(), None).unwrap();
        assert_eq!(answer, Answer::UnmergedIndex);
        assert_eq!(
            texts(&odb),
            format!("error: invalid object 100644 {missing} for 'gone'\n").into_bytes()
        );
        let flags = WriteFlags { missing_ok: true, ..WriteFlags::default() };
        let answer = write_tree(&mut index, &odb, &writer, flags, None).unwrap();
        let expected = tree_oid(HashKind::Sha1, &[("100644", "a", blob), ("100644", "gone", missing)]);
        assert_eq!(answer, Answer::Tree(expected));
    }

    #[test]
    fn a_promisor_remote_covers_skipped_entries_and_does_not_hide_missing_objects() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let mut fixture = Fixture::new("cache-tree-promisor", hash);
            fixture.configure("[remote \"o\"]\n\tpromisor = true\n");
            let blob = fixture.put(ObjectKind::Blob, b"x");
            let missing = object::hash_object(hash, ObjectKind::Blob, b"absent").unwrap();
            let odb = fixture.odb();
            assert!(odb.has_promisor_remote());
            let writer = loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();

            let mut index = index_with(&fixture, &[(b"a", Mode::FILE, blob), (b"gone", Mode::FILE, missing)]);
            let answer = write_tree(&mut index, &odb, &writer, WriteFlags::default(), None).unwrap();
            assert_eq!(answer, Answer::UnmergedIndex);
            assert_eq!(
                texts(&odb),
                format!("error: invalid object 100644 {missing} for 'gone'\n").into_bytes()
            );

            let settings = Settings::from_config(&fixture.repository.config).unwrap();
            let mut index = index_with(&fixture, &[(b"a", Mode::FILE, blob)]);
            let mut skipped = Entry::new(b"gone".to_vec(), Stage::Merged, Mode::FILE, missing);
            skipped.skip_worktree = true;
            index.add(skipped, AddOptions { add: true, replace: true }, &settings).unwrap();
            let answer = write_tree(&mut index, &odb, &writer, WriteFlags::default(), None).unwrap();
            let expected = tree_oid(hash, &[("100644", "a", blob), ("100644", "gone", missing)]);
            assert_eq!(answer, Answer::Tree(expected));
            assert!(texts(&odb).is_empty());
        }
    }

    #[test]
    fn a_cache_tree_reads_back_from_its_extension() {
        let fixture = Fixture::new("cache-tree-roundtrip", HashKind::Sha256);
        let blob = fixture.put(ObjectKind::Blob, b"x");
        let odb = fixture.odb();
        let writer = loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
        let mut index = index_with(&fixture, &[(b"a/b", Mode::FILE, blob), (b"a/c", Mode::FILE, blob)]);
        let Answer::Tree(root) = write_tree(&mut index, &odb, &writer, WriteFlags::default(), None).unwrap()
        else {
            panic!("no tree");
        };
        let stored = CacheTree::read(index.extension(EXTENSION).unwrap(), fixture.hash()).unwrap().unwrap();
        assert_eq!((stored.oid(), index.is_changed()), (root, true));
        index.forget_changes();
        let again = write_tree(&mut index, &odb, &writer, WriteFlags::default(), None).unwrap();
        assert_eq!((again, index.is_changed()), (Answer::Tree(root), false));
        let mut tree = CacheTree::empty(fixture.hash());
        assert!(tree.update(&index, &odb, &writer, WriteFlags::default()).unwrap());
        assert_eq!(tree.oid(), root);
        let mut data = Vec::new();
        tree.write(&mut data).unwrap();
        let read = CacheTree::read(&data, fixture.hash()).unwrap().unwrap();
        assert_eq!(read, tree);
        assert!(read.fully_valid(&odb).unwrap());
        let inner = tree_oid(fixture.hash(), &[("100644", "b", blob), ("100644", "c", blob)]);
        assert_eq!(read.find(b"a").map(CacheTree::oid), Some(inner));
        assert!(CacheTree::read(b"x\0", fixture.hash()).unwrap().is_none());
    }

    #[test]
    fn intent_to_add_entries_are_left_out_and_invalidate_their_directories() {
        let fixture = Fixture::new("cache-tree-ita", HashKind::Sha1);
        let blob = fixture.put(ObjectKind::Blob, b"x");
        let empty_blob = fixture.put(ObjectKind::Blob, b"");
        let odb = fixture.odb();
        let writer = loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();
        let mut index = Index::empty(fixture.hash());
        let settings = Settings::from_config(&fixture.repository.config).unwrap();
        index
            .add(
                Entry::new(b"a".to_vec(), Stage::Merged, Mode::FILE, blob),
                AddOptions { add: true, replace: true },
                &settings,
            )
            .unwrap();
        let mut ita = Entry::new(b"dir/new".to_vec(), Stage::Merged, Mode::FILE, empty_blob);
        ita.intent_to_add = true;
        index.add(ita, AddOptions { add: true, replace: true }, &settings).unwrap();
        let answer = write_tree(&mut index, &odb, &writer, WriteFlags::default(), None).unwrap();
        assert_eq!(answer, Answer::Tree(tree_oid(HashKind::Sha1, &[("100644", "a", blob)])));

        let mut tree = CacheTree::empty(HashKind::Sha1);
        assert!(tree.update(&index, &odb, &writer, WriteFlags::default()).unwrap());
        assert_eq!(tree.entry_count(), -1);
        tree.invalidate_path(b"dir/new");
        assert_eq!(tree.find(b"dir").map(CacheTree::entry_count), Some(-1));
        tree.invalidate_path(b"dir");
        assert!(tree.find(b"dir").is_none());
        assert_eq!(tree.entry_count(), -1);
    }

    #[test]
    fn primed_cache_tree_counts_duplicate_tree_entries_like_upstream() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let fixture = Fixture::new("cache-tree-prime", hash);
            let one = fixture.put(ObjectKind::Blob, b"one");
            let two = fixture.put(ObjectKind::Blob, b"two");
            let inner = fixture.tree(&[
                ("100644", "inner", one),
                ("100644", "inner", two),
                ("100644", "inner", two),
            ]);
            let outer = fixture.tree(&[("040000", "outer", inner)]);
            let odb = fixture.odb();
            let mut index = index_with(&fixture, &[(b"outer/inner", Mode::FILE, two)]);
            prime_cache_tree(&mut index, &odb, &outer).unwrap();
            let stored = CacheTree::read(index.extension(EXTENSION).unwrap(), hash).unwrap().unwrap();
            assert_eq!(stored.entry_count(), 3);
            assert_eq!(stored.oid(), outer);
            let child = stored.find(b"outer").unwrap();
            assert_eq!((child.entry_count(), child.oid()), (3, inner));
            assert_eq!(stored.matched_entries(b"outer", &inner, index.entries()), Some((0, 3)));
            assert_eq!(stored.matched_entries(b"outer", &outer, index.entries()), None);
            assert_eq!(verify(&mut index, &fixture.repository, &fixture.environment, &odb), Ok(false));
            assert_eq!(
                texts(&odb),
                b"error: corrupted cache-tree has entries not present in index\n".to_vec()
            );
        }
    }

    #[test]
    fn a_primed_cache_tree_verifies_against_its_index() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let fixture = Fixture::new("cache-tree-prime-valid", hash);
            let blob = fixture.put(ObjectKind::Blob, b"x");
            let tree = fixture.tree(&[("100644", "renamed", blob)]);
            let odb = fixture.odb();
            let mut index = index_with(&fixture, &[(b"renamed", Mode::FILE, blob)]);
            prime_cache_tree(&mut index, &odb, &tree).unwrap();
            assert_eq!(verify(&mut index, &fixture.repository, &fixture.environment, &odb), Ok(true));
            assert!(texts(&odb).is_empty());
            let stored = CacheTree::read(index.extension(EXTENSION).unwrap(), hash).unwrap().unwrap();
            assert_eq!((stored.entry_count(), stored.oid()), (1, tree));
        }
    }

    #[test]
    fn primed_null_gitlinks_are_never_written_as_objects() {
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let fixture = Fixture::new("cache-tree-null", hash);
            let null = Oid::null(hash);
            let tree = fixture.tree(&[("160000", "broken", null)]);
            let odb = fixture.odb();
            let writer = loose::Writer::open(&odb, &fixture.repository.config, &fixture.environment).unwrap();

            let mut primed = index_with(&fixture, &[(b"broken", Mode::GITLINK, null)]);
            prime_cache_tree(&mut primed, &odb, &tree).unwrap();
            assert!(texts(&odb).is_empty());
            let stored = CacheTree::read(primed.extension(EXTENSION).unwrap(), hash).unwrap().unwrap();
            assert_eq!((stored.entry_count(), stored.oid()), (1, tree));

            let mut index = index_with(&fixture, &[(b"broken", Mode::GITLINK, null)]);
            let flags = WriteFlags { missing_ok: true, ..WriteFlags::default() };
            let answer = write_tree(&mut index, &odb, &writer, flags, None).unwrap();
            assert_eq!(answer, Answer::UnmergedIndex);
            assert_eq!(
                texts(&odb),
                format!("error: invalid object 160000 {null} for 'broken'\n").into_bytes()
            );
        }
    }
}
