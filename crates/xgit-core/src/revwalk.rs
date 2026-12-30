//! Commit walks: reading commits, walking parents and merge bases.
//!
//! Behavior follows upstream `commit.c`, `commit-reach.c`, `revision.c` and `prio-queue.c`.
//! A commit-graph supplies generation numbers when present; walks read commits directly.

mod cherry;
mod fork_point;
mod merge_base;
mod prio_queue;
mod revision;
mod simplify;

#[doc(inline)]
pub use revision::{
    Flags, RevCommit, RevOptions, Revision, SortOrder, ANCESTRY_PATH, BOUNDARY, KEPT_PACK_IN_CORE,
    KEPT_PACK_ON_DISK, NOT_USER_GIVEN, BOTTOM, PATCHSAME, SEEN, SHOWN, SYMMETRIC_LEFT, TREESAME,
    UNINTERESTING, stdin_lines,
};
pub(crate) use revision::Pending;

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::commit_graph;
use crate::commit_object;
use crate::environment::Environment;
use crate::error::message;
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::repository::Repository;
use crate::shallow::Grafts;
use crate::trace2::RepositoryId;
use crate::{Error, Result};

/// What a walk needs from a commit object: its tree, its parents and its dates.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WalkCommit {
    tree: Oid,
    date: i64,
    author_date: i64,
    parents: Vec<Oid>,
}

/// The parsed headers and dates of a commit, after shallow and graft boundaries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CommitData {
    pub oid: Oid,
    pub tree: Oid,
    pub date: i64,
    pub author_date: i64,
    pub parents: Vec<Oid>,
}

/// Reads and caches commits for one walk. Shallow boundaries cut parents. A repository whose
/// parents come from `info/grafts` is refused by the shared shallow module; the walk reads the
/// deprecated graft file itself until that module takes it over.
pub struct Walk<'a> {
    odb: &'a Odb,
    repository: &'a Repository,
    environment: &'a Environment,
    commit_graph: OnceCell<Option<commit_graph::CommitGraph>>,
    generations: HashMap<Oid, u64>,
    grafts: Grafts,
    repository_id: Option<RepositoryId>,
    commits: HashMap<Oid, Option<WalkCommit>>,
    graft_file: Option<PathBuf>,
    shallow_file: Option<PathBuf>,
    graft_parents: OnceCell<HashMap<Oid, Vec<Oid>>>,
    shallow_ends: OnceCell<HashSet<Oid>>,
}

impl<'a> Walk<'a> {
    pub fn new(
        odb: &'a Odb,
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &Path,
    ) -> Self {
        let place = |variable: &str, default: &str| match environment.get(variable) {
            Some(path) if path.is_empty() => None,
            Some(path) => Some(directory.join(path)),
            None => Some(repository.common_dir.join(default)),
        };
        Self {
            odb,
            repository,
            environment,
            commit_graph: OnceCell::new(),
            generations: HashMap::new(),
            grafts: Grafts::new(repository, environment, directory),
            repository_id: Some(RepositoryId::of(repository)),
            commits: HashMap::new(),
            graft_file: place("GIT_GRAFT_FILE", "info/grafts"),
            shallow_file: place("GIT_SHALLOW_FILE", "shallow"),
            graft_parents: OnceCell::new(),
            shallow_ends: OnceCell::new(),
        }
    }

