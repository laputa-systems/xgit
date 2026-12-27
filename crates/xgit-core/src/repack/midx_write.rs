//! Writing the multi-pack-index after a repack.
//!
//! Ported from upstream Git `repack-midx.c`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::midx::{self, Context as MidxContext, MultiPackIndex, WriteOptions};
use crate::odb::Notices;
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

use super::existing::ExistingPacks;
use super::geometry::Geometry;
use super::install::GeneratedPack;
use super::WriteMidx;

struct SnapshotRef<'a> {
    refs: &'a Refs,
    odb: &'a crate::odb::Odb,
    patterns: Vec<Vec<u8>>,
    seen: HashSet<Oid>,
    out: Vec<u8>,
}

impl SnapshotRef<'_> {
    fn add(&mut self, reference: &crate::refs::Reference, preferred: bool) -> Result<()> {
        let peeled = match self.refs.peel(reference, self.odb)? {
            Some(oid) => oid,
            None => reference.oid,
        };
        if !self.seen.insert(peeled) {
            return Ok(());
        }
        match self.odb.info(&peeled) {
            Ok(Some(info)) if info.kind == crate::object::ObjectKind::Commit => {}
            Ok(_) => return Ok(()),
            Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(crate::odb::ReadError::Failed(error)) => return Err(error),
        }
        if preferred {
            self.out.push(b'+');
        }
        self.out.extend_from_slice(peeled.to_string().as_bytes());
        self.out.push(b'\n');
        Ok(())
    }
}

/// Creates the refs snapshot `multi-pack-index write --refs-snapshot` reads.
pub fn create_refs_snapshot(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    packdir: &Path,
    odb: &crate::odb::Odb,
) -> Result<PathBuf> {
    let refs = Refs::open(repository)?;
    let mut patterns = Vec::new();
    for entry in repository.config.get_all("pack.preferbitmaptips") {
        patterns.push(entry.string()?.to_vec());
    }
    let _ = (environment, directory);
    let mut snapshot = SnapshotRef {
        refs: &refs,
        odb,
        patterns,
        seen: HashSet::new(),
        out: Vec::new(),
    };
    for pattern in snapshot.patterns.clone() {
        let mut prefix = pattern.clone();
        if !prefix.ends_with(b"/") {
            prefix.push(b'/');
        }
        for listed in refs.list_all(&prefix)? {
            if let Ok(reference) = listed {
                snapshot.add(&reference, true)?;
            }
        }
    }
    for listed in refs.list_all(b"")? {
        if let Ok(reference) = listed {
            snapshot.add(&reference, false)?;
        }
    }
    let mut prefix = packdir.as_os_str().as_bytes().to_vec();
    if !prefix.ends_with(b"/") {
        prefix.push(b'/');
    }
    prefix.extend_from_slice(b"bitmap-ref-tips_");
    let (name, mut file) = crate::tempfile::create(&prefix)
        .map_err(|error| Error::io("unable to create", packdir, &error))?;
    let path = PathBuf::from(std::ffi::OsString::from_vec(name));
    file.write_all(&snapshot.out)
        .map_err(|error| Error::io("could not write refs snapshot", &path, &error))?;
    Ok(path)
}

fn same_pack(a: &[u8], b: &[u8]) -> bool {
    midx::cmp_idx_or_pack_name(a, b).is_eq()
}

pub fn midx_has_unknown_packs(
    include: &BTreeSet<Vec<u8>>,
    geometry: Option<&Geometry>,
    existing: &ExistingPacks,
    base: Option<&MultiPackIndex>,
) -> bool {
    for pack_name in &existing.midx_packs {
        if include.iter().any(|name| same_pack(name, pack_name))
            || base.is_some_and(|midx| midx.contains_pack(pack_name))
        {
            continue;
        }
        if let Some(geometry) = geometry {
            let mut found = false;
            for &at in &geometry.pack[..geometry.split] {
                let pack = &existing.packs[at];
                let mut idx = pack.stem.clone();
                idx.extend_from_slice(b".idx");
                if same_pack(pack_name, &idx) {
                    found = true;
                    break;
                }
            }
            if found {
                continue;
            }
        } else {
            let mut stem = pack_name.as_slice();
            stem = stem.strip_suffix(b".pack").unwrap_or(stem);
            stem = stem.strip_suffix(b".idx").unwrap_or(stem);
            if existing.non_kept.iter().any(|state| state.stem == stem && !state.delete) {
                continue;
            }
        }
        return true;
    }
    false
}

