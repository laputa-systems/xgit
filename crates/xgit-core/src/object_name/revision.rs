use std::fs;
use std::io::ErrorKind;

use crate::error::message;
use crate::object::ObjectKind;
use crate::odb::{Commit, Notice, Tag};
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
        Ok(self.parents(&commit)?.get(at).map_or(Lookup::Missing, |parent| Lookup::Found(*parent)))
    }

    /// `base~count`.
    fn ancestor(&self, base: &[u8], count: u32, how: How) -> Result<Lookup> {
        let (mut oid, mut commit) = match self.committish(base, how)? {
            Ok(found) => found,
            Err(failed) => return Ok(failed),
        };
        for step in 0..count {
            if step > 0 {
                let Some(next) = self.commit(&oid)? else { return Ok(Lookup::Missing) };
                commit = next;
            }
            let Some(parent) = self.parents(&commit)?.first() else { return Ok(Lookup::Missing) };
            oid = *parent;
        }
        Ok(Lookup::Found(oid))
    }

    fn committish(&self, name: &[u8], how: How) -> Result<std::result::Result<(Oid, Commit), Lookup>> {
        let oid = match self.revision(name, How { hint: Hint::Committish, quiet: false, ..how })? {
            Lookup::Found(oid) => oid,
            failed => return Ok(Err(failed)),
        };
        let Some((peeled, object)) = self.odb.peel_tags(&oid)? else { return Ok(Err(Lookup::Missing)) };
        if object.kind != ObjectKind::Commit {
            let text = format!("object {oid} is a {}, not a commit", object.kind.name());
            self.refs.notices().error(text);
            return Ok(Err(Lookup::Missing));
        }
        Ok(Ok((peeled, Commit::parse(&peeled, &object.data)?)))
    }

    /// Reads a commit, with a notice when it is missing.
    pub(super) fn commit(&self, oid: &Oid) -> Result<Option<Commit>> {
        let commit = self.odb.commit(oid)?;
        if commit.is_none() {
            self.refs.notices().error(format!("Could not read {oid}"));
        }
        Ok(commit)
    }

    /// The commit's parents. Refuses a repository whose history is cut or rewritten by shallow
    /// boundaries or grafts.
    pub(super) fn parents<'c>(&self, commit: &'c Commit) -> Result<&'c [Oid]> {
        for name in ["GIT_SHALLOW_FILE", "GIT_GRAFT_FILE"] {
            if self.environment.get(name).is_some_and(|value| !value.is_empty()) {
                return Err(Error::unsupported(format!("commit parents with {name}")));
            }
        }
        for name in ["shallow", "info/grafts"] {
            let path = self.repository.common_dir.join(name);
            match fs::metadata(&path) {
                Ok(metadata) if metadata.len() > 0 => {
                    return Err(Error::unsupported(format!("commit parents in a repository with {name}")));
                }
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(e) => return Err(Error::io("cannot stat", &path, &e)),
            }
        }
        Ok(&commit.parents)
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
            Peel::Anything => Ok(self.odb.read_verified(&oid)?.map(|_| oid)),
            Peel::To(kind) => self.peel_to(name, oid, kind),
            Peel::Tags => {
                let found = self.odb.peel_tags(&oid)?;
                if found.is_none() && self.odb.exists(&oid)? {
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
        let mut current = oid;
        loop {
            let Some(object) = self.odb.read_verified(&current)? else { return Ok(None) };
            current = match object.kind {
                kind if kind == wanted => return Ok(Some(current)),
                ObjectKind::Tag => Tag::parse(&current, &object.data)?.target,
                ObjectKind::Commit => Commit::parse(&current, &object.data)?.tree,
                ObjectKind::Tree | ObjectKind::Blob => {
                    let text = format!(
                        ": expected {} type, but the object dereferences to {} type",
                        wanted.name(),
                        object.kind.name()
                    );
                    self.refs.notices().error(message([&name as _, &text as _]));
                    return Ok(None);
                }
            };
        }
    }

    /// A full id, a ref, or a reflog entry. Upstream `get_oid_basic`.
    fn basic(&self, name: &[u8], how: How) -> Result<Option<Oid>> {
        let ambiguous = || message([&"refname '" as _, &name as _, &"' is ambiguous." as _]);
        if let Some(oid) = Oid::from_hex(self.odb.hash(), name) {
            if self.warns_about_ids && self.warns_about_refs()? && !self.refs_named(name)?.is_empty() {
                let notices = self.refs.notices();
                notices.warning(ambiguous());
                let advises = self.repository.config.flag("advice.objectnamewarning")?.unwrap_or(true);
                if advises && self.environment.flag("GIT_ADVICE", true)? {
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
            Some(_) if split.name.is_empty() => self.refs_named(b"HEAD")?,
            Some(_) => self.logs_named(split.name)?,
            None => self.refs_named(split.name)?,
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
