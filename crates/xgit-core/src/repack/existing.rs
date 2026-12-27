//! Existing packs, their keep and cruft lists, and the packs a repack marks for deletion.
//!
//! Ported from upstream Git `repack.c` (`existing_packs_*`) and `packfile.c`.

use std::collections::HashSet;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::midx::MultiPackIndex;
use crate::odb::Odb;
use crate::oid::HashKind;
use crate::packidx::PackIndex;
use crate::{Error, Result};

pub struct ExistingPack {
    /// The basename with `.pack`, such as `pack-<hash>.pack`.
    pub name: Vec<u8>,
    /// The basename without `.pack`.
    pub stem: Vec<u8>,
    pub path: PathBuf,
    pub local: bool,
    pub keep: bool,
    pub promisor: bool,
    pub cruft: bool,
    pub pack_size: u64,
    pub num_objects: u32,
    pub index: PackIndex,
    pub midx_member: bool,
}

impl ExistingPack {
    pub fn pack_hash(&self) -> Vec<u8> {
        if let Some(checksum) = self.index.pack_checksum() {
            return checksum.to_string().into_bytes();
        }
        self.stem
            .rsplit(|&byte| byte == b'-')
            .next()
            .unwrap_or(&self.stem)
            .to_vec()
    }

    pub fn objects(&self) -> Vec<crate::oid::Oid> {
        (0..self.num_objects).filter_map(|at| self.index.oid(at)).collect()
    }
}

pub struct PackState {
    pub stem: Vec<u8>,
    pub delete: bool,
    pub retain: bool,
}

pub struct ExistingPacks {
    pub packs: Vec<ExistingPack>,
    pub kept_packs: Vec<Vec<u8>>,
    pub non_kept: Vec<PackState>,
    pub cruft: Vec<PackState>,
    pub midx_packs: Vec<Vec<u8>>,
}

fn canonical_key(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn scan_directory(
    directory: &Path,
    local: bool,
    hash: HashKind,
    midx: Option<&MultiPackIndex>,
    packs: &mut Vec<ExistingPack>,
) -> Result<()> {
    let pack_dir = directory.join("pack");
    let entries = match fs::read_dir(&pack_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::io("unable to read", &pack_dir, &error)),
    };
    let mut names: Vec<Vec<u8>> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| Error::io("unable to read", &pack_dir, &error))?;
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if bytes.ends_with(b".pack") {
            names.push(bytes.to_vec());
        }
    }
    names.sort();
    for name in names {
        let path = pack_dir.join(std::ffi::OsStr::from_bytes(&name));
        let idx_path = path.with_extension("idx");
        if !idx_path.is_file() {
            continue;
        }
        let Ok(index) = PackIndex::open(&idx_path, hash) else { continue };
        let num_objects = index.len();
        let stem = name.strip_suffix(b".pack").unwrap_or(&name).to_vec();
        let pack_size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        let midx_member = midx.is_some_and(|midx| midx.contains_pack(&name));
        packs.push(ExistingPack {
            name,
            stem,
            keep: path.with_extension("keep").is_file(),
            promisor: path.with_extension("promisor").is_file(),
            cruft: path.with_extension("mtimes").is_file(),
            path,
            local,
            pack_size,
            num_objects,
            index,
            midx_member,
        });
    }
    Ok(())
}

impl ExistingPacks {
    pub fn collect(
        odb: &Odb,
        hash: HashKind,
        midx: Option<&MultiPackIndex>,
        extra_keep: &[Vec<u8>],
    ) -> Result<Self> {
        let mut packs = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let primary = odb.directory().0.to_path_buf();
        let primary_key = canonical_key(&primary);
        scan_directory(&primary, true, hash, midx, &mut packs)?;
        seen.insert(primary_key);
        for alternate in odb.alternates() {
            let key = canonical_key(&alternate);
            if seen.insert(key) {
                scan_directory(&alternate, false, hash, midx, &mut packs)?;
            }
        }
        let mut kept_packs = Vec::new();
        let mut non_kept = Vec::new();
        let mut cruft = Vec::new();
        let mut midx_packs = Vec::new();
        for pack in &packs {
            if pack.midx_member {
                midx_packs.push(pack.name.clone());
            }
            if !pack.local {
                continue;
            }
            if pack.keep || extra_keep.iter().any(|name| name.as_slice() == pack.name.as_slice()) {
                kept_packs.push(pack.stem.clone());
            } else if pack.cruft {
                cruft.push(PackState { stem: pack.stem.clone(), delete: false, retain: false });
            } else {
                non_kept.push(PackState { stem: pack.stem.clone(), delete: false, retain: false });
            }
        }
        kept_packs.sort();
        non_kept.sort_by(|a, b| a.stem.cmp(&b.stem));
        cruft.sort_by(|a, b| a.stem.cmp(&b.stem));
        midx_packs.sort();
        Ok(Self { packs, kept_packs, non_kept, cruft, midx_packs })
    }

    pub fn has_non_kept(&self) -> bool {
        !self.non_kept.is_empty() || !self.cruft.is_empty()
    }

    pub fn retain_cruft(&mut self, stem: &[u8]) {
        if let Some(state) = self.cruft.iter_mut().find(|state| state.stem == stem) {
            state.retain = true;
        }
    }

    pub fn retain_midx_packs(&mut self) {
        for name in &self.midx_packs {
            let mut stem = name.as_slice();
            stem = stem.strip_suffix(b".pack").unwrap_or(stem);
            stem = stem.strip_suffix(b".idx").unwrap_or(stem);
            if let Some(state) = self.non_kept.iter_mut().find(|state| state.stem == stem) {
                state.retain = true;
            }
            if let Some(state) = self.cruft.iter_mut().find(|state| state.stem == stem) {
                state.retain = true;
            }
        }
    }

    fn mark_list(list: &mut [PackState], names: &HashSet<Vec<u8>>, hex_len: usize) {
        for state in list.iter_mut() {
            let Some(hex) = state.stem.get(state.stem.len().saturating_sub(hex_len)..) else {
                continue;
            };
            if state.stem.len() < hex_len {
                continue;
            }
            if state.retain {
                state.delete = false;
            } else if !names.contains(hex) {
                state.delete = true;
            }
        }
    }

    pub fn mark_for_deletion(&mut self, names: &HashSet<Vec<u8>>, hex_len: usize) {
        Self::mark_list(&mut self.non_kept, names, hex_len);
        Self::mark_list(&mut self.cruft, names, hex_len);
    }

    pub fn is_kept_stem(&self, stem: &[u8]) -> bool {
        self.kept_packs.iter().any(|kept| kept == stem)
    }
}
