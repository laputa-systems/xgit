//! The `TREE` extension of the index and writing trees from the index.
//!
//! A cache tree remembers, for each directory the index holds, how many entries it covers and
//! the tree object they make. The index keeps it in the `TREE` extension; `git write-tree`
//! rebuilds whatever part of it is stale, writes the missing tree objects and answers with the
//! root tree.

use std::cmp::Ordering;

use crate::error::message;
use crate::index::{Entry, Index, Stage};
use crate::loose;
use crate::object::{self, ObjectKind};
use crate::odb::{Notice, Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::tree::Mode;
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

    /// Whether this tree and every subtree of it have their object in the database. Upstream
    /// `cache_tree_fully_valid`. A tree object that a promisor remote promised counts as missing,
    /// because xgit cannot fetch it.
    pub fn fully_valid(&self, odb: &Odb) -> Result<bool> {
        if self.entry_count < 0 || !contains(odb, &self.oid)? {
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

/// Whether `oid` is in the object database, as the upstream checks that do not fetch asked.
fn contains(odb: &Odb, oid: &Oid) -> Result<bool> {
    odb.exists(oid).map_err(Error::from)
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
    if tree.entry_count >= 0 && contains(context.odb, &tree.oid)? {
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
        } else if missing_ok || contains(context.odb, &oid)? {
            true
        } else if context.odb.has_promisor_remote() {
            let text = format!("fetching the missing object {oid} from a promisor remote");
            return Err(Error::unsupported(text));
        } else {
            false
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
}
