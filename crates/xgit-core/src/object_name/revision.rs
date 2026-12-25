use std::borrow::Cow;
use std::collections::HashSet;

use crate::advice::{Advice, Topic};
use crate::error::message;
use crate::object::ObjectKind;
use crate::odb::{Commit, Notice, Object, ReadError, ReadResult, Tag};
use crate::oid::Oid;
use crate::refs;
use crate::{Error, Result};

use super::branch::{Earlier, earlier_checkout};
use super::reflog;
use super::{Hint, Lookup, ObjectNames};

const OBJECT_NAME_WARNING: &str = "\
Git normally never creates a ref that ends with 40 hex characters
because it will be ignored when you just specify 40-hex. These refs
may be created by mistake. For example,

  git switch -c $br $(git rev-parse ...)

where \"$br\" is somehow empty and a 40-hex ref is created. Please
examine these refs and maybe delete them. Turn this message off by
running \"git config set advice.objectNameWarning false\"";

#[derive(Clone, Copy)]
pub(super) struct How {
    pub hint: Hint,
    /// Leave out warnings about ambiguity.
    pub quiet: bool,
    /// Accept ids in the repository's other hash.
    pub any_hash: bool,
}

/// What the braces of `^{...}` ask for.
enum Peel<'a> {
    Tags,
    Anything,
    To(ObjectKind),
    Search(&'a [u8]),
}

impl<'a> Peel<'a> {
    fn parse(text: &'a [u8]) -> Option<Self> {
        match text {
            b"" => Some(Self::Tags),
            b"object" => Some(Self::Anything),
            [b'/', pattern @ ..] => Some(Self::Search(pattern)),
            _ => ObjectKind::from_name(text).map(Self::To),
        }
    }
}

