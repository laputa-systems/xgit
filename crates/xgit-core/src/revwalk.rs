//! Commit walks: reading commits, walking parents and merge bases.
//!
//! Behavior follows upstream `commit.c`, `commit-reach.c` and `prio-queue.c`. A commit-graph
//! is only a cache of the same objects, so walks read commits directly.

mod fork_point;
mod merge_base;
mod prio_queue;

use std::collections::HashMap;
use std::path::Path;

use crate::environment::Environment;
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::repository::Repository;
use crate::shallow::Grafts;
use crate::trace2::RepositoryId;
use crate::{Error, Result};

/// What a walk needs from a commit object: its committer date and its parents.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WalkCommit {
    date: i64,
    parents: Vec<Oid>,
}

/// Reads and caches commits for one walk. Shallow boundaries cut parents; a repository whose
/// parents come from `info/grafts` is refused, as the shared shallow module does.
pub struct Walk<'a> {
    odb: &'a Odb,
    grafts: Grafts,
    repository_id: Option<RepositoryId>,
    commits: HashMap<Oid, Option<WalkCommit>>,
}

impl<'a> Walk<'a> {
    pub fn new(
        odb: &'a Odb,
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
    ) -> Self {
        Self {
            odb,
            grafts: Grafts::new(repository, environment, directory),
            repository_id: Some(RepositoryId::of(repository)),
            commits: HashMap::new(),
        }
    }

    /// Reads and caches `oid` when it is not known yet. Missing or non-commit objects cache
    /// `None`, with the notice that reading recorded.
    fn load(&mut self, oid: Oid) -> Result<()> {
        if self.commits.contains_key(&oid) {
            return Ok(());
        }
        let entry = match self.odb.commit(&oid) {
            Ok(Some(mut headers)) => {
                self.grafts.apply(&oid, &mut headers)?;
                Some(WalkCommit { date: headers.date, parents: headers.parents })
            }
            Ok(None) => None,
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        self.commits.insert(oid, entry);
        Ok(())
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
