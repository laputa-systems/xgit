//! Merge bases and ancestry checks. Ported from upstream `commit-reach.c`.

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::oid::Oid;
use crate::trace2;
use crate::Result;

use super::prio_queue::PrioQueue;
use super::Walk;

const PARENT1: u8 = 1 << 0;
const PARENT2: u8 = 1 << 1;
const STALE: u8 = 1 << 2;
const RESULT: u8 = 1 << 3;
const ENQUEUED: u8 = 1 << 4;
const P1_P2: u8 = PARENT1 | PARENT2;

#[derive(Clone, Copy, Debug)]
struct QueueCommit {
    date: i64,
    oid: Oid,
}

impl PartialEq for QueueCommit {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for QueueCommit {}

impl PartialOrd for QueueCommit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueCommit {
    fn cmp(&self, other: &Self) -> Ordering {
        other.date.cmp(&self.date)
    }
}

#[derive(Default)]
struct Counts {
    parent1: usize,
    parent2: usize,
    candidates: usize,
}

impl Counts {
    fn update(&mut self, flags: u8, add: bool) {
        let masked = flags & (PARENT1 | PARENT2 | STALE);
        let field = if masked == PARENT1 {
            &mut self.parent1
        } else if masked == PARENT2 {
            &mut self.parent2
        } else if masked == P1_P2 {
            &mut self.candidates
        } else {
            return;
        };
        if add {
            *field += 1;
        } else {
            *field = field.saturating_sub(1);
        }
    }
}

struct Paint {
    flags: HashMap<Oid, u8>,
    queue: PrioQueue<QueueCommit>,
    counts: Counts,
    result: Vec<Oid>,
}

impl Paint {
    fn new() -> Self {
        Self { flags: HashMap::new(), queue: PrioQueue::new(), counts: Counts::default(), result: Vec::new() }
    }

    fn flags_of(&self, oid: &Oid) -> u8 {
        self.flags.get(oid).copied().unwrap_or(0)
    }

    fn put(&mut self, oid: Oid, date: i64, added: u8) {
        let old = self.flags_of(&oid);
        let new = old | added;
        if old & ENQUEUED != 0 {
            self.counts.update(old, false);
            self.counts.update(new, true);
            self.flags.insert(oid, new);
        } else {
            self.flags.insert(oid, new | ENQUEUED);
            self.queue.push(QueueCommit { date, oid });
            self.counts.update(new, true);
        }
    }

    fn get(&mut self) -> Option<Oid> {
        let entry = self.queue.pop()?;
        let oid = entry.oid;
        let flags = self.flags_of(&oid) & !ENQUEUED;
        self.flags.insert(oid, flags);
        if self.counts.candidates == 0 && self.counts.parent1 == 0 && self.counts.parent2 == 0 {
            return None;
        }
        self.counts.update(flags, false);
        Some(oid)
    }
}

impl Walk<'_> {
    /// Upstream `paint_down_to_common`. Both sides of the walk are painted from `one` and
    /// `twos`; commits that see both colors become candidates and mark their ancestors stale.
    fn paint_down_to_common(&mut self, one: Oid, twos: &[Oid]) -> Result<Paint> {
        let mut paint = Paint::new();
        if twos.is_empty() {
            paint.flags.insert(one, PARENT1);
            paint.result.push(one);
            return Ok(paint);
        }
        let date = self.commit(one)?.date;
        paint.put(one, date, PARENT1);
        for &two in twos {
            let date = self.commit(two)?.date;
            paint.put(two, date, PARENT2);
        }
        let mut steps: i64 = 0;
        while let Some(oid) = paint.get() {
            steps += 1;
            let masked = paint.flags_of(&oid) & (PARENT1 | PARENT2 | STALE);
            let mut propagate = masked;
            if masked == P1_P2 {
                if (paint.flags_of(&oid) & RESULT) == 0 {
                    paint.flags.insert(oid, paint.flags_of(&oid) | RESULT);
                    paint.result.push(oid);
                }
                propagate |= STALE;
            }
            let parents = self.commit(oid)?.parents.clone();
            for parent in parents {
                if (paint.flags_of(&parent) & propagate) == propagate {
                    continue;
                }
                let date = self.commit(parent)?.date;
                paint.put(parent, date, propagate);
            }
        }
        trace2::data_integer("paint_down_to_common", self.repository_id, "steps", steps);
        self.sort_by_date(&mut paint.result)?;
        Ok(paint)
    }