impl ObjectNames<'_> {
    /// A name without a path. Upstream `get_oid_1`.
    pub(super) fn revision(&self, name: &[u8], how: How) -> Result<Lookup> {
        let digits = name.iter().rev().take_while(|byte| byte.is_ascii_digit()).count();
        if let Some((mark @ (b'^' | b'~'), base)) = name[..name.len() - digits].split_last() {
            let count = match &name[name.len() - digits..] {
                b"" => Some(1),
                digits => std::str::from_utf8(digits).ok().and_then(|text| text.parse::<u32>().ok()),
            };
            let Some(count) = count.filter(|count| i32::try_from(*count).is_ok()) else {
                return Ok(Lookup::Missing);
            };
            return if *mark == b'^' { self.parent(base, count, how) } else { self.ancestor(base, count, how) };
        }
        if let Some(oid) = self.peeled(name, how)? {
            return Ok(Lookup::Found(oid));
        }
        if let Some(oid) = self.basic(name, how)? {
            return Ok(Lookup::Found(oid));
        }
        if let Some(short) = described_id(name) {
            let commit = How { hint: Hint::Commit, quiet: true, ..how };
            if let found @ Lookup::Found(_) = self.short_id(short, commit)? {
                return Ok(found);
            }
        }
        self.short_id(name, how)
    }

    /// `base^count`. The count 0 means the commit itself.
    fn parent(&self, base: &[u8], count: u32, how: How) -> Result<Lookup> {
        let (oid, commit) = match self.committish(base, how)? {
            Ok(found) => found,
            Err(failed) => return Ok(failed),
        };
        let Some(at) = (count as usize).checked_sub(1) else { return Ok(Lookup::Found(oid)) };
        Ok(self.parents(&oid, &commit)?.get(at).map_or(Lookup::Missing, |parent| Lookup::Found(*parent)))
    }

    /// `base~count`.
    fn ancestor(&self, base: &[u8], count: u32, how: How) -> Result<Lookup> {
        let (mut oid, mut commit) = match self.committish(base, how)? {
            Ok(found) => found,
            Err(failed) => return Ok(failed),
        };
        for step in 0..count {
            if step > 0 {
                let Some(next) = self.odb.commit(&oid)? else { return Ok(Lookup::Missing) };
                commit = next;
            }
            let Some(parent) = self.parents(&oid, &commit)?.first().copied() else { return Ok(Lookup::Missing) };
            oid = parent;
        }
        Ok(Lookup::Found(oid))
    }

    /// Resolves a name to a commit, through tags. Upstream `lookup_commit_reference`.
    fn committish(&self, name: &[u8], how: How) -> Result<std::result::Result<(Oid, Commit), Lookup>> {
        let oid = match self.revision(name, How { hint: Hint::Committish, quiet: false, ..how })? {
            Lookup::Found(oid) => oid,
            failed => return Ok(Err(failed)),
        };
        let Some(info) = unless_damaged(self.odb.info(&oid))? else { return Ok(Err(Lookup::Missing)) };
        let (mut peeled, mut kind) = (oid, info.kind);
        let mut seen = HashSet::new();
        while kind == ObjectKind::Tag {
            let tag = if self.is_new(&mut seen, &peeled) { self.parsed(&peeled, Some(kind))? } else { None };
            let Some(tag) = tag.map(|tag| Tag::parse(&peeled, &tag.data)).transpose()?.flatten() else {
                return Ok(Err(Lookup::Missing));
            };
            (peeled, kind) = (tag.target, tag.kind);
        }
        if kind != ObjectKind::Commit {
            self.refs.notices().error(format!("object {oid} is a {}, not a commit", kind.name()));
            return Ok(Err(Lookup::Missing));
        }
        Ok(self.odb.commit(&peeled)?.map(|commit| (peeled, commit)).ok_or(Lookup::Missing))
    }

    /// Replacements can make a chain of tags lead back to its start.
    fn is_new(&self, seen: &mut HashSet<Oid>, oid: &Oid) -> bool {
        let is_new = seen.insert(*oid);
        if !is_new {
            self.refs.notices().error(format!("object {oid} leads back to itself"));
        }
        is_new
    }

    /// Reads an object whose type a name depends on. `None` when it is missing, malformed, not
    /// what its id or its referrer says. Upstream `parse_object`.
    fn parsed(&self, oid: &Oid, expected: Option<ObjectKind>) -> Result<Option<Object>> {
        let Some(object) = self.odb.read(oid)? else { return Ok(None) };
        if !self.odb.is_intact(oid, &object)? {
            return Ok(None);
        }
        let problem = match (expected, object.kind) {
            (Some(expected), kind) if expected != kind => {
                Some(Error::fatal(format!("object {oid} is a {}, not a {}", expected.name(), kind.name())))
            }
            (_, ObjectKind::Tag) => match Tag::parse(oid, &object.data) {
                Ok(None) => return Ok(None),
                parsed => parsed.err(),
            },
            (_, ObjectKind::Commit) => Commit::parse(oid, &object.data).err(),
            (_, ObjectKind::Tree | ObjectKind::Blob) => None,
        };
        match problem {
            None => return Ok(Some(object)),
            Some(Error::Fatal(text)) => self.refs.notices().error(text),
            Some(error) => return Err(error),
        }
        Ok(None)
    }

    /// The first object that is no tag, or the first one of type `wanted`, on the way from `oid`
    /// through tags and from a commit to its tree. The object may have another type than `wanted`
    /// when the way ends there.
    pub(super) fn peel(&self, oid: &Oid, wanted: Option<ObjectKind>) -> Result<Option<(Oid, Object)>> {
        let (mut current, mut expected) = (*oid, None);
        let mut seen = HashSet::new();
        loop {
            if !self.is_new(&mut seen, &current) {
                return Ok(None);
            }
            let Some(object) = self.parsed(&current, expected)? else { return Ok(None) };
            if wanted == Some(object.kind) {
                return Ok(Some((current, object)));
            }
            (current, expected) = match object.kind {
                ObjectKind::Tag => {
                    let Some(tag) = Tag::parse(&current, &object.data)? else { return Ok(None) };
                    (tag.target, Some(tag.kind))
                }
                ObjectKind::Commit if wanted.is_some() => {
                    (Commit::parse(&current, &object.data)?.tree, Some(ObjectKind::Tree))
                }
                _ => return Ok(Some((current, object))),
            };
        }
    }

    /// The commit's parents, with shallow boundaries and `info/grafts` applied.
    pub(super) fn parents<'c>(&self, oid: &Oid, commit: &'c Commit) -> Result<Cow<'c, [Oid]>> {
        let context = super::grafts::Context {
            repository: self.repository,
            environment: self.environment,
            directory: self.directory,
            hash: self.odb.hash(),
            notices: self.refs.notices(),
        };
        self.grafts.parents(&context, oid, commit)
    }

    /// `base^{what}`. Upstream `peel_onion`.
    fn peeled(&self, name: &[u8], how: How) -> Result<Option<Oid>> {
        let Some(inner) = name.strip_suffix(b"}") else { return Ok(None) };
        let Some(start) = inner.windows(2).rposition(|pair| pair == b"^{") else { return Ok(None) };
        let base = &name[..start];
        let Some(peel) = Peel::parse(&inner[start + 2..]) else { return Ok(None) };
        let hint = match peel {
            Peel::To(ObjectKind::Commit) | Peel::Search(_) => Hint::Committish,
            Peel::To(ObjectKind::Tree) => Hint::Treeish,
            _ => Hint::Any,
        };
        let Lookup::Found(oid) = self.revision(base, How { hint, ..how })? else { return Ok(None) };
        match peel {
            Peel::Anything => Ok(self.parsed(&oid, None)?.map(|_| oid)),
            Peel::To(kind) => self.peel_to(name, oid, kind),
            Peel::Tags => {
                if self.parsed(&oid, None)?.is_none() {
                    return Ok(None);
                }
                let found = self.peel(&oid, None)?;
                if found.is_none() {
                    let text = "missing object referenced by '";
                    self.refs.notices().error(message([&text as _, &base as _, &"'" as _]));
                }
                Ok(found.map(|(oid, _)| oid))
            }
            Peel::Search(pattern) => {
                let Some(start) = self.peel_to(name, oid, ObjectKind::Commit)? else { return Ok(None) };
                if pattern.is_empty() {
                    return Ok(Some(start));
                }
                self.search(pattern, vec![start])
            }
        }
    }

    /// Upstream `repo_peel_to_type`.
    fn peel_to(&self, name: &[u8], oid: Oid, wanted: ObjectKind) -> Result<Option<Oid>> {
        let Some((found, object)) = self.peel(&oid, Some(wanted))? else { return Ok(None) };
        if object.kind == wanted {
            return Ok(Some(found));
        }
        let text = format!(
            ": expected {} type, but the object dereferences to {} type",
            wanted.name(),
            object.kind.name()
        );
        self.refs.notices().error(message([&name as _, &text as _]));
        Ok(None)
    }

    /// A full id, a ref, or a reflog entry. Upstream `get_oid_basic`.
    fn basic(&self, name: &[u8], how: How) -> Result<Option<Oid>> {
        let ambiguous = || message([&"refname '" as _, &name as _, &"' is ambiguous." as _]);
        if let Some(oid) = Oid::from_hex(self.odb.hash(), name) {
            if self.warns_about_ids && self.warns_about_refs()? && !self.refs_named(name, false)?.is_empty() {
                let notices = self.refs.notices();
                notices.warning(ambiguous());
                let advice = Advice::load(self.environment, &self.repository.config)?;
                if advice.is_enabled(Topic::ObjectNameWarning) {
                    notices.push(Notice::Plain(OBJECT_NAME_WARNING.into()));
                }
            }
            return Ok(Some(oid));
        }
        let Some(split) = reflog::split(name) else { return Ok(None) };
        if !split.name.is_empty() && is_ambiguous_path(split.name) {
            return Ok(None);
        }
        if split.is_earlier_checkout
            && let Earlier::Found(found) = earlier_checkout(self.refs, split.name)?
            && let Some(oid) = Oid::from_hex(self.odb.hash(), &found.name)
        {
            return Ok(Some(oid));
        }
        let found = match split.entry {
            Some(_) if split.name.is_empty() => self.refs_named(b"HEAD", how.quiet)?,
            Some(_) => self.logs_named(split.name, how.quiet)?,
            None => self.refs_named(split.name, how.quiet)?,
        };
        let Some((full, oid)) = found.first() else { return Ok(None) };
        if self.warns_about_refs()? && !how.quiet {
            let quiet = How { hint: Hint::Any, quiet: true, any_hash: false };
            if found.len() > 1 || matches!(self.short_id(split.name, quiet)?, Lookup::Found(_)) {
                let text = message([&"refname '" as _, &split.name as _, &"' is ambiguous." as _]);
                self.refs.notices().warning(text);
            }
        }
        match split.entry {
            Some(entry) => self.reflog_entry(split.name, full, *oid, entry, how.quiet),
            None => Ok(Some(*oid)),
        }
    }

    pub(super) fn warns_about_refs(&self) -> Result<bool> {
        Ok(self.repository.config.flag("core.warnambiguousrefs")?.unwrap_or(true))
    }
}

