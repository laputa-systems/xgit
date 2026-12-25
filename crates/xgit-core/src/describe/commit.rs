//! The commit walk that finds the nearest tag. Behavior follows upstream `describe_commit`
//! and `finish_depth_computation` in `builtin/describe.c`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::Path;

use crate::environment::Environment;
use crate::error::message;
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::repository::Repository;
use crate::shallow::Grafts;
use crate::{Error, Result};

use super::Describe;

/// The `SEEN` bit of upstream's commit flags.
const SEEN: u32 = 1;

/// A commit as the walk needs it.
#[derive(Clone, Debug)]
pub(crate) struct WalkCommit {
    pub date: i64,
    pub parents: Vec<Oid>,
    pub tree: Oid,
}

/// Reads and caches commits for one invocation, with shallow boundaries applied.
pub(crate) struct CommitStore<'a> {
    odb: &'a Odb,
    grafts: Grafts,
    commits: HashMap<Oid, Option<WalkCommit>>,
}

impl<'a> CommitStore<'a> {
    pub fn new(
        odb: &'a Odb,
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
    ) -> Self {
        Self { odb, grafts: Grafts::new(repository, environment, directory), commits: HashMap::new() }
    }

    fn load(&mut self, oid: Oid) -> Result<()> {
        if self.commits.contains_key(&oid) {
            return Ok(());
        }
        let entry = match self.odb.commit(&oid) {
            Ok(Some(mut headers)) => {
                self.grafts.apply(&oid, &mut headers)?;
                Some(WalkCommit { date: headers.date, parents: headers.parents, tree: headers.tree })
            }
            Ok(None) => None,
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        self.commits.insert(oid, entry);
        Ok(())
    }

    pub fn commit(&mut self, oid: &Oid) -> Result<Option<&WalkCommit>> {
        self.load(*oid)?;
        Ok(self.commits.get(oid).and_then(Option::as_ref))
    }

    pub fn date(&mut self, oid: Oid) -> Result<i64> {
        self.load(oid)?;
        Ok(self.commits.get(&oid).and_then(Option::as_ref).map_or(0, |commit| commit.date))
    }

    /// The commits reachable from `start` in upstream's date order, reversed.
    pub fn reachable_reverse(&mut self, start: Oid) -> Result<Vec<Oid>> {
        let mut queue = CommitQueue::new();
        let mut seen = HashSet::new();
        let mut list = Vec::new();
        let date = self.date(start)?;
        seen.insert(start);
        queue.push(start, date);
        while let Some(commit) = queue.pop() {
            list.push(commit);
            let parents = match self.commit(&commit)? {
                Some(commit) => commit.parents.clone(),
                None => Vec::new(),
            };
            for parent in parents {
                if seen.insert(parent) {
                    let date = self.date(parent)?;
                    queue.push(parent, date);
                }
            }
        }
        list.reverse();
        Ok(list)
    }
}

/// Upstream `lookup_commit_reference_gently` with a quiet failure: the commit `oid` leads
/// to through tags, when it is one and parses.
pub(crate) fn lookup_commit(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
    let (peeled, object) = match odb.peel_tags(oid) {
        Ok(Some(peeled)) => peeled,
        Ok(None) => return Ok(None),
        Err(ReadError::Corrupt(_)) => return Ok(None),
        Err(ReadError::Failed(error)) => return Err(error),
    };
    if object.kind != ObjectKind::Commit {
        return Ok(None);
    }
    match odb.commit(&peeled) {
        Ok(Some(_)) => Ok(Some(peeled)),
        Ok(None) => Ok(None),
        Err(ReadError::Corrupt(_)) => Ok(None),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

struct QueueEntry {
    oid: Oid,
    date: i64,
    order: u64,
}

impl PartialEq for QueueEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for QueueEntry {}

impl PartialOrd for QueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.date.cmp(&other.date).then_with(|| other.order.cmp(&self.order))
    }
}

/// Upstream `prio_queue` with `compare_commits_by_commit_date`: newer commits first, and
/// equal dates in the order they were pushed.
pub(crate) struct CommitQueue {
    heap: BinaryHeap<QueueEntry>,
    next: u64,
}

impl CommitQueue {
    pub fn new() -> Self {
        Self { heap: BinaryHeap::new(), next: 0 }
    }

    pub fn push(&mut self, oid: Oid, date: i64) {
        let order = self.next;
        self.next += 1;
        self.heap.push(QueueEntry { oid, date, order });
    }

