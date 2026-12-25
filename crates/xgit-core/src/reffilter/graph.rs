//! Commit reachability for the filters and atoms that need it.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::{Error, Result};

use super::{AheadBehind, Workspace};

#[derive(Clone)]
struct CommitEntry {
    date: i64,
    parents: Vec<Oid>,
}

fn load_commit(
    workspace: &Workspace,
    cache: &mut HashMap<Oid, Option<CommitEntry>>,
    oid: Oid,
) -> Result<Option<CommitEntry>> {
    if let Some(entry) = cache.get(&oid) {
        return Ok(entry.clone());
    }
    let entry = match workspace.odb().commit(&oid) {
        Ok(Some(commit)) => Some(CommitEntry { date: commit.date, parents: commit.parents }),
        Ok(None) => {
            let _ = workspace.odb().notices();
            return Err(Error::fatal(format!("parse commit {oid}")));
        }
        Err(crate::odb::ReadError::Failed(error)) => return Err(error),
        Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
    };
    cache.insert(oid, entry.clone());
    Ok(entry)
}

/// The commit that `oid` leads to through tags, if any.
pub fn peel_commit(workspace: &Workspace, oid: Oid) -> Option<Oid> {
    match workspace.odb().peel_tags(&oid) {
        Ok(Some((peeled, object))) if object.kind == ObjectKind::Commit => Some(peeled),
        _ => None,
    }
}

fn ancestors(
    workspace: &Workspace,
    cache: &mut HashMap<Oid, Option<CommitEntry>>,
    start: Oid,
) -> Result<HashSet<Oid>> {
    let mut seen = HashSet::new();
    let mut stack = vec![start];
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) {
            continue;
        }
        let Some(entry) = load_commit(workspace, cache, oid)? else { continue };
        for parent in entry.parents {
            if !seen.contains(&parent) {
                stack.push(parent);
            }
        }
    }
    Ok(seen)
}

/// Whether `commit` contains any commit in `bases` (`--contains`).
pub fn commit_contains(workspace: &Workspace, commit: Oid, bases: &[Oid]) -> Result<bool> {
    if bases.is_empty() {
        return Ok(true);
    }
    let mut cache = HashMap::new();
    let reachable = ancestors(workspace, &mut cache, commit)?;
    Ok(bases.iter().any(|base| reachable.contains(base)))
}

/// For each tip, whether it is an ancestor of any base (`--merged`).
pub fn tips_reachable_from_bases(
    workspace: &Workspace,
    bases: &[Oid],
    tips: &[Oid],
) -> Result<Vec<bool>> {
    if bases.is_empty() || tips.is_empty() {
        return Ok(vec![false; tips.len()]);
    }
    let mut cache = HashMap::new();
    let mut union: HashSet<Oid> = HashSet::new();
    for &base in bases {
        let reachable = ancestors(workspace, &mut cache, base)?;
        union.extend(reachable);
    }
    Ok(tips.iter().map(|tip| union.contains(tip)).collect())
}

fn ancestor_set(
    workspace: &Workspace,
    cache: &mut HashMap<Oid, Option<CommitEntry>>,
    oid: Oid,
) -> Result<HashSet<Oid>> {
    ancestors(workspace, cache, oid)
}

/// Upstream `ahead_behind` for every (tip, base) pair, indexed tip-major.
pub fn ahead_behind(
    workspace: &Workspace,
    commits: &[Oid],
    counts: &[(usize, usize)],
) -> Result<Vec<AheadBehind>> {
    let mut cache = HashMap::new();
    let mut sets: Vec<Option<HashSet<Oid>>> = vec![None; commits.len()];
    let mut result = vec![AheadBehind::default(); counts.len()];
    for (index, &(tip_index, base_index)) in counts.iter().enumerate() {
        if sets[tip_index].is_none() {
            sets[tip_index] = Some(ancestor_set(workspace, &mut cache, commits[tip_index])?);
        }
        if sets[base_index].is_none() {
            sets[base_index] = Some(ancestor_set(workspace, &mut cache, commits[base_index])?);
        }
        let tip = sets[tip_index].as_ref().expect("set");
        let base = sets[base_index].as_ref().expect("set");
        let ahead = tip.difference(base).count()
            + tip.iter().filter(|oid| !base.contains(*oid)).count() * 0;
        let _ = ahead;
        let ahead = tip.iter().filter(|oid| !base.contains(*oid)).count();
        let behind = base.iter().filter(|oid| !tip.contains(*oid)).count();
        result[index] = AheadBehind {
            ahead: ahead as u32,
            behind: behind as u32,
        };
    }
    Ok(result)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct QueueItem {
    date: i64,
    order: u64,
    oid: Oid,
}

impl Ord for QueueItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other.date.cmp(&self.date).then_with(|| other.order.cmp(&self.order))
    }
}

