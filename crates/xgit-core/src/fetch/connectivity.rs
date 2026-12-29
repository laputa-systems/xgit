//! Whether every object reachable from a set of commits is present.
//!
//! Ported from the traversal `check_connected` in upstream `connected.c` and `fetch-pack.c`.
//! The object walk lives in this process instead of starting `git rev-list`.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

use crate::commit_object::Headers;
use crate::environment::Environment;
use crate::fetch_pack::Ref;
use crate::odb::{Odb, ReadError, Tag};
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::revwalk::{Revision, UNINTERESTING};
use crate::shallow::Grafts;
use crate::trace2::{self, RepositoryId};
use crate::tree;
use crate::{Error, Result};

#[derive(Default)]
pub struct Options {
    pub is_deepening_fetch: bool,
    pub allow_promisor: bool,
    pub quiet: bool,
    pub shallow_file: Option<std::path::PathBuf>,
}

/// Upstream `INCREMENTAL_MAX_COMMITS`.
const INCREMENTAL_MAX_COMMITS: u64 = 1000;

/// Upstream `enum connectivity_check_mode` together with the `auto` cutoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectivityCheckMode {
    Full,
    Incremental,
    Auto { max_commits: u64 },
}

impl ConnectivityCheckMode {
    /// Upstream `parse_connectivity_check`, for the value after `--connectivity-check=`. An
    /// unknown mode is left for the caller to refuse.
    pub fn parse(arg: &[u8]) -> Option<Self> {
        if arg == b"full" {
            Some(Self::Full)
        } else if arg == b"incremental" {
            Some(Self::Incremental)
        } else if arg == b"auto" {
            Some(Self::Auto { max_commits: INCREMENTAL_MAX_COMMITS })
        } else {
            let cutoff = arg.strip_prefix(b"auto=")?;
            parse_unsigned(cutoff).map(|max_commits| Self::Auto { max_commits })
        }
    }
}

/// Upstream `git_parse_ulong`: decimal digits that fit in an unsigned long.
fn parse_unsigned(text: &[u8]) -> Option<u64> {
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse::<u64>().ok()
}

/// Upstream `connectivity_check_mode`: the mode the check runs in, warning about an
/// algorithm it does not know. Returns the mode and its spelling for the rev-list child.
pub(crate) fn configured_mode(
    repository: &Repository,
    is_deepening_fetch: bool,
) -> (ConnectivityCheckMode, Vec<u8>) {
    if is_deepening_fetch {
        return (ConnectivityCheckMode::Full, b"full".to_vec());
    }
    let algorithm = repository
        .config
        .get("transfer.connectivitycheck")
        .and_then(|entry| entry.value.clone())
        .unwrap_or_else(|| b"full".to_vec());
    let lowered = algorithm.to_ascii_lowercase();
    if lowered == b"full" {
        (ConnectivityCheckMode::Full, b"full".to_vec())
    } else if lowered == b"incremental" {
        (ConnectivityCheckMode::Incremental, b"incremental".to_vec())
    } else if lowered == b"auto" {
        (
            ConnectivityCheckMode::Auto { max_commits: INCREMENTAL_MAX_COMMITS },
            b"auto".to_vec(),
        )
    } else if let Some(limit) = lowered.strip_prefix(b"auto=").and_then(parse_unsigned) {
        (
            ConnectivityCheckMode::Auto { max_commits: limit },
            format!("auto={limit}").into_bytes(),
        )
    } else {
        let mut line = b"warning: unknown transfer.connectivityCheck algorithm '".to_vec();
        line.extend_from_slice(&algorithm);
        line.extend_from_slice(b"', using 'full'\n");
        if let Some(mut stderr) = crate::system::stderr_file() {
            let _ = std::io::Write::write_all(&mut stderr, &line);
        }
        (ConnectivityCheckMode::Full, b"full".to_vec())
    }
}

