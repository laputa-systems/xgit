//! Reusing objects from bitmapped packs, as upstream `reuse_partial_packfile_from_bitmap`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use crate::bitmap::{BitmapIndex, BitmapSource, BitmappedPack, Words};
use crate::oid::{HashKind, Oid};
use crate::pack::{self, EntryKind};
use crate::{Error, Result};

use super::packs::PackInfo;
use super::write::{encode_header, encode_offset};
use super::{BitmapWrite, Options, PackReuse, PackWrite};

struct ReuseEntry {
    offset: u64,
    end: u64,
}

struct ReusedPack {
    path: PathBuf,
    data: Vec<u8>,
    entries: Vec<ReuseEntry>,
    oids_by_offset: HashMap<u64, Oid>,
}

pub(crate) struct ReusePlan {
    pub objects: u32,
    pub packs_used: u32,
    packs: Vec<ReusedPack>,
}

impl ReusePlan {
    /// Appends the reused pack entries, without the pack header, to `out`.
    pub(super) fn append_to(&self, out: &mut Vec<u8>, options: &Options, hash: HashKind) -> Result<()> {
        for pack in &self.packs {
            let too_large = || Error::fatal(format!("pack {} is too large", pack.path.display()));
            let mut new_offsets: HashMap<u64, u64> = HashMap::new();
            for item in &pack.entries {
                let offset = usize::try_from(item.offset).map_err(|_| too_large())?;
                let item_end = usize::try_from(item.end).map_err(|_| too_large())?;
                let raw = &pack.data[offset..item_end];
                let entry = pack::parse_entry(raw, item.offset, hash)?;
                let new_offset = out.len() as u64;
                match entry.kind {
                    EntryKind::Object(_) | EntryKind::RefDelta { .. } => out.extend_from_slice(raw),
                    EntryKind::OffsetDelta { base } => {
                        let data_start = usize::try_from(entry.data).map_err(|_| too_large())?;
                        let expected = || {
                            Error::fatal(format!(
                                "expected object at offset {base} in pack {}",
                                pack.path.display()
                            ))
                        };
                        if options.allow_ofs_delta {
                            let base_offset = *new_offsets.get(&base).ok_or_else(expected)?;
                            if base_offset >= new_offset {
                                return Err(expected());
                            }
                            out.extend_from_slice(&encode_header(6, entry.size));
                            out.extend_from_slice(&encode_offset(new_offset - base_offset));
                            out.extend_from_slice(&pack.data[data_start..item_end]);
                        } else {
                            let base_oid = pack.oids_by_offset.get(&base).ok_or_else(expected)?;
                            out.extend_from_slice(&encode_header(7, entry.size));
                            out.extend_from_slice(base_oid.as_raw());
                            out.extend_from_slice(&pack.data[data_start..item_end]);
                        }
                    }
                }
                new_offsets.insert(item.offset, new_offset);
            }
        }
        Ok(())
    }
}

struct MidxLayout {
    /// `(pack id, offset)` by bitmap position (pseudo-pack order).
    positions: Vec<(u32, u64)>,
    /// Bitmap position of a MIDX object by `(pack id, offset)`.
    by_pack_offset: HashMap<(u32, u64), u32>,
}

impl MidxLayout {
    fn build(bitmap: &BitmapIndex) -> Option<Self> {
        let BitmapSource::Midx { midx, .. } = &bitmap.source else {
            return None;
        };
        let revindex = bitmap.midx_revindex_flat()?;
        if revindex.len() != bitmap.object_count() as usize {
            return None;
        }
        let mut positions = Vec::with_capacity(revindex.len());
        let mut by_pack_offset = HashMap::with_capacity(revindex.len());
        for (pos, &midx_pos) in revindex.iter().enumerate() {
            let pack_id = midx.object_pack_id(midx_pos).ok().flatten()?;
            let offset = midx.object_offset(midx_pos).ok().flatten()?;
            positions.push((pack_id, offset));
            by_pack_offset.insert((pack_id, offset), pos as u32);
        }
        Some(Self { positions, by_pack_offset })
    }
}

