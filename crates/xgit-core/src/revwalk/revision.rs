//! Revision parsing and commit walking. Ported from upstream `revision.c`.
//!
//! The walker keeps per-object flags and parent lists like upstream's `struct commit`, and
//! computes the same limited list, history simplification, topological ordering and boundary
//! output.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::commit_graph;
use crate::config::{Config, Origin};
use crate::environment::Environment;
use crate::error::message;
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::odb::{Odb, ReadError, Tag};
use crate::oid::Oid;
use crate::pathspec::{AttrLookup, Magic, Pathspec};
use crate::refs::{Refs, Resolution};
use crate::reflog::walk::ReflogWalk;
use crate::repository::{Discovery, Repository};
use crate::run_command::{ChildProcess, Stream};
use crate::wildmatch;
use crate::{Error, Result};

use super::prio_queue::PrioQueue;
use super::{CommitData, Walk};

pub type Flags = u32;

pub const SEEN: u32 = 1 << 0;
pub const UNINTERESTING: u32 = 1 << 1;
pub const TREESAME: u32 = 1 << 2;
pub const SHOWN: u32 = 1 << 3;
pub const TMP_MARK: u32 = 1 << 4;
pub const BOUNDARY: u32 = 1 << 5;
pub const CHILD_SHOWN: u32 = 1 << 6;
pub const SYMMETRIC_LEFT: u32 = 1 << 8;
pub const PATCHSAME: u32 = 1 << 9;
pub const BOTTOM: u32 = 1 << 10;
pub(super) const PULL_MERGE: u32 = 1 << 15;
pub(super) const NOT_USER_GIVEN_FLAG: u32 = 1 << 25;
pub const NOT_USER_GIVEN: u32 = NOT_USER_GIVEN_FLAG;
pub const ANCESTRY_PATH: u32 = 1 << 27;
pub(super) const CHILD_VISITED: u32 = 1 << 28;

pub const KEPT_PACK_ON_DISK: u32 = 1 << 0;
pub const KEPT_PACK_IN_CORE: u32 = 1 << 1;

const TIME_MAX: i64 = i64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortOrder {
    GraphOrder,
    CommitDate,
    AuthorDate,
}

#[derive(Clone, Debug)]
pub struct RevOptions {
    pub max_count: i64,
    pub skip_count: i64,
    pub max_age: i64,
    pub max_age_as_filter: i64,
    pub min_age: i64,
    pub min_parents: i64,
    pub max_parents: i64,
    pub sort_order: SortOrder,
    pub topo_order: bool,
    pub reverse: bool,
    pub no_walk: bool,
    pub unsorted_input: bool,
    pub first_parent_only: bool,
    pub exclude_first_parent_only: bool,
    pub simplify_history: bool,
    pub simplify_merges: bool,
    pub simplify_by_decoration: bool,
    pub dense: bool,
    pub remove_empty_trees: bool,
    pub prune: bool,
    pub show_pulls: bool,
    pub full_diff: bool,
    pub boundary: u8,
    pub left_right: bool,
    pub left_only: bool,
    pub right_only: bool,
    pub cherry_pick: bool,
    pub cherry_mark: bool,
    pub count: bool,
    pub ancestry_path: bool,
    pub ancestry_path_implicit_bottoms: bool,
    pub ancestry_path_bottoms: Vec<Oid>,
    pub tag_objects: bool,
    pub tree_objects: bool,
    pub blob_objects: bool,
    pub edge_hint: bool,
    pub edge_hint_aggressive: bool,
    pub unpacked: bool,
    pub no_kept_objects: bool,
    pub keep_pack_cache_flags: u32,
    pub tree_blobs_in_commit_order: bool,
    pub verify_objects: bool,
    pub exclude_promisor_objects: bool,
    pub do_not_die_on_missing_objects: bool,
    pub ignore_missing: bool,
    pub ignore_missing_links: bool,
    pub maximal_only: bool,
    pub bisect: bool,
    pub show_decorations: bool,
    pub rewrite_parents: bool,
    pub print_parents: bool,
    pub children: bool,
    pub graph: bool,
    pub limited: bool,
    pub filter: Option<crate::list_objects::FilterOptions>,
    pub filter_given: bool,
    pub show_notes: bool,
    pub verbose_header: bool,
    /// Disambiguate revision words as commits or tags leading to commits.
    ///
    /// Upstream `revarg_opt & REVARG_COMMITTISH`.
    pub revarg_committish: bool,
}