/// The arguments upstream `check_connected` gives `git rev-list`, without the leading `git`.
fn rev_list_arguments(options: &Options, has_promisor: bool, mode_name: &[u8]) -> Vec<Vec<u8>> {
    let mut argv: Vec<Vec<u8>> = Vec::new();
    if let Some(shallow) = &options.shallow_file {
        argv.push(b"--shallow-file".to_vec());
        argv.push(shallow.as_os_str().as_encoded_bytes().to_vec());
    }
    argv.push(b"rev-list".to_vec());
    argv.push(b"--objects".to_vec());
    argv.push(b"--stdin".to_vec());
    if has_promisor {
        argv.push(b"--exclude-promisor-objects".to_vec());
    }
    argv.push(b"--not".to_vec());
    if !options.is_deepening_fetch {
        argv.push(b"--exclude-hidden=fetch".to_vec());
        argv.push(b"--all".to_vec());
    }
    argv.push(b"--alternate-refs".to_vec());
    if options.quiet {
        argv.push(b"--quiet".to_vec());
    }
    let mut mode = b"--connectivity-check=".to_vec();
    mode.extend_from_slice(mode_name);
    argv.push(mode);
    argv
}

fn trace_check_with_mode(
    options: &Options,
    has_promisor: bool,
    mode: &[u8],
) -> crate::trace2::Child {
    let arguments = rev_list_arguments(options, has_promisor, mode);
    crate::fetch_pack::trace_git_child(&arguments)
}

/// Upstream `check_connected` starts `git rev-list` for this check; the walk here is in
/// process, so the command is recorded in the traces as the child it stands for.
pub(crate) fn trace_check(
    repository: &Repository,
    options: &Options,
    has_promisor: bool,
) -> crate::trace2::Child {
    let (_, name) = configured_mode(repository, options.is_deepening_fetch);
    trace_check_with_mode(options, has_promisor, &name)
}

/// Upstream `check_connected_promisor`: whether every root is held by a promisor pack, which
/// makes the check a no-op in a partial clone.
pub(crate) fn all_in_promisor_packs(odb: &Odb, roots: &[Oid]) -> Result<bool> {
    odb.look_for_new_packs().map_err(Error::from)?;
    let promised: HashSet<Oid> = odb.promisor_pack_objects().map_err(Error::from)?.into_iter().collect();
    Ok(roots.iter().all(|oid| promised.contains(oid)))
}

fn walk_reachable(
    odb: &Odb,
    grafts: &Grafts,
    hash: crate::oid::HashKind,
    roots: &[Oid],
    options: &Options,
) -> Result<bool> {
    let mut stack: Vec<Oid> = roots.to_vec();
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut promised: Option<HashSet<Oid>> = None;
    while let Some(oid) = stack.pop() {
        if oid.is_null() {
            return Ok(false);
        }
        if !seen.insert(oid) {
            continue;
        }
        let object = match odb.read_without_lazy_fetch(&oid) {
            Ok(Some(object)) => object,
            Ok(None) => {
                if options.allow_promisor {
                    let promised = match &mut promised {
                        Some(promised) => promised,
                        None => promised.insert(crate::promisor::promisor_objects(odb)?),
                    };
                    if promised.contains(&oid) {
                        continue;
                    }
                }
                return Ok(false);
            }
            Err(_) => return Ok(false),
        };
        match object.kind {
            ObjectKind::Commit => {
                let Ok(mut headers) = crate::commit_object::Headers::parse(&oid, &object.data) else {
                    return Ok(false);
                };
                grafts.apply(&oid, &mut headers)?;
                stack.push(headers.tree);
                stack.extend(headers.parents);
            }
            ObjectKind::Tree => {
                for entry in tree::entries(&object.data, hash) {
                    let Ok(entry) = entry else { return Ok(false) };
                    if entry.mode != tree::Mode::GITLINK {
                        stack.push(entry.oid);
                    }
                }
            }
            ObjectKind::Tag => {
                let Ok(Some(tag)) = Tag::parse(&oid, &object.data) else { return Ok(false) };
                stack.push(tag.target);
            }
            ObjectKind::Blob => {}
        }
    }
    Ok(true)
}

