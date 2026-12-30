//! Walking trees together with the index and choosing entries to merge.
//!
//! Ported from upstream `unpack-trees.c` (`unpack_callback`, `unpack_single_entry`, ...) and
//! `tree-walk.c` (`traverse_trees`).

use std::cmp::Ordering;

use super::{Arg, PendingFlags, StageArg, Unpacker};
use crate::index::Stage;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::tree::{self, Mode};
use crate::{Error, Result};

/// One entry of a tree while traversing it.
#[derive(Clone, Debug)]
pub(super) struct DirEntry {
    pub name: Vec<u8>,
    pub mode: Mode,
    pub oid: Oid,
}

/// The entries of one directory of a tree and which of them were consumed.
pub(super) struct TreeCursor {
    entries: Vec<DirEntry>,
    taken: Vec<bool>,
}

impl TreeCursor {
    pub(super) fn empty() -> Self {
        Self { entries: Vec::new(), taken: Vec::new() }
    }

    pub(super) fn open(odb: &crate::odb::Odb, oid: Oid) -> Result<Self> {
        let Some(object) = odb.read(&oid)? else {
            return Err(Error::failed(format!("Could not read {oid}")));
        };
        if object.kind != ObjectKind::Tree {
            return Err(Error::failed(format!("Object {oid} not a tree")));
        }
        let mut entries = Vec::new();
        for entry in tree::entries(&object.data, odb.hash()) {
            let entry = entry?;
            entries.push(DirEntry {
                name: entry.name.to_vec(),
                mode: entry.mode,
                oid: entry.oid,
            });
        }
        let taken = vec![false; entries.len()];
        Ok(Self { entries, taken })
    }

    fn earliest(&self) -> Option<&DirEntry> {
        self.entries.iter().enumerate().find(|&(idx, _)| !self.taken[idx]).map(|(_, entry)| entry)
    }

    /// Upstream `extended_entry_extract`: the entry named `first`, looking past entries
    /// behind which a directory named `first` could be hiding.
    fn extract(&self, first: &[u8]) -> Option<(usize, DirEntry)> {
        for (idx, entry) in self.entries.iter().enumerate() {
            if self.taken[idx] {
                continue;
            }
            match check_entry_match(first, &entry.name) {
                -1 => return None,
                0 => return Some((idx, entry.clone())),
                _ => {}
            }
        }
        None
    }

    fn take(&mut self, idx: usize) {
        self.taken[idx] = true;
    }
}

/// Upstream `struct traverse_info`: the directory path that entries are read under.
pub(super) struct TraverseInfo {
    /// The directory path with a trailing slash, empty at the root.
    pub path: Vec<u8>,
    /// The directory's own name, or the prefix at the root; empty without a prefix.
    pub name: Vec<u8>,
    pub name_is_dir: bool,
    parent_len: usize,
    pub df_conflicts: u64,
}

impl TraverseInfo {
    pub(super) fn root(prefix: Vec<u8>) -> Self {
        let trimmed_len = if prefix.last() == Some(&b'/') { prefix.len() - 1 } else { prefix.len() };
        if trimmed_len == 0 {
            return Self {
                path: Vec::new(),
                name: Vec::new(),
                name_is_dir: false,
                parent_len: 0,
                df_conflicts: 0,
            };
        }
        let name = prefix[..trimmed_len].to_vec();
        let mut path = name.clone();
        path.push(b'/');
        Self { path, name, name_is_dir: false, parent_len: 0, df_conflicts: 0 }
    }

    fn child(&self, name: &[u8], name_is_dir: bool, df_conflicts: u64) -> Self {
        let mut path = self.path.clone();
        path.extend_from_slice(name);
        path.push(b'/');
        Self {
            path,
            name: name.to_vec(),
            name_is_dir,
            parent_len: self.path.len(),
            df_conflicts,
        }
    }
}

/// Upstream `name_compare`: by bytes, a shorter name before a longer one with it as prefix.
fn name_compare(a: &[u8], b: &[u8]) -> Ordering {
    a.cmp(b)
}

/// Upstream `df_name_compare`: like `base_name_compare`, with a file and a directory of the
/// same name comparing equal.
fn df_name_compare(a: &[u8], a_dir: bool, b: &[u8], b_dir: bool) -> Ordering {
    let len = a.len().min(b.len());
    match a[..len].cmp(&b[..len]) {
        Ordering::Equal => {}
        order => return order,
    }
    if a.len() == b.len() {
        return Ordering::Equal;
    }
    let c1 = if len < a.len() {
        a[len]
    } else if a_dir {
        b'/'
    } else {
        0
    };
    let c2 = if len < b.len() {
        b[len]
    } else if b_dir {
        b'/'
    } else {
        0
    };
    if c1 == b'/' && c2 == 0 {
        return Ordering::Equal;
    }
    if c2 == b'/' && c1 == 0 {
        return Ordering::Equal;
    }
    c1.cmp(&c2)
}