impl Default for RevOptions {
    fn default() -> Self {
        Self {
            max_count: -1,
            skip_count: -1,
            max_age: -1,
            max_age_as_filter: -1,
            min_age: -1,
            min_parents: 0,
            max_parents: -1,
            sort_order: SortOrder::GraphOrder,
            topo_order: false,
            reverse: false,
            no_walk: false,
            unsorted_input: false,
            first_parent_only: false,
            exclude_first_parent_only: false,
            simplify_history: true,
            simplify_merges: false,
            simplify_by_decoration: false,
            dense: true,
            remove_empty_trees: false,
            prune: false,
            show_pulls: false,
            full_diff: false,
            boundary: 0,
            left_right: false,
            left_only: false,
            right_only: false,
            cherry_pick: false,
            cherry_mark: false,
            count: false,
            ancestry_path: false,
            ancestry_path_implicit_bottoms: false,
            ancestry_path_bottoms: Vec::new(),
            tag_objects: false,
            tree_objects: false,
            blob_objects: false,
            edge_hint: false,
            edge_hint_aggressive: false,
            unpacked: false,
            no_kept_objects: false,
            keep_pack_cache_flags: 0,
            tree_blobs_in_commit_order: false,
            verify_objects: false,
            exclude_promisor_objects: false,
            do_not_die_on_missing_objects: false,
            ignore_missing: false,
            ignore_missing_links: false,
            maximal_only: false,
            bisect: false,
            show_decorations: false,
            rewrite_parents: false,
            print_parents: false,
            children: false,
            graph: false,
            limited: false,
            filter: None,
            filter_given: false,
            show_notes: false,
            verbose_header: false,
            revarg_committish: false,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Node {
    pub tree: Oid,
    pub date: i64,
    pub author_date: i64,
    pub orig_parents: Vec<Oid>,
    pub parents: Vec<Oid>,
    pub flags: u32,
    pub treesame: Option<Vec<bool>>,
    pub simplified: Option<Oid>,
    pub present: bool,
    pub added: bool,
}

#[derive(Clone, Debug)]
pub struct Pending {
    pub oid: Oid,
    pub kind: ObjectKind,
    pub name: Vec<u8>,
    pub path: Option<Vec<u8>>,
    pub mode: Option<u16>,
}

#[derive(Clone, Debug)]
pub struct RevCommit {
    pub oid: Oid,
    pub tree: Oid,
    pub date: i64,
    pub flags: u32,
    pub parents: Vec<Oid>,
    pub orig_parents: Vec<Oid>,
    pub children: Vec<Oid>,
    pub saved_parents: Option<Vec<Oid>>,
    pub present: bool,
    pub bisect_distance: Option<i32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PseudoRef {
    All,
    Branches,
    Tags,
    Remotes,
}

pub struct Revision<'a> {
    pub(super) odb: &'a Odb,
    pub(super) repository: &'a Repository,
    pub(super) environment: &'a Environment,
    pub(super) directory: &'a Path,
    pub(super) refs: &'a Refs,
    pub(super) names: ObjectNames<'a>,
    pub(super) walk: Walk<'a>,
    pub(super) config: &'a Config,
    pub options: RevOptions,
    pub(super) nodes: Vec<Node>,
    pub(super) index: HashMap<Oid, usize>,
    pub(super) object_flags: HashMap<Oid, u32>,
    pub(super) sources: HashMap<Oid, Vec<u8>>,
    pub(super) pending: Vec<Pending>,
    pub(super) objects_pending: Vec<Pending>,
    pub(super) ref_excluded: Vec<Vec<u8>>,
    pub(super) hidden_refs: Vec<Vec<u8>>,
    pub(super) hidden_configured: bool,
    pub(super) missing_commits: Vec<Oid>,
    pub(super) missing_commit_set: HashSet<Oid>,
    pub(super) initial_commits: Vec<Oid>,
    pub(super) limited_input: bool,
    pub(super) prepared_commits: Vec<Oid>,
    pub(super) work: VecDeque<Oid>,
    pub(super) children_of: HashMap<Oid, Vec<Oid>>,
    pub(super) saved_parents: HashMap<Oid, Vec<Oid>>,
    pub(super) prune_data: Pathspec,
    pub(super) prune_attrs: Option<AttrLookup<'a>>,
    pub(super) reflog: Option<ReflogWalk>,
    pub(super) reflog_time: Option<i64>,
    pub(super) rev_input_given: bool,
    pub(super) boundary_commits: Vec<Oid>,
    pub(super) boundary_queue: VecDeque<Oid>,
    pub(super) boundary_stage: u8,
    pub(super) runtime_max_count: i64,
    pub(super) runtime_skip_count: i64,
    pub(super) reversed_once: bool,
    pub(super) prepared: bool,
    pub(super) no_walk_mode: bool,
    pub(super) got_revision: bool,
    pub(super) commits: Vec<Oid>,
    pub(super) reversed_commits: Option<Vec<RevCommit>>,
    pub(super) reversed_pos: usize,
    pub(super) bisect_distances: HashMap<Oid, i32>,
    kept_packs: Option<Vec<crate::packidx::PackIndex>>,
    bloom_settings: Option<crate::bloom::BloomFilterSettings>,
    bloom_keyvecs: Vec<crate::bloom::BloomKeyVec>,
    bloom_active: bool,
    bloom_not_present: u32,
    bloom_maybe: u32,
    bloom_definitely_not: u32,
    bloom_false_positive: u32,
}

impl<'a> Revision<'a> {
    pub fn new(
        odb: &'a Odb,
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &'a Path,
        refs: &'a Refs,
        config: &'a Config,
    ) -> Self {
        Self {
            odb,
            repository,
            environment,
            directory,
            refs,
            names: ObjectNames::new(repository, environment, directory, refs, odb),
            walk: Walk::new(odb, repository, environment, directory),
            config,
            options: RevOptions::default(),
            nodes: Vec::new(),
            index: HashMap::new(),
            object_flags: HashMap::new(),
            sources: HashMap::new(),
            pending: Vec::new(),
            objects_pending: Vec::new(),
            ref_excluded: Vec::new(),
            hidden_refs: Vec::new(),
            hidden_configured: false,
            missing_commits: Vec::new(),
            missing_commit_set: HashSet::new(),
            initial_commits: Vec::new(),
            limited_input: false,
            prepared_commits: Vec::new(),
            work: VecDeque::new(),
            children_of: HashMap::new(),
            saved_parents: HashMap::new(),
            prune_data: Pathspec::default(),
            prune_attrs: None,
            reflog: None,
            reflog_time: None,
            rev_input_given: false,
            boundary_commits: Vec::new(),
            boundary_queue: VecDeque::new(),
            boundary_stage: 0,
            runtime_max_count: -1,
            runtime_skip_count: -1,
            reversed_once: false,
            prepared: false,
            no_walk_mode: false,
            got_revision: false,
            commits: Vec::new(),
            reversed_commits: None,
            reversed_pos: 0,
            bisect_distances: HashMap::new(),
            kept_packs: None,
            bloom_settings: None,
            bloom_keyvecs: Vec::new(),
            bloom_active: false,
            bloom_not_present: 0,
            bloom_maybe: 0,
            bloom_definitely_not: 0,
            bloom_false_positive: 0,
        }
    }

    pub fn options_mut(&mut self) -> &mut RevOptions {
        &mut self.options
    }

    pub fn options(&self) -> &RevOptions {
        &self.options
    }

    pub fn environment(&self) -> &'a Environment {
        self.environment
    }

    /// Enables `--walk-reflogs` for this walk, as upstream `init_reflog_walk`.
    pub fn start_reflog_walk(&mut self) {
        self.reflog.get_or_insert_with(ReflogWalk::default);
    }

    /// Whether this walk visits reflogs.
    pub fn walk_reflogs(&self) -> bool {
        self.reflog.is_some()
    }

    /// Upstream `date_mode_explicit`: a bare reflog selector prints as a date.
    pub fn set_reflog_force_date(&mut self, force_date: bool) {
        if let Some(walk) = self.reflog.as_mut() {
            walk.set_force_date(force_date);
        }
    }

    /// Upstream `add_reflog_for_walk` reached through `handle_revision_arg`: the argument
    /// names the log and selector a `--walk-reflogs` walk starts from.
    ///
    /// # Errors
    ///
    /// Fails when the argument or its reflog cannot be read.
    pub fn add_reflog_argument(&mut self, arg: &[u8], force_date: bool) -> Result<()> {
        let name = crate::object_name::copy_branchname(
            self.refs,
            self.repository,
            arg,
            crate::object_name::BranchKind::Any,
        )?;
        let now = crate::date::now(self.environment);
        let walk = self.reflog.get_or_insert_with(ReflogWalk::default);
        walk.set_force_date(force_date);
        walk.add(self.refs, &name, now)?;
        self.rev_input_given = true;
        Ok(())
    }

    /// The reflog entry behind the commit [`Self::next_commit`] returned last.
    pub fn reflog_view(&self) -> Option<&crate::reflog::walk::WalkEntry> {
        self.reflog.as_ref().and_then(ReflogWalk::last)
    }

    pub fn rev_input_given(&self) -> bool {
        self.rev_input_given
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn pending_oids(&self) -> Vec<Oid> {
        self.pending.iter().map(|entry| entry.oid).collect()
    }

    pub fn missing_commits(&self) -> &[Oid] {
        &self.missing_commits
    }

    pub fn object_pending(&self) -> &[Pending] {
        &self.objects_pending
    }

    pub fn object_pending_mut(&mut self) -> &mut Vec<Pending> {
        &mut self.objects_pending
    }

    pub fn object_flags(&self, oid: &Oid) -> u32 {
        self.object_flags.get(oid).copied().unwrap_or(0)
    }

    /// Upstream `revs->sources`: the name each commit was reached by first.
    pub fn take_sources(&mut self) -> HashMap<Oid, Vec<u8>> {
        std::mem::take(&mut self.sources)
    }

    pub fn set_object_flags(&mut self, oid: Oid, bits: u32) {
        *self.object_flags.entry(oid).or_insert(0) |= bits;
    }

    pub fn clear_object_flags(&mut self, oid: &Oid, bits: u32) {
        if let Some(flags) = self.object_flags.get_mut(oid) {
            *flags &= !bits;
        }
    }

    pub(super) fn node(&self, oid: &Oid) -> Option<&Node> {
        self.index.get(oid).map(|&at| &self.nodes[at])
    }

    pub fn node_flags(&self, oid: &Oid) -> u32 {
        self.node(oid).map_or_else(|| self.object_flags(oid), |node| node.flags)
    }

    pub fn is_missing(&self, oid: &Oid) -> bool {
        self.missing_commit_set.contains(oid)
    }

    pub fn prune_data(&self) -> &Pathspec {
        &self.prune_data
    }

    pub fn prepared_commits(&self) -> &[Oid] {
        &self.prepared_commits
    }

    /// Whether the walk was limited by an option or a negative revision, as upstream
    /// `revs.limited` before its own limit walk runs.
    pub fn limited_input(&self) -> bool {
        self.limited_input
    }

    pub fn children_of(&self, oid: &Oid) -> &[Oid] {
        self.children_of.get(oid).map_or(&[], Vec::as_slice)
    }

    pub fn flag_name(&self, oid: &Oid) -> &'static str {
        let flags = self.node_flags(oid);
        if flags & BOUNDARY != 0 {
            "-"
        } else if flags & UNINTERESTING != 0 {
            "^"
        } else if flags & PATCHSAME != 0 {
            "="
        } else if self.options.left_right {
            if flags & SYMMETRIC_LEFT != 0 { "<" } else { ">" }
        } else if self.options.cherry_mark {
            "+"
        } else {
            ""
        }
    }

    fn set_flag(&mut self, oid: Oid, bits: u32) {
        if let Some(&at) = self.index.get(&oid) {
            self.nodes[at].flags |= bits;
        } else {
            *self.object_flags.entry(oid).or_insert(0) |= bits;
        }
    }

    fn flags(&self, oid: Oid) -> u32 {
        if let Some(&at) = self.index.get(&oid) {
            self.nodes[at].flags
        } else {
            self.object_flags.get(&oid).copied().unwrap_or(0)
        }
    }

    fn clear_flag(&mut self, oid: Oid, bits: u32) {
        if let Some(&at) = self.index.get(&oid) {
            self.nodes[at].flags &= !bits;
        } else if let Some(flags) = self.object_flags.get_mut(&oid) {
            *flags &= !bits;
        }
    }

    pub fn resolve(&self, name: &[u8], hint: Hint) -> Result<Answer> {
        self.names.resolve(name, &NameOptions { hint, ..NameOptions::default() })
    }

    fn graph(&self) -> Option<&commit_graph::CommitGraph> {
        self.walk.graph()
    }

    fn object_kind(&self, oid: &Oid) -> Result<Option<ObjectKind>> {
        match self.odb.info(oid) {
            Ok(Some(info)) => return Ok(Some(info.kind)),
            Ok(None) => {}
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        }
        let Some(graph) = self.graph() else { return Ok(None) };
        let Some(pos) = graph.find_position(oid) else { return Ok(None) };
        if self.environment.flag(commit_graph::GIT_COMMIT_GRAPH_PARANOIA, false)? {
            let exists = match self.odb.exists(oid) {
                Ok(exists) => exists,
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            if !exists {
                return Ok(None);
            }
        }
        match graph.fill_commit(*oid, pos) {
            Ok(_) => Ok(Some(ObjectKind::Commit)),
            Err(commit_graph::FillFailure::ExtraEdgesOutOfBounds) => {
                self.odb.notices().error("commit-graph extra-edges pointer out of bounds");
                Ok(None)
            }
            Err(failure) => Err(failure.into_error()),
        }
    }

    /// The commit as the commit-graph records it, when the graph lists `oid`. `None` also when
    /// the graph holds the commit but cannot read it, which falls back to the object database.
    fn graph_commit_info(&self, oid: Oid) -> Result<Option<CommitData>> {
        let Some(graph) = self.graph() else { return Ok(None) };
        if graph.find_position(&oid).is_none() {
            return Ok(None);
        }
        let Some(commit) =
            commit_graph::parse_commit_in_graph(graph, self.odb, &oid, self.environment, self.odb.notices())?
        else {
            return Ok(None);
        };
        let author_date = match self.odb.read(&oid) {
            Ok(Some(object)) => super::author_date(&object.data),
            _ => commit.date,
        };
        Ok(Some(CommitData {
            oid,
            tree: commit.tree,
            date: commit.date,
            author_date,
            parents: commit.parents,
        }))
    }

    fn commit_info_with_graph(&mut self, oid: Oid) -> Result<Option<CommitData>> {
        let listed = self.graph().and_then(|graph| graph.find_position(&oid)).is_some();
        if let Some(data) = self.graph_commit_info(oid)? {
            return Ok(Some(data));
        }
        if listed && self.environment.flag(commit_graph::GIT_COMMIT_GRAPH_PARANOIA, false)? {
            return Ok(None);
        }
        self.walk.commit_info(oid)
    }

    fn get_reference(&mut self, name: &[u8], oid: Oid, flags: u32) -> Result<Option<ObjectKind>> {
        let Some(kind) = self.object_kind(&oid)? else {
            if self.options.ignore_missing {
                return Ok(None);
            }
            if self.options.do_not_die_on_missing_objects {
                if self.missing_commit_set.insert(oid) {
                    self.missing_commits.push(oid);
                }
                return Ok(None);
            }
            return Err(Error::Fatal(message([&"bad object " as _, &name as _])));
        };
        self.set_flag(oid, flags);
        Ok(Some(kind))
    }

    fn add_pending_kind(
        &mut self,
        oid: Oid,
        kind: ObjectKind,
        name: Vec<u8>,
        path: Option<Vec<u8>>,
        mode: Option<u16>,
    ) {
        if self.options.no_walk && self.flags(oid) & UNINTERESTING != 0 {
            self.options.no_walk = false;
        }
        self.pending.push(Pending { oid, kind, name, path, mode });
    }

    fn add_pending_oid(
        &mut self,
        name: &[u8],
        oid: Oid,
        flags: u32,
        path: Option<Vec<u8>>,
        mode: Option<u16>,
    ) -> Result<()> {
        let Some(kind) = self.get_reference(name, oid, flags)? else { return Ok(()) };
        if kind == ObjectKind::Commit && self.reflog.is_some() {
            if self.options.no_walk && self.flags(oid) & UNINTERESTING != 0 {
                self.options.no_walk = false;
            }
            let now = crate::date::now(self.environment);
            if let Some(walk) = self.reflog.as_mut() {
                walk.add(self.refs, name, now)?;
            }
            return Ok(());
        }
        self.add_pending_kind(oid, kind, name.to_vec(), path, mode);
        Ok(())
    }

    pub fn add_ancestry_path_bottom(&mut self, oid: Oid) {
        self.options.ancestry_path_bottoms.push(oid);
    }

    pub fn resolve_committish(&self, name: &[u8]) -> Result<Option<Oid>> {
        match self.names.resolve(name, &NameOptions { hint: Hint::Committish, ..NameOptions::default() })? {
            Answer::Found(named) => Ok(Some(named.oid)),
            _ => Ok(None),
        }
    }

    /// Upstream `check_single_commit`: the one positive commit a line-level log starts from.
    pub fn single_positive_commit(&self) -> Result<Oid> {
        let mut found: Option<(Oid, Vec<u8>)> = None;
        for entry in &self.pending {
            if self.flags(entry.oid) & UNINTERESTING != 0 {
                continue;
            }
            let peeled = match self.odb.peel_tags(&entry.oid) {
                Ok(Some((peeled, _))) => peeled,
                Ok(None) => entry.oid,
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            let kind = self.object_kind(&peeled)?;
            if kind != Some(ObjectKind::Commit) {
                return Err(Error::Fatal(
                    [b"Non commit ".as_slice(), &entry.name, b"?"].concat(),
                ));
            }
            if let Some((_, first)) = &found {
                return Err(Error::Fatal(
                    [
                        b"More than one commit to dig from: ".as_slice(),
                        first,
                        b" and ",
                        &entry.name,
                        b"?",
                    ]
                    .concat(),
                ));
            }
            found = Some((peeled, entry.name.clone()));
        }
        match found {
            Some((oid, _)) => Ok(oid),
            None => Err(Error::Fatal(b"No commit specified?".to_vec())),
        }
    }

    fn peel_to_commit(&mut self, oid: Oid) -> Result<Option<Oid>> {
        let Some(kind) = self.object_kind(&oid)? else { return Ok(None) };
        if kind == ObjectKind::Commit {
            return Ok(Some(oid));
        }
        if kind != ObjectKind::Tag {
            return Ok(None);
        }
        match self.odb.peel_tags(&oid) {
            Ok(Some((peeled, object))) => {
                Ok((object.kind == ObjectKind::Commit).then_some(peeled))
            }
            Ok(None) => Ok(None),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    /// Upstream `handle_revision_arg`. Returns false when the word is not a revision.
    pub fn add_revision_arg(&mut self, arg: &[u8], flags: u32) -> Result<bool> {
        if arg == b".." {
            return Ok(false);
        }
        if let Some(consumed) = self.add_dotdot(arg, flags)? {
            if consumed {
                self.rev_input_given = true;
            }
            return Ok(consumed);
        }
        let mut rest = arg;
        let mut local_flags = 0u32;
        if let Some(base) = rest.strip_suffix(b"^@")
            && self.add_parents_only(base, flags, 0)?
        {
            self.rev_input_given = true;
            return Ok(true);
        }
        if let Some(base) = rest.strip_suffix(b"^!")
            && self.add_parents_only(base, flags ^ (UNINTERESTING | BOTTOM), 0)?
        {
            rest = base;
        }
        if let Some(at) = find_last_subslice(rest, b"^-") {
            let base = &rest[..at];
            let suffix = &rest[at + 2..];
            let exclude_parent = if suffix.is_empty() {
                1
            } else {
                match std::str::from_utf8(suffix).ok().and_then(|text| text.parse::<i64>().ok()) {
                    Some(number) if number >= 1 => number,
                    _ => return Ok(false),
                }
            };
            if self.add_parents_only(base, flags ^ (UNINTERESTING | BOTTOM), exclude_parent)? {
                rest = base;
            }
        }
        if let Some(base) = rest.strip_prefix(b"^") {
            local_flags = UNINTERESTING | BOTTOM;
            rest = base;
        }
        let object_flags = flags ^ local_flags;
        let hint = if self.options.revarg_committish { Hint::Committish } else { Hint::Any };
        let answer = self.names.resolve(
            rest,
            &NameOptions {
                hint,
                ..NameOptions::default()
            },
        )?;
        let Answer::Found(named) = answer else {
            return Ok(false);
        };
        if self.get_reference(rest, named.oid, object_flags)?.is_none() {
            self.rev_input_given = true;
            return Ok(true);
        }
        let Some(kind) = self.object_kind(&named.oid)? else { return Ok(true) };
        self.add_pending_kind(named.oid, kind, rest.to_vec(), named.path, named.mode.map(|mode| mode.bits()));
        self.rev_input_given = true;
        Ok(true)
    }

    fn add_dotdot(&mut self, arg: &[u8], flags: u32) -> Result<Option<bool>> {
        let Some(dotdot) = arg.windows(2).position(|pair| pair == b"..") else { return Ok(None) };
        let mut right = &arg[dotdot + 2..];
        let symmetric = right.first() == Some(&b'.');
        if symmetric {
            right = &right[1..];
        }
        let mut left = &arg[..dotdot];
        if left.is_empty() {
            left = b"HEAD";
        }
        if right.is_empty() {
            right = b"HEAD";
        }
        let left_oid = match self.resolve_committish(left)? {
            Some(oid) => oid,
            None => return Ok(Some(false)),
        };
        let right_oid = match self.resolve_committish(right)? {
            Some(oid) => oid,
            None => return Ok(Some(false)),
        };
        let flags_exclude = flags ^ (UNINTERESTING | BOTTOM);
        let (a_flags, b_flags) = if symmetric {
            let (Some(a), Some(b)) = (self.peel_to_commit(left_oid)?, self.peel_to_commit(right_oid)?)
            else {
                if self.options.ignore_missing {
                    return Ok(Some(true));
                }
                return Err(Error::Fatal(format!("Invalid symmetric difference expression {}", text(arg)).into_bytes()));
            };
            let bases = self
                .walk
                .merge_bases_all(a, &[b])
                .map_err(|error| match error {
                    Error::Failed { message, .. } => Error::Failed { message, status: 128 },
                    other => other,
                })?;
            for base in bases {
                if self.get_reference(format!("{base}").as_bytes(), base, flags_exclude)?.is_some() {
                    let kind = self.object_kind(&base)?.unwrap_or(ObjectKind::Commit);
                    self.add_pending_kind(base, kind, base.to_string().into_bytes(), None, None);
                }
            }
            (flags | SYMMETRIC_LEFT, flags)
        } else {
            (flags_exclude, flags)
        };
        let (Some(a_kind), Some(b_kind)) =
            (self.object_kind(&left_oid)?, self.object_kind(&right_oid)?)
        else {
            if self.options.ignore_missing {
                return Ok(Some(true));
            }
            return Err(Error::Fatal(format!(
                "Invalid {} {}",
                if symmetric { "symmetric difference expression" } else { "revision range" },
                text(arg)
            ).into_bytes()));
        };
        self.set_flag(left_oid, a_flags);
        self.set_flag(right_oid, b_flags);
        self.add_pending_kind(left_oid, a_kind, left.to_vec(), None, None);
        self.add_pending_kind(right_oid, b_kind, right.to_vec(), None, None);
        Ok(Some(true))
    }

    fn add_parents_only(&mut self, arg: &[u8], flags: u32, exclude_parent: i64) -> Result<bool> {
        let (mut actual_flags, name) = if let Some(rest) = arg.strip_prefix(b"^") {
            (flags ^ (UNINTERESTING | BOTTOM), rest)
        } else {
            (flags, arg)
        };
        actual_flags &= !0;
        let Some(oid) = self.resolve_committish(name)? else { return Ok(false) };
        if self.options.exclude_promisor_objects
            && self.object_kind(&oid)?.is_none()
            && crate::promisor::is_promisor_object(self.odb, &oid)?
        {
            if self.options.ignore_missing || self.options.do_not_die_on_missing_objects {
                return Ok(false);
            }
            return Ok(true);
        }
        let Some(commit) = self.peel_to_commit(oid)? else { return Ok(false) };
        let Some(data) = self.commit_info_with_graph(commit)? else { return Ok(false) };
        if exclude_parent != 0 && exclude_parent > data.parents.len() as i64 {
            return Ok(false);
        }
        for (number, parent) in data.parents.iter().enumerate() {
            let number = number as i64 + 1;
            if exclude_parent != 0 && number != exclude_parent {
                continue;
            }
            let Some(kind) = self.object_kind(parent)? else {
                if self.options.ignore_missing {
                    continue;
                }
                return Err(Error::Fatal(format!("bad object {parent}").into_bytes()));
            };
            self.set_flag(*parent, actual_flags);
            self.add_pending_kind(*parent, kind, arg.to_vec(), None, None);
        }
        Ok(true)
    }

    pub fn add_exclude(&mut self, pattern: &[u8]) {
        self.ref_excluded.push(pattern.to_vec());
    }

    pub fn add_exclude_hidden(&mut self, section: &[u8]) -> Result<()> {
        let section = match section {
            b"fetch" | b"receive" | b"uploadpack" => section,
            _ => {
                return Err(Error::Fatal(message([
                    &"unsupported section for hidden refs: " as _,
                    &section as _,
                ])))
            }
        };
        if self.hidden_configured {
            return Err(Error::Fatal(b"--exclude-hidden= passed more than once".to_vec()));
        }
        self.hidden_configured = true;
        let section_key = [section, b".hiderefs"].concat();
        let mut added = Vec::new();
        for entry in self.config.entries() {
            if entry.key == b"transfer.hiderefs" || entry.key == section_key {
                let value = entry.string()?.to_vec();
                if value.is_empty() && entry.value.is_none() {
                    continue;
                }
                let mut trimmed = value;
                while trimmed.last() == Some(&b'/') {
                    trimmed.pop();
                }
                added.push(trimmed);
            }
        }
        self.hidden_refs.extend(added);
        Ok(())
    }

    fn clear_ref_exclusions(&mut self) {
        self.ref_excluded.clear();
        self.hidden_refs.clear();
        self.hidden_configured = false;
    }

    fn strip_namespace<'b>(&self, name: &'b [u8]) -> &'b [u8] {
        let Some(namespace) = self.environment.get("GIT_NAMESPACE") else { return name };
        let namespace = std::os::unix::ffi::OsStrExt::as_bytes(namespace);
        if namespace.is_empty() {
            return name;
        }
        let mut prefix = b"refs/namespaces/".to_vec();
        prefix.extend_from_slice(namespace);
        prefix.push(b'/');
        name.strip_prefix(prefix.as_slice()).unwrap_or(name)
    }

    fn ref_is_hidden(&self, refname: &[u8], refname_full: &[u8]) -> bool {
        for pattern in self.hidden_refs.iter().rev() {
            let mut match_slice = pattern.as_slice();
            let negated = match_slice.first() == Some(&b'!');
            if negated {
                match_slice = &match_slice[1..];
            }
            let subject = if match_slice.first() == Some(&b'^') {
                match_slice = &match_slice[1..];
                refname_full
            } else {
                refname
            };
            if let Some(rest) = subject.strip_prefix(match_slice)
                && (rest.is_empty() || rest[0] == b'/')
            {
                return !negated;
            }
        }
        false
    }

    fn ref_excluded(&self, name: &[u8]) -> bool {
        for pattern in &self.ref_excluded {
            if wildmatch::matches(pattern, name, wildmatch::Flags::default()) {
                return true;
            }
        }
        let stripped = self.strip_namespace(name);
        self.ref_is_hidden(stripped, name)
    }

    pub fn add_all_refs(&mut self, flags: u32) -> Result<()> {
        self.add_ref_set(PseudoRef::All, None, flags)
    }

    pub fn add_branch_refs(&mut self, pattern: Option<&[u8]>, flags: u32) -> Result<()> {
        self.add_ref_set(PseudoRef::Branches, pattern, flags)
    }

    pub fn add_tag_refs(&mut self, pattern: Option<&[u8]>, flags: u32) -> Result<()> {
        self.add_ref_set(PseudoRef::Tags, pattern, flags)
    }

    pub fn add_remote_refs(&mut self, pattern: Option<&[u8]>, flags: u32) -> Result<()> {
        self.add_ref_set(PseudoRef::Remotes, pattern, flags)
    }

    pub fn add_glob_refs(&mut self, pattern: &[u8], flags: u32) -> Result<()> {
        self.add_ref_set(PseudoRef::All, Some(pattern), flags).map(|()| {
            let _ = &pattern;
        })
    }

    fn add_ref_set(&mut self, kind: PseudoRef, pattern: Option<&[u8]>, flags: u32) -> Result<()> {
        self.rev_input_given = true;
        if kind != PseudoRef::All && self.hidden_configured {
            let name = match kind {
                PseudoRef::Branches => "--branches",
                PseudoRef::Tags => "--tags",
                PseudoRef::Remotes => "--remotes",
                PseudoRef::All => "--all",
            };
            return Err(Error::Failed {
                message: format!("options '--exclude-hidden' and '{name}' cannot be used together").into_bytes(),
                status: 129,
            });
        }
        let ref_paranoia = self.environment.flag("GIT_REF_PARANOIA", true)?;
        match (kind, pattern) {
            (PseudoRef::All, Some(pattern)) => {
                let real = normalize_glob_pattern(pattern, b"");
                let all = self.refs.list_advertised(b"refs/", ref_paranoia)?;
                for reference in all {
                    if !wildmatch::matches(&real, &reference.name, wildmatch::Flags::default()) {
                        continue;
                    }
                    if self.ref_excluded(&reference.name) {
                        continue;
                    }
                    let name = reference.name.clone();
                    self.add_pending_oid(&name, reference.oid, flags, None, None)?;
                }
            }
            (PseudoRef::All, None) => {
                let all = self.refs.list_advertised(b"refs/", ref_paranoia)?;
                for reference in all {
                    if self.ref_excluded(&reference.name) {
                        continue;
                    }
                    let name = reference.name.clone();
                    self.add_pending_oid(&name, reference.oid, flags, None, None)?;
                }
                if let Resolution::Found { oid, .. } = self.refs.resolve(b"HEAD")?
                    && !self.ref_excluded(b"HEAD")
                {
                    self.add_pending_oid(b"HEAD", oid, flags, None, None)?;
                }
            }
            (kind, pattern) => {
                let prefix: &[u8] = match kind {
                    PseudoRef::Branches => b"refs/heads/",
                    PseudoRef::Tags => b"refs/tags/",
                    PseudoRef::Remotes => b"refs/remotes/",
                    PseudoRef::All => b"",
                };
                let real = pattern.map(|pattern| normalize_glob_pattern(pattern, prefix));
                let all = self.refs.list_advertised(prefix, ref_paranoia)?;
                for reference in all {
                    if let Some(real) = &real
                        && !wildmatch::matches(real, &reference.name, wildmatch::Flags::default())
                    {
                        continue;
                    }
                    if reference.name.len() <= prefix.len() {
                        continue;
                    }
                    let display = reference.name[prefix.len()..].to_vec();
                    if self.ref_excluded(&display) {
                        continue;
                    }
                    self.add_pending_oid(&display, reference.oid, flags, None, None)?;
                }
            }
        }
        self.clear_ref_exclusions();
        Ok(())
    }

    pub fn add_indexed_objects(&mut self, flags: u32) -> Result<()> {
        self.rev_input_given = true;
        let path = crate::index::Index::path(self.repository, self.environment, self.directory);
        let index = if path.exists() {
            crate::index::Index::read(&path, self.odb.hash(), self.refs.notices())?
        } else {
            crate::index::Index::empty(self.odb.hash())
        };
        for entry in index.entries() {
            if entry.mode == crate::tree::Mode::GITLINK {
                continue;
            }
            if entry.stage != crate::index::Stage::Merged {
                continue;
            }
            self.set_flag(entry.oid, flags | NOT_USER_GIVEN_FLAG);
            self.add_pending_kind(
                entry.oid,
                ObjectKind::Blob,
                Vec::new(),
                Some(entry.path.clone()),
                None,
            );
            let _ = flags;
        }
        if let Some(data) = index.extension(*b"TREE")
            && let Some(tree) = crate::cache_tree::CacheTree::read(data, self.odb.hash())?
        {
            let mut path = Vec::new();
            self.add_cache_tree(&tree, &mut path, flags)?;
        }
        Ok(())
    }

    fn add_cache_tree(&mut self, tree: &crate::cache_tree::CacheTree, path: &mut Vec<u8>, flags: u32) -> Result<()> {
        if tree.entry_count() >= 0 {
            let oid = tree.oid();
            self.set_flag(oid, flags | NOT_USER_GIVEN_FLAG);
            let display = if path.is_empty() { Vec::new() } else { path.clone() };
            self.add_pending_kind(oid, ObjectKind::Tree, Vec::new(), Some(display), Some(0o040000));
        }
        let base = path.len();
        for (name, child) in tree.children() {
            if !path.is_empty() {
                path.push(b'/');
            }
            path.extend_from_slice(name);
            self.add_cache_tree(child, path, flags)?;
            path.truncate(base);
        }
        Ok(())
    }

    pub fn add_alternate_refs(&mut self, flags: u32) -> Result<()> {
        let primary_common = crate::config::real_path(&self.repository.common_dir).ok();
        let alternates = self.odb.alternates();
        for alternate in alternates {
            let bytes = alternate.as_os_str().as_bytes();
            let Some(base) = bytes.strip_suffix(b"/objects") else { continue };
            let repo_dir = PathBuf::from(OsStr::from_bytes(base));
            if !repo_dir.join("refs").is_dir() {
                continue;
            }
            if repo_dir.join("shallow").exists() || repo_dir.join("info/grafts").exists() {
                continue;
            }
            if let Some(primary) = &primary_common
                && crate::config::real_path(&repo_dir).ok().as_ref() == Some(primary)
            {
                continue;
            }
            let command = setting_string(self.config, "core.alternaterefscommand", "core.alternateRefsCommand")?;
            let prefixes = if command.is_none() {
                setting_string(self.config, "core.alternaterefsprefixes", "core.alternateRefsPrefixes")?
                    .map(|value| split_whitespace_bytes(&value))
            } else {
                None
            };
            let oids = match &command {
                Some(command) => self.read_alternate_refs_command(command, &repo_dir)?,
                None => self.read_alternate_refs_internal(&repo_dir, prefixes.as_deref())?,
            };
            for oid in oids {
                self.add_pending_oid(b".alternate", oid, flags, None, None)?;
            }
        }
        Ok(())
    }

    fn read_alternate_refs_internal(
        &self,
        repo_dir: &Path,
        prefixes: Option<&[Vec<u8>]>,
    ) -> Result<Vec<Oid>> {
        let mut environment = alternate_environment(self.environment);
        environment.set("GIT_DIR", repo_dir.as_os_str());
        let repository = match Repository::discover(&environment, repo_dir)? {
            Discovery::Found(repository) => repository,
            Discovery::NotFound(_) => return Ok(Vec::new()),
        };
        let refs = Refs::open(&repository)?;
        let mut oids = Vec::new();
        for reference in refs.list(b"refs/")? {
            if let Some(prefixes) = prefixes
                && !prefixes.is_empty()
                && !for_each_ref_pattern_matches(prefixes, &reference.name)
            {
                continue;
            }
            oids.push(reference.oid);
        }
        Ok(oids)
    }

    fn read_alternate_refs_command(&self, command: &[u8], repo_dir: &Path) -> Result<Vec<Oid>> {
        let environment = alternate_environment(self.environment);
        let arguments = vec![
            OsString::from_vec(command.to_vec()),
            OsString::from_vec(repo_dir.as_os_str().as_bytes().to_vec()),
        ];
        let mut process = ChildProcess::new(&environment, arguments);
        process.shell = true;
        process.stdout = Stream::Pipe;
        let mut running = match process.start(self.odb.notices()) {
            Ok(running) => running,
            Err(_) => return Ok(Vec::new()),
        };
        let exchange = running.exchange(b"");
        let _ = running.finish();
        let output = exchange.output;
        let mut oids = Vec::new();
        let mut at = 0usize;
        while at < output.len() {
            let end = output[at..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(output.len(), |offset| at + offset);
            let line = &output[at..end];
            at = if end < output.len() { end + 1 } else { end };
            let Some(oid) = Oid::from_hex(self.odb.hash(), line) else {
                let mut text = b"invalid line while parsing alternate refs: ".to_vec();
                text.extend_from_slice(line);
                self.odb.notices().warning(text);
                break;
            };
            oids.push(oid);
        }
        Ok(oids)
    }

    /// Upstream `prepare_to_use_bloom_filter`: derive changed-path keys from the pathspec.
    fn prepare_bloom_filters(&mut self) -> Result<()> {
        if self.initial_commits.is_empty() {
            return Ok(());
        }
        let allowed = Magic::FROM_TOP
            .union(Magic::MAX_DEPTH)
            .union(Magic::LITERAL)
            .union(Magic::GLOB)
            .union(Magic::ATTR);
        if !self.prune_data.magic.without(allowed).is_empty() {
            return Ok(());
        }
        for item in &self.prune_data.items {
            if !item.magic.without(allowed).is_empty() {
                return Ok(());
            }
        }
        let Some(graph) = self.graph() else { return Ok(()) };
        let Some(settings) = graph.get_bloom_filter_settings().copied() else { return Ok(()) };
        if self.prune_data.items.is_empty() {
            return Ok(());
        }
        let mut keyvecs = Vec::with_capacity(self.prune_data.items.len());
        for item in &self.prune_data.items {
            let pattern = &item.pattern;
            let mut len = item.nowildcard_len;
            if len != pattern.len() {
                while len > 0 && pattern[len - 1] != b'/' {
                    len -= 1;
                }
            }
            if len > 0 && pattern[len - 1] == b'/' {
                len -= 1;
            }
            if len == 0 {
                return Ok(());
            }
            keyvecs.push(crate::bloom::bloom_keyvec_new(&pattern[..len], &settings));
        }
        self.bloom_settings = Some(settings);
        self.bloom_keyvecs = keyvecs;
        self.bloom_active = true;
        Ok(())
    }

    /// Upstream `check_maybe_different_in_bloom_filter`.
    fn check_maybe_different(&mut self, oid: Oid) -> Result<BloomLookup> {
        let configured = commit_graph::get_changed_paths_version(self.config)?;
        let result = {
            let Some(settings) = self.bloom_settings else { return Ok(BloomLookup::NotInGraph) };
            let Some(graph) = self.graph() else { return Ok(BloomLookup::NotInGraph) };
            let Some(pos) = graph.find_position(&oid) else { return Ok(BloomLookup::NotInGraph) };
            if let Some(filter) = graph.bloom_filter_at(pos, self.odb.notices())
                && filter.len != 0
                && (configured < 0 || i64::from(filter.version) == configured)
            {
                let mut maybe = false;
                for keyvec in &self.bloom_keyvecs {
                    if crate::bloom::bloom_filter_contains_vec(&filter, keyvec, &settings)
                        .unwrap_or(false)
                    {
                        maybe = true;
                        break;
                    }
                }
                if maybe { BloomLookup::Maybe } else { BloomLookup::DefinitelyNot }
            } else {
                BloomLookup::NoFilter
            }
        };
        match result {
            BloomLookup::NoFilter => self.bloom_not_present += 1,
            BloomLookup::Maybe => self.bloom_maybe += 1,
            BloomLookup::DefinitelyNot => self.bloom_definitely_not += 1,
            BloomLookup::NotInGraph => {}
        }
        Ok(result)
    }

    /// Consult the changed-path filter where `try_to_simplify_commit` would.
    fn bloom_before_simplify(&mut self, commit: Oid) -> Result<()> {
        if !self.bloom_active || !self.options.prune {
            return Ok(());
        }
        let Some(&at) = self.index.get(&commit) else { return Ok(()) };
        if !self.nodes[at].present {
            return Ok(());
        }
        let parents = self.nodes[at].parents.clone();
        if parents.is_empty() {
            if self.check_maybe_different(commit)? == BloomLookup::Maybe {
                let tree = self.nodes[at].tree;
                let kind = self.trees_differ(Oid::null(self.odb.hash()), tree)?;
                if kind == 0 {
                    self.bloom_false_positive += 1;
                }
            }
            return Ok(());
        }
        if !self.options.dense && parents.len() == 1 {
            return Ok(());
        }
        if self.check_maybe_different(commit)? == BloomLookup::Maybe {
            let parent = parents[0];
            let commit_tree = self.nodes[at].tree;
            let parent_tree = self
                .index
                .get(&parent)
                .map(|&pat| (self.nodes[pat].present, self.nodes[pat].tree));
            if let Some((true, parent_tree)) = parent_tree {
                let kind = self.trees_differ(parent_tree, commit_tree)?;
                if kind == 0 {
                    self.bloom_false_positive += 1;
                }
            }
        }
        Ok(())
    }

    /// Upstream `add_reflogs_to_pending`: every object named old or new by any reflog entry.
    pub fn add_reflogs_to_pending(&mut self, flags: u32) -> Result<()> {
        self.rev_input_given = true;
        let names = self.refs.reflog_names()?;
        for name in names {
            let Some(log) = self.refs.reflog(&name)? else { continue };
            let mut warned = false;
            for entry in &log.entries {
                for oid in [entry.old, entry.new] {
                    if oid.is_null() {
                        continue;
                    }
                    let info = match self.odb.info(&oid) {
                        Ok(info) => info,
                        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                        Err(ReadError::Failed(error)) => return Err(error),
                    };
                    let Some(info) = info else {
                        if !warned {
                            let mut text = b"reflog of '".to_vec();
                            text.extend_from_slice(&name);
                            text.extend_from_slice(b"' references pruned commits");
                            self.odb.notices().warning(text);
                            warned = true;
                        }
                        continue;
                    };
                    self.set_flag(oid, flags);
                    self.add_pending_kind(oid, info.kind, Vec::new(), None, None);
                }
            }
        }
        Ok(())
    }

    pub fn add_bisect_refs(&mut self, flags: u32) -> Result<()> {
        self.rev_input_given = true;
        let terms_path = self.repository.git_dir.join("BISECT_TERMS");
        let (bad, good) = match std::fs::read(&terms_path) {
            Ok(data) => {
                let mut lines = data.split(|&byte| byte == b'\n');
                let bad = lines.next().unwrap_or_default().to_vec();
                let good = lines
                    .next()
                    .ok_or_else(|| {
                        Error::Fatal(
                            format!("could not read good term from file '{}'", terms_path.display())
                                .into_bytes(),
                        )
                    })?
                    .to_vec();
                if bad.is_empty() {
                    return Err(Error::Fatal(
                        format!("could not read bad term from file '{}'", terms_path.display())
                            .into_bytes(),
                    ));
                }
                (bad, good)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (b"bad".to_vec(), b"good".to_vec())
            }
            Err(error) => {
                return Err(Error::io("could not read file", &terms_path, &error));
            }
        };
        let bad_ref = [b"refs/bisect/".as_slice(), &bad].concat();
        let mut good_prefix = b"refs/bisect/".to_vec();
        good_prefix.extend_from_slice(&good);
        good_prefix.push(b'-');
        let all = self.refs.list(b"refs/bisect/")?;
        for reference in all {
            if reference.name.starts_with(&bad_ref) {
                let name = reference.name.clone();
                self.add_pending_oid(&name, reference.oid, flags, None, None)?;
            } else if reference.name.starts_with(&good_prefix) {
                let name = reference.name.clone();
                self.add_pending_oid(
                    &name,
                    reference.oid,
                    flags ^ (UNINTERESTING | BOTTOM),
                    None,
                    None,
                )?;
            }
        }
        self.options.bisect = true;
        Ok(())
    }

    pub fn find_bisection(
        &mut self,
        find_all: bool,
        first_parent_only: bool,
    ) -> Result<crate::bisect::BisectOutcome> {
        let mut inputs = Vec::new();
        for oid in self.commits.clone() {
            let Some(&at) = self.index.get(&oid) else { continue };
            let node = &self.nodes[at];
            inputs.push(crate::bisect::BisectCommit {
                oid,
                parents: node.parents.clone(),
                treesame: node.flags & TREESAME != 0,
            });
        }
        let mut flags = self.object_flags.clone();
        for (oid, at) in &self.index {
            flags.insert(*oid, self.nodes[*at].flags);
        }
        let outcome = crate::bisect::find_bisection(&inputs, &flags, find_all, first_parent_only);
        self.commits = outcome.entries.iter().map(|entry| entry.oid).collect();
        self.work = self.commits.iter().copied().collect();
        self.bisect_distances.clear();
        for entry in &outcome.entries {
            if let Some(distance) = entry.distance {
                self.bisect_distances.insert(entry.oid, distance);
            }
        }
        Ok(outcome)
    }

    fn node_at(&self, oid: Oid) -> Option<usize> {
        self.index.get(&oid).copied()
    }

    /// Loads a commit node; false when the commit is missing or is not a commit.
    fn load_node(&mut self, oid: Oid, quiet: bool) -> Result<bool> {
        if self.index.contains_key(&oid) {
            return Ok(self.nodes[self.index[&oid]].present);
        }
        let data = match self.commit_info_with_graph(oid) {
            Ok(data) => data,
            Err(Error::Failed { .. }) if quiet => None,
            Err(error) => return Err(error),
        };
        let present = data.is_some();
        let node = match data {
            Some(data) => Node {
                tree: data.tree,
                date: data.date,
                author_date: data.author_date,
                orig_parents: data.parents.clone(),
                parents: data.parents,
                flags: self.object_flags.get(&oid).copied().unwrap_or(0),
                treesame: None,
                simplified: None,
                present: true,
                added: false,
            },
            None => Node {
                tree: Oid::null(oid.kind()),
                date: 0,
                author_date: 0,
                orig_parents: Vec::new(),
                parents: Vec::new(),
                flags: self.object_flags.get(&oid).copied().unwrap_or(0),
                treesame: None,
                simplified: None,
                present: false,
                added: false,
            },
        };
        let at = self.nodes.len();
        self.nodes.push(node);
        self.index.insert(oid, at);
        Ok(present)
    }

    fn node_mut(&mut self, oid: Oid) -> &mut Node {
        let at = self.index[&oid];
        &mut self.nodes[at]
    }

    pub fn odb(&self) -> &'a Odb {
        self.odb
    }

    pub fn flags_of(&self, oid: &Oid) -> u32 {
        self.flags(*oid)
    }

    pub fn set_flags(&mut self, oid: Oid, bits: u32) {
        self.set_flag(oid, bits);
    }

    pub fn set_commit_flags(&mut self, oid: Oid, bits: u32) {
        self.set_flag(oid, bits);
    }

    pub fn clear_flags(&mut self, oid: Oid, bits: u32) {
        self.clear_flag(oid, bits);
    }

    pub fn tree_of(&self, oid: &Oid) -> Option<Oid> {
        self.index.get(oid).and_then(|&at| {
            let node = &self.nodes[at];
            node.present.then_some(node.tree)
        })
    }

    pub fn parents_of(&self, oid: &Oid) -> Vec<Oid> {
        self.index.get(oid).map_or_else(Vec::new, |&at| self.nodes[at].parents.clone())
    }

    pub fn mark_tree_uninteresting_public(&mut self, oid: Oid) -> Result<()> {
        self.mark_tree_uninteresting(oid)
    }

    pub fn set_prune_data(&mut self, pathspec: Pathspec) {
        self.prune_data = pathspec;
    }

    /// Attributes consulted while matching a pruned pathspec's `:(attr:...)` conditions.
    pub fn set_prune_attrs(&mut self, attrs: AttrLookup<'a>) {
        self.prune_attrs = Some(attrs);
    }

    pub fn max_tree_depth(&self) -> Result<i64> {
        Ok(self.config.integer("core.maxtreedepth")?.unwrap_or(2048))
    }

    pub fn mark_provided_not_user_given(&mut self) {
        for entry in &mut self.objects_pending {
            *self.object_flags.entry(entry.oid).or_insert(0) |= NOT_USER_GIVEN_FLAG;
        }
        for oid in self.commits.clone() {
            if let Some(&at) = self.index.get(&oid) {
                self.nodes[at].flags |= NOT_USER_GIVEN_FLAG;
            }
            *self.object_flags.entry(oid).or_insert(0) |= NOT_USER_GIVEN_FLAG;
        }
    }

    pub fn prepare(&mut self) -> Result<()> {
        if self.prepared {
            return Ok(());
        }
        self.prepared = true;
        self.limited_input = self.options.limited;
        self.runtime_max_count = self.options.max_count;
        self.runtime_skip_count = self.options.skip_count;
        if self.options.simplify_by_decoration {
            return Err(Error::unsupported("--simplify-by-decoration"));
        }
        if self.options.show_notes {
            return Err(Error::Fatal(b"rev-list does not support display of notes".to_vec()));
        }
        if self.reflog.is_some() {
            if self.options.limited {
                return Err(Error::Fatal(
                    b"cannot combine --walk-reflogs with history-limiting options".to_vec(),
                ));
            }
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        for entry in pending {
            self.handle_pending(entry)?;
        }
        if self.options.exclude_promisor_objects {
            let promised = self.odb.promisor_pack_objects().map_err(Error::from)?;
            for oid in promised {
                self.set_flag(oid, UNINTERESTING | SEEN);
            }
        }
        self.prepare_bloom_filters()?;
        if !self.options.unsorted_input {
            self.sort_commits_by_date();
        }
        if self.options.no_walk {
            self.no_walk_mode = true;
            self.commits = self.initial_commits.clone();
            self.prepare_maximal_independent()?;
            self.finish_preparation();
            return Ok(());
        }
        self.limit_list()?;
        if self.options.topo_order {
            let order = self.options.sort_order;
            self.sort_topological(order)?;
        }
        self.prepare_maximal_independent()?;
        if self.options.simplify_merges && self.options.prune {
            self.simplify_merges()?;
        }
        if self.options.children {
            self.set_children();
        }
        self.finish_preparation();
        Ok(())
    }

    fn finish_preparation(&mut self) {
        self.prepared_commits = self.commits.clone();
        self.work = self.commits.iter().copied().collect();
        self.no_walk_mode = self.no_walk_mode || self.options.no_walk;
    }

    fn sort_commits_by_date(&mut self) {
        let mut positioned: Vec<(i64, usize, Oid)> = Vec::new();
        for oid in self.initial_commits.clone() {
            let date = self.index.get(&oid).map_or(0, |&at| self.nodes[at].date);
            positioned.push((date, positioned.len(), oid));
        }
        positioned.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        self.initial_commits = positioned.into_iter().map(|(_, _, oid)| oid).collect();
    }

    fn handle_pending(&mut self, entry: Pending) -> Result<()> {
        let mut oid = entry.oid;
        let mut kind = entry.kind;
        let name = entry.name;
        let mut path = entry.path;
        let mut mode = entry.mode;
        let flags = self.flags(oid);
        while kind == ObjectKind::Tag {
            let object = match self.odb.read(&oid) {
                Ok(Some(object)) => object,
                Ok(None) => break,
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            let Some(tag) = Tag::parse(&oid, &object.data)? else {
                return Err(Error::Fatal(format!("bad tag object {oid}").into_bytes()));
            };
            if self.options.tag_objects && flags & UNINTERESTING == 0 {
                self.objects_pending.push(Pending {
                    oid,
                    kind: ObjectKind::Tag,
                    name: tag.name,
                    path: None,
                    mode: None,
                });
            }
            oid = tag.target;
            kind = tag.kind;
            path = None;
            mode = None;
            self.set_flag(oid, flags);
            let present = self.object_kind(&oid)?;
            if let Some(actual) = present
                && actual != kind
            {
                return Err(Error::Fatal(
                    format!(
                        "object {oid} is a {}, not a {}",
                        actual.name(),
                        kind.name()
                    )
                    .into_bytes(),
                ));
            }
            if present.is_none() {
                if self.options.ignore_missing_links || flags & UNINTERESTING != 0 {
                    return Ok(());
                }
                if self.options.do_not_die_on_missing_objects {
                    if self.missing_commit_set.insert(oid) {
                        self.missing_commits.push(oid);
                    }
                    return Ok(());
                }
                return Err(Error::Fatal(format!("bad object {oid}").into_bytes()));
            }
            let _ = &name;
        }
        match kind {
            ObjectKind::Commit => {
                if !self.load_node(oid, false)? {
                    if self.options.do_not_die_on_missing_objects {
                        if self.missing_commit_set.insert(oid) {
                            self.missing_commits.push(oid);
                        }
                        return Ok(());
                    }
                    return Err(Error::Fatal(message([&"unable to parse commit " as _, &name as _])));
                }
                self.set_flag(oid, SEEN);
                self.set_flag(oid, flags);
                if !name.is_empty() {
                    self.sources.entry(oid).or_insert(name);
                }
                if flags & UNINTERESTING != 0 {
                    self.mark_parents_uninteresting(oid)?;
                    self.options.limited = true;
                    self.limited_input = true;
                }
                if !self.initial_commits.contains(&oid) {
                    self.initial_commits.push(oid);
                }
                Ok(())
            }
            ObjectKind::Tree => {
                if !self.options.tree_objects {
                    return Ok(());
                }
                if flags & UNINTERESTING != 0 {
                    self.mark_tree_contents_uninteresting(oid)?;
                    return Ok(());
                }
                self.objects_pending.push(Pending { oid, kind, name, path, mode });
                Ok(())
            }
            ObjectKind::Blob => {
                if !self.options.blob_objects || flags & UNINTERESTING != 0 {
                    return Ok(());
                }
                self.objects_pending.push(Pending { oid, kind, name, path, mode });
                Ok(())
            }
            ObjectKind::Tag => Ok(()),
        }
    }

    pub(super) fn mark_tree_uninteresting(&mut self, oid: Oid) -> Result<()> {
        if self.flags(oid) & UNINTERESTING != 0 {
            return Ok(());
        }
        self.set_flag(oid, UNINTERESTING);
        self.mark_tree_contents_uninteresting(oid)
    }

    fn mark_tree_contents_uninteresting(&mut self, oid: Oid) -> Result<()> {
        let object = match self.odb.read(&oid) {
            Ok(Some(object)) => object,
            Ok(None) => return Ok(()),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        if object.kind != ObjectKind::Tree {
            return Ok(());
        }
        for entry in crate::tree::entries(&object.data, oid.kind()) {
            let entry = entry?;
            if entry.mode.is_directory() {
                self.mark_tree_uninteresting(entry.oid)?;
            } else if entry.mode.object_kind() == ObjectKind::Blob {
                self.set_flag(entry.oid, UNINTERESTING);
            }
        }
        Ok(())
    }

    fn mark_parents_uninteresting(&mut self, oid: Oid) -> Result<()> {
        let parents = match self.node_at(oid) {
            Some(at) => self.nodes[at].parents.clone(),
            None => Vec::new(),
        };
        let mut stack: Vec<Oid> = Vec::new();
        for parent in parents {
            self.mark_one_parent_uninteresting(parent, &mut stack)?;
            if self.options.exclude_first_parent_only {
                break;
            }
        }
        while let Some(parent) = stack.pop() {
            self.mark_one_parent_uninteresting(parent, &mut stack)?;
        }
        Ok(())
    }

    fn mark_one_parent_uninteresting(&mut self, oid: Oid, stack: &mut Vec<Oid>) -> Result<()> {
        if self.flags(oid) & UNINTERESTING != 0 {
            return Ok(());
        }
        self.set_flag(oid, UNINTERESTING);
        if !self.load_node(oid, true)? {
            return Ok(());
        }
        let parents = self.node_mut(oid).parents.clone();
        for parent in parents {
            stack.push(parent);
            if self.options.exclude_first_parent_only {
                break;
            }
        }
        Ok(())
    }

    fn limit_list(&mut self) -> Result<()> {
        self.options.limited = true;
        let mut context = LimitWalk::new(self);
        context.run()?;
        Ok(())
    }

    fn prepare_maximal_independent(&mut self) -> Result<()> {
        if !self.options.maximal_only {
            return Ok(());
        }
        for &oid in &self.initial_commits {
            if self.node_flags(&oid) & UNINTERESTING != 0 {
                return Ok(());
            }
        }
        let blocked = {
            let o = &self.options;
            o.limited
                || o.topo_order
                || o.first_parent_only
                || o.reverse
                || o.max_count >= 0
                || o.skip_count >= 0
                || o.min_age != -1
                || o.max_age != -1
                || o.min_parents > 0
                || o.max_parents >= 0
                || !self.prune_data.items.is_empty()
                || o.count
                || o.left_right
                || o.boundary != 0
                || o.tag_objects
                || o.tree_objects
                || o.blob_objects
                || o.filter_given
                || o.verbose_header
                || o.rewrite_parents
                || o.print_parents
                || o.edge_hint
                || o.unpacked
                || o.no_kept_objects
                || o.graph
                || o.children
        };
        if blocked {
            return Ok(());
        }
        let heads = self.commits.clone();
        let reduced = self.walk.reduce(&heads)?;
        self.commits = reduced;
        self.no_walk_mode = true;
        self.options.no_walk = true;
        Ok(())
    }
}

/// The limited walk: pops commits newest-date first, marks parents, simplifies and filters.
struct LimitWalk<'a, 'b> {
    rev: &'b mut Revision<'a>,
    queue: PrioQueue<QueueEntry>,
    slop: i32,
    date: i64,
    interesting_cache: Option<Oid>,
    newlist: Vec<Oid>,
}

#[derive(Clone, Copy, Debug)]
struct QueueEntry {
    date: i64,
    oid: Oid,
}

impl PartialOrd for QueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for QueueEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.date.cmp(&self.date)
    }
}
impl PartialEq for QueueEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}
impl Eq for QueueEntry {}

impl<'a, 'b> LimitWalk<'a, 'b> {
    fn new(rev: &'b mut Revision<'a>) -> Self {
        Self {
            rev,
            queue: PrioQueue::new(),
            slop: 5,
            date: TIME_MAX,
            interesting_cache: None,
            newlist: Vec::new(),
        }
    }

    fn queue_oid(&mut self, oid: Oid) {
        let date = self.rev.index.get(&oid).map_or(0, |&at| self.rev.nodes[at].date);
        self.queue.push(QueueEntry { date, oid });
    }

    fn run(&mut self) -> Result<()> {
        if self.rev.options.ancestry_path {
            for oid in self.rev.options.ancestry_path_bottoms.clone() {
                self.rev.set_flag(oid, ANCESTRY_PATH);
            }
        }
        let initial = self.rev.initial_commits.clone();
        for oid in initial {
            self.queue_oid(oid);
        }
        while let Some(entry) = self.queue.pop() {
            let commit = entry.oid;
            if self.interesting_cache == Some(commit) {
                self.interesting_cache = None;
            }
            if self.rev.options.max_age != -1 && entry.date < self.rev.options.max_age {
                self.rev.set_flag(commit, UNINTERESTING);
            }
            self.process_parents(commit)?;
            if self.rev.flags(commit) & UNINTERESTING != 0 {
                self.rev.mark_parents_uninteresting(commit)?;
                self.slop = self.still_interesting(self.date, self.slop);
                if self.slop != 0 {
                    continue;
                }
                break;
            }
            if self.rev.options.min_age != -1 && self.rev.nodes[self.rev.index[&commit]].date > self.rev.options.min_age {
                continue;
            }
            if self.rev.options.max_age_as_filter != -1
                && self.rev.nodes[self.rev.index[&commit]].date < self.rev.options.max_age_as_filter
            {
                continue;
            }
            self.date = self.rev.nodes[self.rev.index[&commit]].date;
            self.newlist.push(commit);
        }
        if self.rev.options.cherry_pick || self.rev.options.cherry_mark {
            super::cherry::cherry_pick_list(self.rev, &mut self.newlist)?;
        }
        if self.rev.options.left_only || self.rev.options.right_only {
            self.limit_left_right();
        }
        if self.rev.options.ancestry_path {
            self.limit_to_ancestry()?;
        }
        if self.rev.options.prune
            && self.rev.options.dense
            && !self.rev.options.simplify_history
            && !self.rev.options.first_parent_only
        {
            let list = self.newlist.clone();
            for commit in list {
                let flags = self.rev.flags(commit);
                if flags & (UNINTERESTING | TREESAME) != 0 {
                    continue;
                }
                self.rev.update_treesame(commit)?;
            }
        }
        self.rev.commits = self.newlist.clone();
        Ok(())
    }

    fn still_interesting(&mut self, date: i64, slop: i32) -> i32 {
        let Some(peek) = self.queue.peek() else { return 0 };
        if date <= peek.date {
            return 5;
        }
        if let Some(cached) = self.interesting_cache
            && self.rev.flags(cached) & UNINTERESTING == 0
        {
            return 5;
        }
        for entry in self.queue.iter() {
            if self.rev.flags(entry.oid) & UNINTERESTING == 0 {
                self.interesting_cache = Some(entry.oid);
                return 5;
            }
        }
        let _ = slop;
        slop - 1
    }

    fn limit_left_right(&mut self) {
        let list = std::mem::take(&mut self.newlist);
        for commit in list {
            let flags = self.rev.flags(commit);
            if self.rev.options.right_only {
                if flags & SYMMETRIC_LEFT != 0 {
                    self.rev.set_flag(commit, SHOWN);
                }
            } else if flags & SYMMETRIC_LEFT == 0 {
                self.rev.set_flag(commit, SHOWN);
            }
            self.newlist.push(commit);
        }
    }

    fn limit_to_ancestry(&mut self) -> Result<()> {
        let mut bottoms = Vec::new();
        for bottom in self.rev.options.ancestry_path_bottoms.clone() {
            let Some(commit) = self.rev.peel_to_commit(bottom)? else {
                return Err(Error::Failed {
                    message: format!("could not get commit for --ancestry-path argument {bottom}")
                        .into_bytes(),
                    status: 128,
                });
            };
            bottoms.push(commit);
        }
        if self.rev.options.ancestry_path_implicit_bottoms {
            for &commit in &self.rev.initial_commits {
                if self.rev.flags(commit) & BOTTOM != 0 {
                    bottoms.push(commit);
                }
            }
            if bottoms.is_empty() {
                return Err(Error::Fatal(
                    b"--ancestry-path given but there are no bottom commits".to_vec(),
                ));
            }
        }
        for &bottom in &bottoms {
            let flags = self.rev.flags(bottom);
            self.rev.set_flag(bottom, flags | TMP_MARK);
        }
        let mut reversed = self.newlist.clone();
        reversed.reverse();
        loop {
            let mut progress = false;
            for &commit in &reversed {
                let flags = self.rev.flags(commit);
                if flags & (TMP_MARK | UNINTERESTING) != 0 {
                    continue;
                }
                let parents = self.rev.nodes[self.rev.index[&commit]].parents.clone();
                if parents.iter().any(|parent| self.rev.flags(*parent) & TMP_MARK != 0) {
                    self.rev.set_flag(commit, TMP_MARK);
                    progress = true;
                }
            }
            if !progress {
                break;
            }
        }
        for &commit in &self.newlist {
            let flags = self.rev.flags(commit);
            if flags & (TMP_MARK | ANCESTRY_PATH) == 0 {
                self.rev.set_flag(commit, UNINTERESTING);
            }
        }
        for &commit in &self.newlist {
            self.rev.clear_flag(commit, TMP_MARK | ANCESTRY_PATH);
        }
        for &bottom in &bottoms {
            let flags = self.rev.flags(bottom);
            self.rev.set_flag(bottom, flags & !(TMP_MARK | ANCESTRY_PATH));
        }
        Ok(())
    }

    fn process_parents(&mut self, commit: Oid) -> Result<()> {
        if self.rev.node_mut(commit).added {
            return Ok(());
        }
        if self.rev.options.do_not_die_on_missing_objects && self.rev.missing_commit_set.contains(&commit) {
            return Ok(());
        }
        self.rev.node_mut(commit).added = true;
        if self.rev.flags(commit) & UNINTERESTING != 0 {
            let parents = self.rev.node_mut(commit).parents.clone();
            for parent in parents {
                self.rev.set_flag(parent, UNINTERESTING | CHILD_VISITED);
                let present = self.rev.load_node(parent, true)?;
                if !present {
                    if self.rev.options.exclude_first_parent_only {
                        break;
                    }
                    continue;
                }
                let grandparents = self.rev.nodes[self.rev.index[&parent]].parents.clone();
                if !grandparents.is_empty() {
                    self.rev.mark_parents_uninteresting(parent)?;
                }
                if self.rev.flags(parent) & SEEN != 0 {
                    if self.rev.options.exclude_first_parent_only {
                        break;
                    }
                    continue;
                }
                self.rev.set_flag(parent, SEEN | NOT_USER_GIVEN_FLAG);
                self.queue_oid(parent);
                if self.rev.options.exclude_first_parent_only {
                    break;
                }
            }
            return Ok(());
        }
        self.rev.bloom_before_simplify(commit)?;
        self.rev.try_to_simplify_commit(commit)?;
        if self.rev.options.no_walk {
            return Ok(());
        }
        let flags = self.rev.flags(commit);
        let pass_flags = flags & (SYMMETRIC_LEFT | ANCESTRY_PATH);
        let mut parents = self.rev.node_mut(commit).parents.clone();
        if self.rev.options.first_parent_only {
            parents.truncate(1);
        }
        for parent in parents {
            let gently = self.rev.options.ignore_missing_links
                || self.rev.options.exclude_promisor_objects
                || self.rev.options.do_not_die_on_missing_objects;
            let present = self.rev.load_node(parent, gently)?;
            if !present {
                if self.rev.options.exclude_promisor_objects
                    && crate::promisor::is_promisor_object(self.rev.odb, &parent)?
                {
                    if self.rev.options.first_parent_only {
                        break;
                    }
                    continue;
                }
                if self.rev.options.do_not_die_on_missing_objects {
                    if self.rev.missing_commit_set.insert(parent) {
                        self.rev.missing_commits.push(parent);
                    }
                } else {
                    if let Some(kind) = self.rev.object_kind(&parent)?
                        && kind != ObjectKind::Commit
                    {
                        return Err(Error::Fatal(
                            format!("object {parent} is a {}, not a commit", kind.name())
                                .into_bytes(),
                        ));
                    }
                    return Err(Error::Fatal(
                        b"Failed to traverse parents of commit".to_vec(),
                    ));
                }
            }
            let current = self.rev.flags(parent);
            self.rev.set_flag(parent, current | pass_flags | CHILD_VISITED);
            if current & SEEN == 0 {
                self.rev.set_flag(parent, SEEN | NOT_USER_GIVEN_FLAG);
                self.queue_oid(parent);
            }
        }
        Ok(())
    }
}

/// Splits revision input from standard input into lines without the trailing newline or CR.
pub fn stdin_lines(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < bytes.len() {
        let end = bytes[start..].iter().position(|&byte| byte == b'\n').map_or(bytes.len(), |at| start + at);
        let mut line = &bytes[start..end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        lines.push(line.to_vec());
        if end == bytes.len() {
            break;
        }
        start = end + 1;
    }
    lines
}

fn setting_string(config: &Config, key: &str, spelling: &str) -> Result<Option<Vec<u8>>> {
    let Some(entry) = config.get(key) else { return Ok(None) };
    if let Some(value) = &entry.value {
        return Ok(Some(value.clone()));
    }
    let refusal = match &entry.origin {
        Origin::File { path, line } => message([
            &"bad config variable '" as _,
            &spelling as _,
            &"' in file '" as _,
            &&**path as _,
            &format!("' at line {line}") as _,
        ]),
        Origin::Stdin { line } => message([
            &"bad config variable '" as _,
            &spelling as _,
            &format!("' in standard input at line {line}") as _,
        ]),
        Origin::Blob { name, line } => message([
            &"bad config variable '" as _,
            &spelling as _,
            &"' in blob '" as _,
            &&**name as _,
            &format!("' at line {line}") as _,
        ]),
        Origin::CommandLine => message([
            &"unable to parse '" as _,
            &spelling as _,
            &"' from command-line config" as _,
        ]),
    };
    let text = message([
        &"missing value for '" as _,
        &spelling as _,
        &"'\nfatal: " as _,
        &refusal as _,
    ]);
    Err(Error::Failed { message: text, status: 128 })
}

fn split_whitespace_bytes(value: &[u8]) -> Vec<Vec<u8>> {
    let mut result = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.iter().position(|&byte| !crate::ctype::is_space(byte)) {
        rest = &rest[start..];
        let end = rest.iter().position(|&byte| crate::ctype::is_space(byte)).unwrap_or(rest.len());
        result.push(rest[..end].to_vec());
        rest = &rest[end..];
    }
    result
}

fn alternate_environment(environment: &Environment) -> Environment {
    let mut alternate = environment.clone();
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
    ] {
        alternate.remove(name);
    }
    alternate
}

fn for_each_ref_pattern_matches(patterns: &[Vec<u8>], name: &[u8]) -> bool {
    let flags = wildmatch::Flags { ignore_case: false, pathname: true };
    for pattern in patterns {
        let plen = pattern.len();
        if plen <= name.len()
            && name.starts_with(pattern)
            && (name.len() == plen || name[plen] == b'/' || pattern.last() == Some(&b'/'))
        {
            return true;
        }
        if wildmatch::matches(pattern, name, flags) {
            return true;
        }
    }
    false
}

fn find_last_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).rev().find(|&at| &haystack[at..at + needle.len()] == needle)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub(super) fn normalize_glob_pattern(pattern: &[u8], prefix: &[u8]) -> Vec<u8> {
    let mut real = Vec::new();
    if prefix.is_empty() {
        if !pattern.starts_with(b"refs/") && pattern != b"HEAD" {
            real.extend_from_slice(b"refs/");
        }
    } else {
        real.extend_from_slice(prefix);
    }
    real.extend_from_slice(pattern);
    let has_special = pattern.iter().any(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\'));
    if !has_special {
        if real.last() != Some(&b'/') {
            real.push(b'/');
        }
        real.push(b'*');
    }
    real
}

impl<'a> Revision<'a> {
    pub(super) fn update_treesame(&mut self, commit: Oid) -> Result<()> {
        let at = self.index[&commit];
        if self.nodes[at].parents.len() < 2 {
            return Ok(());
        }
        let parents = self.nodes[at].parents.clone();
        let Some(treesame) = self.nodes[at].treesame.clone() else { return Ok(()) };
        let mut relevant_parents = 0;
        let mut relevant_change = false;
        let mut irrelevant_change = false;
        for (n, &parent) in parents.iter().enumerate() {
            let same = treesame.get(n).copied().unwrap_or(false);
            if self.relevant_commit(parent) {
                relevant_change |= !same;
                relevant_parents += 1;
            } else {
                irrelevant_change |= !same;
            }
        }
        let treesame_flag = if relevant_parents > 0 { !relevant_change } else { !irrelevant_change };
        let flags = self.nodes[at].flags;
        self.nodes[at].flags = if treesame_flag { flags | TREESAME } else { flags & !TREESAME };
        Ok(())
    }

    pub(super) fn relevant_commit(&self, oid: Oid) -> bool {
        let flags = self.flags(oid);
        (flags & (UNINTERESTING | BOTTOM)) != UNINTERESTING
    }

    pub(super) fn sort_topological(&mut self, order: SortOrder) -> Result<()> {
        let list = std::mem::take(&mut self.commits);
        if list.is_empty() {
            return Ok(());
        }
        let mut indegree: HashMap<Oid, usize> = HashMap::new();
        for &oid in &list {
            indegree.insert(oid, 1);
        }
        for &oid in &list {
            for parent in &self.nodes[self.index[&oid]].parents {
                if let Some(value) = indegree.get_mut(parent) {
                    *value += 1;
                }
            }
        }
        #[derive(Clone, Copy)]
        struct Item {
            date: i64,
            oid: Oid,
        }
        impl PartialEq for Item {
            fn eq(&self, other: &Self) -> bool {
                self.cmp(other) == std::cmp::Ordering::Equal
            }
        }
        impl Eq for Item {}
        impl PartialOrd for Item {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for Item {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                other.date.cmp(&self.date)
            }
        }
        let mut queue = PrioQueue::<Item>::new();
        let mut stack: Vec<Oid> = Vec::new();
        let mut tips = Vec::new();
        for &oid in &list {
            if indegree[&oid] == 1 {
                tips.push(oid);
            }
        }
        match order {
            SortOrder::GraphOrder => {
                for oid in tips {
                    stack.push(oid);
                }
                stack.reverse();
            }
            SortOrder::CommitDate => {
                for oid in tips {
                    let date = self.nodes[self.index[&oid]].date;
                    queue.push(Item { date, oid });
                }
            }
            SortOrder::AuthorDate => {
                for oid in tips {
                    let date = self.nodes[self.index[&oid]].author_date;
                    queue.push(Item { date, oid });
                }
            }
        }
        let mut result = Vec::with_capacity(list.len());
        loop {
            let next = match order {
                SortOrder::GraphOrder => stack.pop(),
                _ => queue.pop().map(|item| item.oid),
            };
            let Some(commit) = next else { break };
            let parents = self.nodes[self.index[&commit]].parents.clone();
            for parent in parents {
                if let Some(value) = indegree.get_mut(&parent) {
                    if *value == 0 {
                        continue;
                    }
                    *value -= 1;
                    if *value == 1 {
                        match order {
                            SortOrder::GraphOrder => stack.push(parent),
                            SortOrder::CommitDate => {
                                let date = self.nodes[self.index[&parent]].date;
                                queue.push(Item { date, oid: parent });
                            }
                            SortOrder::AuthorDate => {
                                let date = self.nodes[self.index[&parent]].author_date;
                                queue.push(Item { date, oid: parent });
                            }
                        }
                    }
                }
            }
            indegree.insert(commit, 0);
            result.push(commit);
        }
        self.commits = result;
        Ok(())
    }

    fn set_children(&mut self) {
        let commits = self.commits.clone();
        for commit in commits {
            let parents = self.nodes[self.index[&commit]].parents.clone();
            for parent in parents {
                self.children_of.entry(parent).or_default().insert(0, commit);
            }
        }
    }

    pub fn next_commit(&mut self) -> Result<Option<RevCommit>> {
        if !self.options.reverse {
            return self.next_internal();
        }
        if !self.reversed_once {
            self.reversed_once = true;
            let mut all = Vec::new();
            while let Some(commit) = self.next_internal()? {
                all.push(commit);
            }
            all.reverse();
            self.reversed_commits = Some(all);
            self.reversed_pos = 0;
        }
        let Some(all) = self.reversed_commits.as_ref() else { return Ok(None) };
        let Some(commit) = all.get(self.reversed_pos).cloned() else { return Ok(None) };
        self.reversed_pos += 1;
        Ok(Some(commit))
    }

    fn make_commit(&self, oid: Oid) -> RevCommit {
        let node = &self.nodes[self.index[&oid]];
        RevCommit {
            oid,
            tree: node.tree,
            date: node.date,
            flags: node.flags,
            parents: node.parents.clone(),
            orig_parents: node.orig_parents.clone(),
            children: self.children_of.get(&oid).cloned().unwrap_or_default(),
            saved_parents: self.saved_parents.get(&oid).cloned(),
            present: node.present,
            bisect_distance: self.bisect_distances.get(&oid).copied(),
        }
    }

    fn next_internal(&mut self) -> Result<Option<RevCommit>> {
        self.got_revision = true;
        if self.boundary_stage == 2 {
            return self.pop_boundary();
        }
        let mut commit: Option<Oid> = None;
        if self.runtime_max_count != 0 {
            commit = self.get_revision_1()?;
            if commit.is_some() {
                while self.runtime_skip_count > 0 {
                    self.runtime_skip_count -= 1;
                    match self.get_revision_1()? {
                        Some(next) => commit = Some(next),
                        None => {
                            commit = None;
                            break;
                        }
                    }
                }
            }
            if self.runtime_max_count > 0 {
                self.runtime_max_count -= 1;
            }
        }
        if let Some(oid) = commit {
            self.set_flag(oid, SHOWN);
        }
        if self.options.boundary == 0 {
            return Ok(commit.map(|oid| self.make_commit(oid)));
        }
        let Some(oid) = commit else {
            self.boundary_stage = 2;
            self.create_boundary_commit_list()?;
            return self.pop_boundary();
        };
        let parents = self.nodes[self.index[&oid]].parents.clone();
        for parent in parents {
            let _ = self.load_node(parent, true)?;
            let flags = self.flags(parent);
            if flags & (CHILD_SHOWN | SHOWN) != 0 {
                continue;
            }
            self.set_flag(parent, CHILD_SHOWN);
            if !self.boundary_commits.contains(&parent) {
                self.boundary_commits.push(parent);
            }
        }
        Ok(Some(self.make_commit(oid)))
    }

    fn pop_boundary(&mut self) -> Result<Option<RevCommit>> {
        let Some(oid) = self.boundary_queue.pop_front() else { return Ok(None) };
        self.set_flag(oid, SHOWN);
        Ok(Some(self.make_commit(oid)))
    }

    fn create_boundary_commit_list(&mut self) -> Result<()> {
        let candidates = std::mem::take(&mut self.boundary_commits);
        let mut list = Vec::new();
        for oid in candidates {
            let flags = self.flags(oid);
            if flags & CHILD_SHOWN == 0 {
                continue;
            }
            if flags & (SHOWN | BOUNDARY) != 0 {
                continue;
            }
            self.set_flag(oid, BOUNDARY);
            list.insert(0, oid);
        }
        self.commits = list;
        self.sort_topological(self.options.sort_order)?;
        self.boundary_queue = self.commits.iter().copied().collect();
        self.commits = Vec::new();
        Ok(())
    }

    fn get_revision_1(&mut self) -> Result<Option<Oid>> {
        loop {
            let oid = if self.reflog.is_some() {
                let odb = self.odb;
                let entry = match self.reflog.as_mut() {
                    Some(walk) => walk.next(odb)?,
                    None => None,
                };
                let Some(entry) = entry else { return Ok(None) };
                let oid = entry.oid;
                if !self.load_node(oid, false)? {
                    continue;
                }
                self.clear_flag(oid, SHOWN | SEEN);
                if self.options.max_age != -1 && entry.entry.time < self.options.max_age {
                    continue;
                }
                self.reflog_time = Some(entry.entry.time);
                self.try_to_simplify_commit(oid)?;
                oid
            } else {
                let Some(oid) = self.work.pop_front() else { return Ok(None) };
                if self.no_walk_mode {
                    self.bloom_before_simplify(oid)?;
                    self.try_to_simplify_commit(oid)?;
                }
                oid
            };
            if self.simplify_commit(oid)? {
                return Ok(Some(oid));
            }
        }
    }

    pub(super) fn simplify_commit(&mut self, oid: Oid) -> Result<bool> {
        let action = self.get_commit_action(oid)?;
        if action && self.options.prune && self.options.dense && self.want_ancestry() {
            if self.options.full_diff {
                let parents = self.nodes[self.index[&oid]].parents.clone();
                self.saved_parents.entry(oid).or_insert(parents);
            }
            self.rewrite_parents(oid)?;
        }
        Ok(action)
    }

    fn want_ancestry(&self) -> bool {
        self.options.rewrite_parents || self.options.children
    }

    fn get_commit_action(&mut self, oid: Oid) -> Result<bool> {
        let flags = self.node_flags(&oid);
        if flags & SHOWN != 0 {
            return Ok(false);
        }
        if self.options.maximal_only && flags & CHILD_VISITED != 0 {
            return Ok(false);
        }
        if self.options.unpacked && self.is_packed(&oid)? {
            return Ok(false);
        }
        if self.options.no_kept_objects && self.object_in_kept_pack(&oid)? {
            return Ok(false);
        }
        if flags & UNINTERESTING != 0 {
            return Ok(false);
        }
        let node = &self.nodes[self.index[&oid]];
        let date = self.reflog_time.unwrap_or(node.date);
        if self.options.min_age != -1 && date > self.options.min_age {
            return Ok(false);
        }
        if self.options.max_age_as_filter != -1 && date < self.options.max_age_as_filter {
            return Ok(false);
        }
        if self.options.min_parents != 0 || self.options.max_parents >= 0 {
            let n = node.parents.len() as i64;
            if n < self.options.min_parents || (self.options.max_parents >= 0 && n > self.options.max_parents) {
                return Ok(false);
            }
        }
        if self.options.prune && self.options.dense && flags & TREESAME != 0 {
            if !self.want_ancestry() {
                return Ok(false);
            }
            if self.options.show_pulls && flags & PULL_MERGE != 0 {
                return Ok(true);
            }
            let parents = self.nodes[self.index[&oid]].parents.clone();
            let mut relevant = 0;
            for parent in parents {
                if self.relevant_commit(parent) {
                    relevant += 1;
                    if relevant >= 2 {
                        return Ok(true);
                    }
                }
            }
            return Ok(false);
        }
        Ok(true)
    }

    fn is_packed(&self, oid: &Oid) -> Result<bool> {
        match self.odb.packed(oid) {
            Ok(packed) => Ok(packed),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn object_in_kept_pack(&mut self, oid: &Oid) -> Result<bool> {
        if self.options.keep_pack_cache_flags == 0 {
            return Ok(false);
        }
        if self.kept_packs.is_none() {
            let flags = self.options.keep_pack_cache_flags;
            self.kept_packs = Some(crate::packwrite::kept_pack_indices(self.odb, flags)?);
        }
        Ok(self
            .kept_packs
            .as_ref()
            .is_some_and(|packs| packs.iter().any(|index| index.find(oid).is_some())))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BloomLookup {
    NotInGraph,
    NoFilter,
    DefinitelyNot,
    Maybe,
}

impl Drop for Revision<'_> {
    fn drop(&mut self) {
        if !self.bloom_active {
            return;
        }
        let mut object = crate::trace2::json::Object::new();
        object.member(
            "filter_not_present",
            crate::trace2::json::Value::unsigned(u64::from(self.bloom_not_present)),
        );
        object.member(
            "maybe",
            crate::trace2::json::Value::unsigned(u64::from(self.bloom_maybe)),
        );
        object.member(
            "definitely_not",
            crate::trace2::json::Value::unsigned(u64::from(self.bloom_definitely_not)),
        );
        object.member(
            "false_positive",
            crate::trace2::json::Value::unsigned(u64::from(self.bloom_false_positive)),
        );
        let value = object.finish();
        let id = crate::trace2::RepositoryId::of(self.repository);
        crate::trace2::data_json("bloom", Some(id), "statistics", &value);
    }
}
