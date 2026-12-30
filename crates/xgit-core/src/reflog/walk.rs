//! Finding reflogs by short name and taking a reflog name apart into the ref and `@{...}`
//! selector, as upstream `reflog-walk.c` does.

use crate::date;
use crate::environment::Environment;
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::refs::{self, Refs, Resolution};
use crate::{Error, Result};

use super::{Reflog, ReflogEntry};

/// Upstream `normalize_reflog_message`: runs of white space become one space.
pub fn normalize_message(message: &[u8]) -> Vec<u8> {
    let is_space = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r');
    let words: Vec<&[u8]> = message.split(is_space).filter(|word| !word.is_empty()).collect();
    words.join(&b' ')
}

/// The first log a short name can mean, as upstream `repo_dwim_log` finds it.
pub fn dwim_log(refs: &Refs, name: &[u8]) -> Result<Option<Vec<u8>>> {
    for full in refs::candidates(name) {
        let Resolution::Found { name: resolved, .. } = refs.resolve(&full)? else { continue };
        if refs.reflog(&full)?.is_some() {
            return Ok(Some(full));
        }
        if resolved != full && refs.reflog(&resolved)?.is_some() {
            return Ok(Some(resolved));
        }
    }
    Ok(None)
}

/// What a name with an `@{...}` suffix asks a reflog to start at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selector {
    None,
    Index(i64),
    Date { text: Vec<u8>, timestamp: i64 },
}

/// The ref and selector in a `<ref>@{<selector>}` argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitName {
    pub branch: Vec<u8>,
    pub selector: Selector,
}

/// Upstream `add_reflog_for_walk`'s reading of a name.
pub fn split_name(name: &[u8], now: i64) -> SplitName {
    let Some(at) = name.iter().position(|&byte| byte == b'@') else {
        return SplitName { branch: name.to_vec(), selector: Selector::None };
    };
    if name.get(at + 1) != Some(&b'{') {
        return SplitName { branch: name.to_vec(), selector: Selector::None };
    }
    let branch = name[..at].to_vec();
    let rest = &name[at + 2..];
    if let Some(close) = rest.iter().position(|&byte| byte == b'}') {
        let prefix = &rest[..close];
        let trimmed = prefix.strip_prefix(b" ").unwrap_or(prefix);
        let trimmed = trimmed.strip_prefix(b"+").unwrap_or(trimmed);
        if trimmed.iter().all(u8::is_ascii_digit) {
            let value = trimmed.iter().fold(0i64, |value, &digit| {
                value.saturating_mul(10).saturating_add(i64::from(digit - b'0'))
            });
            return SplitName { branch, selector: Selector::Index(value) };
        }
    }
    let timestamp = date::approxidate(rest, now);
    SplitName { branch, selector: Selector::Date { text: rest.to_vec(), timestamp } }
}

/// The log of one ref as a walk shows it, with the ref name printed in `%gD`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalkLog {
    pub display: Vec<u8>,
    pub entries: Vec<ReflogEntry>,
}

impl WalkLog {
    /// The entry to start a walk at, or `None` when there is none.
    pub fn start(&self, selector: &Selector) -> Option<usize> {
        let length = self.entries.len();
        match selector {
            Selector::None => length.checked_sub(1),
            Selector::Index(index) => {
                let start = i64::try_from(length).ok()?.checked_sub(1)?.checked_sub(*index)?;
                usize::try_from(start).ok()
            }
            Selector::Date { timestamp, .. } => {
                (0..length).rev().find(|&at| *timestamp >= self.entries[at].time)
            }
        }
    }
}

/// Upstream `read_complete_reflog` plus the `repo_dwim_log` fallback of `add_reflog_for_walk`.
pub fn read_for_walk(refs: &Refs, branch: &[u8]) -> Result<WalkLog> {
    let branch = if branch.is_empty() {
        match refs.resolve(b"HEAD")? {
            Resolution::Found { name, .. } => name,
            _ => return Err(Error::fatal("no current branch")),
        }
    } else {
        branch.to_vec()
    };
    let mut candidates = vec![branch.clone()];
    if let Resolution::Found { name, .. } = refs.resolve(&branch)?
        && name != branch
    {
        candidates.push(name);
    }
    candidates.push([&b"refs/"[..], &branch].concat());
    candidates.push([&b"refs/heads/"[..], &branch].concat());
    let mut empty: Option<Reflog> = None;
    for candidate in candidates {
        if let Some(log) = refs.reflog(&candidate)? {
            if !log.entries.is_empty() {
                return Ok(WalkLog { display: branch, entries: log.entries });
            }
            empty.get_or_insert(log);
        }
    }
    if let Some(name) = dwim_log(refs, &branch)? {
        let entries = refs.reflog(&name)?.map_or_else(Vec::new, |log| log.entries);
        return Ok(WalkLog { display: name, entries });
    }
    Ok(WalkLog { display: branch, entries: empty.map_or_else(Vec::new, |log| log.entries) })
}

