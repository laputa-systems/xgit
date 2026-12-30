//! Naming commits relative to refs, as `git name-rev` does.
//!
//! Behavior follows upstream `builtin/name-rev.c`. The walk assigns each reachable commit
//! the best ref-derived name, preferring tags, then fewer hops, then older ref dates.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::path::Path;

use crate::commit_graph::{self, CommitGraph, GENERATION_NUMBER_INFINITY};
use crate::commit_object::Headers;
use crate::environment::Environment;
use crate::object::ObjectKind;
use crate::object_name::{Answer, ObjectNames, Options as ObjectOptions};
use crate::odb::{Odb, ReadError, Tag};
use crate::oid::Oid;
use crate::refs::{Reference, Refs};
use crate::repository::Repository;
use crate::shallow::Grafts;
use crate::wildmatch::{self, Flags};
use crate::{Error, Result};

const CUTOFF_DATE_SLOP: u64 = 86_400;
const MERGE_TRAVERSAL_WEIGHT: i64 = 65_535;
const TIME_MAX: u64 = u64::MAX;

/// What the caller asked `name-rev` to do.
#[derive(Clone, Debug)]
pub struct Options {
    /// Only use refs under `refs/tags/`.
    pub tags_only: bool,
    /// Print names without object ids.
    pub name_only: bool,
    /// Patterns that a ref name or one of its path suffixes must match.
    pub ref_filters: Vec<Vec<u8>>,
    /// Patterns that exclude a ref name or one of its path suffixes.
    pub exclude_filters: Vec<Vec<u8>>,
    /// Print `undefined` instead of failing for an unnamed object.
    pub allow_undefined: bool,
    /// Print an abbreviated object id when no name is found and undefined is off.
    pub always: bool,
    /// Replace a tag argument by the commit it peels to.
    pub peel_tag: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            tags_only: false,
            name_only: false,
            ref_filters: Vec::new(),
            exclude_filters: Vec::new(),
            allow_undefined: true,
            always: false,
            peel_tag: false,
        }
    }
}

/// What happened to one revision argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevisionOutcome {
    /// The revision was added and will be printed.
    Added,
    /// Its text did not name an object.
    NoSha1,
    /// The named object could not be read.
    NoObject,
    /// `--peel-tag` found no commit behind the object.
    NoCommit,
}

/// One revision that `show` prints, in argument order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    /// The object to describe.
    pub oid: Oid,
    /// The kind of the object.
    pub kind: ObjectKind,
    /// The argument text to print before the name.
    pub caller_name: Vec<u8>,
}

/// One line of output, or the prefix printed before failing to describe an object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shown {
    /// A complete line, including its newline.
    Line(Vec<u8>),
    /// `--no-undefined` without `--always` on an object with no name.
    CannotDescribe {
        /// The caller name and separating space printed before the failure.
        prefix: Vec<u8>,
        /// The object that has no name.
        oid: Oid,
    },
}

#[derive(Clone, Debug)]
struct RevName {
    tip_name: Vec<u8>,
    taggerdate: u64,
    generation: i64,
    distance: i64,
    from_tag: bool,
}

#[derive(Clone, Debug)]
struct TipEntry {
    oid: Oid,
    refname: Vec<u8>,
    commit: Option<Oid>,
    taggerdate: u64,
    from_tag: bool,
    deref: bool,
}

#[derive(Debug)]
enum Parsed {
    Commit { date: u64, parents: Vec<Oid> },
    Tag(Tag),
    Other(ObjectKind),
}

impl Parsed {
    fn kind(&self) -> ObjectKind {
        match self {
            Self::Commit { .. } => ObjectKind::Commit,
            Self::Tag(_) => ObjectKind::Tag,
            Self::Other(kind) => *kind,
        }
    }
}

/// One `git name-rev` run over a repository.
#[derive(Debug)]
pub struct Session<'a> {
    odb: &'a Odb,
    repository: &'a Repository,
    environment: &'a Environment,
    refs: &'a Refs,
    names: &'a ObjectNames<'a>,
    grafts: Grafts,
    options: Options,
    commit_graph: OnceCell<Option<CommitGraph>>,
    cutoff: u64,
    generation_cutoff: u64,
    rev_names: HashMap<Oid, RevName>,
    tips: Vec<TipEntry>,
    exact: Vec<(Oid, Vec<u8>)>,
    indexed: Vec<(Oid, ObjectKind)>,
    indexed_at: HashMap<Oid, usize>,
    parsed: HashMap<Oid, Parsed>,
    revisions: Vec<Revision>,
    built: bool,
}

