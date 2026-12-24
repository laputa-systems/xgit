use crate::date;
use crate::error::message;
use crate::oid::Oid;
use crate::reflog::{Reflog, ReflogEntry};
use crate::refs::{self, Resolution};
use crate::{Error, Result};

use super::ObjectNames;

/// Numbers from here on in `@{...}` are times, not positions.
const FIRST_TIME: i64 = 100_000_000;

/// A name taken apart at the `@{...}` that asks for a reflog entry.
pub(super) struct Split<'a> {
    pub name: &'a [u8],
    pub entry: Option<&'a [u8]>,
    /// The name is `@{-<count>}`.
    pub is_earlier_checkout: bool,
}

/// `None` for `<name>@{-<count>}`, which means nothing.
pub(super) fn split(name: &[u8]) -> Option<Split<'_>> {
    let whole = Split { name, entry: None, is_earlier_checkout: false };
    if !name.ends_with(b"}") || name.len() < 4 {
        return Some(whole);
    }
    let start = (0..=name.len() - 4).rev().find(|&at| name[at..].starts_with(b"@{"));
    let Some(at) = start else { return Some(whole) };
    if name[at + 2] == b'-' {
        return (at == 0).then_some(Split { is_earlier_checkout: true, ..whole });
    }
    if tracking_mark(&name[at..]).is_some() {
        return Some(whole);
    }
    let entry = &name[at + 2..name.len() - 1];
    Some(Split { name: &name[..at], entry: Some(entry), is_earlier_checkout: false })
}

/// The `@{upstream}` or `@{push}` mark at the start of `text`, in any case or short form.
fn tracking_mark(text: &[u8]) -> Option<&'static str> {
    let marks = ["@{upstream}", "@{u}", "@{push}", "@{p}"];
    marks.into_iter().find(|mark| {
        text.get(..mark.len()).is_some_and(|start| start.eq_ignore_ascii_case(mark.as_bytes()))
    })
}

/// What replaces the first `used` bytes of a branch name.
pub(super) struct Interpreted {
    used: usize,
    pub name: Vec<u8>,
}

pub(super) enum Earlier {
    /// The text does not start with `@{-<count>}`.
    Other,
    /// There were fewer checkouts.
    TooFew,
    Found(Interpreted),
}

