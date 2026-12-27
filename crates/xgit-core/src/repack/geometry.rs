//! Choosing which existing packs a geometric repack rolls up.
//!
//! Ported from upstream Git `repack-geometry.c`.

use std::collections::HashSet;
use std::path::Path;

use crate::midx::MultiPackIndex;
use crate::{Error, Result};

use super::existing::ExistingPacks;

pub struct Geometry {
    pub pack: Vec<usize>,
    pub promisor_pack: Vec<usize>,
    pub split: usize,
    pub promisor_split: usize,
    pub split_factor: i64,
    pub midx_tip_rewritten: bool,
}

fn pack_name(packs: &ExistingPacks, at: usize) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    String::from_utf8_lossy(packs.packs[at].path.as_os_str().as_bytes()).into_owned()
}

pub fn init(
    existing: &ExistingPacks,
    local_only: bool,
    pack_kept_objects: bool,
    midx: Option<&MultiPackIndex>,
    layer_threshold: Option<i64>,
) -> Geometry {
    let mut pack = Vec::new();
    let mut promisor_pack = Vec::new();
    let threshold_set = layer_threshold.is_some();
    let threshold = layer_threshold.unwrap_or(0);
    for (at, entry) in existing.packs.iter().enumerate() {
        if threshold_set
            && let Some(midx) = midx
            && entry.midx_member
        {
            let tip = midx.tip();
            let tip_packs = tip.map_or(0, |layer| i64::from(layer.num_packs));
            let in_tip = tip.is_some_and(|layer| {
                layer
                    .pack_names
                    .iter()
                    .any(|name| crate::midx::cmp_idx_or_pack_name(&entry.name, name).is_eq())
            });
            if tip_packs < threshold || !in_tip {
                continue;
            }
        }
        if local_only && !entry.local {
            continue;
        }
        if !pack_kept_objects {
            if entry.keep {
                continue;
            }
            if existing.is_kept_stem(&entry.stem) {
                continue;
            }
        }
        if entry.cruft {
            continue;
        }
        if entry.promisor {
            promisor_pack.push(at);
        } else {
            pack.push(at);
        }
    }
    pack.sort_by_key(|&at| existing.packs[at].num_objects);
    promisor_pack.sort_by_key(|&at| existing.packs[at].num_objects);
    Geometry {
        pack,
        promisor_pack,
        split: 0,
        promisor_split: 0,
        split_factor: 0,
        midx_tip_rewritten: false,
    }
}

fn weight(packs: &ExistingPacks, at: usize) -> i64 {
    i64::from(packs.packs[at].num_objects)
}

fn compute_split(
    list: &[usize],
    packs: &ExistingPacks,
    split_factor: i64,
) -> Result<usize> {
    if list.is_empty() {
        return Ok(0);
    }
    let mut i = list.len() - 1;
    while i > 0 {
        let ours = list[i];
        let prev = list[i - 1];
        let Some(product) = split_factor.checked_mul(weight(packs, prev)) else {
            return Err(Error::fatal(format!(
                "pack {} too large to consider in geometric progression",
                pack_name(packs, prev)
            )));
        };
        if weight(packs, ours) < product {
            break;
        }
        i -= 1;
    }
    let mut split = i;
    if split != 0 {
        split += 1;
    }
    let mut total_size: i64 = 0;
    for &at in &list[..split] {
        total_size = total_size.checked_add(weight(packs, at)).ok_or_else(|| {
            Error::fatal(format!("pack {} too large to roll up", pack_name(packs, at)))
        })?;
    }
    for &at in &list[split..] {
        let Some(product) = split_factor.checked_mul(total_size) else {
            return Err(Error::fatal(format!(
                "pack {} too large to roll up",
                pack_name(packs, at)
            )));
        };
        if weight(packs, at) < product {
            total_size = total_size.checked_add(weight(packs, at)).ok_or_else(|| {
                Error::fatal(format!("pack {} too large to roll up", pack_name(packs, at)))
            })?;
            split += 1;
        } else {
            break;
        }
    }
    Ok(split)
}

impl Geometry {
    pub fn split(&mut self, packs: &ExistingPacks) -> Result<()> {
        self.split = compute_split(&self.pack, packs, self.split_factor)?;
        self.promisor_split = compute_split(&self.promisor_pack, packs, self.split_factor)?;
        for &at in &self.pack[..self.split] {
            if packs.packs[at].midx_member {
                self.midx_tip_rewritten = true;
            }
        }
        Ok(())
    }

    pub fn preferred_pack<'a>(&self, existing: &'a ExistingPacks) -> Option<&'a super::existing::ExistingPack> {
        if self.split == self.pack.len() {
            return None;
        }
        for i in (self.split + 1..=self.pack.len()).rev() {
            let pack = &existing.packs[self.pack[i - 1]];
            if pack.local {
                return Some(pack);
            }
        }
        None
    }

    pub fn remove_redundant(
        &self,
        existing: &ExistingPacks,
        names: &HashSet<Vec<u8>>,
        packdir: &Path,
        objects_dir: &Path,
        wrote_incremental_midx: bool,
        midx_after: Option<&MultiPackIndex>,
        stderr: &mut dyn std::io::Write,
    ) -> Result<()> {
        let mut remove = |list: &[usize], split: usize| -> Result<()> {
            for &at in &list[..split] {
                let pack = &existing.packs[at];
                if names.contains(&pack.pack_hash()) {
                    continue;
                }
                if pack.keep || existing.is_kept_stem(&pack.stem) {
                    continue;
                }
                super::install::remove_redundant_pack(
                    packdir,
                    objects_dir,
                    &pack.stem,
                    wrote_incremental_midx,
                    midx_after,
                    stderr,
                )?;
            }
            Ok(())
        };
        remove(&self.pack, self.split)?;
        remove(&self.promisor_pack, self.promisor_split)?;
        Ok(())
    }
}