    pub fn pop(&mut self) -> Option<Oid> {
        self.heap.pop().map(|entry| entry.oid)
    }

    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    pub fn oids(&self) -> impl Iterator<Item = Oid> + '_ {
        self.heap.iter().map(|entry| entry.oid)
    }
}

struct PossibleTag {
    name: usize,
    depth: i64,
    found_order: usize,
    flag_within: u32,
}

fn flags_of(flags: &HashMap<Oid, u32>, oid: &Oid) -> u32 {
    flags.get(oid).copied().unwrap_or(0)
}

fn finish_depth_computation(
    queue: &mut CommitQueue,
    best: &mut PossibleTag,
    flags: &mut HashMap<Oid, u32>,
    store: &mut CommitStore<'_>,
) -> Result<u64> {
    let mut seen_commits = 0u64;
    let mut unflagged: HashSet<Oid> = HashSet::new();
    for oid in queue.oids() {
        if flags_of(flags, &oid) & best.flag_within == 0 {
            unflagged.insert(oid);
        }
    }
    while let Some(c) = queue.pop() {
        seen_commits += 1;
        if flags_of(flags, &c) & best.flag_within != 0 {
            if unflagged.is_empty() {
                break;
            }
        } else {
            unflagged.remove(&c);
            best.depth += 1;
        }
        let parents = match store.commit(&c)? {
            Some(commit) => commit.parents.clone(),
            None => Vec::new(),
        };
        let c_flags = flags_of(flags, &c);
        for parent in parents {
            let date = store.date(parent)?;
            let before_flags = flags_of(flags, &parent);
            let was_seen = before_flags & SEEN != 0;
            if !was_seen {
                queue.push(parent, date);
            }
            let flag_before = before_flags & best.flag_within;
            let after_flags = before_flags | c_flags;
            flags.insert(parent, after_flags);
            let flag_after = after_flags & best.flag_within;
            if !was_seen && flag_after == 0 {
                unflagged.insert(parent);
            }
            if was_seen && flag_before == 0 && flag_after != 0 {
                unflagged.remove(&parent);
            }
        }
    }
    Ok(seen_commits)
}