/// Takes an object with no readable copy, which has been reported, for a missing one.
pub(super) fn unless_damaged<T>(read: ReadResult<Option<T>>) -> Result<Option<T>> {
    match read {
        Err(ReadError::Corrupt(_)) => Ok(None),
        read => Ok(read?),
    }
}

/// Whether a path has an empty component or one made of dots.
fn is_ambiguous_path(path: &[u8]) -> bool {
    path.split(|&byte| byte == b'/').any(|part| part.iter().all(|&byte| byte == b'.'))
}

/// The id in `git describe` output, `<name>-<count>-g<id>`.
fn described_id(name: &[u8]) -> Option<&[u8]> {
    let digits = name.iter().rev().take_while(|byte| byte.is_ascii_hexdigit()).count();
    let (rest, id) = name.split_at(name.len() - digits);
    let rest = rest.strip_suffix(b"-g")?;
    let count = rest.iter().rev().take_while(|byte| byte.is_ascii_hexdigit()).count();
    let base = rest[..rest.len() - count].strip_suffix(b"-")?;
    (count > 0 && refs::is_valid(base)).then_some(id)
}


impl ObjectNames<'_> {
    /// The commit at the end of a tag chain, when the chain leads to one.
    pub fn peel_to_commit(&self, oid: &Oid) -> Result<Option<Oid>> {
        Ok(match self.peel(oid, Some(ObjectKind::Commit))? {
            Some((found, object)) if object.kind == ObjectKind::Commit => Some(found),
            _ => None,
        })
    }

    /// The parents of a commit, after shallow boundaries and grafts.
    pub fn commit_parents(&self, oid: &Oid) -> Result<Option<Vec<Oid>>> {
        let Some(commit) = self.odb.commit(oid)? else { return Ok(None) };
        Ok(Some(self.parents(oid, &commit)?.into_owned()))
    }

    /// The best common ancestors of two commits, with grafts and shallow boundaries applied.
    pub fn merge_bases(&self, one: &Oid, two: &Oid) -> Result<Vec<Oid>> {
        let mut ancestors = HashSet::new();
        let mut stack = vec![*one];
        while let Some(oid) = stack.pop() {
            if !ancestors.insert(oid) {
                continue;
            }
            if let Some(parents) = self.commit_parents(&oid)? {
                stack.extend(parents);
            }
        }
        let mut seen = HashSet::new();
        let mut queue = std::collections::BinaryHeap::new();
        let mut order = 0_u64;
        let mut push = |oid: Oid, queue: &mut std::collections::BinaryHeap<(i64, std::cmp::Reverse<u64>, Oid)>| -> Result<()> {
            let date = self.odb.commit(&oid)?.map_or(0, |commit| commit.date);
            queue.push((date, std::cmp::Reverse(order), oid));
            order += 1;
            Ok(())
        };
        push(*two, &mut queue)?;
        let mut candidates: Vec<Oid> = Vec::new();
        while let Some((_, _, oid)) = queue.pop() {
            if !seen.insert(oid) {
                continue;
            }
            if ancestors.contains(&oid) {
                if !candidates.contains(&oid) {
                    candidates.push(oid);
                }
                continue;
            }
            if let Some(parents) = self.commit_parents(&oid)? {
                for parent in parents {
                    if !seen.contains(&parent) {
                        push(parent, &mut queue)?;
                    }
                }
            }
        }
        let mut best = candidates.clone();
        for &candidate in &candidates {
            for &other in &candidates {
                if candidate != other && self.is_ancestor(&candidate, &other)? {
                    best.retain(|&item| item != candidate);
                    break;
                }
            }
        }
        Ok(best)
    }

    fn is_ancestor(&self, ancestor: &Oid, descendant: &Oid) -> Result<bool> {
        let mut seen = HashSet::new();
        let mut stack = vec![*descendant];
        while let Some(oid) = stack.pop() {
            if oid == *ancestor {
                return Ok(true);
            }
            if !seen.insert(oid) {
                continue;
            }
            if let Some(parents) = self.commit_parents(&oid)? {
                stack.extend(parents);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_output_needs_a_ref_name_a_count_and_an_id() {
        assert_eq!(described_id(b"v1.7.4.2-679-g3bee7fb"), Some(&b"3bee7fb"[..]));
        for bad in [&b"name:path/to/i-gaffed"[..], b"v1-g3bee7fb", b"v1--g3bee7fb", b"-1-g3bee", b"3bee7fb"] {
            assert_eq!(described_id(bad), None, "{}", bad.escape_ascii());
        }
    }

    #[test]
    fn paths_with_empty_or_dotted_parts_are_no_refs() {
        for bad in [&b"/a"[..], b"a/", b"a//b", b"..", b"a/./b"] {
            assert!(is_ambiguous_path(bad));
        }
        assert!(!is_ambiguous_path(b"a/.b/c."));
    }
}
