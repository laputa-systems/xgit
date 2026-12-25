//! The `%(describe)` atom, following upstream `builtin/describe.c`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use crate::object::ObjectKind;
use crate::odb::Tag;
use crate::oid::Oid;
use crate::wildmatch::{Flags as WildFlags, matches as wildmatch};
use crate::{Error, Result};

use super::atom::{match_arg_value, match_bool_arg};
use super::Workspace;

#[derive(Clone, Debug)]
pub enum DescribeArg {
    Tags(bool),
    Abbrev(u32),
    Match(Vec<u8>),
    Exclude(Vec<u8>),
}

#[derive(Clone, Debug, Default)]
pub struct DescribeArgs {
    pub args: Vec<DescribeArg>,
}

fn parse_abbrev(value: &[u8]) -> std::result::Result<u32, Error> {
    let text = std::str::from_utf8(value).unwrap_or_default();
    let trimmed = text.trim_start_matches([' ', '\t']);
    let (negative, digits) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let digit_len = digits.bytes().take_while(u8::is_ascii_digit).count();
    if negative && digit_len > 0 {
        let mut message = b"positive value expected describe:abbrev=".to_vec();
        message.extend_from_slice(value);
        return Err(Error::fatal(message));
    }
    if digit_len != digits.len() || digit_len == 0 || trimmed.len() != value.len()
        || trimmed.as_bytes().len() != value.len()
    {
        if negative && digit_len > 0 {
            let mut message = b"positive value expected describe:abbrev=".to_vec();
            message.extend_from_slice(value);
            return Err(Error::fatal(message));
        }
        let mut message = b"cannot fully parse describe:abbrev=".to_vec();
        message.extend_from_slice(value);
        return Err(Error::fatal(message));
    }
    let number: u64 = digits.parse().unwrap_or(u64::MAX);
    Ok(number.min(u32::MAX as u64) as u32)
}

/// Upstream `describe_atom_parser`.
pub fn parse_atom_args(arg: Option<&[u8]>) -> Result<DescribeArgs> {
    let mut args = Vec::new();
    let mut rest = arg;
    loop {
        let Some(current) = rest else { break };
        if current.is_empty() {
            break;
        }
        let bad = current.to_vec();
        if let Some((tail, value)) = match_bool_arg(current, b"tags") {
            args.push(DescribeArg::Tags(value));
            rest = Some(tail);
            continue;
        }
        if let Some((tail, value)) = match_arg_value(current, b"abbrev") {
            let Some(value) = value else {
                return Err(Error::fatal("argument expected for describe:abbrev"));
            };
            if value.is_empty() {
                return Err(Error::fatal("argument expected for describe:abbrev"));
            }
            args.push(DescribeArg::Abbrev(parse_abbrev(value)?));
            rest = Some(tail);
            continue;
        }
        if let Some((tail, value)) = match_arg_value(current, b"match") {
            let Some(value) = value.filter(|value| !value.is_empty()) else {
                return Err(Error::fatal("value expected describe:match="));
            };
            args.push(DescribeArg::Match(value.to_vec()));
            rest = Some(tail);
            continue;
        }
        if let Some((tail, value)) = match_arg_value(current, b"exclude") {
            let Some(value) = value.filter(|value| !value.is_empty()) else {
                return Err(Error::fatal("value expected describe:exclude="));
            };
            args.push(DescribeArg::Exclude(value.to_vec()));
            rest = Some(tail);
            continue;
        }
        let mut message = b"unrecognized %(describe) argument: ".to_vec();
        message.extend_from_slice(&bad);
        return Err(Error::fatal(message));
    }
    Ok(DescribeArgs { args })
}

#[derive(Clone, Debug)]
struct CommitEntry {
    date: i64,
    parents: Vec<Oid>,
}

struct Commits<'a> {
    odb: &'a crate::odb::Odb,
    cache: HashMap<Oid, Option<CommitEntry>>,
}

impl<'a> Commits<'a> {
    fn new(odb: &'a crate::odb::Odb) -> Self {
        Self { odb, cache: HashMap::new() }
    }

