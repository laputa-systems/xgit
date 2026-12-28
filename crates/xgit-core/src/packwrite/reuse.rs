//! Reusing objects from an existing bitmapped pack, as upstream `reuse_partial_packfile_from_bitmap`.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use crate::oid::{HashKind, Oid};
use crate::pack::{self, EntryKind};
use crate::{Error, Result};

use super::write::encode_header;
use super::{BitmapWrite, Options, PackReuse, PackWrite};

struct ReuseEntry {
    offset: u64,
    end: u64,
}

pub(crate) struct ReusePlan {
    pub objects: u32,
    data: Vec<u8>,
    pack_end: u64,
    entries: Vec<ReuseEntry>,
    oids_by_offset: HashMap<u64, Oid>,
    path: PathBuf,
}

impl ReusePlan {
    /// Appends the reused pack entries, without the pack header, to `out`.
    pub(super) fn append_to(&self, out: &mut Vec<u8>, options: &Options, hash: HashKind) -> Result<()> {
        let start = 12usize;
        let end = usize::try_from(self.pack_end)
            .map_err(|_| Error::fatal(format!("pack {} is too large", self.path.display())))?;
        if options.allow_ofs_delta {
            out.extend_from_slice(&self.data[start..end]);
            return Ok(());
        }
        for item in &self.entries {
            let offset = usize::try_from(item.offset)
                .map_err(|_| Error::fatal(format!("pack {} is too large", self.path.display())))?;
            let item_end = usize::try_from(item.end)
                .map_err(|_| Error::fatal(format!("pack {} is too large", self.path.display())))?;
            let raw = &self.data[offset..item_end];
            let entry = pack::parse_entry(raw, item.offset, hash)?;
            match entry.kind {
                EntryKind::Object(_) | EntryKind::RefDelta { .. } => out.extend_from_slice(raw),
                EntryKind::OffsetDelta { base } => {
                    let Some(base_oid) = self.oids_by_offset.get(&base) else {
                        return Err(Error::fatal(format!(
                            "expected object at offset {base} in pack {}",
                            self.path.display()
                        )));
                    };
                    out.extend_from_slice(&encode_header(7, entry.size));
                    out.extend_from_slice(base_oid.as_raw());
                    let data_start = usize::try_from(entry.data)
                        .map_err(|_| Error::fatal(format!("pack {} is too large", self.path.display())))?;
                    out.extend_from_slice(&self.data[data_start..item_end]);
                }
            }
        }
        Ok(())
    }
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
        let Some(path) = bitmap.reuse_pack_path() else { return Ok(()) };
        let Some(pack_at) = self.packs.list.iter().position(|pack| pack.path == path) else {
            return Ok(());
        };
        let raw = self.hash.raw_len();
        let data = match fs::read(&path) {
            Ok(data) => data,
            Err(_) => return Ok(()),
        };
        if data.len() < 12 + raw || data.get(..4) != Some(b"PACK".as_slice()) {
            return Ok(());
        }
        let Some(version) = data.get(4..8).and_then(|bytes| <[u8; 4]>::try_from(bytes).ok()) else {
            return Ok(());
        };
        if u32::from_be_bytes(version) != 2 {
            return Ok(());
        }
        let Some(count) = data.get(8..12).and_then(|bytes| <[u8; 4]>::try_from(bytes).ok()) else {
            return Ok(());
        };
        let count = u32::from_be_bytes(count);
        let pack = &self.packs.list[pack_at];
        if count != pack.index.len() || count == 0 {
            return Ok(());
        }
        let pack_end_usize = data.len() - raw;
        let pack_end = pack_end_usize as u64;
        if pack.offset_order.len() != count as usize {
            return Ok(());
        }
        let mut entries = Vec::with_capacity(pack.offset_order.len());
        let mut oids_by_offset = HashMap::with_capacity(pack.offset_order.len());
        for (index, &(offset, position)) in pack.offset_order.iter().enumerate() {
            let end = pack
                .offset_order
                .get(index + 1)
                .map_or(pack_end as u64, |entry| entry.0);
            if offset >= end || end as usize > pack_end_usize {
                return Ok(());
            }
            let Some(oid) = pack.oid_at(position) else { return Ok(()) };
            if bitmap.object_position(&oid).is_none() {
                return Ok(());
            }
            let Some(at) = self.entries.find(&oid) else { return Ok(()) };
            if self.entries.entries[at].preferred_base {
                return Ok(());
            }
            entries.push(ReuseEntry { offset, end });
            oids_by_offset.insert(offset, oid);
        }
        if entries.first().map(|entry| entry.offset) != Some(12)
            || entries.last().map(|entry| entry.end) != Some(pack_end as u64)
        {
            return Ok(());
        }
        let mut keep = Vec::with_capacity(self.entries.entries.len());
        let mut removed = 0usize;
        for entry in &self.entries.entries {
            if pack.holds(&entry.oid).is_some() {
                removed += 1;
            } else {
                keep.push(entry.clone());
            }
        }
        if removed != count as usize {
            return Ok(());
        }
        self.entries.entries = keep;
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
            objects: count,
            data,
            pack_end,
            entries,
            oids_by_offset,
            path,
        });
        Ok(())
    }
}
