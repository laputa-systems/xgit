use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use crate::oid::Oid;
use crate::Result;

use super::store::Store;
use super::{REV_SHIFT, UNINTERESTING, all_mask, all_revs};

struct Entry {
    oid: Oid,
    date: i64,
    ctr: u64,
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Entry {}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.date.cmp(&other.date).then_with(|| other.ctr.cmp(&self.ctr))
    }
}

pub(super) struct Queue {
    heap: BinaryHeap<Entry>,
    inserted: u64,
}

impl Queue {
    pub fn new() -> Self {
        Self { heap: BinaryHeap::new(), inserted: 0 }
    }

    pub fn push(&mut self, oid: Oid, date: i64) {
        let ctr = self.inserted;
        self.inserted += 1;
        self.heap.push(Entry { oid, date, ctr });
    }

    pub fn peek(&self) -> Option<Oid> {
        self.heap.peek().map(|entry| entry.oid)
    }

    pub fn pop(&mut self) -> Option<Oid> {
        self.heap.pop().map(|entry| entry.oid)
    }

    fn any_interesting(&self, flags: &HashMap<Oid, u32>) -> bool {
        self.heap.iter().any(|entry| {
            flags.get(&entry.oid).copied().unwrap_or(0) & UNINTERESTING == 0
        })
    }
}

pub(super) fn mark_seen(flags: &mut HashMap<Oid, u32>, seen: &mut Vec<Oid>, oid: Oid) -> bool {
    if flags.get(&oid).copied().unwrap_or(0) == 0 {
        seen.insert(0, oid);
        true
    } else {
        false
    }
}

pub(super) fn join_revs(
    store: &mut Store<'_>,
    flags: &mut HashMap<Oid, u32>,
    seen: &mut Vec<Oid>,
    queue: &mut Queue,
    num_rev: usize,
    extra: i32,
) -> Result<()> {
    let mut extra = extra;
    let mask = all_mask(num_rev);
    let revs = all_revs(num_rev);
    while let Some(commit) = queue.peek() {
        let still_interesting = queue.any_interesting(flags);
        let mut commit_flags = flags.get(&commit).copied().unwrap_or(0) & mask;
        if !still_interesting && extra <= 0 {
            break;
        }
        queue.pop();
        mark_seen(flags, seen, commit);
        if (commit_flags & revs) == revs {
            commit_flags |= UNINTERESTING;
        }
        let parents = store.parents(&commit).to_vec();
        for parent in parents {
            let parent_flags = flags.get(&parent).copied().unwrap_or(0);
            if (parent_flags & commit_flags) == commit_flags {
                continue;
            }
            store.ensure(&parent)?;
            if mark_seen(flags, seen, parent) && !still_interesting {
                extra -= 1;
            }
            *flags.entry(parent).or_insert(0) |= commit_flags;
            queue.push(parent, store.date(&parent));
        }
    }
    loop {
        let mut changed = false;
        for &commit in seen.iter() {
            let commit_flags = flags.get(&commit).copied().unwrap_or(0);
            if (commit_flags & revs) != revs && commit_flags & UNINTERESTING == 0 {
                continue;
            }
            for &parent in store.parents(&commit) {
                let parent_flags = flags.get(&parent).copied().unwrap_or(0);
                if parent_flags & UNINTERESTING == 0 {
                    *flags.entry(parent).or_insert(0) |= UNINTERESTING;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
    Ok(())
}

pub(super) fn sort_seen_by_date(store: &Store<'_>, seen: &mut [Oid]) {
    seen.sort_by_key(|oid| std::cmp::Reverse(store.date(oid)));
}

enum TopoQueue {
    Lifo(Vec<Oid>),
    Date(Queue),
}

impl TopoQueue {
    fn pop(&mut self) -> Option<Oid> {
        match self {
            Self::Lifo(items) => items.pop(),
            Self::Date(queue) => queue.pop(),
        }
    }

    fn push(&mut self, oid: Oid, date: i64) {
        match self {
            Self::Lifo(items) => items.push(oid),
            Self::Date(queue) => queue.push(oid, date),
        }
    }
}

pub(super) fn sort_topologically(store: &Store<'_>, seen: &mut Vec<Oid>, date_order: bool) {
    if seen.is_empty() {
        return;
    }
    let original = std::mem::take(seen);
    let mut indegree: HashMap<Oid, u32> = HashMap::new();
    for &oid in &original {
        indegree.insert(oid, 1);
    }
    for &oid in &original {
        for &parent in store.parents(&oid) {
            if let Some(value) = indegree.get_mut(&parent) {
                *value += 1;
            }
        }
    }
    let mut tips = Vec::new();
    for &oid in &original {
        if indegree.get(&oid).copied() == Some(1) {
            tips.push(oid);
        }
    }
    let mut queue = if date_order {
        let mut queue = Queue::new();
        for &oid in &tips {
            queue.push(oid, store.date(&oid));
        }
        TopoQueue::Date(queue)
    } else {
        tips.reverse();
        TopoQueue::Lifo(tips)
    };
    while let Some(commit) = queue.pop() {
        for &parent in store.parents(&commit) {
            let Some(value) = indegree.get_mut(&parent) else { continue };
            if *value == 0 {
                continue;
            }
            *value -= 1;
            if *value == 1 {
                queue.push(parent, store.date(&parent));
            }
        }
        indegree.insert(commit, 0);
        seen.push(commit);
    }
}

pub(super) fn omit_in_dense(flags: u32, commit: Oid, rev: &[Oid]) -> bool {
    for &tip in rev {
        if tip == commit {
            return false;
        }
    }
    let mut count = 0;
    for index in 0..rev.len() {
        if flags & (1u32 << (index as u32 + REV_SHIFT)) != 0 {
            count += 1;
        }
    }
    count == 1
}