struct CandidateSpec {
    pack_at: usize,
    pack_id: Option<u32>,
    bitmap_pos: u32,
    bitmap_nr: u32,
}

fn pack_data_end(data: &[u8], pack: &PackInfo, hash: HashKind) -> Option<u64> {
    let raw = hash.raw_len();
    if data.len() < 12 + raw || data.get(..4) != Some(b"PACK".as_slice()) {
        return None;
    }
    let version = u32::from_be_bytes(data.get(4..8)?.try_into().ok()?);
    if version != 2 {
        return None;
    }
    let count = u32::from_be_bytes(data.get(8..12)?.try_into().ok()?);
    if count == 0 || count != pack.index.len() || count as usize != pack.offset_order.len() {
        return None;
    }
    let pack_end = (data.len() - raw) as u64;
    if pack.offset_order.first().map(|entry| entry.0) != Some(12) {
        return None;
    }
    for (index, &(offset, _)) in pack.offset_order.iter().enumerate() {
        let end = pack.offset_order.get(index + 1).map_or(pack_end, |entry| entry.0);
        if offset >= end || end > pack_end {
            return None;
        }
    }
    Some(pack_end)
}

fn offset_slot(pack: &PackInfo, offset: u64, pack_end: u64) -> Option<(usize, u64)> {
    let slot = pack.offset_order.binary_search_by_key(&offset, |entry| entry.0).ok()?;
    let end = pack.offset_order.get(slot + 1).map_or(pack_end, |entry| entry.0);
    Some((slot, end))
}

fn locate_bit(
    bit_pos: u32,
    spec: &CandidateSpec,
    pack: &PackInfo,
    layout: Option<&MidxLayout>,
    pack_end: u64,
) -> Option<(usize, u64, u64)> {
    if let Some(layout) = layout {
        let &(pack_id, offset) = layout.positions.get(bit_pos as usize)?;
        if Some(pack_id) != spec.pack_id {
            return None;
        }
        let (slot, end) = offset_slot(pack, offset, pack_end)?;
        Some((slot, offset, end))
    } else {
        let slot = (bit_pos as usize).checked_sub(spec.bitmap_pos as usize)?;
        let &(offset, _) = pack.offset_order.get(slot)?;
        let end = pack.offset_order.get(slot + 1).map_or(pack_end, |entry| entry.0);
        Some((slot, offset, end))
    }
}

fn result_has_bits(result: &Words, start: u32, nr: u32) -> bool {
    if nr == 0 {
        return false;
    }
    let start = start as usize;
    let end = start + nr as usize;
    let words = result.raw_words();
    let first_word = start / 64;
    let last_word = (end - 1) / 64;
    for word_index in first_word..=last_word {
        let Some(&word) = words.get(word_index) else { continue };
        let mut masked = word;
        if word_index == first_word {
            masked &= u64::MAX << (start % 64);
        }
        if word_index == last_word && end % 64 != 0 {
            masked &= (1u64 << (end % 64)) - 1;
        }
        if masked != 0 {
            return true;
        }
    }
    false
}