    fn load(&mut self, oid: Oid) -> Option<&CommitEntry> {
        if !self.cache.contains_key(&oid) {
            let entry = self
                .odb
                .commit(&oid)
                .ok()
                .flatten()
                .map(|commit| CommitEntry { date: commit.date, parents: commit.parents });
            self.cache.insert(oid, entry);
        }
        self.cache.get(&oid).and_then(Option::as_ref)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct QueueCommit {
    date: i64,
    order: u64,
    oid: Oid,
}

impl Ord for QueueCommit {
    fn cmp(&self, other: &Self) -> Ordering {
        other.date.cmp(&self.date).then_with(|| other.order.cmp(&self.order))
    }
}

impl PartialOrd for QueueCommit {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct CommitName {
    peeled: Oid,
    prio: u8,
    path: Vec<u8>,
    tag_name: Option<Vec<u8>>,
    date: i64,
}

struct PossibleTag {
    name: usize,
    depth: u64,
    found_order: u32,
    flag_within: u32,
}

const SEEN: u32 = 1 << 0;

/// Upstream `describe_commit`. `None` when no tag can describe the commit.
pub fn describe(workspace: &Workspace, oid: Oid, args: &DescribeArgs) -> Option<Vec<u8>> {
    let odb = workspace.odb();
    let (commit_oid, _) = match odb.peel_tags(&oid) {
        Ok(Some((peeled, object))) if object.kind == ObjectKind::Commit => (peeled, object),
        Ok(_) | Err(_) => return None,
    };
    let tags = args.args.iter().rev().find_map(|arg| match arg {
        DescribeArg::Tags(value) => Some(*value),
        _ => None,
    }).unwrap_or(false);
    let abbrev = args.args.iter().rev().find_map(|arg| match arg {
        DescribeArg::Abbrev(value) => Some(*value),
        _ => None,
    });
    let patterns: Vec<&[u8]> = args.args.iter().filter_map(|arg| match arg {
        DescribeArg::Match(pattern) => Some(pattern.as_slice()),
        _ => None,
    }).collect();
    let excludes: Vec<&[u8]> = args.args.iter().filter_map(|arg| match arg {
        DescribeArg::Exclude(pattern) => Some(pattern.as_slice()),
        _ => None,
    }).collect();

    let mut names: Vec<CommitName> = Vec::new();
    let refs = workspace.refs().list(b"refs/tags/").ok()?;
    for reference in refs {
        let Some(path) = reference.name.strip_prefix(b"refs/tags/") else { continue };
        if excludes.iter().any(|pattern| wildmatch(pattern, path, WildFlags::default())) {
            continue;
        }
        if !patterns.is_empty()
            && !patterns.iter().any(|pattern| wildmatch(pattern, path, WildFlags::default()))
        {
            continue;
        }
        let (peeled, is_annotated, date, tag_name) = match odb.info(&reference.oid) {
            Ok(Some(info)) if info.kind == ObjectKind::Tag => {
                let tag = match odb.read(&reference.oid) {
                    Ok(Some(object)) => Tag::parse(&reference.oid, &object.data).ok().flatten(),
                    _ => None,
                };
                let Some(tag) = tag else { continue };
                (tag.target, true, tag.date, Some(tag.name))
            }
            Ok(Some(_)) => (reference.oid, false, 0, None),
            _ => continue,
        };
        let prio = if is_annotated { 2 } else { 1 };
        let path = path.to_vec();
        let replace = match names.iter().position(|name| name.peeled == peeled) {
            None => true,
            Some(index) => {
                let existing = &mut names[index];
                if existing.prio < prio {
                    true
                } else if existing.prio == 2 && prio == 2 {
                    if existing.date < date {
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };
        if replace {
            let entry = CommitName {
                peeled,
                prio,
                path,
                tag_name,
                date,
            };
            match names.iter().position(|name| name.peeled == peeled) {
                Some(index) => names[index] = entry,
                None => names.push(entry),
            }
        }
    }

    let name_lookup: HashMap<Oid, usize> =
        names.iter().enumerate().map(|(index, name)| (name.peeled, index)).collect();

    let append_name = |name: &CommitName| -> Vec<u8> {
        match &name.tag_name {
            Some(tag_name) => tag_name.clone(),
            None => name.path.clone(),
        }
    };

    if let Some(&index) = name_lookup.get(&commit_oid) {
        let name = &names[index];
        if tags || name.prio == 2 {
            return Some(append_name(name));
        }
    } else if names.is_empty() {
        return None;
    }

    let mut commits = Commits::new(odb);
    let mut flags: HashMap<Oid, u32> = HashMap::new();
    let mut queue: BinaryHeap<QueueCommit> = BinaryHeap::new();
    let mut counter = 0u64;
    flags.insert(commit_oid, SEEN);
    let date = commits.load(commit_oid)?.date;
    queue.push(QueueCommit { date, order: counter, oid: commit_oid });
    counter += 1;

    let max_candidates = 10usize;
    let mut all_matches: Vec<PossibleTag> = Vec::new();
    let mut annotated_cnt = 0usize;
    let mut unannotated_cnt = 0usize;
    let mut seen_commits: u64 = 0;
    let mut gave_up_on = None;

    while let Some(entry) = queue.pop() {
        let c = entry.oid;
        let c_flags = flags.get(&c).copied().unwrap_or(0);
        seen_commits += 1;

        if all_matches.len() == max_candidates || all_matches.len() == names.len() {
            gave_up_on = Some(c);
            break;
        }
        if let Some(&name_index) = name_lookup.get(&c) {
            let name = &names[name_index];
            if !tags && name.prio < 2 {
                unannotated_cnt += 1;
            } else if all_matches.len() < max_candidates {
                let flag_within = 1u32 << (all_matches.len() + 1);
                let found_order = (all_matches.len() + 1) as u32;
                all_matches.push(PossibleTag {
                    name: name_index,
                    depth: seen_commits - 1,
                    found_order,
                    flag_within,
                });
                flags.insert(c, c_flags | flag_within);
                if name.prio == 2 {
                    annotated_cnt += 1;
                }
            }
        }
        let current_flags = flags.get(&c).copied().unwrap_or(0);
        for tag in &mut all_matches {
            if current_flags & tag.flag_within == 0 {
                tag.depth += 1;
            }
        }
        if annotated_cnt > 0 && queue.is_empty() {
            let best_depth = all_matches.iter().map(|tag| tag.depth).min().unwrap_or(0);
            let mut best_within = 0u32;
            for tag in &all_matches {
                if tag.depth == best_depth {
                    best_within |= tag.flag_within;
                }
            }
            if current_flags & best_within == best_within {
                break;
            }
        }
        let parents = match commits.load(c) {
            Some(entry) => entry.parents.clone(),
            None => return None,
        };
        for parent in parents {
            let parent_entry = commits.load(parent)?.clone();
            let seen = flags.contains_key(&parent);
            if !seen {
                queue.push(QueueCommit {
                    date: parent_entry.date,
                    order: counter,
                    oid: parent,
                });
                counter += 1;
            }
            let old = flags.get(&parent).copied().unwrap_or(0);
            flags.insert(parent, old | current_flags);
        }
    }

    if all_matches.is_empty() {
        let _ = unannotated_cnt;
        return None;
    }
    all_matches.sort_by(|a, b| {
        a.depth.cmp(&b.depth).then_with(|| a.found_order.cmp(&b.found_order))
    });

    let mut best = all_matches.remove(0);
    if let Some(gave_up) = gave_up_on {
        let date = commits.load(gave_up)?.date;
        queue.push(QueueCommit { date, order: counter, oid: gave_up });
        counter += 1;
        let mut unflagged: HashSet<Oid> = queue
            .iter()
            .filter(|entry| flags.get(&entry.oid).copied().unwrap_or(0) & best.flag_within == 0)
            .map(|entry| entry.oid)
            .collect();
        while let Some(entry) = queue.pop() {
            let c = entry.oid;
            let c_flags = flags.get(&c).copied().unwrap_or(0);
            if c_flags & best.flag_within != 0 {
                if unflagged.is_empty() {
                    break;
                }
            } else {
                unflagged.remove(&c);
                best.depth += 1;
            }
            let parents = match commits.load(c) {
                Some(entry) => entry.parents.clone(),
                None => return None,
            };
            for parent in parents {
                let parent_entry = commits.load(parent)?.clone();
                let seen = flags.contains_key(&parent);
                if !seen {
                    queue.push(QueueCommit {
                        date: parent_entry.date,
                        order: counter,
                        oid: parent,
                    });
                    counter += 1;
                }
                let old = flags.get(&parent).copied().unwrap_or(0);
                let new = old | c_flags;
                flags.insert(parent, new);
                if !seen && new & best.flag_within == 0 {
                    unflagged.insert(parent);
                } else if seen && old & best.flag_within == 0 && new & best.flag_within != 0 {
                    unflagged.remove(&parent);
                }
            }
        }
    }

    let name = &names[best.name];
    let mut out = append_name(name);
    if abbrev.is_some() || best.depth > 0 {
        let length = abbrev.unwrap_or(7) as usize;
        let hex = format!("{commit_oid}");
        let least = if length == 0 { hex.len() } else { length };
        let digits = odb.unique_digits(&commit_oid, least).unwrap_or(least).min(hex.len());
        out.extend_from_slice(format!("-{}-g{}", best.depth, &hex[..digits]).as_bytes());
    }
    Some(out)
}