    /// Reads and caches `oid` when it is not known yet. Missing or non-commit objects cache
    /// `None`, with the notice that reading recorded.
    fn load(&mut self, oid: Oid) -> Result<()> {
        if self.commits.contains_key(&oid) {
            return Ok(());
        }
        let exists = match self.odb.exists(&oid) {
            Ok(exists) => exists,
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        if !exists {
            self.commits.insert(oid, None);
            return Ok(());
        }
        let entry = match self.odb.commit(&oid) {
            Ok(Some(mut headers)) => {
                match self.grafts.apply(&oid, &mut headers) {
                    Ok(()) => {}
                    Err(Error::Unsupported(what))
                        if what == b"commit parents in a repository with info/grafts" =>
                    {
                        let replacement = self.grafted_parents(oid)?;
                        if let Some(parents) = replacement {
                            headers.parents = parents;
                        } else if self.is_shallow_end(oid)? {
                            headers.parents.clear();
                        }
                    }
                    Err(error) => return Err(error),
                }
                let author_date = match self.odb.read(&oid) {
                    Ok(Some(object)) => author_date(&object.data),
                    Ok(None) => 0,
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                };
                Some(WalkCommit {
                    tree: headers.tree,
                    date: headers.date,
                    author_date,
                    parents: headers.parents,
                })
            }
            Ok(None) => None,
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        self.commits.insert(oid, entry);
        Ok(())
    }

    /// The commit graph when this repository has a usable one. Upstream `prepare_commit_graph`.
    pub(super) fn graph(&self) -> Option<&commit_graph::CommitGraph> {
        self.commit_graph
            .get_or_init(|| {
                let (primary, _) = self.odb.directory();
                let mut object_dirs = vec![primary.to_owned()];
                object_dirs.extend(self.odb.alternates());
                let refs = crate::refs::Refs::open(self.repository).ok()?;
                commit_graph::prepare_commit_graph(
                    self.repository,
                    self.environment,
                    &refs,
                    self.odb.notices(),
                    &object_dirs,
                )
                .ok()
                .flatten()
            })
            .as_ref()
    }

    /// Upstream `commit_graph_generation_from_graph`: the stored generation, 0 when the commit
    /// is not in the graph or the graph cannot read it.
    fn graph_raw_generation(&self, oid: &Oid) -> u64 {
        let Some(graph) = self.graph() else { return 0 };
        let Some(pos) = graph.find_position(oid) else { return 0 };
        match graph.fill_commit(*oid, pos) {
            Ok(commit) => commit.generation,
            Err(_) => 0,
        }
    }

    /// Upstream `commit_graph_data`'s stored generation: 0 when not computed yet.
    fn raw_generation(&mut self, oid: Oid) -> Result<u64> {
        self.commit(oid)?;
        if let Some(&generation) = self.generations.get(&oid) {
            return Ok(generation);
        }
        let generation = self.graph_raw_generation(&oid);
        self.generations.insert(oid, generation);
        Ok(generation)
    }

    /// Upstream `commit_graph_generation`: the commit's generation, INFINITY when absent.
    fn generation(&mut self, oid: Oid) -> Result<u64> {
        let raw = self.raw_generation(oid)?;
        Ok(if raw == 0 { commit_graph::GENERATION_NUMBER_INFINITY } else { raw })
    }

    /// Upstream `corrected_commit_dates_enabled`.
    fn corrected_commit_dates_enabled(&self) -> bool {
        self.graph().is_some_and(commit_graph::CommitGraph::corrected_commit_dates_enabled)
    }

    fn grafted_parents(&self, oid: Oid) -> Result<Option<Vec<Oid>>> {
        if self.graft_parents.get().is_none() {
            let map = read_grafts(self.graft_file.as_deref(), oid.kind())?;
            let _ = self.graft_parents.set(map);
        }
        Ok(self.graft_parents.get().and_then(|map| map.get(&oid).cloned()))
    }

    fn is_shallow_end(&self, oid: Oid) -> Result<bool> {
        if self.shallow_ends.get().is_none() {
            let ends = match self.shallow_file.as_deref() {
                Some(path) => read_shallow(path, oid.kind())?,
                None => HashSet::new(),
            };
            let _ = self.shallow_ends.set(ends);
        }
        Ok(self.shallow_ends.get().is_some_and(|ends| ends.contains(&oid)))
    }

    /// The commit `oid`, or `None` when it is missing or not a commit. Upstream
    /// `repo_parse_commit`.
    fn parsed(&mut self, oid: Oid) -> Result<Option<&WalkCommit>> {
        self.load(oid)?;
        Ok(self.commits.get(&oid).and_then(Option::as_ref))
    }

    /// The commit `oid`. A commit the walk reads must parse. Upstream `repo_parse_commit`
    /// followed by the caller's `error("could not parse commit %s")`.
    fn commit(&mut self, oid: Oid) -> Result<&WalkCommit> {
        self.load(oid)?;
        match self.commits.get(&oid).and_then(Option::as_ref) {
            Some(commit) => Ok(commit),
            None => Err(Error::Failed {
                message: format!("could not parse commit {oid}").into_bytes(),
                status: 255,
            }),
        }
    }

    /// The cached commit data, or `None` when it is missing or not a commit.
    fn data(&mut self, oid: Oid) -> Result<Option<CommitData>> {
        let Some(commit) = self.parsed(oid)?.cloned() else { return Ok(None) };
        Ok(Some(CommitData {
            oid,
            tree: commit.tree,
            date: commit.date,
            author_date: commit.author_date,
            parents: commit.parents,
        }))
    }

    /// Orders commits newest committer date first, keeping the order of equal dates.
    /// Upstream `commit_list_sort_by_date`.
    fn sort_by_date(&mut self, list: &mut [Oid]) -> Result<()> {
        let mut dated = Vec::with_capacity(list.len());
        for &oid in list.iter() {
            let date = self.commit(oid)?.date;
            dated.push((date, oid));
        }
        dated.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        for (slot, (_, oid)) in list.iter_mut().zip(dated) {
            *slot = oid;
        }
        Ok(())
    }
}

fn author_date(data: &[u8]) -> i64 {
    for line in data.split(|&byte| byte == b'\n') {
        if let Some(rest) = line.strip_prefix(b"author ") {
            let start = rest.iter().rposition(|&byte| byte == b'>').map_or(0, |at| at + 1);
            return commit_object::timestamp(&rest[start..]);
        }
        if line.is_empty() {
            break;
        }
    }
    0
}

fn read_shallow(path: &Path, hash: crate::oid::HashKind) -> Result<HashSet<Oid>> {
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(HashSet::new());
        }
        Err(error) => return Err(Error::io("cannot read", path, &error)),
    };
    text.split_inclusive(|byte| *byte == b'\n')
        .flat_map(|line| line.chunks(1023))
        .map(|line| {
            let id = line.get(..hash.hex_len()).and_then(|hex| Oid::from_hex(hash, hex));
            id.ok_or_else(|| Error::Fatal(message([&"bad shallow line: " as _, &line as _])))
        })
        .collect()
}