impl<'a> Session<'a> {
    /// Starts a run that resolves revisions and then collects names from `refs`.
    pub fn new(
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &Path,
        refs: &'a Refs,
        odb: &'a Odb,
        names: &'a ObjectNames<'a>,
        options: Options,
    ) -> Self {
        Self {
            odb,
            repository,
            environment,
            refs,
            names,
            grafts: Grafts::new(repository, environment, directory),
            options,
            commit_graph: OnceCell::new(),
            cutoff: TIME_MAX,
            generation_cutoff: GENERATION_NUMBER_INFINITY,
            rev_names: HashMap::new(),
            tips: Vec::new(),
            exact: Vec::new(),
            indexed: Vec::new(),
            indexed_at: HashMap::new(),
            parsed: HashMap::new(),
            revisions: Vec::new(),
            built: false,
        }
    }

    /// Turns off the commit date cutoff, for `--all` and `--annotate-stdin`.
    pub fn disable_cutoff(&mut self) {
        self.cutoff = 0;
        self.generation_cutoff = 0;
    }

    fn graph(&self) -> Option<&CommitGraph> {
        self.commit_graph
            .get_or_init(|| {
                let (primary, _) = self.odb.directory();
                let mut object_dirs = vec![primary.to_owned()];
                object_dirs.extend(self.odb.alternates());
                commit_graph::prepare_commit_graph(
                    self.repository,
                    self.environment,
                    self.refs,
                    self.odb.notices(),
                    &object_dirs,
                )
                .ok()
                .flatten()
            })
            .as_ref()
    }

    /// Upstream `commit_graph_generation`: the commit's generation, INFINITY when absent.
    fn graph_generation(&self, oid: &Oid) -> u64 {
        let Some(graph) = self.graph() else { return GENERATION_NUMBER_INFINITY };
        let Some(position) = graph.find_position(oid) else { return GENERATION_NUMBER_INFINITY };
        match graph.fill_commit(*oid, position) {
            Ok(commit) if commit.generation != 0 => commit.generation,
            _ => GENERATION_NUMBER_INFINITY,
        }
    }

    fn index(&mut self, oid: &Oid, kind: ObjectKind) {
        if !self.indexed_at.contains_key(oid) {
            self.indexed_at.insert(*oid, self.indexed.len());
            self.indexed.push((*oid, kind));
        }
    }