    /// Every merge base of `one` and the union of the histories of `twos`. Upstream
    /// `repo_get_merge_bases_many`.
    pub fn merge_bases_many(&mut self, one: Oid, twos: &[Oid]) -> Result<Vec<Oid>> {
        for &two in twos {
            if two == one {
                return Ok(vec![one]);
            }
        }
        self.commit(one)?;
        for &two in twos {
            self.commit(two)?;
        }
        let paint = self.paint_down_to_common(one, twos)?;
        let result: Vec<Oid> =
            paint.result.iter().copied().filter(|oid| (paint.flags_of(oid) & STALE) == 0).collect();
        if result.len() <= 1 {
            return Ok(result);
        }
        self.remove_redundant(&result)
    }

    /// Every merge base of two commits. Upstream `repo_get_merge_bases`.
    pub fn merge_bases(&mut self, one: Oid, two: Oid) -> Result<Vec<Oid>> {
        self.merge_bases_many(one, &[two])
    }

    /// Drops the commits in `array` that are reachable from another one, keeping input order.
    /// Upstream `remove_redundant`.
    fn remove_redundant(&mut self, array: &[Oid]) -> Result<Vec<Oid>> {
        let count = array.len();
        if count <= 1 {
            return Ok(array.to_vec());
        }
        let mut redundant = vec![false; count];
        for i in 0..count {
            if redundant[i] {
                continue;
            }
            let mut work = Vec::with_capacity(count - 1);
            let mut filled_index = Vec::with_capacity(count - 1);
            for j in 0..count {
                if i == j || redundant[j] {
                    continue;
                }
                filled_index.push(j);
                work.push(array[j]);
            }
            let paint = self.paint_down_to_common(array[i], &work)?;
            if (paint.flags_of(&array[i]) & PARENT2) != 0 {
                redundant[i] = true;
            }
            for (slot, &j) in filled_index.iter().enumerate() {
                if (paint.flags_of(&work[slot]) & PARENT1) != 0 {
                    redundant[j] = true;
                }
            }
        }
        Ok(array.iter().zip(&redundant).filter(|(_, skip)| !**skip).map(|(&oid, _)| oid).collect())
    }

    /// Merge bases accumulated across all commits in preparation for an n-way merge. Upstream
    /// `get_octopus_merge_bases`, before `reduce_heads`.
    pub fn octopus_merge_bases(&mut self, commits: &[Oid]) -> Result<Vec<Oid>> {
        let Some((&first, rest)) = commits.split_first() else {
            return Ok(Vec::new());
        };
        let mut result = vec![first];
        for &commit in rest {
            let mut new_commits = Vec::new();
            for &base in &result {
                new_commits.extend(self.merge_bases(commit, base)?);
            }
            result = new_commits;
        }
        Ok(result)
    }

    /// A minimal subset of `heads` with the same ancestors, keeping input order and dropping
    /// repeats. Upstream `reduce_heads`.
    pub fn reduce_heads(&mut self, heads: &[Oid]) -> Result<Vec<Oid>> {
        let mut seen = std::collections::HashSet::new();
        let unique: Vec<Oid> = heads.iter().copied().filter(|oid| seen.insert(*oid)).collect();
        self.remove_redundant(&unique)
    }

    /// Whether `ancestor` is reachable from `descendant`. Upstream `repo_in_merge_bases`.
    pub fn is_ancestor(&mut self, ancestor: Oid, descendant: Oid) -> Result<bool> {
        self.commit(ancestor)?;
        self.commit(descendant)?;
        let paint = self.paint_down_to_common(ancestor, &[descendant])?;
        Ok((paint.flags_of(&ancestor) & PARENT2) != 0)
    }
}
