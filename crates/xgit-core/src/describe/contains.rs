//! `git describe --contains`: naming commits relative to the refs that contain them.
//!
//! Upstream delegates this to `builtin/name-rev.c`; the subset name-rev needs here lives in
//! this module so the describe contract holds without another command.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::object::ObjectKind;
use crate::object_name::{Answer, ObjectNames, Options as NameOptions};
use crate::odb::{Odb, Tag};
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::wildmatch;
use crate::{Error, Result};

use super::commit::CommitStore;

const MERGE_TRAVERSAL_WEIGHT: i64 = 65535;
const CUTOFF_DATE_SLOP: i64 = 86400;

#[derive(Debug)]
pub struct ContainsOptions<'a> {
    pub all: bool,
    pub always: bool,
    pub patterns: &'a [Vec<u8>],
    pub exclude_patterns: &'a [Vec<u8>],
}

struct TipEntry {
    refname: Vec<u8>,
    commit: Oid,
    taggerdate: i64,
    from_tag: bool,
    deref: bool,
}

#[derive(Clone)]
struct RevName {
    tip_name: Vec<u8>,
    taggerdate: i64,
    generation: i64,
    distance: i64,
    from_tag: bool,
}

fn write_out(out: &mut dyn Write, data: &[u8]) -> Result<()> {
    out.write_all(data).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            return Error::ClosedOutput;
        }
        Error::fatal(format!("write failure on standard output: {}", errno_text(&error)))
    })
}

fn subpath_matches(path: &[u8], filter: &[u8]) -> Option<usize> {
    let mut start = 0usize;
    loop {
        if wildmatch::matches(filter, &path[start..], wildmatch::Flags::default()) {
            return Some(start);
        }
        let slash = path[start..].iter().position(|&byte| byte == b'/')?;
        start += slash + 1;
    }
}

fn effective_distance(name: &RevName) -> i64 {
    name.distance + if name.generation > 0 { MERGE_TRAVERSAL_WEIGHT } else { 0 }
}

fn is_better_name(existing: &RevName, taggerdate: i64, generation: i64, distance: i64, from_tag: bool) -> bool {
    let name_distance = effective_distance(existing);
    let new_distance = distance + if generation > 0 { MERGE_TRAVERSAL_WEIGHT } else { 0 };
    if from_tag && existing.from_tag {
        return name_distance > new_distance;
    }
    if existing.from_tag != from_tag {
        return from_tag;
    }
    if name_distance != new_distance {
        return name_distance > new_distance;
    }
    if existing.taggerdate != taggerdate {
        return existing.taggerdate > taggerdate;
    }
    false
}

fn create_or_update(
    names: &mut HashMap<Oid, RevName>,
    commit: Oid,
    taggerdate: i64,
    generation: i64,
    distance: i64,
    from_tag: bool,
) -> bool {
    if let Some(existing) = names.get(&commit)
        && !is_better_name(existing, taggerdate, generation, distance, from_tag)
    {
        return false;
    }
    names.insert(
        commit,
        RevName { tip_name: Vec::new(), taggerdate, generation, distance, from_tag },
    );
    true
}

fn get_parent_name(name: &RevName, parent_number: usize) -> Vec<u8> {
    let mut out = match name.tip_name.strip_suffix(b"^0") {
        Some(stripped) => stripped.to_vec(),
        None => name.tip_name.clone(),
    };
    if name.generation > 0 {
        out.extend_from_slice(format!("~{}", name.generation).as_bytes());
    }
    out.extend_from_slice(format!("^{parent_number}").as_bytes());
    out
}

