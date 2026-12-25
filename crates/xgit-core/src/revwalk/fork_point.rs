//! Fork point from a ref's reflog. Ported from upstream `get_fork_point` in `commit.c`.

use std::collections::HashSet;

use crate::error::message;
use crate::object_name::ObjectNames;
use crate::oid::Oid;
use crate::refs::Refs;
use crate::{Error, Result};

use super::Walk;

impl Walk<'_> {
    /// The point where `commit` forked from `refname`, using that ref's reflog. `commit` is
    /// `None` when the named revision is not a commit; the walk then finds nothing. Upstream
    /// `get_fork_point`.
    pub fn fork_point(
        &mut self,
        names: &ObjectNames<'_>,
        refs: &Refs,
        refname: &[u8],
        commit: Option<Oid>,
    ) -> Result<Option<Oid>> {
        let matches = names.dwim_ref(refname)?;
        let (full_name, ref_oid) = match matches.as_slice() {
            [] => return Err(Error::Fatal(message([&"No such ref: '" as _, &refname as _, &"'" as _]))),
            [(name, oid)] => (name.clone(), *oid),
            _ => {
                return Err(Error::Fatal(message([&"Ambiguous refname: '" as _, &refname as _, &"'" as _])))
            }
        };
        let entries = refs.reflog(&full_name)?.map(|log| log.entries).unwrap_or_default();
        let mut revs = Vec::new();
        let mut seen = HashSet::new();
        let mut initial = true;
        for entry in &entries {
            if initial {
                initial = false;
                self.add_fork_commit(entry.old, &mut revs, &mut seen)?;
            }
            self.add_fork_commit(entry.new, &mut revs, &mut seen)?;
        }
        if revs.is_empty() {
            self.add_fork_commit(ref_oid, &mut revs, &mut seen)?;
        }
        let Some(commit) = commit else {
            return Ok(None);
        };
        let bases = match self.merge_bases_many(commit, &revs) {
            Ok(bases) => bases,
            Err(Error::Failed { message, .. }) => return Err(Error::Failed { message, status: 128 }),
            Err(error) => return Err(error),
        };
        if bases.len() != 1 {
            return Ok(None);
        }
        let base = bases[0];
        Ok(revs.contains(&base).then_some(base))
    }

    /// Records `oid` as a fork-point candidate when it is a commit not recorded yet. Upstream
    /// `add_one_commit`.
    fn add_fork_commit(&mut self, oid: Oid, revs: &mut Vec<Oid>, seen: &mut HashSet<Oid>) -> Result<()> {
        if oid.is_null() || seen.contains(&oid) {
            return Ok(());
        }
        if self.parsed(oid)?.is_some() {
            seen.insert(oid);
            revs.push(oid);
        }
        Ok(())
    }
}
