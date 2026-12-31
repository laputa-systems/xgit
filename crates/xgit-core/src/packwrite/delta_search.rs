//! Delta selection over the entries of a pack. Upstream `prepare_pack` and `find_deltas`.

use std::sync::Arc;

use crate::delta::DeltaIndex;
use crate::odb::ReadError;
use crate::progress::Progress as Meter;
use crate::{Error, Result};

use super::PackWrite;
use super::entry::compare_for_delta;

struct Slot {
    entry: Option<usize>,
    data: Option<Arc<[u8]>>,
    index: Option<DeltaIndex>,
    depth: u32,
    mem: u64,
}

impl Slot {
    fn new() -> Self {
        Self { entry: None, data: None, index: None, depth: 0, mem: 0 }
    }

    fn clear(&mut self) {
        *self = Self::new();
    }

    fn payload(&mut self, packer: &PackWrite<'_>, oid: &crate::oid::Oid) -> Result<Arc<[u8]>> {
        if let Some(data) = &self.data {
            return Ok(Arc::clone(data));
        }
        let object = match packer.odb.read(oid) {
            Ok(Some(object)) => object,
            Ok(None) => return Err(Error::fatal(format!("object {oid} cannot be read"))),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        let data: Arc<[u8]> = Arc::from(object.data);
        self.data = Some(Arc::clone(&data));
        self.mem += data.len() as u64;
        Ok(data)
    }

    fn index(&mut self, base: Arc<[u8]>) -> Option<&DeltaIndex> {
        if self.index.is_none() {
            self.mem += base.len() as u64;
            self.index = Some(DeltaIndex::from_shared(base));
        }
        self.index.as_ref()
    }
}

pub(super) fn prepare(packer: &mut PackWrite<'_>, stderr: &mut dyn std::io::Write) -> Result<()> {
    packer.resolve_tree_islands()?;
    packer.resolve_entries()?;
    if !packer.options.stdout {
        packer.odb.check_packed_crc();
    }
    let window = packer.options.window.max(0) as usize;
    let depth = packer.options.depth.max(0) as u32;
    if packer.entries.entries.is_empty() || window == 0 || depth == 0 {
        return Ok(());
    }
    if packer.options.path_walk && !packer.regions.is_empty() {
        return prepare_regions(packer, stderr, window, depth);
    }
    let order: Vec<usize> = packer
        .entries
        .sorted_for_delta(packer.islands.as_ref())
        .into_iter()
        .filter(|&at| should_attempt(&packer.entries.entries[at]))
        .collect();
    if order.is_empty() {
        return Ok(());
    }
    run_order(packer, &order, window, depth)
}

fn prepare_regions(
    packer: &mut PackWrite<'_>,
    stderr: &mut dyn std::io::Write,
    window: usize,
    depth: u32,
) -> Result<()> {
    let regions = packer.regions.clone();
    let progress_nr = regions
        .last()
        .map_or(0u64, |&(start, nr)| u64::try_from(start + nr).unwrap_or(u64::MAX));
    let mut progress = (packer.options.progress != super::Progress::None && progress_nr > 0)
        .then(|| Meter::start(packer.environment, "Compressing objects by path", Some(progress_nr)));
    let mut processed = 0u64;
    for (start, nr) in regions {
        let end = (start + nr).min(packer.entries.entries.len());
        if start < end {
            let mut order: Vec<usize> = (start..end)
                .filter(|&at| should_attempt(&packer.entries.entries[at]))
                .collect();
            {
                let entries = &packer.entries.entries;
                let islands = packer.islands.as_ref();
                order.sort_by(|&a, &b| compare_for_delta(&entries[a], &entries[b], islands, a, b));
            }
            if !order.is_empty() {
                run_order(packer, &order, window, depth)?;
            }
        }
        processed = processed.saturating_add(nr as u64);
        if let Some(meter) = progress.as_mut() {
            meter.update(stderr, processed.min(progress_nr));
        }
    }
    if let Some(meter) = progress {
        meter.stop(stderr);
    }
    Ok(())
}

fn run_order(packer: &mut PackWrite<'_>, order: &[usize], window: usize, depth: u32) -> Result<()> {
    let hash_len = packer.hash.raw_len() as i64;
    // Chains of reused deltas already under each entry, as upstream `check_delta_limit`:
    // a new delta under an entry must leave room for them within `--depth`.
    let count = packer.entries.entries.len();
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (index, entry) in packer.entries.entries.iter().enumerate() {
        if let Some(base) = entry.delta_base
            && base < count
            && base != index
        {
            children[base].push(index);
        }
    }
    let mut below = vec![0u32; count];
    let mut computed = vec![false; count];
    for start in 0..count {
        if computed[start] {
            continue;
        }
        let mut stack = vec![(start, 0usize)];
        while let Some((node, next)) = stack.last_mut() {
            if *next < children[*node].len() {
                let child = children[*node][*next];
                *next += 1;
                if !computed[child] {
                    stack.push((child, 0));
                }
            } else {
                let deepest = children[*node].iter().map(|&child| 1 + below[child]).max().unwrap_or(0);
                below[*node] = deepest;
                computed[*node] = true;
                stack.pop();
            }
        }
    }
    let window_memory = packer.options.window_memory;
    let mut slots: Vec<Slot> = (0..window + 1).map(|_| Slot::new()).collect();
    let mut slot = 0usize;
    for &target in order {
        slots[slot].clear();
        let (trg_size, kind, preferred, target_oid) = {
            let entry = &packer.entries.entries[target];
            (entry.size as i64, entry.kind, entry.preferred_base, entry.oid)
        };
        slots[slot].entry = Some(target);
        slots[slot].depth = packer.entries.entries[target].depth;
        if preferred {
            slot = (slot + 1) % slots.len();
            continue;
        }
        let max_depth = depth.saturating_sub(below[target]);
        if max_depth == 0 {
            slot = (slot + 1) % slots.len();
            continue;
        }
        let mut best_base: Option<usize> = None;
        let mut target_depth = 0u32;
        let mut best_delta: Option<Vec<u8>> = None;
        let mut used_memory = slots.iter().map(|slot| slot.mem).sum::<u64>();
        let slot_count = slots.len();
        for back in 1..slot_count {
            let source = (slot + slot_count - back) % slot_count;
            let Some(source_entry) = slots[source].entry else { break };
            let (source_oid, source_size, source_kind) = {
                let entry = &packer.entries.entries[source_entry];
                (entry.oid, entry.size as i64, entry.kind)
            };
            if source_kind != kind {
                break;
            }
            if slots[source].depth >= max_depth {
                continue;
            }
            let current = best_delta.as_ref().map_or((None, 0i64), |delta| (Some(delta.len() as i64), target_depth as i64));
            let (existing_len, existing_depth) = current;
            let mut max_size = match existing_len {
                None => trg_size / 2 - hash_len,
                Some(len) => len,
            };
            let ref_depth = if existing_len.is_none() { 1 } else { existing_depth as u32 };
            let remaining = max_depth - slots[source].depth;
            let denominator = max_depth as i64 - ref_depth as i64 + 1;
            max_size = max_size * remaining as i64 / denominator.max(1);
            if max_size <= 0 {
                continue;
            }
            let sizediff = if source_size < trg_size { trg_size - source_size } else { 0 };
            if sizediff >= max_size {
                continue;
            }
            if trg_size < source_size / 32 {
                continue;
            }
            if !packer.in_same_island(&target_oid, &source_oid) {
                continue;
            }
            let target_data = {
                let oid = packer.entries.entries[target].oid;
                let data = slots[slot].payload(packer, &oid)?;
                if data.len() as i64 != trg_size {
                    return Err(Error::fatal(format!(
                        "object {oid} inconsistent object length ({} vs {trg_size})",
                        data.len()
                    )));
                }
                data
            };
            let source_data = match slots[source].payload(packer, &source_oid) {
                Ok(data) => data,
                Err(_) if packer.entries.entries[source_entry].preferred_base => continue,
                Err(error) => return Err(error),
            };
            if source_data.len() as i64 != source_size {
                return Err(Error::fatal(format!(
                    "object {source_oid} inconsistent object length ({} vs {source_size})",
                    source_data.len()
                )));
            }
            used_memory = slots.iter().map(|slot| slot.mem).sum();
            let delta = {
                let index = slots[source].index(Arc::clone(&source_data));
                index.and_then(|index| index.encode(&target_data, max_size as usize))
            };
            let Some(delta) = delta else { continue };
            if let Some(old) = &best_delta
                && delta.len() == old.len()
                && slots[source].depth + 1 >= target_depth
            {
                continue;
            }
            target_depth = slots[source].depth + 1;
            best_base = Some(source_entry);
            best_delta = Some(delta);
        }
        if let (Some(base), Some(delta)) = (best_base, best_delta) {
            let entry = &mut packer.entries.entries[target];
            entry.delta_base = Some(base);
            entry.delta_size = Some(delta.len());
            entry.delta_data = Some(delta);
            entry.depth = target_depth;
            packer.entries.entries[target].depth = target_depth;
            let _ = used_memory;
            let _ = window_memory;
            slots[slot].depth = target_depth;
        } else {
            packer.entries.entries[target].depth = 0;
        }
        if packer.entries.entries[target].delta_base.is_some() && target_depth >= depth {
            slots[slot].clear();
        }
        slot = (slot + 1) % slots.len();
    }
    Ok(())
}

fn should_attempt(entry: &super::entry::Entry) -> bool {
    if entry.delta_base.is_some() || entry.delta_ext.is_some() {
        return false;
    }
    let Some(kind) = entry.kind else { return false };
    let _ = kind;
    if entry.size < 50 || entry.no_try_delta {
        return false;
    }
    if entry.preferred_base && entry.kind.is_none() {
        return false;
    }
    true
}