/// Upstream `check_connected` over explicit head ids.
pub fn check_connected(
    odb: &Odb,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    roots: &[Oid],
    options: &Options,
) -> Result<bool> {
    if roots.is_empty() {
        return Ok(true);
    }
    let has_promisor = odb.has_promisor_remote();
    if has_promisor && all_in_promisor_packs(odb, roots)? {
        return Ok(true);
    }
    let (mode, mode_name) = configured_mode(repository, options.is_deepening_fetch);
    let child = trace_check_with_mode(options, has_promisor, &mode_name);
    let mut outcome = Ok(true);
    if mode != ConnectivityCheckMode::Full {
        match incremental_check_for_roots(repository, odb, environment, directory, roots, options, mode)
        {
            Ok(Some(false)) => outcome = Ok(false),
            Ok(Some(true) | None) => {}
            Err(error) => outcome = Err(error),
        }
    }
    if outcome.as_ref().is_ok_and(|connected| *connected) {
        let allow_promisor = options.allow_promisor || has_promisor;
        let grafts = Grafts::new(repository, environment, directory);
        outcome = walk_reachable(
            odb,
            &grafts,
            repository.format.hash,
            roots,
            &Options {
                is_deepening_fetch: options.is_deepening_fetch,
                allow_promisor,
                ..Options::default()
            },
        );
    }
    child.exit(None, if matches!(outcome, Ok(true)) { 0 } else { 128 });
    outcome
}

fn incremental_check_for_roots(
    repository: &Repository,
    odb: &Odb,
    environment: &Environment,
    directory: &Path,
    roots: &[Oid],
    options: &Options,
    mode: ConnectivityCheckMode,
) -> Result<Option<bool>> {
    let refs = Refs::open(repository)?;
    let mut revision = Revision::new(odb, repository, environment, directory, &refs, &repository.config);
    {
        let options_mut = revision.options_mut();
        options_mut.tag_objects = true;
        options_mut.tree_objects = true;
        options_mut.blob_objects = true;
        if odb.has_promisor_remote() {
            options_mut.exclude_promisor_objects = true;
        }
    }
    if !options.is_deepening_fetch {
        revision.add_exclude_hidden(b"fetch")?;
    }
    revision.add_all_refs(UNINTERESTING)?;
    revision.add_alternate_refs(UNINTERESTING)?;
    for oid in roots {
        let text = oid.to_string().into_bytes();
        let _ = revision.add_revision_arg(&text, 0)?;
    }
    revision.prepare()?;
    verify_incremental_revision(repository, odb, &mut revision, mode)
}

/// One commit the incremental connectivity check verifies against its parents.
#[derive(Clone, Debug)]
struct IncomingCommit {
    pub oid: Oid,
    pub tree: Oid,
    pub parents: Vec<Oid>,
}

/// Verifies the incoming commits against their parent trees and emits the trace counters.
///
/// Upstream `verify_commits_incremental`. `None` means the full check is still to run: the
/// walk was not limited or the `auto` cutoff chose `full`.
///
/// # Errors
///
/// Returns an error when the object database cannot be read or a tree cannot be parsed.
pub fn verify_incremental_revision(
    repository: &Repository,
    odb: &Odb,
    revision: &mut Revision<'_>,
    mode: ConnectivityCheckMode,
) -> Result<Option<bool>> {
    if mode == ConnectivityCheckMode::Full {
        return Ok(None);
    }
    if !revision.limited_input() {
        return Ok(None);
    }
    if let ConnectivityCheckMode::Auto { max_commits } = mode
        && revision.prepared_commits().len() as u64 > max_commits
    {
        return Ok(None);
    }
    let commits: Vec<IncomingCommit> = revision
        .prepared_commits()
        .iter()
        .map(|oid| IncomingCommit {
            oid: *oid,
            tree: revision.tree_of(oid).unwrap_or_else(|| Oid::null(oid.kind())),
            parents: revision.parents_of(oid),
        })
        .collect();
    let exclude_promisor_objects = revision.options().exclude_promisor_objects;
    let max_tree_depth = revision.max_tree_depth()?;
    let connected = verify_commits_incremental(
        repository,
        odb,
        &commits,
        exclude_promisor_objects,
        max_tree_depth,
    )?;
    Ok(Some(connected))
}

const TREE_TRUSTED: u8 = 1;
const TREE_EXPANDED: u8 = 2;

struct WorkEntry {
    name: Vec<u8>,
    mode: tree::Mode,
    oid: Oid,
    parent_trees: Vec<Oid>,
}

#[derive(Default)]
struct WorkList {
    entries: Vec<WorkEntry>,
    has_subtrees: bool,
}

enum ReadTree {
    Missing,
    Bad,
    Tree(Vec<u8>),
}