impl Describe<'_> {
    pub(crate) fn describe_commit(
        &mut self,
        cmit: &Oid,
        suffix: Option<&[u8]>,
        dst: &mut Vec<u8>,
    ) -> Result<()> {
        if let Some(index) = self.find_commit_name(cmit) {
            let exact = self
                .name_entry(index)
                .is_some_and(|entry| self.options.tags || self.options.all || entry.prio == 2);
            if exact {
                self.append_name(index, dst)?;
                let (misnamed, tag_target) = match self.name_entry(index) {
                    Some(entry) => (entry.misnamed, entry.tag.as_ref().map(|tag| tag.target)),
                    None => (false, None),
                };
                if misnamed || self.options.long_format {
                    let target = tag_target.unwrap_or(*cmit);
                    self.append_suffix(0, &target, dst)?;
                }
                if let Some(suffix) = suffix {
                    dst.extend_from_slice(suffix);
                }
                return Ok(());
            }
        }

        if self.options.max_candidates == 0 {
            return Err(Error::Fatal(message([
                &"no tag exactly matches '" as _,
                &cmit.to_string() as _,
                &"'" as _,
            ])));
        }
        if self.options.debug {
            self.notice_debug(b"No exact match on refs or tags, searching to describe".to_vec());
        }

        self.ensure_commit_names()?;
        let odb = self.odb;
        let repository = self.repository;
        let environment = self.environment;
        let directory = self.directory;
        let mut store = CommitStore::new(odb, repository, environment, directory);
        let first_parent = self.options.first_parent;
        let tags = self.options.tags;
        let all = self.options.all;
        let max_candidates = self.options.max_candidates;
        let debug = self.options.debug;

        let mut queue = CommitQueue::new();
        let mut flags: HashMap<Oid, u32> = HashMap::new();
        let mut matches: Vec<PossibleTag> = Vec::new();
        let mut annotated_count = 0usize;
        let mut unannotated_count = 0usize;
        let mut seen_commits = 0u64;
        let mut gave_up_on: Option<Oid> = None;

        flags.insert(*cmit, SEEN);
        let date = store.date(*cmit)?;
        queue.push(*cmit, date);

        while let Some(c) = queue.pop() {
            seen_commits += 1;
            if matches.len() == max_candidates || matches.len() == self.names_len() {
                gave_up_on = Some(c);
                break;
            }
            if let Some(&index) = self.commit_names.get(&c) {
                let prio = self.name_entry(index).map_or(0, |entry| entry.prio);
                if !tags && !all && prio < 2 {
                    unannotated_count += 1;
                } else if matches.len() < max_candidates {
                    let number = matches.len() + 1;
                    let bit = 1u32 << number;
                    let depth = i64::try_from(seen_commits.saturating_sub(1)).unwrap_or(i64::MAX);
                    matches.push(PossibleTag {
                        name: index,
                        depth,
                        found_order: number,
                        flag_within: bit,
                    });
                    *flags.entry(c).or_insert(0) |= bit;
                    if prio == 2 {
                        annotated_count += 1;
                    }
                }
            }
            let c_flags_now = flags_of(&flags, &c);
            for entry in matches.iter_mut() {
                if c_flags_now & entry.flag_within == 0 {
                    entry.depth += 1;
                }
            }
            if annotated_count > 0 && queue.is_empty() {
                let mut best_depth = i64::MAX;
                let mut best_within = 0u32;
                for entry in &matches {
                    if entry.depth < best_depth {
                        best_depth = entry.depth;
                        best_within = entry.flag_within;
                    } else if entry.depth == best_depth {
                        best_within |= entry.flag_within;
                    }
                }
                if flags_of(&flags, &c) & best_within == best_within {
                    if debug {
                        let mut text = b"finished search at ".to_vec();
                        text.extend_from_slice(c.to_string().as_bytes());
                        self.notice_debug(text);
                    }
                    break;
                }
            }
            let parents = match store.commit(&c)? {
                Some(commit) => commit.parents.clone(),
                None => Vec::new(),
            };
            let c_flags = flags_of(&flags, &c);
            let limit = if first_parent { 1 } else { usize::MAX };
            for parent in parents.into_iter().take(limit) {
                let parent_date = store.date(parent)?;
                let parent_flags = flags_of(&flags, &parent);
                if parent_flags & SEEN == 0 {
                    queue.push(parent, parent_date);
                }
                flags.insert(parent, parent_flags | c_flags);
            }
        }

        if matches.is_empty() {
            if self.options.always {
                let text = self.abbreviate(cmit)?;
                dst.extend_from_slice(&text);
                if let Some(suffix) = suffix {
                    dst.extend_from_slice(suffix);
                }
                return Ok(());
            }
            let hex = cmit.to_string();
            if unannotated_count > 0 {
                return Err(Error::Fatal(message([
                    &"No annotated tags can describe '" as _,
                    &hex as _,
                    &"'.\nHowever, there were unannotated tags: try --tags." as _,
                ])));
            }
            return Err(Error::Fatal(message([
                &"No tags can describe '" as _,
                &hex as _,
                &"'.\nTry --always, or create some tags." as _,
            ])));
        }

        matches.sort_by_key(|entry| (entry.depth, entry.found_order));
        if let Some(gave_up) = gave_up_on {
            let date = store.date(gave_up)?;
            queue.push(gave_up, date);
            seen_commits -= 1;
        }
        let added = finish_depth_computation(&mut queue, &mut matches[0], &mut flags, &mut store)?;
        seen_commits += added;

        if debug {
            const PRIO_NAMES: [&str; 3] = ["head", "lightweight", "annotated"];
            const LABEL_WIDTH: usize = 11;
            for entry in &matches {
                let prio = self.name_entry(entry.name).map_or(0, |name| name.prio);
                let path = self.name_entry(entry.name).map_or(&b""[..], |name| name.path.as_slice());
                let label = PRIO_NAMES.get(prio as usize).copied().unwrap_or("head");
                let mut text = format!(" {label:<LABEL_WIDTH$} {:8} ", entry.depth).into_bytes();
                text.extend_from_slice(path);
                self.notice_debug(text);
            }
            let mut text = format!("traversed {seen_commits} commits").into_bytes();
            if let Some(gave_up) = gave_up_on {
                text.extend_from_slice(
                    format!(
                        "\nfound {max_candidates} tags; gave up search at {gave_up}"
                    )
                    .as_bytes(),
                );
            }
            self.notice_debug(text);
        }

        let best = matches[0].name;
        let depth = matches[0].depth;
        self.append_name(best, dst)?;
        let misnamed = self.name_entry(best).is_some_and(|entry| entry.misnamed);
        if misnamed || self.options.abbrev != 0 {
            self.append_suffix(depth, cmit, dst)?;
        }
        if let Some(suffix) = suffix {
            dst.extend_from_slice(suffix);
        }
        Ok(())
    }
}
