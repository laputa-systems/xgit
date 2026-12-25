use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

use crate::error::message;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::refs::Resolution;
use crate::{Error, Result};

use super::{Lookup, ObjectNames};

/// The pattern of `:/<text>` and `^{/<text>}`. Only text without regular expression syntax is
/// supported, apart from a `^` at the start; the rest needs the `regex` module.
#[derive(Debug, PartialEq, Eq)]
struct Pattern<'a> {
    text: &'a [u8],
    at_start: bool,
    negated: bool,
}

impl<'a> Pattern<'a> {
    /// `None` for the forms after `!` that upstream reserves.
    fn parse(pattern: &'a [u8]) -> Result<Option<Self>> {
        let (negated, text) = match pattern {
            [b'!', b'-', text @ ..] => (true, text),
            [b'!', b'!', ..] => (false, &pattern[1..]),
            [b'!', ..] => return Ok(None),
            _ => (false, pattern),
        };
        let (at_start, text) = match text.strip_prefix(b"^") {
            Some(text) => (true, text),
            None => (false, text),
        };
        if text.iter().any(|byte| b"\\.[()*+?{|^$".contains(byte)) {
            let what = "searching commit messages with a regular expression: ";
            return Err(Error::Unsupported(message([&what as _, &pattern as _])));
        }
        Ok(Some(Self { text, at_start, negated }))
    }

    /// Whether a commit object's content matches: its message, up to a NUL byte.
    fn matches(&self, commit: &[u8]) -> bool {
        let commit = commit.split(|&byte| byte == 0).next().unwrap_or_default();
        let body = commit.windows(2).position(|pair| pair == b"\n\n").map(|end| &commit[end + 2..]);
        let found = body.is_some_and(|body| {
            if self.at_start || self.text.is_empty() {
                return body.starts_with(self.text);
            }
            body.windows(self.text.len()).any(|window| window == self.text)
        });
        found != self.negated
    }
}

impl ObjectNames<'_> {
    /// The newest commit whose message matches, among all that any ref or `HEAD` reaches. Of
    /// commits with the same date, upstream takes the one from `HEAD` or the last ref first.
    pub(super) fn search_all(&self, pattern: &[u8]) -> Result<Lookup> {
        let mut tips: Vec<Oid> = self.refs.list(b"refs/")?.into_iter().map(|reference| reference.oid).collect();
        if let Resolution::Found { oid, .. } = self.refs.resolve(b"HEAD")? {
            tips.push(oid);
        }
        let mut commits = Vec::new();
        for tip in tips {
            let peeled = self.peel(&tip, None)?;
            commits.extend(peeled.filter(|(_, object)| object.kind == ObjectKind::Commit).map(|(oid, _)| oid));
        }
        commits.reverse();
        let mut seen = HashSet::new();
        commits.retain(|oid| seen.insert(*oid));
        Ok(self.search(pattern, commits)?.map_or(Lookup::Missing, Lookup::Found))
    }

    /// The first match on a walk from `tips` by commit date, newest first. Upstream
    /// `get_oid_oneline`.
    pub(super) fn search(&self, pattern: &[u8], tips: Vec<Oid>) -> Result<Option<Oid>> {
        let Some(pattern) = Pattern::parse(pattern)? else { return Ok(None) };
        let mut seen: HashSet<Oid> = tips.iter().copied().collect();
        let mut queue = BinaryHeap::new();
        let mut order = 0_u64;
        let mut push = |oid: Oid, queue: &mut BinaryHeap<_>| -> Result<()> {
            if let Some(commit) = self.odb.commit(&oid)? {
                queue.push((commit.date, Reverse(order), oid));
                order += 1;
            }
            Ok(())
        };
        for tip in tips {
            push(tip, &mut queue)?;
        }
        while let Some((_, _, oid)) = queue.pop() {
            let Some(object) = self.odb.read_verified(&oid)? else { continue };
            if pattern.matches(&object.data) {
                return Ok(Some(oid));
            }
            let Some(commit) = self.odb.commit(&oid)? else { continue };
            for parent in self.parents(&commit)? {
                if seen.insert(*parent) {
                    push(*parent, &mut queue)?;
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_matches_anywhere_and_anything_else_is_refused() {
        let commit = b"tree x\nauthor testing: y\n\ntitle a}b\n\nbody\0hidden";
        let matches = |pattern: &[u8]| Pattern::parse(pattern).unwrap().unwrap().matches(commit);
        assert!(matches(b"body") && matches(b"a}b") && matches(b"^title") && matches(b"") && matches(b"!-none"));
        assert!(!matches(b"testing:") && !matches(b"^body") && !matches(b"hidden") && !matches(b"!-title"));
        assert!(!matches(b"!!title"));
        assert_eq!(Pattern::parse(b"!x"), Ok(None));
        for pattern in [&b"a.b"[..], b"a*", b"a|b", b"end$", b"\\n", b"x{2}"] {
            assert!(matches!(Pattern::parse(pattern), Err(Error::Unsupported(_))));
        }
    }
}