struct IncrementalVerifier<'a> {
    odb: &'a Odb,
    trees: HashMap<Oid, u8>,
    trusted_blobs: HashSet<Oid>,
    trees_loaded: u64,
    blobs_checked: u64,
    exclude_promisor_objects: bool,
    promised: Option<HashSet<Oid>>,
    max_tree_depth: i64,
}

impl<'a> IncrementalVerifier<'a> {
    fn tree_state(&self, oid: &Oid) -> u8 {
        self.trees.get(oid).copied().unwrap_or(0)
    }

    fn tree_mark(&mut self, oid: &Oid, state: u8) {
        let current = self.trees.entry(*oid).or_insert(0);
        if state > *current {
            *current = state;
        }
    }

    fn is_promised(&mut self, oid: &Oid) -> Result<bool> {
        if !self.exclude_promisor_objects {
            return Ok(false);
        }
        if self.promised.is_none() {
            self.promised = Some(crate::promisor::promisor_objects(self.odb)?);
        }
        Ok(self.promised.as_ref().is_some_and(|promised| promised.contains(oid)))
    }

    /// Upstream `unreadable_object_error`: tell a missing object from one that exists but
    /// cannot be read.
    fn unreadable_object_error(&self, oid: &Oid, kind: ObjectKind) -> Result<bool> {
        let exists = self.odb.exists(oid).map_err(Error::from)?;
        let kind = kind.name();
        let text = if exists {
            format!("unable to read {kind} object {oid}")
        } else {
            format!("missing {kind} object {oid}")
        };
        self.odb.notices().error(text);
        Ok(false)
    }