impl ObjectNames<'_> {
    /// Expands `@`, `@{-<count>}` and the like at the start of a branch name. Upstream
    /// `repo_interpret_branch_name`. `None` when nothing applies.
    fn interpret(&self, name: &[u8]) -> Result<Option<Interpreted>> {
        match self.earlier_checkout(name)? {
            Earlier::Other => {}
            Earlier::TooFew => return Ok(None),
            Earlier::Found(found) if found.used == name.len() => return Ok(Some(found)),
            Earlier::Found(found) => return self.reinterpret(name, found).map(Some),
        }
        let is_head = match name {
            [b'@'] => true,
            [b'@', b'@', rest @ ..] => rest.starts_with(b"{"),
            _ => false,
        };
        if is_head {
            return self.reinterpret(name, Interpreted { used: 1, name: b"HEAD".to_vec() }).map(Some);
        }
        let end = name.iter().position(|&byte| byte == b':').unwrap_or(name.len());
        for at in 0..end {
            if let Some(mark) = tracking_mark(&name[at..]) {
                return Err(Error::Unsupported(message([
                    &"the remote configuration behind " as _,
                    &&name[..at] as _,
                    &mark as _,
                ])));
            }
        }
        Ok(None)
    }

    /// Expands what the first expansion and the rest of the text make together.
    fn reinterpret(&self, name: &[u8], first: Interpreted) -> Result<Interpreted> {
        let joined = [&first.name, &name[first.used..]].concat();
        match self.interpret(&joined)? {
            Some(second) if second.used >= first.name.len() => {
                Ok(Interpreted { used: second.used - first.name.len() + first.used, name: second.name })
            }
            _ => Ok(first),
        }
    }

    /// Upstream `interpret_nth_prior_checkout`.
    pub(super) fn earlier_checkout(&self, name: &[u8]) -> Result<Earlier> {
        let Some(rest) = name.strip_prefix(b"@{-") else { return Ok(Earlier::Other) };
        let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if digits == 0 || rest.get(digits) != Some(&b'}') {
            return Ok(Earlier::Other);
        }
        let count = std::str::from_utf8(&rest[..digits]).ok().and_then(|text| text.parse::<usize>().ok());
        let Some(skip) = count.unwrap_or(usize::MAX).checked_sub(1) else { return Ok(Earlier::Other) };
        let log = self.refs.reflog(b"HEAD")?.unwrap_or_default();
        let mut branches = log.entries.iter().rev().filter_map(|entry| {
            let moved = entry.message.strip_prefix(b"checkout: moving from ")?;
            let end = moved.windows(4).position(|window| window == b" to ")?;
            Some(&moved[..end])
        });
        Ok(match branches.nth(skip) {
            Some(branch) => Earlier::Found(Interpreted { used: digits + 4, name: branch.to_vec() }),
            None => Earlier::TooFew,
        })
    }

    fn substituted(&self, name: &[u8]) -> Result<Vec<u8>> {
        let found = self.interpret(name)?.filter(|found| found.used == name.len());
        Ok(found.map_or_else(|| name.to_vec(), |found| found.name))
    }

    /// Every ref that a short name can mean, by precedence: the name of the ref that holds the
    /// id, and the id. Upstream `repo_dwim_ref`.
    pub(super) fn refs_named(&self, short: &[u8]) -> Result<Vec<(Vec<u8>, Oid)>> {
        let notices = self.refs.notices();
        let mut found = Vec::new();
        for full in refs::candidates(&self.substituted(short)?) {
            match self.refs.resolve(&full)? {
                Resolution::Found { name, oid } => {
                    found.push((name, oid));
                    if !self.warns_about_refs()? {
                        break;
                    }
                }
                Resolution::Dangling | Resolution::TooDeep if full != b"HEAD" => {
                    notices.warning(message([&"ignoring dangling symref " as _, &full as _]));
                }
                Resolution::Broken if full.contains(&b'/') => {
                    notices.warning(message([&"ignoring broken ref " as _, &full as _]));
                }
                _ => {}
            }
        }
        Ok(found)
    }

    /// Every ref with a log that a short name can mean: the name of the log, and the current id.
    /// Upstream `repo_dwim_log`.
    pub(super) fn logs_named(&self, short: &[u8]) -> Result<Vec<(Vec<u8>, Oid)>> {
        let mut found = Vec::new();
        for full in refs::candidates(&self.substituted(short)?) {
            let Resolution::Found { name, oid } = self.refs.resolve(&full)? else { continue };
            if self.refs.reflog(&full)?.is_some() {
                found.push((full, oid));
            } else if name != full && self.refs.reflog(&name)?.is_some() {
                found.push((name, oid));
            } else {
                continue;
            }
            if !self.warns_about_refs()? {
                break;
            }
        }
        Ok(found)
    }

    /// The id that `full`, now at `current`, had by its log. `name` is what the user wrote before
    /// `@{entry}`. Upstream `read_ref_at` and its caller.
    pub(super) fn reflog_entry(
        &self,
        name: &[u8],
        full: &[u8],
        current: Oid,
        entry: &[u8],
        quiet: bool,
    ) -> Result<Option<Oid>> {
        let is_number = entry.iter().all(u8::is_ascii_digit);
        let number = std::str::from_utf8(entry).ok().and_then(|text| text.parse::<i64>().ok());
        let Some(number) = number.filter(|_| is_number) else {
            let text = "reading the date in ";
            return Err(Error::Unsupported(message([&text as _, &name as _, &"@{" as _, &entry as _, &"}" as _])));
        };
        let (position, time) = if number < FIRST_TIME { (Some(number), 0) } else { (None, number) };
        let log = self.refs.reflog(full)?.unwrap_or_default();
        let Some(oldest) = log.entries.first() else {
            if position == Some(0) {
                return Ok(Some(current));
            }
            return Err(Error::Fatal(message([&"log for " as _, &full as _, &" is empty" as _])));
        };
        if let Some(found) = self.entry_at(&log, full, current, position, time) {
            return Ok(Some(found));
        }
        let name = if name.is_empty() { full.strip_prefix(b"refs/heads/").unwrap_or(b"HEAD") } else { name };
        match position {
            None => {
                if !quiet {
                    let date = date::show_rfc2822(oldest.time, oldest.zone);
                    let text = format!("' only goes back to {date}");
                    self.refs.notices().warning(message([&"log for '" as _, &name as _, &text as _]));
                }
                Ok(Some(if oldest.old.is_null() { oldest.new } else { oldest.old }))
            }
            Some(position) if position == log.entries.len() as i64 && !oldest.old.is_null() => {
                Ok(Some(oldest.old))
            }
            Some(_) => {
                let text = format!("' only has {} entries", log.entries.len());
                Err(Error::Fatal(message([&"log for '" as _, &name as _, &text as _])))
            }
        }
    }

    fn entry_at(
        &self,
        log: &Reflog,
        full: &[u8],
        current: Oid,
        position: Option<i64>,
        time: i64,
    ) -> Option<Oid> {
        let warn = |what: &str, entry: &ReflogEntry| {
            let text = format!(" {what} {}", date::show_rfc2822(entry.time, entry.zone));
            self.refs.notices().warning(message([&"log for ref " as _, &full as _, &text as _]));
        };
        let mut newer: Option<&ReflogEntry> = None;
        for (at, entry) in log.entries.iter().rev().enumerate() {
            if entry.time > time && position != Some(at as i64) {
                newer = Some(entry);
                continue;
            }
            return Some(match newer.filter(|newer| !newer.old.is_null()) {
                Some(newer) => {
                    if newer.old != entry.new {
                        warn("has gap after", entry);
                    }
                    entry.new
                }
                None if entry.time == time => entry.new,
                None => {
                    if entry.new != current {
                        warn("unexpectedly ended on", entry);
                    }
                    current
                }
            });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_reflog_suffix_is_split_off() {
        let parts = |name| split(name).map(|split| (split.name, split.entry, split.is_earlier_checkout));
        assert_eq!(parts(b"main@{1}"), Some((&b"main"[..], Some(&b"1"[..]), false)));
        assert_eq!(parts(b"@{0}"), Some((&b""[..], Some(&b"0"[..]), false)));
        assert_eq!(parts(b"@{-1}@{0}"), Some((&b"@{-1}"[..], Some(&b"0"[..]), false)));
        assert_eq!(parts(b"@{-1}"), Some((&b"@{-1}"[..], None, true)));
        assert_eq!(parts(b"main@{-1}"), None);
        assert_eq!(parts(b"main@{U}"), Some((&b"main@{U}"[..], None, false)));
        assert_eq!(parts(b"a}"), Some((&b"a}"[..], None, false)));
        assert_eq!(parts(b"@{}"), Some((&b"@{}"[..], None, false)));
    }
}