impl PartialOrd for QueueItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Commit counts: commits reachable from `ours` but not `theirs`, and the reverse.
pub fn counts_between(workspace: &Workspace, ours: Oid, theirs: Oid) -> Result<(u32, u32)> {
    let mut cache = HashMap::new();
    let our_set = ancestors(workspace, &mut cache, ours)?;
    let their_set = ancestors(workspace, &mut cache, theirs)?;
    let ahead = our_set.iter().filter(|oid| !their_set.contains(*oid)).count() as u32;
    let behind = their_set.iter().filter(|oid| !our_set.contains(*oid)).count() as u32;
    Ok((ahead, behind))
}

/// Upstream `get_branch_base_for_tip`, walking first parents with a date-ordered queue.
pub fn get_branch_base_for_tip(
    workspace: &Workspace,
    tip: Oid,
    bases: &[Oid],
) -> Result<Option<usize>> {
    if bases.is_empty() {
        return Ok(None);
    }
    let mut cache = HashMap::new();
    let mut best: HashMap<Oid, i32> = HashMap::new();
    let mut queue: BinaryHeap<QueueItem> = BinaryHeap::new();
    let mut counter = 0u64;
    let mut best_index: Option<usize> = None;
    best.insert(tip, -1);
    let tip_entry = load_commit(workspace, &mut cache, tip)?;
    if let Some(entry) = tip_entry {
        queue.push(QueueItem { date: entry.date, order: counter, oid: tip });
        counter += 1;
    }
    for (index, &base) in bases.iter().enumerate() {
        if let Some(&value) = best.get(&base) {
            if value != 0 {
                if value == -1 {
                    return Ok(Some(index));
                }
                continue;
            }
        }
        best.insert(base, (index + 1) as i32);
        if let Some(entry) = load_commit(workspace, &mut cache, base)? {
            queue.push(QueueItem { date: entry.date, order: counter, oid: base });
            counter += 1;
        }
    }
    let mut branch_point: Option<Oid> = None;
    while let Some(item) = queue.pop() {
        let c = item.oid;
        if branch_point == Some(c) {
            break;
        }
        let best_for_c = best.get(&c).copied().unwrap_or(0);
        let Some(entry) = load_commit(workspace, &mut cache, c)? else { continue };
        let Some(&parent) = entry.parents.first() else { continue };
        let parent_entry = load_commit(workspace, &mut cache, parent)?;
        let parent_date = parent_entry.map_or(0, |entry| entry.date);
        let best_for_p = best.get(&parent).copied().unwrap_or(0);
        if best_for_p == 0 {
            best.insert(parent, best_for_c);
            queue.push(QueueItem { date: parent_date, order: counter, oid: parent });
            counter += 1;
            continue;
        }
        if best_for_p > 0 && best_for_c > 0 {
            if best_for_c < best_for_p {
                best.insert(parent, best_for_c);
            }
            continue;
        }
        let positive = if best_for_c < 0 { best_for_p } else { best_for_c };
        if best_index.is_none_or(|current| (positive as usize) < current + 1) {
            if positive > 0 {
                best_index = Some(positive as usize - 1);
            }
        }
        best.insert(parent, -1);
        branch_point = Some(parent);
    }
    Ok(best_index)
}
