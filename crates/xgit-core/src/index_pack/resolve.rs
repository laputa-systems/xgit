//! The second pass: rebuild the objects that are stored as deltas.

use std::ops::Range;

use crate::object;
use crate::odb::Notices;
use crate::oid::Oid;
use crate::{Result, pack};

use super::entries::{Entries, Stored, bad_object};
use super::examine::{Examiner, Received};

/// The deltas of a pack, sorted by what they apply to.
#[derive(Default)]
pub(super) struct Deltas {
    pub by_offset: Vec<(u64, usize)>,
    pub by_oid: Vec<(Oid, usize)>,
    pub resolved: usize,
}

impl Deltas {
    pub fn len(&self) -> usize {
        self.by_offset.len() + self.by_oid.len()
    }

    pub fn unresolved(&self) -> usize {
        self.len() - self.resolved
    }

    pub fn sort(&mut self) {
        self.by_offset.sort_unstable();
        self.by_oid.sort_unstable_by(|a, b| (a.0.as_raw(), a.1).cmp(&(b.0.as_raw(), b.1)));
    }

    fn on_offset(&self, offset: u64) -> Range<usize> {
        let start = self.by_offset.partition_point(|delta| delta.0 < offset);
        start..start + self.by_offset[start..].partition_point(|delta| delta.0 == offset)
    }

    fn on_oid(&self, oid: &Oid) -> Range<usize> {
        let start = self.by_oid.partition_point(|delta| delta.0.as_raw() < oid.as_raw());
        start..start + self.by_oid[start..].partition_point(|delta| delta.0 == *oid)
    }
}

/// An object that deltas apply to, while they are being resolved.
struct Link {
    entry: usize,
    refs: Range<usize>,
    offsets: Range<usize>,
    /// None when the cache had no room. It can be rebuilt from the links before this one.
    data: Option<Vec<u8>>,
}

/// Resolves deltas depth first, so that only one chain of bases is open at a time.
pub(super) struct Resolver<'a> {
    pub deltas: Deltas,
    /// From an object that is stored whole to the base in use.
    chain: Vec<Link>,
    cached: u64,
    limit: u64,
    notices: Notices,
    progress: &'a mut dyn FnMut(usize),
}

impl<'a> Resolver<'a> {
    /// The data of all open bases together stays within `limit` bytes, except for the one
    /// base that is in use.
    pub fn new(
        deltas: Deltas,
        limit: u64,
        notices: Notices,
        progress: &'a mut dyn FnMut(usize),
    ) -> Self {
        Self { deltas, chain: Vec::new(), cached: 0, limit, notices, progress }
    }

    /// Resolves every delta that depends, directly or not, on the entry at `root`, which is
    /// stored whole. Upstream `threaded_second_pass`.
    pub fn resolve_from(&mut self, root: usize, entries: &mut Entries<'_>, examiner: &mut Examiner<'_>) -> Result<()> {
        self.open(root, None, entries);
        while !self.chain.is_empty() {
            let Some(delta) = self.next_delta(entries) else {
                self.close();
                continue;
            };
            let base = self.chain.len() - 1;
            self.load(base, entries)?;
            let content = self.apply(base, delta, entries)?;
            let base = self.chain[base].entry;
            let kind = entries.list[base].kind;
            let depth = entries.list[base].depth + 1;
            let entry = &mut entries.list[delta];
            (entry.kind, entry.base, entry.depth) = (kind, base, depth);
            if let Some(kind) = kind {
                entry.oid = object::hash_object(entry.oid.kind(), kind, &content)?;
                let received = Received { oid: entry.oid, kind, size: content.len() as u64 };
                examiner.examine(received, &content)?;
            }
            self.deltas.resolved += 1;
            self.open(delta, Some(content), entries);
            (self.progress)(self.deltas.resolved);
        }
        Ok(())
    }

    /// Adds an object to the chain if deltas apply to it.
    fn open(&mut self, entry: usize, data: Option<Vec<u8>>, entries: &Entries<'_>) {
        let object = &entries.list[entry];
        let (refs, offsets) = (self.deltas.on_oid(&object.oid), self.deltas.on_offset(object.offset));
        if refs.is_empty() && offsets.is_empty() {
            return;
        }
        self.chain.push(Link { entry, refs, offsets, data: None });
        if let Some(data) = data {
            self.store(self.chain.len() - 1, data);
        }
    }

    fn close(&mut self) {
        if let Some(Link { data: Some(data), .. }) = self.chain.pop() {
            self.cached -= data.len() as u64;
        }
    }

    /// The next delta on the last link. One that names its base by id was resolved before if
    /// the pack holds that base twice.
    fn next_delta(&mut self, entries: &Entries<'_>) -> Option<usize> {
        let link = self.chain.last_mut()?;
        let by_oid = &self.deltas.by_oid;
        let open = link.refs.by_ref().map(|at| by_oid[at].1).find(|&delta| entries.list[delta].kind.is_none());
        open.or_else(|| link.offsets.next().map(|at| self.deltas.by_offset[at].1))
    }

    /// Makes sure that the link at `position` has its data. Upstream `get_base_data`.
    fn load(&mut self, position: usize, entries: &Entries<'_>) -> Result<()> {
        let ready = self.chain[..=position].iter().rposition(|link| link.data.is_some());
        let start = match ready {
            Some(ready) => ready + 1,
            None => {
                let data = entries.read(self.chain[0].entry)?;
                self.store(0, data);
                1
            }
        };
        for next in start..=position {
            let data = self.apply(next - 1, self.chain[next].entry, entries)?;
            self.store(next, data);
        }
        Ok(())
    }

    fn apply(&self, base: usize, delta: usize, entries: &Entries<'_>) -> Result<Vec<u8>> {
        debug_assert!(entries.list[delta].stored != Stored::Whole);
        let instructions = entries.read(delta)?;
        let base = self.chain[base].data.as_deref().unwrap_or_default();
        if let Some((base_size, result_size)) = pack::delta_sizes(&instructions)
            && base_size == base.len() as u64
        {
            entries.check_alloc(result_size)?;
        }
        pack::patch(base, &instructions).map_err(|error| {
            if let Some(detail) = error.detail() {
                self.notices.error(detail);
            }
            bad_object(entries.list[delta].offset, "failed to apply delta")
        })
    }

    /// Keeps `data` and drops the data of other links, oldest first, until the rest fits.
    fn store(&mut self, position: usize, data: Vec<u8>) {
        self.cached += data.len() as u64;
        self.chain[position].data = Some(data);
        for (at, link) in self.chain.iter_mut().enumerate() {
            if self.cached <= self.limit {
                break;
            }
            if at != position
                && let Some(data) = link.data.take()
            {
                self.cached -= data.len() as u64;
            }
        }
    }
}
