//! Choosing bisection points for `git rev-list --bisect`. Ported from upstream `bisect.c`.

use std::collections::HashMap;

use crate::oid::Oid;
use crate::revwalk::UNINTERESTING;

/// One commit of the walk as bisection sees it.
#[derive(Clone, Debug)]
pub struct BisectCommit {
    pub oid: Oid,
    pub parents: Vec<Oid>,
    pub treesame: bool,
}

/// One entry of the result list, with the distance shown by `--bisect-all`.
#[derive(Clone, Debug)]
pub struct BisectEntry {
    pub oid: Oid,
    pub distance: Option<i32>,
}

#[derive(Clone, Debug)]
pub struct BisectOutcome {
    pub entries: Vec<BisectEntry>,
    pub reaches: i32,
    pub all: i32,
}

const COUNTED: u32 = 1 << 16;

struct Graph<'a> {
    commits: &'a [BisectCommit],
    flags: &'a HashMap<Oid, u32>,
    first_parent_only: bool,
    counted: HashMap<Oid, u32>,
    weight: HashMap<Oid, i32>,
}

impl Graph<'_> {
    fn uninteresting(&self, oid: &Oid) -> bool {
        self.flags.get(oid).copied().unwrap_or(0) & UNINTERESTING != 0
    }

    fn count_distance(&mut self, entry: Oid) -> i32 {
        let mut nr = 0;
        let mut current = Some(entry);
        while let Some(oid) = current {
            let flags = self.flags.get(&oid).copied().unwrap_or(0);
            let counted = self.counted.get(&oid).copied().unwrap_or(0);
            if flags & UNINTERESTING != 0 || counted & COUNTED != 0 {
                break;
            }
            if let Some(commit) = self.commit(&oid)
                && !commit.treesame
            {
                nr += 1;
            }
            self.counted.insert(oid, counted | COUNTED);
            let Some(commit) = self.commit(&oid) else { break };
            let parents = commit.parents.clone();
            current = parents.first().copied();
            if self.first_parent_only {
                continue;
            }
            for parent in parents.into_iter().skip(1) {
                nr += self.count_distance(parent);
            }
        }
        nr
    }

    fn commit(&self, oid: &Oid) -> Option<&BisectCommit> {
        self.commits.iter().find(|commit| &commit.oid == oid)
    }

    fn clear_distance(&mut self) {
        for commit in self.commits {
            if let Some(flags) = self.counted.get_mut(&commit.oid) {
                *flags &= !COUNTED;
            }
        }
    }

    fn count_interesting_parents(&self, parents: &[Oid]) -> usize {
        let mut count = 0;
        for parent in parents {
            if !self.uninteresting(parent) {
                count += 1;
            }
            if self.first_parent_only {
                break;
            }
        }
        count
    }

    fn weight(&self, oid: &Oid) -> i32 {
        self.weight.get(oid).copied().unwrap_or(0)
    }
}

fn approx_halfway(treesame: bool, weight: i32, nr: i32) -> bool {
    if treesame {
        return false;
    }
    let diff = 2 * weight - nr;
    matches!(diff, -1..=1) || diff.abs() < nr / 1024
}