fn read_grafts(path: Option<&Path>, hash: crate::oid::HashKind) -> Result<HashMap<Oid, Vec<Oid>>> {
    let Some(path) = path else { return Ok(HashMap::new()) };
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(HashMap::new());
        }
        Err(error) => return Err(Error::io("cannot read", path, &error)),
    };
    let mut grafts = HashMap::new();
    for line in text.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split(|&byte| byte == b' ' || byte == b'\t').filter(|field| !field.is_empty());
        let Some(first) = fields.next() else { continue };
        let Some(commit) = Oid::from_hex(hash, first) else {
            return Err(Error::Fatal(message([&"bad graft data: " as _, &line as _])));
        };
        let mut parents = Vec::new();
        for field in fields {
            let Some(parent) = Oid::from_hex(hash, field) else {
                return Err(Error::Fatal(message([&"bad graft data: " as _, &line as _])));
            };
            parents.push(parent);
        }
        grafts.insert(commit, parents);
    }
    Ok(grafts)
}

impl Walk<'_> {
    /// Merge bases of `one` and the union of the histories of `twos` and counting support
    /// for the revision walker: exposed without cloning the cache.
    pub(crate) fn commit_info(&mut self, oid: Oid) -> Result<Option<CommitData>> {
        self.data(oid)
    }

    pub(crate) fn merge_bases_all(&mut self, one: Oid, twos: &[Oid]) -> Result<Vec<Oid>> {
        self.merge_bases_many(one, twos)
    }

    pub(crate) fn reduce(&mut self, heads: &[Oid]) -> Result<Vec<Oid>> {
        self.reduce_heads(heads)
    }
}
