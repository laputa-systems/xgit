//! Who names which commit: the refs of a repository, peeled and ranked. Behavior follows
//! upstream `get_name`, `replace_name` and `add_to_known_names` in `builtin/describe.c`.

use std::collections::HashMap;

use crate::error::message;
use crate::object::ObjectKind;
use crate::odb::{Odb, Tag};
use crate::oid::Oid;
use crate::refs::{Peeled, Reference, Refs};
use crate::repository::Repository;
use crate::wildmatch;
use crate::{Error, Result};

use super::{Describe, Options};

/// An annotated tag as the command needs it.
#[derive(Clone, Debug)]
pub(crate) struct TagData {
    pub target: Oid,
    pub name: Vec<u8>,
    pub date: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct CommitName {
    pub peeled: Oid,
    /// The object the ref itself holds.
    pub oid: Oid,
    /// 2 for an annotated tag, 1 for a lightweight tag, 0 for any other ref.
    pub prio: u8,
    pub path: Vec<u8>,
    pub tag: Option<TagData>,
    pub name_checked: bool,
    pub misnamed: bool,
}

#[derive(Debug)]
pub(crate) struct Names {
    entries: Vec<CommitName>,
    by_peeled: HashMap<Oid, usize>,
}

impl Names {
    fn empty() -> Self {
        Self { entries: Vec::new(), by_peeled: HashMap::new() }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, CommitName> {
        self.entries.iter()
    }

    pub fn get(&self, index: usize) -> Option<&CommitName> {
        self.entries.get(index)
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut CommitName> {
        self.entries.get_mut(index)
    }

    pub fn find(&self, peeled: &Oid) -> Option<usize> {
        self.by_peeled.get(peeled).copied()
    }
}

pub(crate) fn load_tag(odb: &Odb, oid: &Oid) -> Option<TagData> {
    let object = match odb.read(oid) {
        Ok(Some(object)) => object,
        Ok(None) => return None,
        Err(crate::odb::ReadError::Failed(error)) => {
            odb.notices().report(error);
            return None;
        }
        Err(crate::odb::ReadError::Corrupt(_)) => return None,
    };
    if object.kind != ObjectKind::Tag {
        return None;
    }
    match Tag::parse(oid, &object.data) {
        Ok(Some(tag)) => Some(TagData { target: tag.target, name: tag.name, date: tag.date }),
        Ok(None) => None,
        Err(error) => {
            odb.notices().report(error);
            None
        }
    }
}

/// Upstream `replace_name`: whether the new ref replaces the old one, and the tag the new
/// entry starts with.
fn replace_name(entry: &mut CommitName, prio: u8, oid: &Oid, odb: &Odb) -> (bool, Option<TagData>) {
    if entry.prio < prio {
        return (true, None);
    }
    if entry.prio == 2 && prio == 2 {
        if entry.tag.is_none() {
            match load_tag(odb, &entry.oid) {
                Some(tag) => entry.tag = Some(tag),
                None => return (true, None),
            }
        }
        let new_tag = match load_tag(odb, oid) {
            Some(tag) => tag,
            None => return (false, None),
        };
        let old_date = match &entry.tag {
            Some(tag) => tag.date,
            None => return (true, Some(new_tag)),
        };
        if old_date < new_tag.date {
            return (true, Some(new_tag));
        }
    }
    (false, None)
}

fn add_to_known_names(
    names: &mut Names,
    path: &[u8],
    peeled: &Oid,
    prio: u8,
    oid: &Oid,
    odb: &Odb,
) {
    if let Some(index) = names.find(peeled) {
        let entry = match names.get_mut(index) {
            Some(entry) => entry,
            None => return,
        };
        let (replace, tag) = replace_name(entry, prio, oid, odb);
        if replace {
            entry.tag = tag;
            entry.prio = prio;
            entry.name_checked = false;
            entry.misnamed = false;
            entry.oid = *oid;
            entry.path = path.to_vec();
        }
        return;
    }
    let index = names.entries.len();
    names.entries.push(CommitName {
        peeled: *peeled,
        oid: *oid,
        prio,
        path: path.to_vec(),
        tag: None,
        name_checked: false,
        misnamed: false,
    });
    names.by_peeled.insert(*peeled, index);
}

fn path_matches(patterns: &[Vec<u8>], text: &[u8]) -> bool {
    patterns.iter().any(|pattern| wildmatch::matches(pattern, text, wildmatch::Flags::default()))
}

pub(crate) fn collect(
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    options: &Options,
) -> Result<Names> {
    let prefix: &[u8] = if options.all { b"refs/" } else { b"refs/tags/" };
    let listed = refs.list_all(prefix)?;
    let mut names = Names::empty();
    for item in listed {
        let reference = match item {
            Ok(reference) => reference,
            Err(unresolved) => Reference {
                name: unresolved.name,
                oid: Oid::null(repository.format.hash),
                is_symbolic: false,
                peeled: Peeled::Unknown,
            },
        };
        let name = reference.name.as_slice();
        let mut is_tag = false;
        let mut matched: Option<&[u8]> = None;
        if let Some(rest) = name.strip_prefix(b"refs/tags/") {
            is_tag = true;
            matched = Some(rest);
        } else if options.all {
            if !options.patterns.is_empty() || !options.exclude_patterns.is_empty() {
                if let Some(rest) = name.strip_prefix(b"refs/heads/") {
                    matched = Some(rest);
                } else if let Some(rest) = name.strip_prefix(b"refs/remotes/") {
                    matched = Some(rest);
                } else {
                    continue;
                }
            }
        } else {
            continue;
        }
        if !options.exclude_patterns.is_empty()
            && let Some(text) = matched
            && path_matches(&options.exclude_patterns, text)
        {
            continue;
        }
        if !options.patterns.is_empty() {
            match matched {
                Some(text) if path_matches(&options.patterns, text) => {}
                _ => continue,
            }
        }
        let peeled = match refs.peel(&reference, odb) {
            Ok(peeled) => peeled,
            Err(Error::Fatal(_)) => None,
            Err(error) => return Err(error),
        };
        let (peeled, is_annotated) = match peeled {
            Some(peeled) => (peeled, peeled != reference.oid),
            None => (reference.oid, false),
        };
        let prio = if is_annotated {
            2
        } else if is_tag {
            1
        } else {
            0
        };
        let path = if options.all { &name[5..] } else { &name[10..] };
        add_to_known_names(&mut names, path, &peeled, prio, &reference.oid, odb);
    }
    Ok(names)
}

impl Describe<'_> {
    pub(crate) fn names_len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn name_entry(&self, index: usize) -> Option<&CommitName> {
        self.entries.get(index)
    }

    pub(crate) fn find_commit_name(&self, peeled: &Oid) -> Option<usize> {
        self.entries.find(peeled)
    }

    pub(crate) fn append_name(&mut self, index: usize, dst: &mut Vec<u8>) -> Result<()> {
        let (prio, oid, path) = match self.entries.get(index) {
            Some(entry) => (entry.prio, entry.oid, entry.path.clone()),
            None => return Ok(()),
        };
        if prio == 2 && self.entries.get(index).is_some_and(|entry| entry.tag.is_none()) {
            let loaded = load_tag(self.odb, &oid);
            let Some(tag) = loaded else {
                return Err(Error::Fatal(message([
                    &"annotated tag " as _,
                    &path as _,
                    &" not available" as _,
                ])));
            };
            if let Some(entry) = self.entries.get_mut(index) {
                entry.tag = Some(tag);
            }
        }
        let checked = self.entries.get(index).is_some_and(|entry| entry.tag.is_some() && !entry.name_checked);
        if checked {
            let (tag_name, known) = match self.entries.get(index) {
                Some(entry) => {
                    let tag_name = entry.tag.as_ref().map(|tag| tag.name.clone()).unwrap_or_default();
                    let known = if self.options.all {
                        entry.path.get(5..).unwrap_or_default().to_vec()
                    } else {
                        entry.path.clone()
                    };
                    (tag_name, known)
                }
                None => return Ok(()),
            };
            if tag_name != known {
                self.notice_warning(message([
                    &"tag '" as _,
                    &path as _,
                    &"' is externally known as '" as _,
                    &tag_name as _,
                    &"'" as _,
                ]));
                if let Some(entry) = self.entries.get_mut(index) {
                    entry.misnamed = true;
                }
            }
            if let Some(entry) = self.entries.get_mut(index) {
                entry.name_checked = true;
            }
        }
        let (has_tag, tag_name) = match self.entries.get(index) {
            Some(entry) => match &entry.tag {
                Some(tag) => (true, Some(tag.name.clone())),
                None => (false, None),
            },
            None => (false, None),
        };
        if let Some(tag_name) = tag_name.filter(|_| has_tag) {
            if self.options.all {
                dst.extend_from_slice(b"tags/");
            }
            dst.extend_from_slice(&tag_name);
        } else {
            dst.extend_from_slice(&path);
        }
        Ok(())
    }

    pub(crate) fn append_suffix(&self, depth: i64, oid: &Oid, dst: &mut Vec<u8>) -> Result<()> {
        dst.extend_from_slice(format!("-{depth}-g").as_bytes());
        let abbreviated = self.abbreviate(oid)?;
        dst.extend_from_slice(&abbreviated);
        Ok(())
    }

    pub(crate) fn abbreviate(&self, oid: &Oid) -> Result<Vec<u8>> {
        match self.options.abbrev {
            value if value < 0 => self.names.abbreviate(oid, None),
            0 => Ok(oid.to_string().into_bytes()),
            value => {
                let least = usize::try_from(value).unwrap_or(usize::MAX);
                self.names.abbreviate(oid, Some(least))
            }
        }
    }
}