impl PackWrite<'_> {
    fn reuse_allowed(&self) -> bool {
        let options = self.options;
        if options.pack_reuse == PackReuse::None {
            return false;
        }
        if !options.stdout || !options.revs || options.incremental {
            return false;
        }
        if options.use_bitmap_index == Some(false) {
            return false;
        }
        if options.write_bitmap_index != BitmapWrite::No || options.shallow {
            return false;
        }
        if options.stdin_packs.is_some() || options.cruft {
            return false;
        }
        if options.honor_pack_keep && self.packs.list.iter().any(|pack| pack.local && pack.keep) {
            return false;
        }
        if !options.keep_packs.is_empty()
            || self.packs.list.iter().any(|pack| pack.keep_in_core || pack.keep_in_core_open)
        {
            return false;
        }
        if options.local && self.packs.list.iter().any(|pack| !pack.local) {
            return false;
        }
        true
    }

    pub(super) fn plan_reuse(&mut self) -> Result<()> {
        if !self.reuse_allowed() {
            return Ok(());
        }
        let Some(bitmap) = crate::bitmap::open_bitmap(self.odb, self.repository)? else {
            return Ok(());
        };
        let mut result = Words::new();
        for entry in &self.entries.entries {
            if entry.preferred_base {
                continue;
            }
            if let Some(position) = bitmap.object_position(&entry.oid) {
                result.set(position as usize);
            }
        }
        if result.is_empty() {
            return Ok(());
        }
        let multi_packs: Option<Vec<BitmappedPack>> =
            if self.options.pack_reuse == PackReuse::Multi {
                bitmap.midx_bitmapped_packs()
            } else {
                None
            };
        let is_multi = multi_packs.is_some();
        let is_midx = matches!(&bitmap.source, BitmapSource::Midx { .. });
        let layout = if is_midx { MidxLayout::build(&bitmap) } else { None };
        if is_midx && layout.is_none() {
            return Ok(());
        }
        let mut specs = Vec::new();
        if let Some(packs) = multi_packs {
            for info in packs {
                let found = self.packs.list.iter().position(|pack| pack.path == info.path);
                let Some(pack_at) = found else {
                    let name = String::from_utf8_lossy(&info.name);
                    self.warn(format!("unable to load pack: '{name}', disabling pack-reuse"));
                    return Ok(());
                };
                if info.bitmap_nr == 0 || !self.packs.list[pack_at].path.is_file() {
                    continue;
                }
                specs.push(CandidateSpec {
                    pack_at,
                    pack_id: Some(info.pack_id),
                    bitmap_pos: info.bitmap_pos,
                    bitmap_nr: info.bitmap_nr,
                });
            }
            specs.sort_by_key(|spec| spec.bitmap_pos);
        } else {
            let Some(path) = bitmap.reuse_pack_path() else { return Ok(()) };
            let found = self.packs.list.iter().position(|pack| pack.path == path);
            let Some(pack_at) = found else { return Ok(()) };
            let len = self.packs.list[pack_at].index.len();
            if len == 0 {
                return Ok(());
            }
            let pack_id = if is_midx { bitmap.midx_preferred_pack_id() } else { None };
            if is_midx && pack_id.is_none() {
                return Ok(());
            }
            specs.push(CandidateSpec { pack_at, pack_id, bitmap_pos: 0, bitmap_nr: len });
        }
        if specs.is_empty() {
            return Ok(());
        }
        let hash = self.hash;
        let mut reuse = Words::new();
        let mut plan_packs: Vec<ReusedPack> = Vec::new();
        for spec in &specs {
            if !result_has_bits(&result, spec.bitmap_pos, spec.bitmap_nr) {
                continue;
            }
            let pack = &self.packs.list[spec.pack_at];
            let data = match fs::read(&pack.path) {
                Ok(data) => data,
                Err(_) if is_multi => continue,
                Err(_) => return Ok(()),
            };
            let Some(pack_end) = pack_data_end(&data, pack, hash) else {
                if is_multi {
                    continue;
                }
                return Ok(());
            };
            let start_bit = spec.bitmap_pos as usize;
            let end_bit = start_bit + spec.bitmap_nr as usize;
            let mut marked: Vec<u32> = Vec::new();
            let mut pos_word = start_bit / 64;
            if spec.bitmap_pos == 0 {
                let words = result.raw_words();
                let limit = ((spec.bitmap_nr / 64) as usize).min(words.len());
                while pos_word < limit && words[pos_word] == u64::MAX {
                    let base = pos_word * 64;
                    for bit in base..base + 64 {
                        reuse.set(bit);
                        marked.push(bit as u32);
                    }
                    pos_word += 1;
                }
            }
            let skip_before = pos_word * 64;
            for bit in result.set_bits() {
                if bit < skip_before || bit < start_bit {
                    continue;
                }
                if bit >= end_bit {
                    break;
                }
                let Some((slot, offset, end)) =
                    locate_bit(bit as u32, spec, pack, layout.as_ref(), pack_end)
                else {
                    return Ok(());
                };
                if slot >= pack.index.len() as usize {
                    break;
                }
                let Ok(offset_index) = usize::try_from(offset) else { break };
                let Ok(end_index) = usize::try_from(end) else { break };
                let Some(raw) = data.get(offset_index..end_index) else { break };
                let Ok(entry) = pack::parse_entry(raw, offset, hash) else { break };
                let base_offset = match entry.kind {
                    EntryKind::Object(_) => None,
                    EntryKind::OffsetDelta { base } => Some(base),
                    EntryKind::RefDelta { base } => {
                        match pack.index.find(&base) {
                            Some(position) => pack.index.offset(position).ok(),
                            None => None,
                        }
                    }
                };
                if matches!(entry.kind, EntryKind::RefDelta { .. }) && base_offset.is_none() {
                    continue;
                }
                if let Some(base) = base_offset {
                    let base_bitmap = if let Some(pack_id) = spec.pack_id {
                        layout
                            .as_ref()
                            .and_then(|layout| layout.by_pack_offset.get(&(pack_id, base)).copied())
                    } else {
                        match pack.offset_order.binary_search_by_key(&base, |entry| entry.0) {
                            Ok(base_pos) if base_pos < slot => {
                                Some((spec.bitmap_pos as usize + base_pos) as u32)
                            }
                            _ => None,
                        }
                    };
                    let Some(base_bitmap) = base_bitmap else { continue };
                    if !reuse.get(base_bitmap as usize) {
                        continue;
                    }
                }
                reuse.set(bit);
                marked.push(bit as u32);
            }
            if marked.is_empty() {
                continue;
            }
            let mut entries = Vec::with_capacity(marked.len());
            let mut oids_by_offset = HashMap::new();
            for &bit in &marked {
                let Some((slot, offset, end)) =
                    locate_bit(bit, spec, pack, layout.as_ref(), pack_end)
                else {
                    return Ok(());
                };
                let Some(entry) = pack.offset_order.get(slot) else { return Ok(()) };
                let Some(oid) = pack.oid_at(entry.1) else { return Ok(()) };
                oids_by_offset.insert(offset, oid);
                entries.push(ReuseEntry { offset, end });
            }
            plan_packs.push(ReusedPack {
                path: pack.path.clone(),
                data,
                entries,
                oids_by_offset,
            });
        }
        let objects = reuse.popcount();
        if objects == 0 || plan_packs.is_empty() {
            return Ok(());
        }
        let mut reused_oids: HashSet<Oid> = HashSet::with_capacity(objects as usize);
        for bit in reuse.set_bits() {
            let Some(oid) = bitmap.object_oid(bit as u32) else {
                return Ok(());
            };
            if !reused_oids.insert(oid) {
                return Ok(());
            }
        }
        if reused_oids.len() != objects as usize {
            return Ok(());
        }
        let mut kept = Vec::with_capacity(self.entries.entries.len());
        let mut removed = 0usize;
        for entry in &self.entries.entries {
            if reused_oids.contains(&entry.oid) {
                if entry.preferred_base {
                    return Ok(());
                }
                removed += 1;
            } else {
                kept.push(entry.clone());
            }
        }
        if removed != objects as usize {
            return Ok(());
        }
        self.entries.entries = kept;
        self.entries.index.clear();
        let mut nr_result = 0usize;
        for (at, entry) in self.entries.entries.iter().enumerate() {
            self.entries.index.insert(entry.oid, at);
            if !entry.preferred_base {
                nr_result += 1;
            }
        }
        self.entries.nr_result = nr_result;
        self.reuse = Some(ReusePlan {
            objects,
            packs_used: plan_packs.len() as u32,
            packs: plan_packs,
        });
        Ok(())
    }
}
