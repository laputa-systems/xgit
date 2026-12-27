//! Incremental multi-pack-index layers written by repack.
//!
//! Ported from upstream Git `repack-midx.c` (`write_midx_incremental` and the compaction plan).

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::lockfile::{Lock, LockOptions};
use crate::midx::{self, Context as MidxContext, Layer, MultiPackIndex, WriteOptions};
use crate::packidx::PackIndex;
use crate::{Error, Result};

use super::midx_write::{midx_included_packs, MidxRequest};

#[derive(Clone, Debug)]
struct WriteStep {
    packs: Vec<Vec<u8>>,
    objects_nr: u32,
    preferred: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
enum Step {
    Write(WriteStep),
    Copy { checksum: String },
    Compact { packs: Vec<Vec<u8>>, preferred: Option<Vec<u8>>, to: String },
}

impl Step {
    fn base(&self) -> Option<String> {
        match self {
            Step::Copy { checksum } => Some(checksum.clone()),
            Step::Compact { to, .. } => Some(to.clone()),
            Step::Write(_) => None,
        }
    }
}

fn preferred_pack_in_layer(layer: &Layer) -> Result<u32> {
    let value = layer
        .revindex_first()
        .ok_or_else(|| Error::fatal(format!("could not find preferred pack for MIDX {}", layer.checksum)))?;
    let local_pos = value.checked_sub(layer.num_objects_in_base);
    let local_pack = local_pos
        .and_then(|pos| layer.pack_int_id_at(pos).ok().flatten())
        .ok_or_else(|| Error::fatal(format!("could not find preferred pack for MIDX {}", layer.checksum)))?;
    Ok(local_pack + layer.num_packs_in_base)
}

fn contains_name(names: &[Vec<u8>], name: &[u8]) -> bool {
    names.iter().any(|entry| entry.as_slice() == name)
}

fn include_packs(
    request: &MidxRequest<'_>,
    include: &BTreeSet<Vec<u8>>,
    base: Option<&MultiPackIndex>,
    step: &mut WriteStep,
) -> Result<()> {
    for name in include {
        if contains_name(&step.packs, name)
            || base.is_some_and(|midx| midx.contains_pack(name))
        {
            continue;
        }
        let idx_path = request.packdir.join(std::ffi::OsStr::from_bytes(name));
        let Ok(index) = PackIndex::open(&idx_path, request.hash) else {
            return Err(Error::fatal(format!(
                "cannot open index for {}",
                String::from_utf8_lossy(idx_path.as_os_str().as_bytes())
            )));
        };
        step.objects_nr = step
            .objects_nr
            .checked_add(index.len())
            .ok_or_else(|| Error::fatal("too many objects in MIDX compaction step"))?;
        step.packs.push(name.clone());
    }
    Ok(())
}

fn append_plan(request: &MidxRequest<'_>, original: Option<&MultiPackIndex>) -> Result<Vec<Step>> {
    let include = midx_included_packs(
        request.existing,
        None,
        request.names,
        request.midx_must_contain_cruft,
        original,
    );
    let mut packs: Vec<Vec<u8>> = Vec::new();
    for name in &include {
        if original.is_some_and(|midx| midx.contains_pack(name)) {
            continue;
        }
        packs.push(name.clone());
    }
    if packs.is_empty() && original.is_some() {
        return Ok(Vec::new());
    }
    let mut steps = Vec::new();
    if !packs.is_empty() {
        steps.push(Step::Write(WriteStep {
            packs,
            objects_nr: 0,
            preferred: None,
        }));
    }
    if let Some(original) = original {
        for layer in original.layers.iter().rev() {
            steps.push(Step::Copy { checksum: layer.checksum.to_string() });
        }
    }
    Ok(steps)
}

fn compaction_plan(request: &MidxRequest<'_>, original: Option<&MultiPackIndex>) -> Result<Vec<Step>> {
    let geometry = request
        .geometry
        .ok_or_else(|| Error::fatal("internal: geometric repack without geometry"))?;
    let mut step = WriteStep { packs: Vec::new(), objects_nr: 0, preferred: None };
    for hash in request.names.keys() {
        let mut name = b"pack-".to_vec();
        name.extend_from_slice(hash);
        name.extend_from_slice(b".idx");
        step.packs.push(name);
    }
    for &at in &geometry.pack[..geometry.split] {
        step.objects_nr = step
            .objects_nr
            .checked_add(request.existing.packs[at].num_objects)
            .ok_or_else(|| Error::fatal("too many objects in MIDX compaction step"))?;
    }
    let pack_nr = geometry.pack.len();
    for (offset, &at) in geometry.pack[geometry.split..].iter().enumerate() {
        let i = geometry.split + offset;
        let pack = &request.existing.packs[at];
        if pack.midx_member && !geometry.midx_tip_rewritten {
            continue;
        }
        let mut name = pack.stem.clone();
        name.extend_from_slice(b".idx");
        step.packs.push(name.clone());
        if pack.midx_member || i == pack_nr - 1 {
            step.preferred = Some(name);
        }
        step.objects_nr = step
            .objects_nr
            .checked_add(pack.num_objects)
            .ok_or_else(|| Error::fatal("too many objects in MIDX compaction step"))?;
    }

    let layer_count = original.map_or(0, |midx| midx.layers.len());
    let candidate_tip = if layer_count == 0 {
        None
    } else if geometry.midx_tip_rewritten {
        if layer_count > 1 { Some(layer_count - 2) } else { None }
    } else {
        Some(layer_count - 1)
    };
    let base_subset = match (candidate_tip, original) {
        (Some(tip), Some(original)) => Some(MultiPackIndex {
            layers: original.layers[..=tip].to_vec(),
            hash: request.hash,
            has_chain: true,
        }),
        _ => None,
    };
    let include = midx_included_packs(
        request.existing,
        request.geometry,
        request.names,
        request.midx_must_contain_cruft,
        base_subset.as_ref(),
    );
    include_packs(request, &include, base_subset.as_ref(), &mut step)?;

    let split_factor = request.split_factor;
    let mut cursor = candidate_tip;
    if let Some(original) = original {
        while let Some(index) = cursor {
            let layer = &original.layers[index];
            if i64::from(step.objects_nr) < i64::from(layer.num_objects) / split_factor {
                break;
            }
            let preferred = preferred_pack_in_layer(layer)?;
            for local in 0..layer.num_packs {
                let name = layer.pack_names[local as usize].clone();
                let pack_int_id = local + layer.num_packs_in_base;
                step.packs.push(name.clone());
                if pack_int_id == preferred {
                    step.preferred = Some(name);
                }
            }
            step.objects_nr = step
                .objects_nr
                .checked_add(layer.num_objects)
                .ok_or_else(|| Error::fatal("too many objects in MIDX compaction step"))?;
            cursor = if index == 0 { None } else { Some(index - 1) };
        }
    }

    let mut steps = Vec::new();
    if !step.packs.is_empty() {
        steps.push(Step::Write(step));
    }
    if let Some(original) = original {
        let mut m = cursor;
        while let Some(m_index) = m {
            let mut next_index = m_index;
            let mut objects_nr: u32 = 0;
            loop {
                let layer = &original.layers[next_index];
                let proposed = objects_nr
                    .checked_add(layer.num_objects)
                    .ok_or_else(|| Error::fatal("too many objects in MIDX compaction step"))?;
                if next_index == 0 {
                    break;
                }
                let base_objects = original.layers[next_index - 1].num_objects;
                let threshold = (i64::from(base_objects) / split_factor) as u32;
                if proposed < threshold {
                    break;
                }
                objects_nr = proposed;
                next_index -= 1;
            }
            if m_index == next_index {
                steps.push(Step::Copy {
                    checksum: original.layers[m_index].checksum.to_string(),
                });
            } else {
                let mut packs: Vec<Vec<u8>> = Vec::new();
                for layer in &original.layers[next_index..=m_index] {
                    for name in &layer.pack_names {
                        if !contains_name(&packs, name) {
                            packs.push(name.clone());
                        }
                    }
                }
                let top = &original.layers[m_index];
                let preferred = preferred_pack_in_layer(top).ok().map(|global| {
                    let local = global.saturating_sub(top.num_packs_in_base) as usize;
                    top.pack_names.get(local).cloned().unwrap_or_default()
                }).filter(|name| !name.is_empty());
                steps.push(Step::Compact {
                    packs,
                    preferred,
                    to: top.checksum.to_string(),
                });
            }
            m = if next_index == 0 { None } else { Some(next_index - 1) };
        }
    }
    Ok(steps)
}

fn unlink_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::io("failed to remove", path, &error)),
    }
}

