//! Have/want strategies used while finding common commits with a remote.
//!
//! Ported from upstream `fetch-negotiator.c`, `negotiator/default.c`, `negotiator/skipping.c`
//! and `negotiator/noop.c`.

use std::cmp::Ordering;
use std::cell::RefCell;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::rc::Rc;

use crate::config::Config;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::{Error, Result};

/// Which strategy `fetch.negotiationAlgorithm` and `feature.experimental` select.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    Consecutive,
    Skipping,
    Noop,
}

/// Upstream `prepare_repo_settings` and `fetch_negotiator_init`.
pub fn algorithm(config: &Config) -> Result<Algorithm> {
    let experimental = config.flag("feature.experimental")?.unwrap_or(false);
    let mut algorithm = if experimental { Algorithm::Skipping } else { Algorithm::Consecutive };
    if let Some(value) = config.string("fetch.negotiationalgorithm")? {
        if value.eq_ignore_ascii_case(b"skipping") {
            algorithm = Algorithm::Skipping;
        } else if value.eq_ignore_ascii_case(b"noop") {
            algorithm = Algorithm::Noop;
        } else if value.eq_ignore_ascii_case(b"consecutive") {
            algorithm = Algorithm::Consecutive;
        } else if value.eq_ignore_ascii_case(b"default") {
        } else {
            return Err(Error::fatal(format!(
                "unknown fetch negotiation algorithm '{}'",
                String::from_utf8_lossy(value)
            )));
        }
    }
    Ok(algorithm)
}

const COMMON: u8 = 1 << 2;
const COMMON_REF: u8 = 1 << 3;
const ADVERTISED: u8 = 1 << 3;
const SEEN: u8 = 1 << 4;
const POPPED: u8 = 1 << 5;

/// One commit in the walk queue. Newer commits come first; the insertion order breaks ties,
/// as upstream's priority queue does.
#[derive(Clone, Copy, Debug)]
struct Queued {
    date: i64,
    sequence: u64,
    oid: Oid,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Queued {}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> Ordering {
        self.date
            .cmp(&other.date)
            .then_with(|| other.sequence.cmp(&self.sequence))
            .then_with(|| self.oid.cmp(&other.oid))
    }
}

struct Commits<'r> {
    odb: &'r Odb,
    shallow: Rc<RefCell<HashSet<Oid>>>,
}

impl Commits<'_> {
    fn parents_and_date(&self, oid: &Oid) -> Option<(Vec<Oid>, i64)> {
        let headers = self.odb.commit(oid).ok().flatten()?;
        let parents = if self.shallow.borrow().contains(oid) { Vec::new() } else { headers.parents };
        Some((parents, headers.date))
    }

    fn date(&self, oid: &Oid) -> i64 {
        self.odb.commit(oid).ok().flatten().map_or(0, |commit| commit.date)
    }
}

struct Consecutive<'r> {
    commits: Commits<'r>,
    flags: HashMap<Oid, u8>,
    queue: BinaryHeap<Queued>,
    sequence: u64,
    non_common_revs: i64,
    parsed: HashSet<Oid>,
}

impl Consecutive<'_> {
    fn flag(&self, oid: &Oid) -> u8 {
        self.flags.get(oid).copied().unwrap_or(0)
    }

    fn set(&mut self, oid: &Oid, mark: u8) {
        *self.flags.entry(*oid).or_insert(0) |= mark;
    }

    fn rev_list_push(&mut self, oid: Oid, mark: u8) {
        if self.flag(&oid) & mark != 0 {
            return;
        }
        self.set(&oid, mark);
        let Some((_, date)) = self.commits.parents_and_date(&oid) else { return };
        self.parsed.insert(oid);
        self.sequence += 1;
        self.queue.push(Queued { date, sequence: self.sequence, oid });
        if self.flag(&oid) & COMMON == 0 {
            self.non_common_revs += 1;
        }
    }

    fn mark_common(&mut self, oid: Oid, ancestors_only: bool, dont_parse: bool) {
        if self.flag(&oid) & COMMON != 0 {
            return;
        }
        let mut stack = vec![oid];
        if !ancestors_only {
            self.set(&oid, COMMON);
            if self.flag(&oid) & SEEN != 0 && self.flag(&oid) & POPPED == 0 {
                self.non_common_revs -= 1;
            }
        }
        while let Some(commit) = stack.pop() {
            if self.flag(&commit) & SEEN == 0 {
                self.rev_list_push(commit, SEEN);
                continue;
            }
            if !self.parsed.contains(&commit) {
                if dont_parse {
                    continue;
                }
                if self.commits.parents_and_date(&commit).is_none() {
                    continue;
                }
                self.parsed.insert(commit);
            }
            let Some((parents, _)) = self.commits.parents_and_date(&commit) else { continue };
            for parent in parents {
                if self.flag(&parent) & COMMON != 0 {
                    continue;
                }
                self.set(&parent, COMMON);
                if self.flag(&parent) & SEEN != 0 && self.flag(&parent) & POPPED == 0 {
                    self.non_common_revs -= 1;
                }
                stack.push(parent);
            }
        }
    }

    fn known_common(&mut self, oid: Oid) {
        if self.flag(&oid) & SEEN != 0 {
            return;
        }
        self.rev_list_push(oid, COMMON_REF | SEEN);
        self.mark_common(oid, true, true);
    }

    fn add_tip(&mut self, oid: Oid) {
        self.rev_list_push(oid, SEEN);
    }

    fn next(&mut self) -> Option<Oid> {
        loop {
            if self.non_common_revs == 0 {
                return None;
            }
            let item = self.queue.pop()?;
            let commit = item.oid;
            let (parents, _) = self.commits.parents_and_date(&commit).unwrap_or_default();
            self.parsed.insert(commit);
            self.set(&commit, POPPED);
            if self.flag(&commit) & COMMON == 0 {
                self.non_common_revs -= 1;
            }
            let (send, mark) = if self.flag(&commit) & COMMON != 0 {
                (false, COMMON | SEEN)
            } else if self.flag(&commit) & COMMON_REF != 0 {
                (true, COMMON | SEEN)
            } else {
                (true, SEEN)
            };
            for parent in parents {
                if self.flag(&parent) & SEEN == 0 {
                    self.rev_list_push(parent, mark);
                }
                if mark & COMMON != 0 {
                    self.mark_common(parent, true, false);
                }
            }
            if send {
                return Some(commit);
            }
        }
    }

    fn ack(&mut self, oid: Oid) -> bool {
        let known = self.flag(&oid) & COMMON != 0;
        self.mark_common(oid, false, true);
        known
    }

    fn have_sent(&mut self, oid: Oid) {
        if self.commits.parents_and_date(&oid).is_none() {
            return;
        }
        self.parsed.insert(oid);
        self.mark_common(oid, false, false);
    }
}

