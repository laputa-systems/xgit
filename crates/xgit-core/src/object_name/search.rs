use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

use crate::environment::Environment;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::refs::Resolution;
use crate::regex::{CompileError, Flags, Regex, Syntax, uses_utf8};
use crate::Result;

use super::{Lookup, ObjectNames};

struct Pattern {
    /// `None` for an empty expression, which matches every message.
    regex: Option<Regex>,
    negative: bool,
}

impl Pattern {
    fn parse(pattern: &[u8], environment: &Environment) -> Result<Option<Self>> {
        let (negative, text) = match pattern {
            [b'!', b'-', text @ ..] => (true, text),
            [b'!', b'!', ..] => (false, &pattern[1..]),
            [b'!', ..] => return Ok(None),
            _ => (false, pattern),
        };
        if text.is_empty() {
            return Ok(Some(Self { regex: None, negative }));
        }
        let flags = Flags { utf8: uses_utf8(environment), ..Flags::default() };
        match Regex::compile(text, Syntax::Extended, flags) {
            Ok(regex) => Ok(Some(Self { regex: Some(regex), negative })),
            Err(CompileError::Invalid(_)) => Ok(None),
            Err(error) => {
                let failure = error.into_failure("", pattern, 1);
                Err(failure)
            }
        }
    }

    fn matches(&self, commit: &[u8]) -> Result<bool> {
        let body = commit.windows(2).position(|pair| pair == b"\n\n").map(|end| &commit[end + 2..]);
        let body = body.map(|body| body.split(|&byte| byte == 0).next().unwrap_or(body));
        let matched = match (&self.regex, body) {
            (None, _) => true,
            (Some(regex), Some(body)) => regex.is_match(body)?,
            (Some(_), None) => false,
        };
        Ok(matched != self.negative)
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
        let Some(pattern) = Pattern::parse(pattern, self.environment)? else { return Ok(None) };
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
            if pattern.matches(&object.data)? {
                return Ok(Some(oid));
            }
            let Some(commit) = self.odb.commit(&oid)? else { continue };
            let parents = self.parents(&oid, &commit)?.into_owned();
            for parent in parents {
                if seen.insert(parent) {
                    push(parent, &mut queue)?;
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::Environment;

    #[test]
    fn patterns_follow_upstream_negation_and_extended_regex() {
        let environment = Environment::default();
        let matches = |pattern: &[u8]| {
            let pattern = Pattern::parse(pattern, &environment).unwrap().unwrap();
            pattern.matches(b"tree x\nauthor a\n\ntitle a}b\n\nbody\0hidden").unwrap()
        };
        assert!(matches(b"body") && matches(b"a}b") && matches(b"^title") && matches(b"") && matches(b"!-none"));
        assert!(matches(b"a.b") && matches(b"title|none"));
        assert!(!matches(b"^body") && !matches(b"hidden") && !matches(b"!-title"));
        assert!(!matches(b"!!title"));
        assert!(Pattern::parse(b"!x", &environment).unwrap().is_none());
        assert!(Pattern::parse(b"[", &environment).unwrap().is_none());
    }
}