pub fn midx_included_packs(
    existing: &ExistingPacks,
    geometry: Option<&Geometry>,
    names: &BTreeMap<Vec<u8>, GeneratedPack>,
    midx_must_contain_cruft: bool,
    base: Option<&MultiPackIndex>,
) -> BTreeSet<Vec<u8>> {
    let mut include = BTreeSet::new();
    for stem in &existing.kept_packs {
        let mut name = stem.clone();
        name.extend_from_slice(b".idx");
        include.insert(name);
    }
    for hash in names.keys() {
        let mut name = b"pack-".to_vec();
        name.extend_from_slice(hash);
        name.extend_from_slice(b".idx");
        include.insert(name);
    }
    if let Some(geometry) = geometry {
        for &at in &geometry.pack[geometry.split..] {
            let pack = &existing.packs[at];
            if !pack.local {
                continue;
            }
            let mut name = pack.stem.clone();
            name.extend_from_slice(b".idx");
            include.insert(name);
        }
    } else {
        for state in &existing.non_kept {
            if state.delete {
                continue;
            }
            let mut name = state.stem.clone();
            name.extend_from_slice(b".idx");
            include.insert(name);
        }
    }
    let include_cruft = midx_must_contain_cruft
        || (geometry.is_none() && !existing.kept_packs.is_empty())
        || midx_has_unknown_packs(&include, geometry, existing, base);
    if include_cruft {
        for state in &existing.cruft {
            if state.delete {
                continue;
            }
            let mut name = state.stem.clone();
            name.extend_from_slice(b".idx");
            include.insert(name);
        }
    }
    include
}

fn remove_redundant_bitmaps(include: &BTreeSet<Vec<u8>>, packdir: &Path) {
    for idx in include {
        let Some(stem) = idx.strip_suffix(b".idx") else { continue };
        let mut name = stem.to_vec();
        name.extend_from_slice(b".bitmap");
        let path = packdir.join(std::ffi::OsStr::from_bytes(&name));
        let _ = fs::remove_file(path);
    }
}

pub struct MidxRequest<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub objects_dir: &'a Path,
    pub packdir: &'a Path,
    pub hash: crate::oid::HashKind,
    pub notices: &'a Notices,
    pub existing: &'a ExistingPacks,
    pub geometry: Option<&'a Geometry>,
    pub names: &'a BTreeMap<Vec<u8>, GeneratedPack>,
    pub refs_snapshot: Option<&'a Path>,
    pub show_progress: bool,
    pub write_bitmaps: bool,
    pub midx_must_contain_cruft: bool,
    pub mode: WriteMidx,
    pub split_factor: i64,
}

fn preferred_pack_name(request: &MidxRequest<'_>) -> Option<Vec<u8>> {
    if let Some(geometry) = request.geometry
        && let Some(pack) = geometry.preferred_pack(request.existing)
    {
        return Some(pack.name.clone());
    }
    for (hash, pack) in request.names {
        if pack.has_ext(".mtimes") {
            continue;
        }
        let mut name = b"pack-".to_vec();
        name.extend_from_slice(hash);
        name.extend_from_slice(b".pack");
        return Some(name);
    }
    None
}

fn write_default(request: &MidxRequest<'_>, stderr: &mut dyn Write) -> Result<()> {
    let include = midx_included_packs(
        request.existing,
        request.geometry,
        request.names,
        request.midx_must_contain_cruft,
        None,
    );
    if include.is_empty() {
        return Ok(());
    }
    let preferred = preferred_pack_name(request);
    let midx_ctx = MidxContext {
        repository: request.repository,
        environment: request.environment,
        directory: request.directory,
        hash: request.hash,
        objects_dir: request.objects_dir.to_path_buf(),
        notices: request.notices,
    };
    let options = WriteOptions {
        preferred_pack: preferred,
        refs_snapshot: request
            .refs_snapshot
            .map(|path| path.as_os_str().as_bytes().to_vec()),
        bitmap: request.write_bitmaps,
        incremental: false,
        no_chain: false,
        stdin_packs: Some(include.iter().cloned().collect()),
        base: None,
        progress: request.show_progress,
    };
    let mut out = Vec::new();
    let status = midx::write(&midx_ctx, &options, stderr, &mut out)?;
    if status != 0 {
        return Err(Error::Status(status));
    }
    if request.write_bitmaps {
        remove_redundant_bitmaps(&include, request.packdir);
    }
    Ok(())
}

pub fn write_midx(request: &MidxRequest<'_>, stderr: &mut dyn Write) -> Result<()> {
    match request.mode {
        WriteMidx::None => Ok(()),
        WriteMidx::Default => write_default(request, stderr),
        WriteMidx::Incremental => super::midx_incremental::write_incremental(request, stderr),
    }
}