/// Upstream `check_entry_match`. Returns 0 when equal, 1 to keep looking and -1 when the
/// name cannot appear in this tree.
fn check_entry_match(first: &[u8], candidate: &[u8]) -> i8 {
    match name_compare(first, candidate) {
        Ordering::Equal => 0,
        Ordering::Greater => 1,
        Ordering::Less => {
            if first.len() < candidate.len()
                && candidate.starts_with(first)
                && candidate[first.len()] < b'/'
            {
                1
            } else {
                -1
            }
        }
    }
}

/// Upstream `do_compare_entry` with the traverse path known.
fn do_compare_entry(ce_path: &[u8], parent: &[u8], name: &[u8], name_is_dir: bool) -> Ordering {
    if !ce_path.starts_with(parent) {
        let common = ce_path.len().min(parent.len());
        match ce_path[..common].cmp(&parent[..common]) {
            Ordering::Equal => {
                return if ce_path.len() < parent.len() {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            order => return order,
        }
    }
    let rest = &ce_path[parent.len()..];
    df_name_compare(rest, false, name, name_is_dir)
}

/// Upstream `compare_entry`.
pub(super) fn compare_entry(ce_path: &[u8], info: &TraverseInfo, name: &[u8], name_mode: Mode) -> Ordering {
    let order = do_compare_entry(ce_path, &info.path, name, name_mode.is_directory());
    if order != Ordering::Equal {
        return order;
    }
    let expected = info.path.len() + name.len();
    if ce_path.len() > expected {
        if ce_path.len() == expected + 1 && ce_path.last() == Some(&b'/') {
            Ordering::Equal
        } else {
            Ordering::Greater
        }
    } else {
        Ordering::Equal
    }
}

/// Upstream `sparse_dir_matches_path`: whether the sparse directory entry `ce_path` (ending
/// in `/`) names the directory `name` below `info`.
pub(super) fn sparse_dir_matches_path(ce_path: &[u8], info: &TraverseInfo, name: &[u8]) -> bool {
    if !ce_path.ends_with(b"/") {
        return false;
    }
    if !info.path.is_empty() {
        ce_path.len() == info.path.len() + name.len() + 1
            && ce_path.starts_with(&info.path)
            && &ce_path[info.path.len()..info.path.len() + name.len()] == name
    } else {
        ce_path.len() == name.len() + 1 && ce_path.starts_with(name)
    }
}

/// Upstream `ce_in_traverse_path`.
pub(super) fn ce_in_traverse_path(ce_path: &[u8], info: &TraverseInfo) -> bool {
    if info.name.is_empty() {
        return true;
    }
    let parent = &info.path[..info.parent_len];
    if do_compare_entry(ce_path, parent, &info.name, info.name_is_dir) != Ordering::Equal {
        return false;
    }
    info.path.len() < ce_path.len()
}

impl Unpacker<'_> {
    pub(super) fn traverse_trees(&mut self, cursors: &mut [TreeCursor], info: &mut TraverseInfo) -> Result<()> {
        self.traverse_trees_with(cursors, info, false)
    }

    pub(super) fn traverse_trees_with(
        &mut self,
        cursors: &mut [TreeCursor],
        info: &mut TraverseInfo,
        sparse: bool,
    ) -> Result<()> {
        let n = cursors.len();
        // Upstream `traverse_trees` consumes an entry whose callback failed and
        // keeps walking while `show_all_errors` is set, returning the failure
        // once every entry has been seen.
        let show_all_errors = self.porcelain.is_some();
        let mut failed = false;
        loop {
            let mut first: Option<Vec<u8>> = None;
            for cursor in cursors.iter() {
                let Some(entry) = cursor.earliest() else { continue };
                let replace = match &first {
                    None => true,
                    Some(current) => name_compare(&entry.name, current) == Ordering::Less,
                };
                if replace {
                    first = Some(entry.name.clone());
                }
            }
            let Some(first) = first else { break };
            let mut names: Vec<Option<DirEntry>> = vec![None; n];
            let mut matched: Vec<Option<usize>> = vec![None; n];
            let mut mask = 0_u64;
            let mut dirmask = 0_u64;
            for i in 0..n {
                if let Some((idx, entry)) = cursors[i].extract(&first) {
                    mask |= 1_u64 << i;
                    if entry.mode.is_directory() {
                        dirmask |= 1_u64 << i;
                    }
                    names[i] = Some(entry);
                    matched[i] = Some(idx);
                }
            }
            if mask == 0 {
                break;
            }
            let used = if sparse {
                self.unpack_sparse_callback(n, mask, dirmask, &names, info)
            } else {
                self.unpack_callback(n, mask, dirmask, &names, info)
            };
            let used = match used {
                Ok(used) => used,
                Err(Error::Status(128)) if show_all_errors => {
                    failed = true;
                    mask
                }
                Err(error) => return Err(error),
            };
            for i in 0..n {
                if used & (1_u64 << i) != 0
                    && let Some(idx) = matched[i]
                {
                    cursors[i].take(idx);
                }
            }
        }
        if failed { Err(Error::Status(128)) } else { Ok(()) }
    }

    fn find_cache_entry(&self, info: &TraverseInfo, p_name: &[u8]) -> Option<usize> {
        for (idx, source) in self.src.iter().enumerate() {
            if source.used {
                continue;
            }
            let ce = &source.entry;
            if !ce_in_traverse_path(&ce.path, info) {
                continue;
            }
            let rel = &ce.path[info.path.len()..];
            let slash = rel.iter().position(|&byte| byte == b'/');
            let ce_name = match slash {
                Some(at) => &rel[..at],
                None => rel,
            };
            match name_compare(p_name, ce_name) {
                Ordering::Equal => {
                    if slash.is_none() {
                        return Some(idx);
                    }
                    if ce.mode.is_directory() {
                        return Some(idx);
                    }
                    return None;
                }
                Ordering::Greater => continue,
                Ordering::Less => {
                    if p_name.len() < ce_name.len()
                        && ce_name.starts_with(p_name)
                        && ce_name[p_name.len()] < b'/'
                    {
                        continue;
                    }
                    return None;
                }
            }
        }
        None
    }

    fn add_same_unmerged(&mut self, idx: usize) -> Result<()> {
        let path = self.src[idx].entry.path.clone();
        for at in 0..self.src.len() {
            if self.src[at].path() != path || self.src[at].used {
                continue;
            }
            let arg = Arg::from_source(&self.src[at]);
            self.add_entry(&arg, PendingFlags::default(), false)?;
            self.mark_ce_used(at);
        }
        Ok(())
    }

    fn unpack_callback(
        &mut self,
        n: usize,
        mask: u64,
        dirmask: u64,
        names: &[Option<DirEntry>],
        info: &TraverseInfo,
    ) -> Result<u64> {
        let merge = self.options.merge;
        let mut src: Vec<StageArg> = vec![StageArg::Missing; n + usize::from(merge)];
        let Some(p) = names.iter().find_map(Option::as_ref).cloned() else { return Ok(mask) };
        let mut matched_index: Option<usize> = None;
        if merge {
            while let Some(idx) = self.find_cache_entry(info, &p.name) {
                let ce = Arg::from_source(&self.src[idx]);
                match compare_entry(&ce.entry.path, info, &p.name, p.mode) {
                    Ordering::Less => {
                        self.unpack_index_entry(idx)?;
                    }
                    Ordering::Equal => {
                        if ce.entry.stage != Stage::Merged && self.options.skip_unmerged {
                            self.add_same_unmerged(idx)?;
                            return Ok(mask);
                        }
                        src[0] = StageArg::Entry(ce);
                        matched_index = Some(idx);
                        break;
                    }
                    Ordering::Greater => break,
                }
            }
        }
        let is_new_sparse_dir = self.unpack_single_entry(n, mask, dirmask, &mut src, names, info)?;
        if merge && let Some(idx) = matched_index {
            let same_name = self.src[idx].entry.stage != Stage::Merged;
            if same_name {
                self.mark_ce_used_same_name(idx);
            } else {
                self.mark_ce_used(idx);
            }
        }
        if dirmask != 0 {
            let sparse_entry = match &src[0] {
                StageArg::Entry(arg) => {
                    arg.entry.mode.is_directory()
                        && sparse_dir_matches_path(&arg.entry.path, info, &p.name)
                }
                _ => false,
            };
            if !sparse_entry && !is_new_sparse_dir {
                let mut children = Vec::with_capacity(n);
                for (i, name) in names.iter().enumerate() {
                    if dirmask & (1_u64 << i) != 0
                        && let Some(entry) = name
                    {
                        children.push(TreeCursor::open(self.odb, entry.oid)?);
                    } else {
                        children.push(TreeCursor::empty());
                    }
                }
                let df_conflicts = info.df_conflicts | (mask & !dirmask);
                let mut child = info.child(&p.name, p.mode.is_directory(), df_conflicts);
                self.traverse_trees(&mut children, &mut child)?;
            }
        }
        Ok(mask)
    }

    /// Upstream `unpack_sparse_callback`: merge inside a sparse directory, with the old
    /// sparse directory's tree as the "index" side.
    fn unpack_sparse_callback(
        &mut self,
        n: usize,
        mask: u64,
        dirmask: u64,
        names: &[Option<DirEntry>],
        info: &TraverseInfo,
    ) -> Result<u64> {
        let mut src: Vec<StageArg> = vec![StageArg::Missing; n];
        if let Some(entry) = names.first().and_then(Option::as_ref) {
            let mut path = info.path.clone();
            path.extend_from_slice(&entry.name);
            if dirmask & 1 != 0 {
                path.push(b'/');
            }
            let mut transient = crate::index::Entry::new(path, Stage::Merged, entry.mode, entry.oid);
            transient.skip_worktree = true;
            src[0] = StageArg::Entry(Arg {
                entry: transient,
                conflicted: false,
                new_skip_worktree: true,
            });
        }
        let shifted = &names[1.min(n)..];
        self.unpack_single_entry(n.saturating_sub(1), mask >> 1, dirmask >> 1, &mut src, shifted, info)?;
        Ok(mask)
    }
}

impl super::Source {
    fn path(&self) -> &[u8] {
        &self.entry.path
    }
}