struct Skipping<'r> {
    commits: Commits<'r>,
    flags: HashMap<Oid, u8>,
    ttl: HashMap<Oid, (u16, u16)>,
    parsed: HashSet<Oid>,
    queue: BinaryHeap<Queued>,
    sequence: u64,
    non_common_revs: i64,
}

impl Skipping<'_> {
    fn flag(&self, oid: &Oid) -> u8 {
        self.flags.get(oid).copied().unwrap_or(0)
    }

    fn set(&mut self, oid: &Oid, mark: u8) {
        *self.flags.entry(*oid).or_insert(0) |= mark;
    }

    fn rev_list_push(&mut self, oid: Oid, mark: u8) {
        self.set(&oid, mark | SEEN);
        self.ttl.insert(oid, (0, 0));
        if mark & COMMON == 0 {
            self.non_common_revs += 1;
        }
        let date = self.commits.date(&oid);
        self.sequence += 1;
        self.queue.push(Queued { date, sequence: self.sequence, oid });
    }

    fn mark_common(&mut self, oid: Oid) {
        if self.flag(&oid) & COMMON != 0 {
            return;
        }
        let mut stack = vec![oid];
        self.set(&oid, COMMON);
        while let Some(commit) = stack.pop() {
            if self.flag(&commit) & POPPED == 0 {
                self.non_common_revs -= 1;
            }
            if !self.parsed.contains(&commit) {
                continue;
            }
            let Some((parents, _)) = self.commits.parents_and_date(&commit) else { continue };
            for parent in parents {
                if self.flag(&parent) & SEEN == 0 || self.flag(&parent) & COMMON != 0 {
                    continue;
                }
                self.set(&parent, COMMON);
                stack.push(parent);
            }
        }
    }


    fn known_common(&mut self, oid: Oid) {
        if self.flag(&oid) & SEEN != 0 {
            return;
        }
        self.rev_list_push(oid, ADVERTISED);
    }

    fn add_tip(&mut self, oid: Oid) {
        if self.flag(&oid) & SEEN != 0 {
            return;
        }
        self.rev_list_push(oid, 0);
    }

    fn push_parent(&mut self, entry: Oid, to_push: Oid) -> bool {
        let (entry_ttl, entry_orig) = self.ttl.get(&entry).copied().unwrap_or((0, 0));
        let entry_common_or_adv = self.flag(&entry) & (COMMON | ADVERTISED) != 0;
        if self.flag(&to_push) & SEEN != 0 {
            if self.flag(&to_push) & POPPED != 0 {
                return false;
            }
        } else {
            self.rev_list_push(to_push, 0);
        }
        if entry_common_or_adv {
            self.mark_common(to_push);
        } else {
            let parent_ttl = self.ttl.get(&to_push).copied().unwrap_or((0, 0));
            let new_original = if entry_ttl != 0 { entry_orig } else { entry_orig * 3 / 2 + 1 };
            let new_ttl = if entry_ttl != 0 { entry_ttl - 1 } else { new_original };
            if parent_ttl.0 < new_original {
                self.ttl.insert(to_push, (new_original, new_ttl));
            }
        }
        true
    }

    fn next(&mut self) -> Option<Oid> {
        loop {
            if self.non_common_revs == 0 {
                return None;
            }
            let item = self.queue.pop()?;
            let commit = item.oid;
            let ttl = self.ttl.get(&commit).map_or(0, |entry| entry.1);
            self.set(&commit, POPPED);
            if self.flag(&commit) & COMMON == 0 {
                self.non_common_revs -= 1;
            }
            let mut to_send = self.flag(&commit) & COMMON == 0 && ttl == 0;
            let parents = match self.commits.parents_and_date(&commit) {
                Some((parents, _)) => {
                    self.parsed.insert(commit);
                    parents
                }
                None => Vec::new(),
            };
            let mut parent_pushed = false;
            for parent in parents {
                parent_pushed |= self.push_parent(commit, parent);
            }
            if self.flag(&commit) & COMMON == 0 && !parent_pushed {
                to_send = true;
            }
            self.ttl.remove(&commit);
            if to_send {
                return Some(commit);
            }
        }
    }

    fn ack(&mut self, oid: Oid) -> Result<bool> {
        if self.flag(&oid) & SEEN == 0 {
            return Err(Error::fatal(format!(
                "received ack for commit {oid} not sent as 'have'"
            )));
        }
        let known = self.flag(&oid) & COMMON != 0;
        self.mark_common(oid);
        Ok(known)
    }

    fn have_sent(&mut self, oid: Oid) {
        if self.commits.parents_and_date(&oid).is_none() {
            return;
        }
        self.parsed.insert(oid);
        self.mark_common(oid);
    }
}

