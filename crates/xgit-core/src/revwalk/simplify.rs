//! History simplification: TREESAME comparisons, parent rewriting and merge simplification.
//! Ported from upstream `revision.c`.

use std::collections::{HashSet, VecDeque};

use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::pathspec::Interesting;
use crate::tree::{self, Mode};
use crate::{Error, Result};

use super::revision::{Node, Revision, PULL_MERGE, TMP_MARK, TREESAME, UNINTERESTING};

const REV_TREE_SAME: u8 = 0;
const REV_TREE_NEW: u8 = 1;
const REV_TREE_OLD: u8 = 2;
const REV_TREE_DIFFERENT: u8 = 3;

#[derive(Default)]
struct TreeDifference {
    added: bool,
    removed: bool,
    changed: bool,
}

impl TreeDifference {
    fn kind(&self) -> u8 {
        if self.changed || (self.added && self.removed) {
            REV_TREE_DIFFERENT
        } else if self.added {
            REV_TREE_NEW
        } else if self.removed {
            REV_TREE_OLD
        } else {
            REV_TREE_SAME
        }
    }
}

struct Entry {
    mode: Mode,
    name: Vec<u8>,
    oid: Oid,
}

fn read_tree_entries(rev: &Revision<'_>, oid: Oid) -> Result<Vec<Entry>> {
    let object = match rev.odb.read(&oid) {
        Ok(Some(object)) => object,
        Ok(None) => return Ok(Vec::new()),
        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => return Err(error),
    };
    if object.kind != ObjectKind::Tree {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry in tree::entries(&object.data, oid.kind()) {
        let entry = entry?;
        entries.push(Entry { mode: entry.mode, name: entry.name.to_vec(), oid: entry.oid });
    }
    Ok(entries)
}

impl Revision<'_> {
    fn diff_tree_pair(
        &self,
        old: Option<Oid>,
        new: Option<Oid>,
        base: &mut Vec<u8>,
        diff: &mut TreeDifference,
    ) -> Result<()> {
        if old.is_some() && old == new {
            return Ok(());
        }
        let old_entries = match old {
            Some(oid) => read_tree_entries(self, oid)?,
            None => Vec::new(),
        };
        let new_entries = match new {
            Some(oid) => read_tree_entries(self, oid)?,
            None => Vec::new(),
        };
        let mut old_at = 0usize;
        let mut new_at = 0usize;
        while old_at < old_entries.len() || new_at < new_entries.len() {
            let ordering = if old_at >= old_entries.len() {
                std::cmp::Ordering::Greater
            } else if new_at >= new_entries.len() {
                std::cmp::Ordering::Less
            } else {
                tree::compare_names(
                    (&old_entries[old_at].name, old_entries[old_at].mode),
                    (&new_entries[new_at].name, new_entries[new_at].mode),
                )
            };
            let (old_entry, new_entry) = match ordering {
                std::cmp::Ordering::Less => {
                    let entry = &old_entries[old_at];
                    old_at += 1;
                    (Some(entry), None)
                }
                std::cmp::Ordering::Greater => {
                    let entry = &new_entries[new_at];
                    new_at += 1;
                    (None, Some(entry))
                }
                std::cmp::Ordering::Equal => {
                    let entry = (&old_entries[old_at], &new_entries[new_at]);
                    old_at += 1;
                    new_at += 1;
                    (Some(entry.0), Some(entry.1))
                }
            };
            let (name, mode) = match (old_entry, new_entry) {
                (Some(o), Some(n)) => {
                    if o.mode.is_directory() && n.mode.is_directory() {
                        (n.name.clone(), n.mode)
                    } else if o.mode.is_directory() {
                        (o.name.clone(), o.mode)
                    } else {
                        (n.name.clone(), n.mode)
                    }
                }
                (Some(o), None) => (o.name.clone(), o.mode),
                (None, Some(n)) => (n.name.clone(), n.mode),
                (None, None) => unreachable!(),
            };
            if !self.prune_data.items.is_empty() {
                let interesting = self.prune_data.tree_entry_interesting(&name, mode, base);
                if interesting == Interesting::AllEntriesNotInteresting
                    || interesting == Interesting::EntryNotInteresting
                {
                    continue;
                }
            }
            let base_len = base.len();
            base.extend_from_slice(&name);
            match (old_entry, new_entry) {
                (Some(o), Some(n)) if o.mode.is_directory() && n.mode.is_directory() => {
                    base.push(b'/');
                    if o.oid != n.oid {
                        self.diff_tree_pair(Some(o.oid), Some(n.oid), base, diff)?;
                    }
                }
                (Some(o), Some(n)) => {
                    if o.mode != n.mode || o.oid != n.oid {
                        if o.mode.object_kind() != n.mode.object_kind() {
                            diff.changed = true;
                        } else {
                            diff.changed = true;
                        }
                    }
                }
                (Some(o), None) => {
                    if o.mode.is_directory() {
                        base.push(b'/');
                        self.diff_tree_pair(Some(o.oid), None, base, diff)?;
                    } else {
                        diff.removed = true;
                    }
                }
                (None, Some(n)) => {
                    if n.mode.is_directory() {
                        base.push(b'/');
                        self.diff_tree_pair(None, Some(n.oid), base, diff)?;
                    } else {
                        diff.added = true;
                    }
                }
                (None, None) => unreachable!(),
            }
            base.truncate(base_len);
        }
        Ok(())
    }

    pub(super) fn trees_differ(&self, old: Oid, new: Oid) -> Result<u8> {
        if old == new {
            return Ok(REV_TREE_SAME);
        }
        let mut base = Vec::new();
        let mut diff = TreeDifference::default();
        self.diff_tree_pair(Some(old), Some(new), &mut base, &mut diff)?;
        Ok(diff.kind())
    }

    fn trees_differ_from_empty(&self, tree: Oid) -> Result<u8> {
        let mut base = Vec::new();
        let mut diff = TreeDifference::default();
        self.diff_tree_pair(None, Some(tree), &mut base, &mut diff)?;
        Ok(diff.kind())
    }

    fn rev_compare_tree(&mut self, parent: Oid, commit: Oid, _nth_parent: usize) -> Result<u8> {
        let Some(parent_at) = self.index.get(&parent).copied() else { return Ok(REV_TREE_NEW) };
        if !self.nodes[parent_at].present {
            return Ok(REV_TREE_NEW);
        }
        let commit_at = self.index[&commit];
        if !self.nodes[commit_at].present {
            return Ok(REV_TREE_OLD);
        }
        let t1 = self.nodes[parent_at].tree;
        let t2 = self.nodes[commit_at].tree;
        self.trees_differ(t1, t2)
    }

    fn rev_same_tree_as_empty(&mut self, commit: Oid) -> Result<bool> {
        let Some(at) = self.index.get(&commit).copied() else { return Ok(true) };
        if !self.nodes[at].present {
            return Ok(true);
        }
        let kind = self.trees_differ_from_empty(self.nodes[at].tree)?;
        Ok(kind == REV_TREE_SAME)
    }

    pub(super) fn treesame_decoration_enabled(&self) -> bool {
        self.options.simplify_merges
            || (self.options.prune
                && self.options.dense
                && !self.options.simplify_history
                && !self.options.first_parent_only
                && self.options.limited)
    }

    pub(super) fn try_to_simplify_commit(&mut self, commit: Oid) -> Result<()> {
        if !self.options.prune {
            return Ok(());
        }
        let Some(&at) = self.index.get(&commit) else { return Ok(()) };
        if !self.nodes[at].present {
            return Ok(());
        }
        let parents = self.nodes[at].parents.clone();
        if parents.is_empty() {
            if self.rev_same_tree_as_empty(commit)? {
                self.nodes[at].flags |= TREESAME;
            }
            return Ok(());
        }
        if !self.options.dense && parents.len() == 1 {
            return Ok(());
        }
        let first_parent_only = self.options.first_parent_only;
        let simplify_history = self.options.simplify_history;
        let decoration = self.treesame_decoration_enabled();
        let commit_flags = self.nodes[at].flags;
        let mut treesame: Option<Vec<bool>> = None;
        let mut relevant_change = false;
        let mut irrelevant_change = false;
        let mut relevant_parents = 0usize;
        for (nth, &parent) in parents.iter().enumerate() {
            if self.relevant_commit(parent) {
                relevant_parents += 1;
            }
            if nth == 1 {
                if first_parent_only {
                    break;
                }
                if decoration && !simplify_history && commit_flags & UNINTERESTING == 0 {
                    let mut values = vec![false; parents.len()];
                    if !(irrelevant_change || relevant_change) {
                        values[0] = true;
                    }
                    treesame = Some(values);
                }
            }
            let present = self.load_node_for_simplify(parent)?;
            if !present {
                return Err(Error::Fatal(format!("cannot simplify commit {commit}").into_bytes()));
            }
            let difference = self.rev_compare_tree(parent, commit, nth)?;
            match difference {
                REV_TREE_SAME => {
                    if !simplify_history || !self.relevant_commit(parent) {
                        if let Some(values) = &mut treesame {
                            values[nth] = true;
                        }
                        continue;
                    }
                    let kept = parents[..=nth].to_vec();
                    self.nodes[at].parents = kept;
                    if !(self.options.show_pulls && nth != 0) {
                        self.nodes[at].flags |= TREESAME;
                    }
                    if let Some(values) = treesame {
                        self.nodes[at].treesame = Some(values);
                    }
                    return Ok(());
                }
                REV_TREE_NEW | REV_TREE_OLD | REV_TREE_DIFFERENT => {
                    if difference == REV_TREE_NEW
                        && self.options.remove_empty_trees
                        && self.rev_same_tree_as_empty(parent)?
                    {
                        if let Some(&parent_at) = self.index.get(&parent) {
                            self.nodes[parent_at].parents.clear();
                            self.nodes[parent_at].orig_parents.clear();
                        }
                    }
                    if self.relevant_commit(parent) {
                        relevant_change = true;
                    } else {
                        irrelevant_change = true;
                    }
                    if nth == 0 {
                        self.nodes[at].flags |= PULL_MERGE;
                    }
                    continue;
                }
                _ => {
                    return Err(Error::Fatal(format!("bad tree compare for commit {commit}").into_bytes()));
                }
            }
        }
        let same = if relevant_parents > 0 { !relevant_change } else { !irrelevant_change };
        if same {
            self.nodes[at].flags |= TREESAME;
        }
        if let Some(values) = treesame {
            self.nodes[at].treesame = Some(values);
        }
        Ok(())
    }

    fn load_node_for_simplify(&mut self, oid: Oid) -> Result<bool> {
        if self.index.contains_key(&oid) {
            return Ok(self.nodes[self.index[&oid]].present);
        }
        // A parent missing from the cache is loaded through the walk.
        let data = match self.walk.commit_info(oid)? {
            Some(data) => data,
            None => {
                let node = Node {
                    tree: Oid::null(oid.kind()),
                    date: 0,
                    author_date: 0,
                    orig_parents: Vec::new(),
                    parents: Vec::new(),
                    flags: self.object_flags.get(&oid).copied().unwrap_or(0),
                    treesame: None,
                    simplified: None,
                    present: false,
                    added: false,
                };
                let at = self.nodes.len();
                self.nodes.push(node);
                self.index.insert(oid, at);
                return Ok(false);
            }
        };
        let node = Node {
            tree: data.tree,
            date: data.date,
            author_date: data.author_date,
            orig_parents: data.parents.clone(),
            parents: data.parents,
            flags: self.object_flags.get(&oid).copied().unwrap_or(0),
            treesame: None,
            simplified: None,
            present: true,
            added: false,
        };
        let at = self.nodes.len();
        self.nodes.push(node);
        self.index.insert(oid, at);
        Ok(true)
    }

    pub(super) fn one_relevant_parent(&self, parents: &[Oid]) -> Option<Oid> {
        let Some(first) = parents.first().copied() else { return None };
        if self.options.first_parent_only || parents.len() == 1 {
            return Some(first);
        }
        let mut relevant: Option<Oid> = None;
        for &parent in parents {
            if self.relevant_commit(parent) {
                if relevant.is_some() {
                    return None;
                }
                relevant = Some(parent);
            }
        }
        relevant
    }

    fn rewrite_one(&mut self, mut current: Oid) -> Result<Option<Oid>> {
        loop {
            let flags = self.node_flags(&current);
            if flags & UNINTERESTING != 0 {
                return Ok(Some(current));
            }
            if flags & TREESAME == 0 {
                return Ok(Some(current));
            }
            let Some(&at) = self.index.get(&current) else { return Ok(Some(current)) };
            let parents = self.nodes[at].parents.clone();
            if parents.is_empty() {
                return Ok(None);
            }
            match self.one_relevant_parent(&parents) {
                Some(next) => current = next,
                None => return Ok(Some(current)),
            }
        }
    }

    pub(super) fn rewrite_parents(&mut self, commit: Oid) -> Result<()> {
        let Some(&at) = self.index.get(&commit) else { return Ok(()) };
        let parents = self.nodes[at].parents.clone();
        let mut kept = Vec::new();
        for parent in parents {
            match self.rewrite_one(parent)? {
                Some(rewritten) => {
                    if !kept.contains(&rewritten) {
                        kept.push(rewritten);
                    }
                }
                None => {}
            }
        }
        let at = self.index[&commit];
        self.nodes[at].parents = kept;
        Ok(())
    }

    fn remove_duplicate_parents(&mut self, commit: Oid) -> usize {
        let Some(&at) = self.index.get(&commit) else { return 0 };
        let parents = self.nodes[at].parents.clone();
        let mut seen = HashSet::new();
        let mut kept = Vec::with_capacity(parents.len());
        let mut removed_indices = Vec::new();
        for (index, parent) in parents.iter().enumerate() {
            if seen.insert(*parent) {
                kept.push(*parent);
            } else {
                removed_indices.push(index);
            }
        }
        self.nodes[at].parents = kept.clone();
        if let Some(values) = self.nodes[at].treesame.clone() {
            let mut compact = Vec::with_capacity(kept.len());
            let mut removed = removed_indices.into_iter().peekable();
            for (index, value) in values.into_iter().enumerate() {
                if removed.peek() == Some(&index) {
                    removed.next();
                    continue;
                }
                compact.push(value);
            }
            self.nodes[at].treesame = Some(compact);
        }
        kept.len()
    }

    fn mark_redundant_parents(&mut self, commit: Oid) -> Result<usize> {
        let at = self.index[&commit];
        let parents = self.nodes[at].parents.clone();
        if parents.len() <= 1 {
            return Ok(0);
        }
        let reduced = self.walk.reduce(&parents)?;
        let reduced_set: HashSet<Oid> = reduced.iter().copied().collect();
        let mut marked = 0;
        for parent in parents {
            if !reduced_set.contains(&parent) {
                self.set_simplify_mark(parent, true);
                marked += 1;
            }
        }
        Ok(marked)
    }

    fn set_simplify_mark(&mut self, oid: Oid, mark: bool) {
        if let Some(&at) = self.index.get(&oid) {
            if mark {
                self.nodes[at].flags |= TMP_MARK;
            } else {
                self.nodes[at].flags &= !TMP_MARK;
            }
        }
    }

    fn mark_treesame_root_parents(&mut self, commit: Oid) -> usize {
        let at = self.index[&commit];
        let parents = self.nodes[at].parents.clone();
        let mut marked = 0;
        for parent in parents {
            let Some(&pat) = self.index.get(&parent) else { continue };
            if self.nodes[pat].parents.is_empty() && self.nodes[pat].flags & TREESAME != 0 {
                self.nodes[pat].flags |= TMP_MARK;
                marked += 1;
            }
        }
        marked
    }

    fn leave_one_treesame_to_parent(&mut self, commit: Oid) -> usize {
        let at = self.index[&commit];
        let parents = self.nodes[at].parents.clone();
        let Some(treesame) = self.nodes[at].treesame.clone() else { return 0 };
        let mut marked: Option<Oid> = None;
        let mut unmarked: Option<Oid> = None;
        for (n, parent) in parents.iter().enumerate() {
            if !treesame.get(n).copied().unwrap_or(false) {
                continue;
            }
            let flags = self.node_flags(parent);
            if flags & TMP_MARK != 0 {
                if marked.is_none() {
                    marked = Some(*parent);
                }
            } else if unmarked.is_none() {
                unmarked = Some(*parent);
                break;
            }
        }
        if unmarked.is_none()
            && let Some(parent) = marked
        {
            self.set_simplify_mark(parent, false);
            return 1;
        }
        0
    }

    fn remove_marked_parents(&mut self, commit: Oid) -> usize {
        let at = self.index[&commit];
        let parents = self.nodes[at].parents.clone();
        let mut kept = Vec::new();
        let mut removed_indices = Vec::new();
        for (index, parent) in parents.iter().enumerate() {
            if self.node_flags(parent) & TMP_MARK != 0 {
                self.set_simplify_mark(*parent, false);
                removed_indices.push(index);
            } else {
                kept.push(*parent);
            }
        }
        let removed = removed_indices.len();
        self.nodes[at].parents = kept.clone();
        if removed > 0 {
            if let Some(values) = self.nodes[at].treesame.clone() {
                let mut compact = Vec::new();
                let mut removed_iter = removed_indices.into_iter().peekable();
                for (index, value) in values.into_iter().enumerate() {
                    if removed_iter.peek() == Some(&index) {
                        removed_iter.next();
                        continue;
                    }
                    compact.push(value);
                }
                if compact.len() == 1 && self.options.dense {
                    if compact[0] {
                        self.nodes[at].flags |= TREESAME;
                    } else {
                        self.nodes[at].flags &= !TREESAME;
                    }
                    self.nodes[at].treesame = None;
                } else {
                    self.nodes[at].treesame = Some(compact);
                }
            }
            if self.nodes[at].flags & TREESAME == 0 {
                let _ = self.update_treesame(commit);
            }
        }
        kept.len()
    }

    pub(super) fn simplify_merges(&mut self) -> Result<()> {
        if !self.options.prune {
            return Ok(());
        }
        let mut batch: VecDeque<Oid> = self.commits.iter().rev().copied().collect();
        while !batch.is_empty() {
            let mut next_batch: VecDeque<Oid> = VecDeque::new();
            while let Some(commit) = batch.pop_front() {
                self.simplify_one(commit, &mut next_batch)?;
            }
            batch = next_batch;
        }
        let commits = std::mem::take(&mut self.commits);
        let mut kept = Vec::new();
        for commit in commits {
            if let Some(&at) = self.index.get(&commit)
                && self.nodes[at].simplified == Some(commit)
            {
                kept.push(commit);
            }
        }
        self.commits = kept;
        Ok(())
    }

    fn simplify_one(&mut self, commit: Oid, next: &mut VecDeque<Oid>) -> Result<()> {
        let Some(&at) = self.index.get(&commit) else { return Ok(()) };
        if self.nodes[at].simplified.is_some() {
            return Ok(());
        }
        let flags = self.nodes[at].flags;
        let parents = self.nodes[at].parents.clone();
        if flags & UNINTERESTING != 0 || parents.is_empty() {
            self.nodes[at].simplified = Some(commit);
            return Ok(());
        }
        let mut pending = 0usize;
        for (nth, &parent) in parents.iter().enumerate() {
            let simplified = self.index.get(&parent).and_then(|&pat| self.nodes[pat].simplified);
            if simplified.is_none() {
                next.push_back(parent);
                pending += 1;
            }
            if self.options.first_parent_only && nth == 0 {
                break;
            }
        }
        if pending > 0 {
            next.push_back(commit);
            return Ok(());
        }
        let mut rewritten = parents.clone();
        for (nth, slot) in rewritten.iter_mut().enumerate() {
            let simplified = self.index.get(slot).and_then(|&pat| self.nodes[pat].simplified);
            if let Some(parent) = simplified {
                *slot = parent;
            }
            if self.options.first_parent_only && nth == 0 {
                break;
            }
        }
        let at = self.index[&commit];
        self.nodes[at].parents = rewritten;
        let mut count = if self.options.first_parent_only { 1 } else { self.remove_duplicate_parents(commit) };
        if count > 1 {
            let mut marked = self.mark_redundant_parents(commit)?;
            marked += self.mark_treesame_root_parents(commit);
            if marked > 0 {
                marked -= self.leave_one_treesame_to_parent(commit);
            }
            if marked > 0 {
                count = self.remove_marked_parents(commit);
            }
        }
        let at = self.index[&commit];
        let flags = self.nodes[at].flags;
        let parents = self.nodes[at].parents.clone();
        let chosen = self.one_relevant_parent(&parents);
        let keep = count == 0
            || flags & UNINTERESTING != 0
            || flags & TREESAME == 0
            || chosen.is_none()
            || (self.options.show_pulls && flags & PULL_MERGE != 0);
        if keep {
            self.nodes[at].simplified = Some(commit);
        } else {
            let parent = chosen.expect("chosen parent exists");
            let parent_simplified = self
                .index
                .get(&parent)
                .and_then(|&pat| self.nodes[pat].simplified)
                .unwrap_or(parent);
            self.nodes[at].simplified = Some(parent_simplified);
        }
        Ok(())
    }
}