    fn parse_object(&mut self, oid: &Oid) -> Result<Option<ObjectKind>> {
        if let Some(parsed) = self.parsed.get(oid) {
            return Ok(Some(parsed.kind()));
        }
        let object = match self.odb.read_verified(oid) {
            Ok(Some(object)) => object,
            Ok(None) | Err(ReadError::Corrupt(_)) => return Ok(None),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        let kind = object.kind;
        self.index(oid, kind);
        match kind {
            ObjectKind::Tree | ObjectKind::Blob => {
                self.parsed.insert(*oid, Parsed::Other(kind));
            }
            ObjectKind::Commit => {
                let mut headers = match Headers::parse(oid, &object.data) {
                    Ok(headers) => headers,
                    Err(Error::Fatal(text)) => {
                        self.odb.notices().error(text);
                        return Ok(None);
                    }
                    Err(error) => return Err(error),
                };
                self.grafts.apply(oid, &mut headers)?;
                self.index(&headers.tree, ObjectKind::Tree);
                for parent in &headers.parents {
                    self.index(parent, ObjectKind::Commit);
                }
                let date = headers.date.max(0) as u64;
                self.parsed.insert(*oid, Parsed::Commit { date, parents: headers.parents });
            }
            ObjectKind::Tag => match Tag::parse(oid, &object.data) {
                Ok(Some(tag)) => {
                    self.index(&tag.target, tag.kind);
                    self.parsed.insert(*oid, Parsed::Tag(tag));
                }
                Ok(None) => return Ok(None),
                Err(Error::Fatal(text)) => {
                    self.odb.notices().error(text);
                    return Ok(None);
                }
                Err(error) => return Err(error),
            },
        }
        Ok(Some(kind))
    }

    fn parse_commit(&mut self, oid: &Oid) -> Result<bool> {
        if matches!(self.parsed.get(oid), Some(Parsed::Commit { .. })) {
            return Ok(true);
        }
        match self.parse_object(oid)? {
            Some(ObjectKind::Commit) => Ok(true),
            Some(_) => {
                self.odb.notices().error(format!("Object {oid} not a commit"));
                Ok(false)
            }
            None => {
                if !self.indexed_at.contains_key(oid) {
                    self.odb.notices().error(format!("Could not read {oid}"));
                }
                Ok(false)
            }
        }
    }

    fn commit_date(&self, oid: &Oid) -> u64 {
        match self.parsed.get(oid) {
            Some(Parsed::Commit { date, .. }) => *date,
            _ => 0,
        }
    }

    fn commit_parents(&self, oid: &Oid) -> Vec<Oid> {
        match self.parsed.get(oid) {
            Some(Parsed::Commit { parents, .. }) => parents.clone(),
            _ => Vec::new(),
        }
    }

    fn tag(&self, oid: &Oid) -> Option<Tag> {
        match self.parsed.get(oid) {
            Some(Parsed::Tag(tag)) => Some(tag.clone()),
            _ => None,
        }
    }

    fn set_commit_cutoff(&mut self, commit: &Oid) {
        let date = self.commit_date(commit);
        if self.cutoff > date {
            self.cutoff = date;
        }
        if self.generation_cutoff != 0 {
            let generation = self.graph_generation(commit);
            if self.generation_cutoff > generation {
                self.generation_cutoff = generation;
            }
        }
    }

    fn commit_is_before_cutoff(&self, commit: &Oid) -> bool {
        if self.generation_cutoff < GENERATION_NUMBER_INFINITY {
            self.generation_cutoff != 0 && self.graph_generation(commit) < self.generation_cutoff
        } else {
            self.commit_date(commit) < self.cutoff
        }
    }

    fn peel_to_object(
        &mut self,
        start_oid: Oid,
        start_kind: ObjectKind,
        warn: Option<&[u8]>,
    ) -> Result<Option<(Oid, ObjectKind)>> {
        let (mut oid, mut kind) = (start_oid, start_kind);
        while kind == ObjectKind::Tag {
            let Some(tag) = self.tag(&oid) else { return Ok(None) };
            oid = tag.target;
            match self.parse_object(&oid)? {
                Some(next) => kind = next,
                None => {
                    if let Some(warn) = warn {
                        let mut text = b"missing object referenced by '".to_vec();
                        text.extend_from_slice(warn);
                        text.push(b'\'');
                        self.odb.notices().error(text);
                    }
                    return Ok(None);
                }
            }
        }
        Ok(Some((oid, kind)))
    }

    /// Resolves one revision argument and adds it to the output list.
    ///
    /// # Errors
    ///
    /// Returns an error from reading a repository object or resolving a damaged name.
    pub fn add_revision(&mut self, argument: &[u8]) -> Result<RevisionOutcome> {
        let oid = match self.names.resolve(argument, &ObjectOptions::default())? {
            Answer::Found(named) => named.oid,
            _ => return Ok(RevisionOutcome::NoSha1),
        };
        let Some(kind) = self.parse_object(&oid)? else { return Ok(RevisionOutcome::NoObject) };
        let peeled = self.peel_to_object(oid, kind, Some(argument))?;
        let commit = match peeled {
            Some((peeled_oid, ObjectKind::Commit)) => Some(peeled_oid),
            _ => None,
        };
        if let Some(commit) = commit {
            self.set_commit_cutoff(&commit);
        }
        let (object_oid, object_kind) = if self.options.peel_tag {
            let Some(commit) = commit else { return Ok(RevisionOutcome::NoCommit) };
            (commit, ObjectKind::Commit)
        } else {
            (oid, kind)
        };
        self.revisions.push(Revision { oid: object_oid, kind: object_kind, caller_name: argument.to_vec() });
        Ok(RevisionOutcome::Added)
    }

    /// Applies the one-day slop after the arguments gave the cutoff.
    pub fn adjust_cutoff(&mut self) {
        if self.cutoff != 0 {
            if self.cutoff > CUTOFF_DATE_SLOP {
                self.cutoff -= CUTOFF_DATE_SLOP;
            } else {
                self.cutoff = 0;
            }
        }
    }

    /// Collects refs and walks the graph, filling in every name.
    ///
    /// # Errors
    ///
    /// Returns an error from listing refs or reading objects.
    pub fn build(&mut self) -> Result<()> {
        if self.built {
            return Ok(());
        }
        let references = self.refs.list(b"refs/")?;
        for reference in &references {
            self.name_ref(reference)?;
        }
        self.name_tips()?;
        let mut exact: Vec<(Oid, Vec<u8>)> =
            self.tips.iter().map(|entry| (entry.oid, entry.refname.clone())).collect();
        exact.sort_by_key(|entry| entry.0);
        self.exact = exact;
        self.built = true;
        Ok(())
    }

    fn name_ref(&mut self, reference: &Reference) -> Result<()> {
        let object = self.parse_object(&reference.oid)?;
        let mut can_abbreviate = self.options.tags_only && self.options.name_only;
        let refname = &reference.name;
        if self.options.tags_only && !refname.starts_with(b"refs/tags/") {
            return Ok(());
        }
        if self.options.exclude_filters.iter().any(|filter| subpath_matches(refname, filter) >= 0) {
            return Ok(());
        }
        if !self.options.ref_filters.is_empty() {
            let mut matched = false;
            for filter in &self.options.ref_filters {
                match subpath_matches(refname, filter) {
                    -1 => {}
                    0 => matched = true,
                    _ => {
                        matched = true;
                        can_abbreviate = true;
                    }
                }
            }
            if !matched {
                return Ok(());
            }
        }
        let mut oid = reference.oid;
        let mut kind = object;
        let mut deref = false;
        let mut taggerdate = TIME_MAX;
        while kind == Some(ObjectKind::Tag) {
            let Some(tag) = self.tag(&oid) else { break };
            oid = tag.target;
            let next = self.parse_object(&oid)?;
            deref = true;
            taggerdate = tag.date.max(0) as u64;
            kind = next;
        }
        let mut commit = None;
        let mut from_tag = false;
        if kind == Some(ObjectKind::Commit) {
            commit = Some(oid);
            from_tag = refname.starts_with(b"refs/tags/");
            if taggerdate == TIME_MAX {
                taggerdate = self.commit_date(&oid);
            }
        }
        let display = if can_abbreviate {
            self.refs.shorten(refname, false)?
        } else if let Some(rest) = refname.strip_prefix(b"refs/heads/") {
            rest.to_vec()
        } else if let Some(rest) = refname.strip_prefix(b"refs/") {
            rest.to_vec()
        } else {
            refname.clone()
        };
        self.tips.push(TipEntry {
            oid: reference.oid,
            refname: display,
            commit,
            taggerdate,
            from_tag,
            deref,
        });
        Ok(())
    }

    fn name_tips(&mut self) -> Result<()> {
        self.tips.sort_by_key(|entry| (!entry.from_tag, entry.taggerdate));
        let tips = self.tips.clone();
        for entry in tips {
            if let Some(commit) = entry.commit {
                self.name_rev(commit, &entry.refname, entry.taggerdate, entry.from_tag, entry.deref)?;
            }
        }
        Ok(())
    }

    fn create_or_update_name(
        &mut self,
        commit: Oid,
        tip_name: Vec<u8>,
        taggerdate: u64,
        generation: i64,
        distance: i64,
        from_tag: bool,
    ) -> bool {
        if let Some(name) = self.rev_names.get(&commit)
            && !is_better_name(name, taggerdate, generation, distance, from_tag)
        {
            return false;
        }
        let name = RevName { tip_name, taggerdate, generation, distance, from_tag };
        self.rev_names.insert(commit, name);
        true
    }

    fn name_rev(
        &mut self,
        start_commit: Oid,
        tip_name: &[u8],
        taggerdate: u64,
        from_tag: bool,
        deref: bool,
    ) -> Result<()> {
        self.parse_commit(&start_commit)?;
        if self.commit_is_before_cutoff(&start_commit) {
            return Ok(());
        }
        let mut start_tip = tip_name.to_vec();
        if deref {
            start_tip.extend_from_slice(b"^0");
        }
        if !self.create_or_update_name(start_commit, start_tip, taggerdate, 0, 0, from_tag) {
            return Ok(());
        }
        let mut stack = vec![start_commit];
        while let Some(commit) = stack.pop() {
            let Some(name) = self.rev_names.get(&commit).cloned() else { continue };
            let mut parents_to_queue = Vec::new();
            for (index, parent) in self.commit_parents(&commit).into_iter().enumerate() {
                let parent_number = (index + 1) as i64;
                self.parse_commit(&parent)?;
                if self.commit_is_before_cutoff(&parent) {
                    continue;
                }
                let (generation, distance) = if parent_number > 1 {
                    (0, name.distance + MERGE_TRAVERSAL_WEIGHT)
                } else {
                    (name.generation + 1, name.distance + 1)
                };
                let parent_tip = if parent_number > 1 {
                    get_parent_name(&name.tip_name, name.generation, parent_number)
                } else {
                    name.tip_name.clone()
                };
                if self.create_or_update_name(parent, parent_tip, taggerdate, generation, distance, from_tag) {
                    parents_to_queue.push(parent);
                }
            }
            while let Some(parent) = parents_to_queue.pop() {
                stack.push(parent);
            }
        }
        Ok(())
    }

    fn get_commit_rev_name(&self, oid: &Oid) -> Option<Vec<u8>> {
        let name = self.rev_names.get(oid)?;
        if name.generation == 0 {
            return Some(name.tip_name.clone());
        }
        let mut named = name.tip_name.as_slice();
        if let Some(stripped) = named.strip_suffix(b"^0") {
            named = stripped;
        }
        let mut out = named.to_vec();
        out.extend_from_slice(format!("~{}", name.generation).as_bytes());
        Some(out)
    }

    fn get_exact_ref_match(&self, oid: &Oid) -> Option<Vec<u8>> {
        if self.exact.is_empty() {
            return None;
        }
        self.exact.binary_search_by(|(candidate, _)| candidate.cmp(oid)).ok().map(|index| self.exact[index].1.clone())
    }

    fn get_rev_name(&self, oid: &Oid, kind: ObjectKind) -> Option<Vec<u8>> {
        if kind != ObjectKind::Commit {
            return self.get_exact_ref_match(oid);
        }
        self.get_commit_rev_name(oid)
    }

    /// Builds the output for one object.
    ///
    /// # Errors
    ///
    /// Returns an error when an abbreviated fallback cannot be found.
    pub fn show_name(&self, oid: &Oid, kind: ObjectKind, caller_name: Option<&[u8]>) -> Result<Shown> {
        let mut prefix = Vec::new();
        if !self.options.name_only {
            match caller_name {
                Some(name) => prefix.extend_from_slice(name),
                None => prefix.extend_from_slice(oid.to_string().as_bytes()),
            }
            prefix.push(b' ');
        }
        let Some(name) = self.get_rev_name(oid, kind) else {
            if self.options.allow_undefined {
                let mut line = prefix;
                line.extend_from_slice(b"undefined\n");
                return Ok(Shown::Line(line));
            }
            if self.options.always {
                let mut line = prefix;
                let short = self.names.abbreviate(oid, None)?;
                line.extend(short);
                line.push(b'\n');
                return Ok(Shown::Line(line));
            }
            return Ok(Shown::CannotDescribe { prefix, oid: *oid });
        };
        let mut line = prefix;
        line.extend(name);
        line.push(b'\n');
        Ok(Shown::Line(line))
    }

    /// The commits `--all` prints, in the order they entered the object table.
    pub fn all_commits(&self) -> Vec<Oid> {
        self.indexed
            .iter()
            .filter(|(_, kind)| *kind == ObjectKind::Commit)
            .map(|(oid, _)| *oid)
            .collect()
    }

    /// The revisions added by [`Self::add_revision`], in order.
    pub fn revisions(&self) -> &[Revision] {
        &self.revisions
    }

    /// Annotates one input line, which already carries its terminating newline.
    ///
    /// # Errors
    ///
    /// Returns an error when a replacement cannot be formatted.
    pub fn annotate_line(&self, line: &[u8]) -> Result<Vec<u8>> {
        let hex_len = self.odb.hash().hex_len();
        let end = line.iter().position(|&byte| byte == 0).unwrap_or(line.len());
        let mut out = Vec::new();
        let mut start_of_kept = 0usize;
        let mut counter = 0usize;
        for position in 0..end {
            let byte = line[position];
            let is_hex = byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
            if !is_hex {
                counter = 0;
                continue;
            }
            counter += 1;
            if counter != hex_len {
                continue;
            }
            let next = line.get(position + 1).copied().unwrap_or(0);
            let next_is_hex = next.is_ascii_digit() || (b'a'..=b'f').contains(&next);
            if next_is_hex {
                continue;
            }
            counter = 0;
            let start = position + 1 - hex_len;
            let Some(oid) = Oid::from_hex(self.odb.hash(), &line[start..=position]) else { continue };
            let Some(&index) = self.indexed_at.get(&oid) else { continue };
            let name = match self.indexed[index].1 {
                ObjectKind::Commit => self.get_commit_rev_name(&oid),
                _ => self.get_exact_ref_match(&oid),
            };
            let Some(name) = name else { continue };
            out.extend_from_slice(&line[start_of_kept..start]);
            if self.options.name_only {
                out.extend(name);
            } else {
                out.extend_from_slice(&line[start..=position]);
                out.extend_from_slice(b" (");
                out.extend(name);
                out.push(b')');
            }
            start_of_kept = position + 1;
        }
        out.extend_from_slice(&line[start_of_kept..end]);
        Ok(out)
    }
}

fn effective_distance(distance: i64, generation: i64) -> i64 {
    distance + if generation > 0 { MERGE_TRAVERSAL_WEIGHT } else { 0 }
}

fn is_better_name(name: &RevName, taggerdate: u64, generation: i64, distance: i64, from_tag: bool) -> bool {
    let name_distance = effective_distance(name.distance, name.generation);
    let new_distance = effective_distance(distance, generation);
    if from_tag && name.from_tag {
        return name_distance > new_distance;
    }
    if name.from_tag != from_tag {
        return from_tag;
    }
    if name_distance != new_distance {
        return name_distance > new_distance;
    }
    if name.taggerdate != taggerdate {
        return name.taggerdate > taggerdate;
    }
    false
}

fn get_parent_name(tip_name: &[u8], generation: i64, parent_number: i64) -> Vec<u8> {
    let base = tip_name.strip_suffix(b"^0").unwrap_or(tip_name);
    let mut out = base.to_vec();
    if generation > 0 {
        out.extend_from_slice(format!("~{}^", generation).as_bytes());
    } else {
        out.push(b'^');
    }
    out.extend_from_slice(parent_number.to_string().as_bytes());
    out
}

fn subpath_matches(path: &[u8], filter: &[u8]) -> i32 {
    let mut offset = 0usize;
    loop {
        if wildmatch::matches(filter, &path[offset..], Flags::default()) {
            return offset as i32;
        }
        match path[offset..].iter().position(|&byte| byte == b'/') {
            Some(found) => offset += found + 1,
            None => return -1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_matches_whole_or_a_trailing_subpath() {
        assert_eq!(subpath_matches(b"refs/tags/v1", b"refs/tags/v1"), 0);
        assert_eq!(subpath_matches(b"refs/tags/v1", b"v1"), 10);
        assert_eq!(subpath_matches(b"refs/tags/v1", b"tags/*"), 5);
        assert_eq!(subpath_matches(b"refs/tags/v1", b"heads/*"), -1);
    }

    #[test]
    fn parent_names_add_generation_and_merge_marker() {
        assert_eq!(get_parent_name(b"tags/A^0", 0, 2), b"tags/A^2");
        assert_eq!(get_parent_name(b"tags/A", 3, 2), b"tags/A~3^2");
        assert_eq!(get_parent_name(b"tags/A^0", 2, 2), b"tags/A~2^2");
    }

    #[test]
    fn tags_win_and_nearer_names_replace_farther_ones() {
        let existing = RevName {
            tip_name: b"tags/A".to_vec(),
            taggerdate: 5,
            generation: 0,
            distance: 0,
            from_tag: true,
        };
        assert!(!is_better_name(&existing, 5, 1, 1, true));
        assert!(!is_better_name(&existing, 5, 0, 0, true));
        assert!(!is_better_name(&existing, 4, 0, 0, false));
        assert!(!is_better_name(&existing, 5, 0, 0, false));
        let non_tag = RevName { from_tag: false, ..existing.clone() };
        assert!(!is_better_name(&non_tag, 5, 0, 0, false));
        assert!(is_better_name(&non_tag, 4, 0, 0, false));
        assert!(!is_better_name(&non_tag, 6, 0, 0, false));
        assert!(is_better_name(&non_tag, 5, 0, 0, true));
    }
}