enum Inner<'r> {
    Consecutive(Consecutive<'r>),
    Skipping(Skipping<'r>),
    Noop,
}

/// The negotiator interface of upstream `struct fetch_negotiator`.
pub struct Negotiator<'r> {
    inner: Inner<'r>,
    shallow: Rc<RefCell<HashSet<Oid>>>,
}

impl<'r> Negotiator<'r> {
    pub fn new(odb: &'r Odb, algorithm: Algorithm) -> Self {
        let shallow = Rc::new(RefCell::new(HashSet::new()));
        let commits = Commits { odb, shallow: Rc::clone(&shallow) };
        let inner = match algorithm {
            Algorithm::Consecutive => Inner::Consecutive(Consecutive {
                commits,
                flags: HashMap::new(),
                queue: BinaryHeap::new(),
                sequence: 0,
                non_common_revs: 0,
                parsed: HashSet::new(),
            }),
            Algorithm::Skipping => Inner::Skipping(Skipping {
                commits,
                flags: HashMap::new(),
                ttl: HashMap::new(),
                parsed: HashSet::new(),
                queue: BinaryHeap::new(),
                sequence: 0,
                non_common_revs: 0,
            }),
            Algorithm::Noop => Inner::Noop,
        };
        Self { inner, shallow }
    }

    /// Upstream `fetch_negotiator_init_noop`, which `--refetch` uses.
    pub fn noop() -> Negotiator<'static> {
        Negotiator { inner: Inner::Noop, shallow: Rc::new(RefCell::new(HashSet::new())) }
    }

    /// Marks a commit as one whose parents are grafted away, as `register_shallow` does.
    pub fn register_shallow(&mut self, oid: Oid) {
        self.shallow.borrow_mut().insert(oid);
    }

    /// The reverse of [`Self::register_shallow`].
    pub fn unregister_shallow(&mut self, oid: &Oid) -> bool {
        self.shallow.borrow_mut().remove(oid)
    }

    pub fn known_common(&mut self, oid: Oid) {
        match &mut self.inner {
            Inner::Consecutive(inner) => inner.known_common(oid),
            Inner::Skipping(inner) => inner.known_common(oid),
            Inner::Noop => {}
        }
    }

    pub fn add_tip(&mut self, oid: Oid) {
        match &mut self.inner {
            Inner::Consecutive(inner) => inner.add_tip(oid),
            Inner::Skipping(inner) => inner.add_tip(oid),
            Inner::Noop => {}
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Oid> {
        match &mut self.inner {
            Inner::Consecutive(inner) => inner.next(),
            Inner::Skipping(inner) => inner.next(),
            Inner::Noop => None,
        }
    }

    pub fn ack(&mut self, oid: Oid) -> Result<bool> {
        match &mut self.inner {
            Inner::Consecutive(inner) => Ok(inner.ack(oid)),
            Inner::Skipping(inner) => inner.ack(oid),
            Inner::Noop => Err(Error::fatal("BUG: ack with noop negotiator, which does not emit any commits")),
        }
    }

    pub fn have_sent(&mut self, oid: Oid) {
        match &mut self.inner {
            Inner::Consecutive(inner) => inner.have_sent(oid),
            Inner::Skipping(inner) => inner.have_sent(oid),
            Inner::Noop => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn algorithm_defaults_to_consecutive() {
        let config = Config::default();
        assert_eq!(algorithm(&config).unwrap(), Algorithm::Consecutive);
    }
}