fn parse_tag(odb: &Odb, oid: &Oid) -> Option<Tag> {
    let object = match odb.read(oid) {
        Ok(Some(object)) => object,
        _ => return None,
    };
    if object.kind != ObjectKind::Tag {
        return None;
    }
    match Tag::parse(oid, &object.data) {
        Ok(Some(tag)) => Some(tag),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn name_rev(
    store: &mut CommitStore<'_>,
    names: &mut HashMap<Oid, RevName>,
    start: Oid,
    tip_name: &[u8],
    taggerdate: i64,
    from_tag: bool,
    deref: bool,
    cutoff: i64,
) -> Result<()> {
    let start_date = store.date(start)?;
    if start_date < cutoff {
        return Ok(());
    }
    if !create_or_update(names, start, taggerdate, 0, 0, from_tag) {
        return Ok(());
    }
    let mut start_tip = tip_name.to_vec();
    if deref {
        start_tip.extend_from_slice(b"^0");
    }
    if let Some(name) = names.get_mut(&start) {
        name.tip_name = start_tip;
    }

    let mut stack = vec![start];
    while let Some(commit) = stack.pop() {
        let name = match names.get(&commit) {
            Some(name) => name.clone(),
            None => continue,
        };
        let parents = match store.commit(&commit)? {
            Some(commit) => commit.parents.clone(),
            None => Vec::new(),
        };
        let mut updated = Vec::new();
        for (at, parent) in parents.into_iter().enumerate() {
            let parent_number = at + 1;
            let date = store.date(parent)?;
            if date < cutoff {
                continue;
            }
            let (generation, distance) = if parent_number > 1 {
                (0, name.distance + MERGE_TRAVERSAL_WEIGHT)
            } else {
                (name.generation + 1, name.distance + 1)
            };
            if create_or_update(names, parent, taggerdate, generation, distance, from_tag) {
                let parent_tip = if parent_number > 1 {
                    get_parent_name(&name, parent_number)
                } else {
                    name.tip_name.clone()
                };
                if let Some(entry) = names.get_mut(&parent) {
                    entry.tip_name = parent_tip;
                }
                updated.push(parent);
            }
        }
        for parent in updated.into_iter().rev() {
            stack.push(parent);
        }
    }
    Ok(())
}

fn revision_name(names: &HashMap<Oid, RevName>, oid: &Oid) -> Option<Vec<u8>> {
    let name = names.get(oid)?;
    if name.generation == 0 {
        return Some(name.tip_name.clone());
    }
    let mut out = match name.tip_name.strip_suffix(b"^0") {
        Some(stripped) => stripped.to_vec(),
        None => name.tip_name.clone(),
    };
    out.extend_from_slice(format!("~{}", name.generation).as_bytes());
    Some(out)
}

#[allow(clippy::too_many_arguments)]
pub fn contains(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    object_names: &ObjectNames<'_>,
    options: &ContainsOptions<'_>,
    arguments: &[OsString],
    out: &mut dyn Write,
) -> Result<u8> {
    let tags_only = !options.all;
    let mut ref_filters: Vec<Vec<u8>> = Vec::new();
    let mut exclude_filters: Vec<Vec<u8>> = Vec::new();
    let prefixed = |prefix: &[u8], pattern: &[u8]| [prefix, pattern].concat();
    for pattern in options.patterns {
        ref_filters.push(prefixed(b"refs/tags/", pattern));
    }
    for pattern in options.exclude_patterns {
        exclude_filters.push(prefixed(b"refs/tags/", pattern));
    }
    if options.all {
        for pattern in options.patterns {
            ref_filters.push(prefixed(b"refs/heads/", pattern));
        }
        for pattern in options.exclude_patterns {
            exclude_filters.push(prefixed(b"refs/heads/", pattern));
        }
        for pattern in options.patterns {
            ref_filters.push(prefixed(b"refs/remotes/", pattern));
        }
        for pattern in options.exclude_patterns {
            exclude_filters.push(prefixed(b"refs/remotes/", pattern));
        }
    }

    let mut store = CommitStore::new(odb, repository, environment, directory);
    let mut targets: Vec<Oid> = Vec::new();
    let mut cutoff = i64::MAX;
    let argument_list: Vec<&OsString> = if arguments.is_empty() {
        Vec::new()
    } else {
        arguments.iter().collect()
    };
    let default_head;
    let listed: Vec<&OsString> = if argument_list.is_empty() {
        default_head = OsString::from("HEAD");
        vec![&default_head]
    } else {
        argument_list
    };
    for argument in listed {
        let word = argument.as_bytes();
        let oid = match object_names.resolve(word, &NameOptions::default())? {
            Answer::Found(named) => named.oid,
            _ => {
                let mut text = b"Could not get sha1 for ".to_vec();
                text.extend_from_slice(word);
                text.extend_from_slice(b". Skipping.");
                skip_notice(refs, text);
                continue;
            }
        };
        let exists = match odb.info(&oid) {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(crate::odb::ReadError::Failed(error)) => return Err(error),
        };
        if !exists {
            let mut text = b"Could not get object for ".to_vec();
            text.extend_from_slice(word);
            text.extend_from_slice(b". Skipping.");
            skip_notice(refs, text);
            continue;
        }
        let commit = match odb.peel_tags(&oid) {
            Ok(Some((peeled, object))) if object.kind == ObjectKind::Commit => Some(peeled),
            Ok(_) => None,
            Err(crate::odb::ReadError::Corrupt(_)) => None,
            Err(crate::odb::ReadError::Failed(error)) => return Err(error),
        };
        let Some(commit) = commit else {
            let mut text = b"Could not get commit for ".to_vec();
            text.extend_from_slice(word);
            text.extend_from_slice(b". Skipping.");
            skip_notice(refs, text);
            continue;
        };
        let date = store.date(commit)?;
        if date < cutoff {
            cutoff = date;
        }
        targets.push(commit);
    }
    if cutoff != 0 {
        if cutoff > i64::MIN + CUTOFF_DATE_SLOP {
            cutoff -= CUTOFF_DATE_SLOP;
        } else {
            cutoff = i64::MIN;
        }
    }

    let mut tips: Vec<TipEntry> = Vec::new();
    for reference in refs.list(b"refs/")? {
        let name = reference.name.as_slice();
        if tags_only && !name.starts_with(b"refs/tags/") {
            continue;
        }
        if !exclude_filters.is_empty()
            && exclude_filters.iter().any(|filter| subpath_matches(name, filter).is_some())
        {
            continue;
        }
        let mut can_abbreviate = tags_only;
        if !ref_filters.is_empty() {
            let mut matched = false;
            for filter in &ref_filters {
                if let Some(offset) = subpath_matches(name, filter) {
                    matched = true;
                    if offset > 0 {
                        can_abbreviate = true;
                    }
                }
            }
            if !matched {
                continue;
            }
        }
        let mut current = reference.oid;
        let mut deref = false;
        let mut taggerdate: Option<i64> = None;
        let mut commit = None;
        loop {
            let info = match odb.info(&current) {
                Ok(Some(info)) => info,
                Ok(None) => break,
                Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(crate::odb::ReadError::Failed(error)) => return Err(error),
            };
            match info.kind {
                ObjectKind::Tag => {
                    let Some(tag) = parse_tag(odb, &current) else { break };
                    deref = true;
                    taggerdate = Some(tag.date);
                    current = tag.target;
                }
                ObjectKind::Commit => {
                    commit = Some(current);
                    break;
                }
                _ => break,
            }
        }
        let Some(commit) = commit else { continue };
        let from_tag = name.starts_with(b"refs/tags/");
        let date = match taggerdate {
            Some(date) => date,
            None => store.date(commit)?,
        };
        let refname = if can_abbreviate {
            refs.shorten(name, false)?
        } else if let Some(rest) = name.strip_prefix(b"refs/heads/") {
            rest.to_vec()
        } else if let Some(rest) = name.strip_prefix(b"refs/") {
            rest.to_vec()
        } else {
            name.to_vec()
        };
        tips.push(TipEntry { refname, commit, taggerdate: date, from_tag, deref });
    }
    tips.sort_by(|a, b| {
        let tag_order = b.from_tag.cmp(&a.from_tag);
        if tag_order != Ordering::Equal {
            return tag_order;
        }
        a.taggerdate.cmp(&b.taggerdate)
    });

    let mut names: HashMap<Oid, RevName> = HashMap::new();
    for tip in &tips {
        name_rev(
            &mut store,
            &mut names,
            tip.commit,
            &tip.refname,
            tip.taggerdate,
            tip.from_tag,
            tip.deref,
            cutoff,
        )?;
    }

    for target in &targets {
        match revision_name(&names, target) {
            Some(name) => {
                write_out(out, &name)?;
                write_out(out, b"\n")?;
            }
            None if options.always => {
                let abbreviated = object_names.abbreviate(target, None)?;
                write_out(out, &abbreviated)?;
                write_out(out, b"\n")?;
            }
            None => {
                return Err(Error::Fatal(message([
                    &"cannot describe '" as _,
                    &target.to_string() as _,
                    &"'" as _,
                ])))
            }
        }
    }
    Ok(0)
}

fn skip_notice(refs: &Refs, text: Vec<u8>) {
    refs.notices().push(crate::odb::Notice::Plain(text));
}