fn backup_path(directory: &Path, stem: &str) -> PathBuf {
    let mut name = format!(".tmp-repack-{stem}-").into_bytes();
    name.extend_from_slice(crate::tempfile::random_suffix().as_bytes());
    directory.join(std::ffi::OsStr::from_bytes(&name))
}

fn write_chain_file(chain: &Path, hashes: &[String]) -> Result<()> {
    if let Some(parent) = chain.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| Error::io("unable to create leading directories of", parent, &error))?;
    }
    let mut lock = Lock::acquire(chain, LockOptions::default())?;
    for hash in hashes {
        lock.write_all(hash.as_bytes())
            .map_err(|error| Error::io("unable to write", chain, &error))?;
        lock.write_all(b"\n")
            .map_err(|error| Error::io("unable to write", chain, &error))?;
    }
    lock.commit().map_err(|error| Error::io("unable to write", chain, &error))
}

fn cleanup_chain_files(request: &MidxRequest<'_>, keep: &[String]) -> Result<()> {
    let chain_dir = request.packdir.join("multi-pack-index.d");
    let keep_names: BTreeSet<Vec<u8>> = keep
        .iter()
        .flat_map(|hash| {
            ["midx", "bitmap", "rev"].map(|ext| format!("multi-pack-index-{hash}.{ext}").into_bytes())
        })
        .collect();
    for ext in ["midx", "bitmap", "rev"] {
        let suffix = format!(".{ext}");
        let entries = match fs::read_dir(&chain_dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(Error::io("unable to open directory", &chain_dir, &error)),
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let bytes = name.as_bytes();
            if !bytes.starts_with(b"multi-pack-index-") || !bytes.ends_with(suffix.as_bytes()) {
                continue;
            }
            if keep_names.contains(bytes) {
                continue;
            }
            unlink_if_exists(&entry.path())?;
        }
    }
    unlink_if_exists(&request.packdir.join("multi-pack-index"))?;
    for ext in ["bitmap", "rev"] {
        let suffix = format!(".{ext}");
        let entries = match fs::read_dir(request.packdir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(Error::io("unable to open directory", request.packdir, &error)),
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let bytes = name.as_bytes();
            if bytes.starts_with(b"multi-pack-index-") && bytes.ends_with(suffix.as_bytes()) {
                unlink_if_exists(&entry.path())?;
            }
        }
    }
    Ok(())
}