    /// Upstream `read_tree_object`.
    fn read_tree_object(&self, oid: &Oid) -> Result<ReadTree> {
        match self.odb.read_without_lazy_fetch(oid) {
            Ok(Some(object)) => {
                if object.kind != ObjectKind::Tree {
                    self.odb.notices().error(format!(
                        "object {oid} is a {}, not a tree",
                        object.kind.name()
                    ));
                    Ok(ReadTree::Bad)
                } else {
                    Ok(ReadTree::Tree(object.data))
                }
            }
            Ok(None) => Ok(ReadTree::Missing),
            Err(ReadError::Corrupt(_)) => Ok(ReadTree::Missing),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    /// Upstream `list_untrusted_entries`.
    fn list_untrusted_entries(
        &self,
        tree_oid: &Oid,
        data: &[u8],
        list: &mut WorkList,
    ) -> Result<()> {
        for entry in tree::entries(data, tree_oid.kind()) {
            let entry = entry?;
            if entry.mode == tree::Mode::GITLINK {
                continue;
            }
            if entry.mode.is_directory() {
                if self.tree_state(&entry.oid) >= TREE_TRUSTED {
                    continue;
                }
                list.has_subtrees = true;
            } else if self.trusted_blobs.contains(&entry.oid) {
                continue;
            }
            list.entries.push(WorkEntry {
                name: entry.name.to_vec(),
                mode: entry.mode,
                oid: entry.oid,
                parent_trees: Vec::new(),
            });
        }
        Ok(())
    }

    /// Upstream `scan_base_tree`.
    fn scan_base_tree(&mut self, base_oid: &Oid, list: &mut WorkList) -> Result<bool> {
        let expanded = self.tree_state(base_oid) >= TREE_EXPANDED;
        if expanded && !list.has_subtrees {
            return Ok(true);
        }
        let data = match self.read_tree_object(base_oid)? {
            ReadTree::Tree(data) => data,
            ReadTree::Bad => return Ok(false),
            ReadTree::Missing => {
                if self.is_promised(base_oid)? {
                    return Ok(true);
                }
                return self.unreadable_object_error(base_oid, ObjectKind::Tree);
            }
        };
        self.trees_loaded += 1;
        let mut wi = 0usize;
        for entry in tree::entries(&data, base_oid.kind()) {
            let entry = entry?;
            if entry.mode == tree::Mode::GITLINK {
                continue;
            }
            if list.has_subtrees {
                wi = collect_subtree_bases(list, wi, &entry);
            }
            if !expanded {
                if entry.mode.is_directory() {
                    self.tree_mark(&entry.oid, TREE_TRUSTED);
                } else {
                    self.trusted_blobs.insert(entry.oid);
                }
            }
        }
        if !expanded {
            self.tree_mark(base_oid, TREE_EXPANDED);
        }
        Ok(true)
    }

    /// Upstream `verify_blob`.
    fn verify_blob(&mut self, oid: &Oid) -> Result<bool> {
        if self.trusted_blobs.contains(oid) {
            return Ok(true);
        }
        self.blobs_checked += 1;
        match self.odb.info_without_lazy_fetch(oid) {
            Ok(Some(info)) => {
                if info.kind != ObjectKind::Blob {
                    self.odb.notices().error(format!(
                        "object {oid} is a {}, not a blob",
                        info.kind.name()
                    ));
                    return Ok(false);
                }
                self.trusted_blobs.insert(*oid);
                Ok(true)
            }
            Ok(None) | Err(ReadError::Corrupt(_)) => {
                if self.is_promised(oid)? {
                    return Ok(true);
                }
                self.unreadable_object_error(oid, ObjectKind::Blob)
            }
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    /// Upstream `verify_tree`.
    fn verify_tree(&mut self, tree_oid: &Oid, trusted_bases: &[Oid], depth: i64) -> Result<bool> {
        if depth > self.max_tree_depth {
            self.odb.notices().error("exceeded maximum allowed tree depth");
            return Ok(false);
        }
        if self.tree_state(tree_oid) >= TREE_TRUSTED {
            return Ok(true);
        }
        let data = match self.read_tree_object(tree_oid)? {
            ReadTree::Tree(data) => data,
            ReadTree::Bad => return Ok(false),
            ReadTree::Missing => {
                if self.is_promised(tree_oid)? {
                    return Ok(true);
                }
                return self.unreadable_object_error(tree_oid, ObjectKind::Tree);
            }
        };
        self.trees_loaded += 1;
        let mut list = WorkList::default();
        self.list_untrusted_entries(tree_oid, &data, &mut list)?;
        for base in trusted_bases {
            if list.entries.is_empty() {
                break;
            }
            if !self.scan_base_tree(base, &mut list)? {
                return Ok(false);
            }
        }
        for item in list.entries {
            if item.mode.is_directory() {
                if !self.verify_tree(&item.oid, &item.parent_trees, depth + 1)? {
                    return Ok(false);
                }
            } else if !self.verify_blob(&item.oid)? {
                return Ok(false);
            }
        }
        self.tree_mark(tree_oid, TREE_EXPANDED);
        Ok(true)
    }

    /// Upstream `verify_commit_tree`.
    fn verify_commit_tree(&mut self, commit: &IncomingCommit) -> Result<bool> {
        let mut parent_trees = Vec::new();
        for parent in &commit.parents {
            let read = if self.exclude_promisor_objects {
                self.odb.read_without_lazy_fetch(parent)
            } else {
                self.odb.read(parent)
            };
            let headers = match read {
                Ok(Some(object)) if object.kind == ObjectKind::Commit => {
                    Headers::parse(parent, &object.data).ok()
                }
                Ok(_) => None,
                Err(ReadError::Corrupt(_)) => None,
                Err(ReadError::Failed(error)) => return Err(error),
            };
            let Some(headers) = headers else {
                if self.is_promised(parent)? {
                    continue;
                }
                self.odb.notices().error(format!("unable to parse commit {parent}"));
                return Ok(false);
            };
            self.tree_mark(&headers.tree, TREE_TRUSTED);
            parent_trees.push(headers.tree);
        }
        if commit.tree.is_null() {
            self.odb.notices().error(format!(
                "unable to load root tree for commit {}",
                commit.oid
            ));
            return Ok(false);
        }
        self.verify_tree(&commit.tree, &parent_trees, 0)
    }
}

/// Upstream `collect_subtree_bases`: record same-path parent subtrees as comparison bases.
fn collect_subtree_bases(list: &mut WorkList, mut wi: usize, base: &tree::Entry<'_>) -> usize {
    while wi < list.entries.len() {
        let item = &mut list.entries[wi];
        let cmp = tree::compare_names((&item.name, item.mode), (base.name, base.mode));
        if cmp == Ordering::Greater {
            break;
        }
        if cmp == Ordering::Less {
            wi += 1;
            continue;
        }
        if item.mode.is_directory() && base.mode.is_directory() {
            item.parent_trees.push(base.oid);
        }
        return wi + 1;
    }
    wi
}

/// Upstream `sort_in_topological_order` followed by `commit_list_reverse`: parents come
/// before children. A cycle leaves commits out and is an error.
fn topological_order(commits: &[IncomingCommit], odb: &Odb) -> Option<Vec<usize>> {
    let mut positions: HashMap<Oid, usize> = HashMap::with_capacity(commits.len());
    for (index, commit) in commits.iter().enumerate() {
        positions.insert(commit.oid, index);
    }
    let mut pending = vec![0usize; commits.len()];
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for (index, commit) in commits.iter().enumerate() {
        for parent in &commit.parents {
            if let Some(&parent_index) = positions.get(parent) {
                pending[index] += 1;
                children.entry(parent_index).or_default().push(index);
            }
        }
    }
    let mut queue: VecDeque<usize> = (0..commits.len()).filter(|&i| pending[i] == 0).collect();
    let mut order = Vec::with_capacity(commits.len());
    while let Some(index) = queue.pop_front() {
        order.push(index);
        if let Some(list) = children.get(&index) {
            for &child in list {
                pending[child] -= 1;
                if pending[child] == 0 {
                    queue.push_back(child);
                }
            }
        }
    }
    if order.len() != commits.len() {
        odb.notices().error("cycle detected in incoming commit graph");
        return None;
    }
    Some(order)
}

/// Upstream `verify_commits_incremental`.
fn verify_commits_incremental(
    repository: &Repository,
    odb: &Odb,
    commits: &[IncomingCommit],
    exclude_promisor_objects: bool,
    max_tree_depth: i64,
) -> Result<bool> {
    let mut verifier = IncrementalVerifier {
        odb,
        trees: HashMap::new(),
        trusted_blobs: HashSet::new(),
        trees_loaded: 0,
        blobs_checked: 0,
        exclude_promisor_objects,
        promised: None,
        max_tree_depth,
    };
    let outcome = (|| -> Result<bool> {
        let Some(order) = topological_order(commits, odb) else { return Ok(false) };
        for index in order {
            if !verifier.verify_commit_tree(&commits[index])? {
                return Ok(false);
            }
        }
        Ok(true)
    })();
    if outcome.is_ok() {
        trace2::data_integer(
            "connectivity",
            Some(RepositoryId::of(repository)),
            "trees_loaded",
            verifier.trees_loaded as i64,
        );
        trace2::data_integer(
            "connectivity",
            Some(RepositoryId::of(repository)),
            "blobs_checked",
            verifier.blobs_checked as i64,
        );
    }
    outcome
}

/// All advertised ids that a fetch still needs checked, skipping shallow-rejected refs.
pub fn head_oids(refs: &[crate::remote::FetchRef]) -> Vec<Oid> {
    refs.iter()
        .filter(|reference| reference.status != crate::remote::RefStatus::RejectShallow)
        .map(|reference| reference.old_oid)
        .collect()
}

/// Upstream `check_exist_and_connected`: `false` when the transfer must happen.
pub fn exists_and_connected(
    odb: &Odb,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    ref_map: &[crate::remote::FetchRef],
    deepen: bool,
    refetch: bool,
) -> Result<bool> {
    if deepen || refetch {
        return Ok(false);
    }
    for reference in ref_map {
        if matches!(odb.exists(&reference.old_oid), Ok(false) | Err(_)) {
            return Ok(false);
        }
    }
    let roots: Vec<Oid> = head_oids(ref_map);
    check_connected(
        odb,
        repository,
        environment,
        directory,
        &roots,
        &Options { quiet: true, ..Options::default() },
    )
}

/// Whether the pack a fetch just received holds every object it should. The ids of the
/// fetched refs, after the transfer.
pub fn fetched_connected(
    odb: &Odb,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    fetched: &[Ref],
    is_deepening_fetch: bool,
) -> Result<bool> {
    let roots: Vec<Oid> = fetched.iter().map(|reference| reference.oid).collect();
    check_connected(
        odb,
        repository,
        environment,
        directory,
        &roots,
        &Options { is_deepening_fetch, allow_promisor: false, ..Options::default() },
    )
}

pub fn unused(_: &Error) {}