pub fn find_bisection(
    inputs: &[BisectCommit],
    flags: &HashMap<Oid, u32>,
    find_all: bool,
    first_parent_only: bool,
) -> BisectOutcome {
    let mut list: Vec<BisectCommit> = Vec::new();
    let mut nr = 0i32;
    for commit in inputs {
        // upstream reverses the list while counting
        if flags.get(&commit.oid).copied().unwrap_or(0) & UNINTERESTING != 0 {
            continue;
        }
        if !commit.treesame {
            nr += 1;
        }
        let _ = &commit.oid;
    }
    for commit in inputs.iter().rev() {
        if flags.get(&commit.oid).copied().unwrap_or(0) & UNINTERESTING != 0 {
            continue;
        }
        list.push(commit.clone());
    }
    let all = nr;
    if list.is_empty() {
        return BisectOutcome { entries: Vec::new(), reaches: 0, all: 0 };
    }
    let on_list = list.len();
    let mut graph = Graph {
        commits: &list,
        flags,
        first_parent_only,
        counted: HashMap::new(),
        weight: HashMap::new(),
    };
    let mut counted = 0usize;
    for commit in &list {
        let count = graph.count_interesting_parents(&commit.parents);
        match count {
            0 => {
                if !commit.treesame {
                    graph.weight.insert(commit.oid, 1);
                    counted += 1;
                } else {
                    graph.weight.insert(commit.oid, 0);
                }
            }
            1 => {
                graph.weight.insert(commit.oid, -1);
            }
            _ => {
                graph.weight.insert(commit.oid, -2);
            }
        }
    }
    let mut early: Option<Oid> = None;
    for commit in &list {
        if graph.uninteresting(&commit.oid) {
            continue;
        }
        if graph.weight(&commit.oid) != -2 {
            continue;
        }
        let distance = graph.count_distance(commit.oid);
        graph.weight.insert(commit.oid, distance);
        graph.clear_distance();
        if !find_all && approx_halfway(commit.treesame, distance, nr) {
            early = Some(commit.oid);
            break;
        }
        counted += 1;
    }
    if early.is_none() {
        let _ = on_list;
        while counted < nr as usize {
            for commit in &list {
                if graph.weight(&commit.oid) >= 0 {
                    continue;
                }
                let mut found: Option<Oid> = None;
                for parent in &commit.parents {
                    if graph.uninteresting(parent) {
                        continue;
                    }
                    if graph.weight(parent) >= 0 {
                        found = Some(*parent);
                        break;
                    }
                    if first_parent_only {
                        break;
                    }
                }
                let Some(parent) = found else { continue };
                if !commit.treesame {
                    let value = graph.weight(&parent) + 1;
                    graph.weight.insert(commit.oid, value);
                    counted += 1;
                    if !find_all && approx_halfway(commit.treesame, value, nr) {
                        early = Some(commit.oid);
                        break;
                    }
                } else {
                    let value = graph.weight(&parent);
                    graph.weight.insert(commit.oid, value);
                    if !find_all && approx_halfway(commit.treesame, value, nr) {
                        early = Some(commit.oid);
                        break;
                    }
                }
            }
            if early.is_some() {
                break;
            }
        }
    }
    if let Some(oid) = early {
        let reaches = graph.weight(&oid);
        return BisectOutcome {
            entries: vec![BisectEntry { oid, distance: None }],
            reaches,
            all,
        };
    }
    if !find_all {
        let mut best = list[0].oid;
        let mut best_distance = -1i32;
        for commit in &list {
            if commit.treesame {
                continue;
            }
            let weight = graph.weight(&commit.oid);
            let distance = weight.min(nr - weight);
            if distance > best_distance {
                best = commit.oid;
                best_distance = distance;
            }
        }
        let reaches = graph.weight(&best);
        BisectOutcome {
            entries: vec![BisectEntry { oid: best, distance: None }],
            reaches,
            all,
        }
    } else {
        let mut entries: Vec<BisectEntry> = Vec::new();
        for commit in &list {
            if commit.treesame {
                continue;
            }
            let weight = graph.weight(&commit.oid);
            let distance = weight.min(nr - weight);
            entries.push(BisectEntry { oid: commit.oid, distance: Some(distance) });
        }
        entries.sort_by(|a, b| {
            b.distance.cmp(&a.distance).then_with(|| a.oid.cmp(&b.oid))
        });
        let reaches = entries.first().map_or(0, |entry| graph.weight(&entry.oid));
        BisectOutcome { entries, reaches, all }
    }
}

pub fn estimate_bisect_steps(all: i32) -> i32 {
    if all < 3 {
        return 0;
    }
    let mut n = 0i32;
    while (1i32 << (n + 1)) <= all {
        n += 1;
    }
    let e = 1i32 << n;
    let x = all - e;
    if e < 3 * x { n } else { n - 1 }
}