fn write_layer(
    request: &MidxRequest<'_>,
    stdin_packs: Vec<Vec<u8>>,
    preferred: Option<Vec<u8>>,
    base: Option<&str>,
    original: Option<&MultiPackIndex>,
    stderr: &mut dyn Write,
) -> Result<String> {
    let chain_dir = request.packdir.join("multi-pack-index.d");
    fs::create_dir_all(&chain_dir)
        .map_err(|error| Error::io("unable to create leading directories of", &chain_dir, &error))?;
    let chain = chain_dir.join("multi-pack-index-chain");
    let root = request.packdir.join("multi-pack-index");

    let original_exists = load_layer_hash(request, base)?;
    if let Some(hash) = &original_exists
        && original.is_some_and(|midx| !midx.has_chain)
    {
        let layer_target = chain_dir.join(format!("multi-pack-index-{hash}.midx"));
        if !layer_target.exists() {
            fs::copy(&root, &layer_target)
                .map_err(|error| Error::io("unable to link", &root, &error))?;
        }
        for ext in ["bitmap", "rev"] {
            let from = request.packdir.join(format!("multi-pack-index-{hash}.{ext}"));
            if from.exists() {
                let to = chain_dir.join(format!("multi-pack-index-{hash}.{ext}"));
                if !to.exists() {
                    fs::copy(&from, &to).map_err(|error| Error::io("unable to link", &from, &error))?;
                }
            }
        }
    }

    let root_backup = if root.exists() {
        let backup = backup_path(request.packdir, "midx-root");
        fs::rename(&root, &backup)
            .map_err(|error| Error::io("unable to move", &root, &error))?;
        Some(backup)
    } else {
        None
    };
    let chain_backup = if chain.exists() {
        let backup = backup_path(&chain_dir, "midx-chain");
        fs::rename(&chain, &backup)
            .map_err(|error| Error::io("unable to move", &chain, &error))?;
        Some(backup)
    } else {
        None
    };

    let prefix_hashes: Vec<String> = match (base, original, original_exists.as_deref()) {
        (Some(hash), Some(original), Some(_)) => {
            let Some(index) = original
                .layers
                .iter()
                .position(|layer| layer.checksum.to_string() == hash)
            else {
                restore_files(&root, root_backup.as_deref(), &chain, chain_backup.as_deref());
                return Err(Error::fatal(format!("could not find base MIDX '{hash}'")));
            };
            original.layers[..=index]
                .iter()
                .map(|layer| layer.checksum.to_string())
                .collect()
        }
        _ => Vec::new(),
    };

    let outcome = (|| -> Result<String> {
        if !prefix_hashes.is_empty() {
            let mut text = Vec::new();
            for hash in &prefix_hashes {
                text.extend_from_slice(hash.as_bytes());
                text.push(b'\n');
            }
            let mut lock = Lock::acquire(&chain, LockOptions::default())?;
            lock.write_all(&text)
                .map_err(|error| Error::io("unable to write", &chain, &error))?;
            lock.commit().map_err(|error| Error::io("unable to write", &chain, &error))?;
        }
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
            incremental: true,
            no_chain: true,
            stdin_packs: Some(stdin_packs),
            base: None,
            progress: request.show_progress,
        };
        let mut out = Vec::new();
        let status = midx::write(&midx_ctx, &options, stderr, &mut out)?;
        if status != 0 {
            return Err(Error::Status(status));
        }
        let text = String::from_utf8_lossy(&out);
        let line = text.lines().next().unwrap_or("").trim();
        if line.is_empty() {
            return Err(Error::fatal("multi-pack-index write produced no checksum"));
        }
        Ok(line.to_owned())
    })();

    restore_files(&root, root_backup.as_deref(), &chain, chain_backup.as_deref());
    outcome
}