/// The time a selector's text means, when it is a date.
pub fn now(environment: &Environment) -> i64 {
    date::now(environment)
}

/// One reflog walk argument with the entry it currently points at.
#[derive(Debug)]
struct ReflogLog {
    display: Vec<u8>,
    short: Vec<u8>,
    entries: Vec<ReflogEntry>,
    recno: isize,
    is_date_selector: bool,
    is_none_selector: bool,
}

/// One commit yielded by a reflog walk, with the entry that named it.
#[derive(Clone, Debug)]
pub struct WalkEntry {
    pub oid: Oid,
    pub display: Vec<u8>,
    pub short: Vec<u8>,
    pub selector_index: usize,
    pub selector_is_date: bool,
    pub entry: ReflogEntry,
}

/// The reflogs a `--walk-reflogs` walk visits, as upstream `reflog_walk_info`.
#[derive(Debug, Default)]
pub(crate) struct ReflogWalk {
    logs: Vec<ReflogLog>,
    last: Option<WalkEntry>,
    force_date: bool,
}

fn object_is_commit(odb: &Odb, oid: &Oid) -> Result<bool> {
    match odb.info(oid) {
        Ok(Some(info)) => Ok(info.kind == ObjectKind::Commit),
        Ok(None) => Ok(false),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

impl ReflogWalk {
    /// Upstream `date_mode_explicit`: a bare selector prints as a date.
    pub(crate) fn set_force_date(&mut self, force_date: bool) {
        self.force_date = force_date;
    }

    /// Upstream `add_reflog_for_walk`: adds one argument's log, starting where its
    /// selector points. An argument whose log or selector yields nothing adds nothing.
    pub(crate) fn add(&mut self, refs: &Refs, name: &[u8], now: i64) -> Result<()> {
        let split = split_name(name, now);
        let log = read_for_walk(refs, &split.branch)?;
        let Some(start) = log.start(&split.selector) else { return Ok(()) };
        let short = refs.shorten(&log.display, false)?;
        self.logs.push(ReflogLog {
            display: log.display,
            short,
            entries: log.entries,
            recno: start as isize,
            is_date_selector: matches!(split.selector, Selector::Date { .. }),
            is_none_selector: matches!(split.selector, Selector::None),
        });
        Ok(())
    }

    /// Upstream `next_reflog_entry`: picks the greatest entry timestamp across the logs,
    /// earlier logs winning ties.
    pub(crate) fn next(&mut self, odb: &Odb) -> Result<Option<WalkEntry>> {
        let mut best: Option<usize> = None;
        let mut best_time = 0i64;
        for index in 0..self.logs.len() {
            let log = &mut self.logs[index];
            while log.recno >= 0 {
                let at = log.recno as usize;
                let oid = log.entries[at].new;
                if !oid.is_null() && object_is_commit(odb, &oid)? {
                    break;
                }
                log.recno -= 1;
            }
            if log.recno < 0 {
                continue;
            }
            let time = log.entries[log.recno as usize].time;
            if best.is_none() || time > best_time {
                best = Some(index);
                best_time = time;
            }
        }
        let Some(index) = best else {
            self.last = None;
            return Ok(None);
        };
        let force_date = self.force_date;
        let log = &mut self.logs[index];
        let at = log.recno as usize;
        let entry = log.entries[at].clone();
        log.recno -= 1;
        let view = WalkEntry {
            oid: entry.new,
            display: log.display.clone(),
            short: log.short.clone(),
            selector_index: log.entries.len() - 1 - at,
            selector_is_date: log.is_date_selector || (log.is_none_selector && force_date),
            entry,
        };
        self.last = Some(view.clone());
        Ok(Some(view))
    }

    pub(crate) fn last(&self) -> Option<&WalkEntry> {
        self.last.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_split_into_ref_and_selector() {
        let now = 1_000_000_000;
        assert_eq!(
            split_name(b"HEAD@{2}", now),
            SplitName { branch: b"HEAD".to_vec(), selector: Selector::Index(2) }
        );
        assert_eq!(
            split_name(b"main", now),
            SplitName { branch: b"main".to_vec(), selector: Selector::None }
        );
        assert!(matches!(split_name(b"HEAD@{now}", now).selector, Selector::Date { .. }));
        assert_eq!(
            split_name(b"HEAD@U", now),
            SplitName { branch: b"HEAD@U".to_vec(), selector: Selector::None }
        );
    }

    #[test]
    fn messages_become_one_line() {
        assert_eq!(normalize_message(b"  a\n b\t c  "), b"a b c");
        assert_eq!(normalize_message(b""), b"");
    }
}