fn restore_files(root: &Path, root_backup: Option<&Path>, chain: &Path, chain_backup: Option<&Path>) {
    let _ = if let Some(backup) = root_backup {
        fs::rename(backup, root)
    } else {
        fs::remove_file(root)
    };
    if let Some(backup) = chain_backup {
        let _ = fs::rename(backup, chain);
    } else if chain.exists() {
        let _ = fs::remove_file(chain);
    }
}

fn load_layer_hash(request: &MidxRequest<'_>, base: Option<&str>) -> Result<Option<String>> {
    let Some(hash) = base else { return Ok(None) };
    let loaded = midx::load_multi_pack_index(request.objects_dir, request.hash, request.notices)?;
    let Some(loaded) = loaded else {
        return Err(Error::fatal(format!("could not find base MIDX '{hash}'")));
    };
    if !loaded.layers.iter().any(|layer| layer.checksum.to_string() == hash) {
        return Err(Error::fatal(format!("could not find base MIDX '{hash}'")));
    }
    Ok(Some(hash.to_owned()))
}

pub fn write_incremental(request: &MidxRequest<'_>, stderr: &mut dyn Write) -> Result<()> {
    let original = midx::load_multi_pack_index(request.objects_dir, request.hash, request.notices)?;
    let steps = if request.geometry.is_some() {
        compaction_plan(request, original.as_ref())?
    } else {
        append_plan(request, original.as_ref())?
    };
    if steps.is_empty() {
        return Ok(());
    }
    if steps.iter().all(|step| matches!(step, Step::Copy { .. })) {
        return Ok(());
    }
    let mut results: Vec<String> = Vec::with_capacity(steps.len());
    for index in 0..steps.len() {
        let base = if index + 1 < steps.len() { steps[index + 1].base() } else { None };
        let checksum = match &steps[index] {
            Step::Write(write) => write_layer(
                request,
                write.packs.clone(),
                write.preferred.clone(),
                base.as_deref(),
                original.as_ref(),
                stderr,
            )?,
            Step::Copy { checksum } => checksum.clone(),
            Step::Compact { packs, preferred, .. } => write_layer(
                request,
                packs.clone(),
                preferred.clone(),
                base.as_deref(),
                original.as_ref(),
                stderr,
            )?,
        };
        results.push(checksum);
    }
    let mut keep: Vec<String> = results.iter().rev().cloned().collect();
    keep.sort();
    keep.dedup();
    let chain = request.packdir.join("multi-pack-index.d/multi-pack-index-chain");
    let final_hashes: Vec<String> = results.iter().rev().cloned().collect();
    write_chain_file(&chain, &final_hashes)?;
    cleanup_chain_files(request, &keep)?;
    Ok(())
}

