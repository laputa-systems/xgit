use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::durability::{Component, Durability};
use crate::error::message;
use crate::lockfile::{Lock, LockOptions};
use crate::packidx::PackIndex;
use crate::permissions::{Sharing};
use crate::progress::Progress;
use crate::tempfile;
use crate::{Error, Result};

use super::file::{Layer, MultiPackIndex, load_multi_pack_index};
use super::{
    Context, MIDX_CHUNKID_BITMAPPEDPACKS, MIDX_CHUNKID_LARGEOFFSETS, MIDX_CHUNKID_OBJECTOFFSETS,
    MIDX_CHUNKID_OIDFANOUT, MIDX_CHUNKID_OIDLOOKUP, MIDX_CHUNKID_PACKNAMES,
    MIDX_CHUNKID_REVINDEX, MIDX_CHUNK_ALIGNMENT, MIDX_CHUNK_FANOUT_SIZE,
    MIDX_CHUNK_OFFSET_WIDTH, MIDX_HEADER_SIZE,
    MIDX_LARGE_OFFSET_NEEDED, MIDX_SIGNATURE, MIDX_VERSION_V1, MIDX_VERSION_V2,
    cmp_idx_or_pack_name, midx_chain_dirname, midx_chain_filename, midx_filename,
    midx_filename_ext, midx_sidecar_path, oid_version, split_midx_filename_ext,
};

#[derive(Clone, Debug, Default)]
pub struct WriteOptions {
    pub preferred_pack: Option<Vec<u8>>,
    pub refs_snapshot: Option<Vec<u8>>,
    pub bitmap: bool,
    pub incremental: bool,
    pub no_chain: bool,
    pub stdin_packs: Option<Vec<Vec<u8>>>,
    pub base: Option<Vec<u8>>,
    pub progress: bool,
}

#[derive(Clone, Debug, Default)]
pub struct CompactOptions {
    pub incremental: bool,
    pub bitmap: bool,
    pub no_chain: bool,
    pub base: Option<Vec<u8>>,
    pub progress: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ExpireOptions {
    pub progress: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RepackOptions {
    pub batch_size: u64,
    pub progress: bool,
}

struct PackInfo {
    name: Vec<u8>,
    idx_path: PathBuf,
    pack_path: PathBuf,
    orig_id: u32,
    mtime: i64,
    num_objects: u32,
    index: Option<PackIndex>,
    expired: bool,
    bitmap_pos: Option<u32>,
    bitmap_nr: u32,
}

#[derive(Clone, Debug)]
struct Entry {
    oid: crate::oid::Oid,
    pack_int_id: u32,
    pack_mtime: i64,
    offset: u64,
    preferred: bool,
}

fn metadata_mtime(path: &Path) -> i64 {
    fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_secs() as i64)
}

fn pack_paths(objects_dir: &Path, idx_name: &[u8]) -> (PathBuf, PathBuf) {
    let idx = objects_dir.join("pack").join(std::ffi::OsStr::from_bytes(idx_name));
    let mut stem = idx.clone().into_os_string();
    if let Some(text) = stem.to_str().and_then(|text| text.strip_suffix(".idx")) {
        stem = OsString::from(format!("{text}.pack"));
    }
    (idx, PathBuf::from(stem))
}

fn read_dir_pack_names(objects_dir: &Path) -> Result<Vec<Vec<u8>>> {
    let directory = objects_dir.join("pack");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io("unable to open object pack directory", &directory, &error)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if bytes.ends_with(b".idx") {
            names.push(bytes.to_vec());
        }
    }
    names.sort();
    Ok(names)
}

fn read_version(ctx: &Context<'_>, compact: bool) -> Result<u8> {
    let mut version = if compact { MIDX_VERSION_V2 } else { MIDX_VERSION_V1 };
    if let Some(value) = ctx.repository.config.integer("midx.version")? {
        version = u8::try_from(value).unwrap_or(0);
        if version != MIDX_VERSION_V1 && version != MIDX_VERSION_V2 {
            return Err(super::unsupported_version(value));
        }
    }
    Ok(version)
}

fn link_or_copy(source: &Path, target: &Path) -> std::io::Result<()> {
    if target.exists() {
        return Ok(());
    }
    match fs::hard_link(source, target) {
        Ok(()) => Ok(()),
        Err(_) => fs::copy(source, target).map(|_| ()),
    }
}

fn ensure_index(ctx: &Context<'_>, info: &mut PackInfo, required: bool) -> Result<bool> {
    if info.index.is_some() {
        return Ok(true);
    }
    match PackIndex::open(&info.idx_path, ctx.hash) {
        Ok(index) => {
            info.num_objects = index.len();
            info.index = Some(index);
            Ok(true)
        }
        Err(error) => {
            if required {
                let display = info.idx_path.as_os_str().as_bytes();
                let text = message([&"failed to open pack-index '" as _, &display as _, &"'" as _]);
                ctx.notices.warning(text);
            }
            let _ = error;
            Ok(false)
        }
    }
}

fn infos_from_existing(
    ctx: &Context<'_>,
    existing: &MultiPackIndex,
    progress: &mut Option<Progress>,
    stderr: &mut dyn Write,
    checked: &mut u64,
) -> Result<Option<Vec<PackInfo>>> {
    let mut infos = Vec::new();
    let mut global_id = 0u32;
    for layer in &existing.layers {
        for local in 0..layer.num_packs {
            let name = layer.pack_names[local as usize].clone();
            let (idx_path, pack_path) = pack_paths(&ctx.objects_dir, &name);
            if let Some(bar) = progress.as_mut() {
                *checked += 1;
                bar.update(stderr, *checked);
            }
            if !fs::metadata(&pack_path).is_ok_and(|meta| meta.is_file()) {
                ctx.notices.error(format!("could not load pack {global_id}"));
                return Ok(None);
            }
            let mtime = metadata_mtime(&pack_path);
            infos.push(PackInfo {
                name,
                idx_path,
                pack_path,
                orig_id: global_id,
                mtime,
                num_objects: 0,
                index: None,
                expired: false,
                bitmap_pos: None,
                bitmap_nr: 0,
            });
            global_id += 1;
        }
    }
    Ok(Some(infos))
}

fn scan_new_packs(
    ctx: &Context<'_>,
    infos: &mut Vec<PackInfo>,
    existing: Option<&MultiPackIndex>,
    incremental: bool,
    stdin_packs: Option<&[Vec<u8>]>,
    progress: &mut Option<Progress>,
    checked: &mut u64,
    stderr: &mut dyn Write,
) -> Result<()> {
    let wanted: Option<HashSet<&[u8]>> =
        stdin_packs.map(|list| list.iter().map(Vec::as_slice).collect());
    let known: HashSet<Vec<u8>> = infos.iter().map(|info| info.name.clone()).collect();
    for name in read_dir_pack_names(&ctx.objects_dir)? {
        if let Some(bar) = progress.as_mut() {
            *checked += 1;
            bar.update(stderr, *checked);
        }
        if let Some(wanted) = &wanted
            && !wanted.contains(name.as_slice())
        {
            continue;
        }
        if known.contains(&name) {
            continue;
        }
        if let Some(existing) = existing {
            let in_existing = existing.contains_pack(&name);
            if incremental && in_existing {
                continue;
            }
            if !incremental && stdin_packs.is_none() && in_existing {
                continue;
            }
        }
        let (idx_path, pack_path) = pack_paths(&ctx.objects_dir, &name);
        let pack_meta = fs::metadata(&pack_path).ok().filter(|meta| meta.is_file());
        if pack_meta.is_none() {
            let full = pack_path.as_os_str().as_bytes();
            let text = message([&"failed to add packfile '" as _, &full as _, &"'" as _]);
            ctx.notices.warning(text);
            continue;
        }
        let index = match PackIndex::open(&idx_path, ctx.hash) {
            Ok(index) => index,
            Err(_) => {
                let full = idx_path.as_os_str().as_bytes();
                let text = message([&"failed to open pack-index '" as _, &full as _, &"'" as _]);
                ctx.notices.warning(text);
                continue;
            }
        };
        let mtime = pack_meta.map_or(0, |meta| {
            meta.modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs() as i64)
        });
        let orig_id = infos.len() as u32;
        let num_objects = index.len();
        infos.push(PackInfo {
            name,
            idx_path,
            pack_path,
            orig_id,
            mtime,
            num_objects,
            index: Some(index),
            expired: false,
            bitmap_pos: None,
            bitmap_nr: 0,
        });
    }
    Ok(())
}

struct EntrySources<'a> {
    include_existing: Option<&'a MultiPackIndex>,
    skip_oids: Option<&'a MultiPackIndex>,
    start_pack: usize,
    compact_layers: Option<(&'a [&'a Layer], u32)>,
}

fn collect_entries(
    ctx: &Context<'_>,
    infos: &[PackInfo],
    preferred_idx: Option<usize>,
    sources: EntrySources<'_>,
) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = Vec::new();
    if let Some(existing) = sources.include_existing {
        for layer in &existing.layers {
            for local in 0..layer.num_objects {
                let Some(oid) = layer.oid_at(local) else { continue };
                let Some(pack_local) = layer.pack_int_id_at(local)? else { continue };
                let Some(offset) = layer.offset_at(local)? else { continue };
                let pack_id = layer.num_packs_in_base + pack_local;
                entries.push(Entry {
                    oid,
                    pack_int_id: pack_id,
                    pack_mtime: 0,
                    offset,
                    preferred: preferred_idx == Some(pack_id as usize),
                });
            }
        }
    }
    if let Some((layers, base_packs)) = sources.compact_layers {
        for layer in layers {
            for local in 0..layer.num_objects {
                let Some(oid) = layer.oid_at(local) else { continue };
                if let Some(skip) = sources.skip_oids
                    && skip.contains_oid(&oid)
                {
                    continue;
                }
                let Some(pack_local) = layer.pack_int_id_at(local)? else { continue };
                let Some(offset) = layer.offset_at(local)? else { continue };
                let pack_id = layer.num_packs_in_base + pack_local - base_packs;
                entries.push(Entry {
                    oid,
                    pack_int_id: pack_id,
                    pack_mtime: 0,
                    offset,
                    preferred: false,
                });
            }
        }
    }
    for (pack_index, info) in infos.iter().enumerate().skip(sources.start_pack) {
        let Some(index) = info.index.as_ref() else { continue };
        for position in 0..index.len() {
            let Some(oid) = index.oid(position) else { continue };
            if let Some(skip) = sources.skip_oids
                && skip.contains_oid(&oid)
            {
                continue;
            }
            let offset = index.offset(position)?;
            entries.push(Entry {
                oid,
                pack_int_id: pack_index as u32,
                pack_mtime: info.mtime,
                offset,
                preferred: preferred_idx == Some(pack_index),
            });
        }
    }
    entries.sort_by(|a, b| {
        a.oid
            .as_raw()
            .cmp(b.oid.as_raw())
            .then_with(|| b.preferred.cmp(&a.preferred))
            .then_with(|| b.pack_mtime.cmp(&a.pack_mtime))
            .then_with(|| a.pack_int_id.cmp(&b.pack_int_id))
    });
    let mut deduped: Vec<Entry> = Vec::with_capacity(entries.len());
    for entry in entries {
        if deduped.last().is_some_and(|last| last.oid.as_raw() == entry.oid.as_raw()) {
            continue;
        }
        deduped.push(entry);
    }
    let _ = ctx;
    Ok(deduped)
}

fn select_preferred(
    ctx: &Context<'_>,
    infos: &mut [PackInfo],
    options: &WriteOptions,
) -> Result<Option<Option<usize>>> {
    if let Some(preferred) = options.preferred_pack.as_deref() {
        let found = infos
            .iter()
            .position(|info| cmp_idx_or_pack_name(preferred, &info.name).is_eq());
        let Some(index) = found else {
            let mut text = b"unknown preferred pack: ".to_vec();
            text.push(b'\'');
            text.extend_from_slice(preferred);
            text.push(b'\'');
            ctx.notices.warning(text);
            return Ok(Some(None));
        };
        if !ensure_index(ctx, &mut infos[index], false)? {
            let idx = infos[index].idx_path.as_os_str().as_bytes();
            return Err(Error::Fatal(message([
                &"failed to open preferred pack " as _,
                &idx as _,
            ])));
        }
        if infos[index].num_objects == 0 {
            let pack = infos[index].pack_path.as_os_str().as_bytes();
            let text = message([
                &"cannot select preferred pack " as _,
                &pack as _,
                &" with no objects" as _,
            ]);
            ctx.notices.error(text);
            return Ok(None);
        }
        return Ok(Some(Some(index)));
    }
    if options.bitmap && !infos.is_empty() {
        let mut chosen = 0usize;
        let _ = ensure_index(ctx, &mut infos[chosen], false)?;
        for index in 1..infos.len() {
            if infos[chosen].num_objects == 0 || infos[index].mtime < infos[chosen].mtime {
                chosen = index;
                let _ = ensure_index(ctx, &mut infos[chosen], false)?;
            }
        }
        if infos[chosen].num_objects == 0 {
            return Ok(Some(None));
        }
        return Ok(Some(Some(chosen)));
    }
    Ok(Some(None))
}

fn finish_midx(chunks: Vec<(u32, Vec<u8>)>, hash: crate::oid::HashKind, version: u8, num_packs: u32) -> Result<(Vec<u8>, String)> {
    let mut out = Vec::new();
    out.extend_from_slice(&MIDX_SIGNATURE.to_be_bytes());
    out.push(version);
    out.push(oid_version(hash));
    out.push(chunks.len() as u8);
    out.push(0);
    out.extend_from_slice(&num_packs.to_be_bytes());
    let mut offset = (MIDX_HEADER_SIZE + (chunks.len() + 1) * 12) as u64;
    for (id, data) in &chunks {
        out.extend_from_slice(&id.to_be_bytes());
        out.extend_from_slice(&offset.to_be_bytes());
        offset += data.len() as u64;
    }
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&offset.to_be_bytes());
    for (_, data) in &chunks {
        out.extend_from_slice(data);
    }
    let mut hasher = hash.hasher();
    hasher.update(&out);
    let checksum = hasher
        .finish()
        .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
    out.extend_from_slice(checksum.as_raw());
    Ok((out, checksum.to_string()))
}

struct BuiltLayer {
    bytes: Vec<u8>,
    checksum_hex: String,
    pack_order: Vec<u32>,
    revindex_bytes: Vec<u8>,
}

fn build_layer(
    ctx: &Context<'_>,
    version: u8,
    compact: bool,
    bitmap: bool,
    base_objects: u32,
    infos: &mut [PackInfo],
    perm: &[u32],
    entries: &[Entry],
) -> Result<BuiltLayer> {
    let hash = ctx.hash;
    let raw = hash.raw_len();
    let mut pack_names = Vec::new();
    for info in infos.iter() {
        if info.expired {
            continue;
        }
        pack_names.extend_from_slice(&info.name);
        pack_names.push(0);
    }
    while pack_names.len() % MIDX_CHUNK_ALIGNMENT != 0 {
        pack_names.push(0);
    }

    let mut fanout = vec![0u32; 256];
    for entry in entries {
        fanout[usize::from(entry.oid.as_raw()[0])] += 1;
    }
    let mut total = 0u32;
    let mut fanout_bytes = Vec::with_capacity(MIDX_CHUNK_FANOUT_SIZE);
    for count in &mut fanout {
        total += *count;
        *count = total;
        fanout_bytes.extend_from_slice(&total.to_be_bytes());
    }

    let mut oid_lookup = Vec::with_capacity(entries.len() * raw);
    for entry in entries {
        oid_lookup.extend_from_slice(entry.oid.as_raw());
    }

    let large_needed = entries.iter().any(|entry| entry.offset > 0xffff_ffff);
    let mut object_offsets = Vec::with_capacity(entries.len() * MIDX_CHUNK_OFFSET_WIDTH);
    let mut large_index = 0u32;
    for entry in entries {
        let pack = perm[entry.pack_int_id as usize];
        if pack == u32::MAX {
            return Err(Error::fatal("object is in an expired pack"));
        }
        object_offsets.extend_from_slice(&pack.to_be_bytes());
        if large_needed && entry.offset >> 31 != 0 {
            object_offsets.extend_from_slice(&(MIDX_LARGE_OFFSET_NEEDED | large_index).to_be_bytes());
            large_index += 1;
        } else {
            object_offsets.extend_from_slice(&(entry.offset as u32).to_be_bytes());
        }
    }
    let mut large_offsets = Vec::new();
    if large_needed {
        for entry in entries {
            if entry.offset >> 31 != 0 {
                large_offsets.extend_from_slice(&entry.offset.to_be_bytes());
            }
        }
    }

    let mut pack_order: Vec<u32> = Vec::new();
    let mut revindex_bytes = Vec::new();
    let mut chunks: Vec<(u32, Vec<u8>)> = Vec::new();
    chunks.push((MIDX_CHUNKID_PACKNAMES, pack_names));
    chunks.push((MIDX_CHUNKID_OIDFANOUT, fanout_bytes));
    chunks.push((MIDX_CHUNKID_OIDLOOKUP, oid_lookup));
    chunks.push((MIDX_CHUNKID_OBJECTOFFSETS, object_offsets));
    if large_needed {
        chunks.push((MIDX_CHUNKID_LARGEOFFSETS, large_offsets));
    }
    if bitmap {
        let mut keys: Vec<(u32, u64, u32)> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let pack = perm[entry.pack_int_id as usize];
                let key = if !entry.preferred || compact { pack | (1 << 31) } else { pack };
                (key, entry.offset, index as u32)
            })
            .collect();
        keys.sort_unstable();
        let mut ridx = Vec::with_capacity(entries.len() * 4);
        for (rank, &(_, _, entry_index)) in keys.iter().enumerate() {
            let entry = &entries[entry_index as usize];
            let pack = perm[entry.pack_int_id as usize];
            let info = &mut infos[pack as usize];
            if info.bitmap_pos.is_none() {
                info.bitmap_pos = Some(rank as u32 + base_objects);
            }
            info.bitmap_nr += 1;
            pack_order.push(entry_index);
            ridx.extend_from_slice(&(entry_index + base_objects).to_be_bytes());
        }
        for info in infos.iter_mut() {
            if info.bitmap_pos.is_none() {
                info.bitmap_pos = Some(0);
            }
        }
        let mut btmp = Vec::new();
        for info in infos.iter() {
            if info.expired {
                continue;
            }
            btmp.extend_from_slice(&info.bitmap_pos.unwrap_or(0).to_be_bytes());
            btmp.extend_from_slice(&info.bitmap_nr.to_be_bytes());
        }
        chunks.push((MIDX_CHUNKID_REVINDEX, ridx));
        chunks.push((MIDX_CHUNKID_BITMAPPEDPACKS, btmp));
        revindex_bytes.extend_from_slice(b"RIDX");
        revindex_bytes.extend_from_slice(&1u32.to_be_bytes());
        revindex_bytes.extend_from_slice(&u32::from(oid_version(hash)).to_be_bytes());
        for &entry_index in &pack_order {
            revindex_bytes.extend_from_slice(&entry_index.to_be_bytes());
        }
    }
    let num_packs = infos.iter().filter(|info| !info.expired).count() as u32;
    let (bytes, checksum_hex) = finish_midx(chunks, hash, version, num_packs)?;
    if bitmap {
        let raw_checksum = crate::oid::Oid::from_hex(hash, checksum_hex.as_bytes())
            .ok_or_else(|| Error::fatal("multi-pack-index checksum is not hex"))?;
        revindex_bytes.extend_from_slice(raw_checksum.as_raw());
        let mut hasher = hash.hasher();
        hasher.update(&revindex_bytes);
        let rev_checksum = hasher
            .finish()
            .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
        revindex_bytes.extend_from_slice(rev_checksum.as_raw());
    }
    Ok(BuiltLayer { bytes, checksum_hex, pack_order, revindex_bytes })
}

fn write_locked(ctx: &Context<'_>, path: &Path, bytes: &[u8]) -> Result<()> {
    let sharing = Sharing::from_config(&ctx.repository.config)?;
    let durability =
        Durability::from_config(&ctx.repository.config, ctx.environment, ctx.notices)?;
    let lock = Lock::acquire(path, LockOptions { sharing, ..LockOptions::default() })?;
    let mut lock = lock;
    lock.write_all(bytes).map_err(|error| Error::io("unable to write", path, &error))?;
    if durability.covers(Component::PackMetadata) {
        lock.sync().map_err(|error| Error::io("unable to write", path, &error))?;
    }
    lock.commit().map_err(|error| Error::io("unable to write", path, &error))
}

fn write_layer_file(ctx: &Context<'_>, path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| Error::io("unable to create leading directories of", parent, &error))?;
    }
    let sharing = Sharing::from_config(&ctx.repository.config)?;
    let durability =
        Durability::from_config(&ctx.repository.config, ctx.environment, ctx.notices)?;
    let mut prefix = path.parent().unwrap_or_else(|| Path::new("")).as_os_str().as_bytes().to_vec();
    if !prefix.is_empty() && !prefix.ends_with(b"/") {
        prefix.push(b'/');
    }
    prefix.extend_from_slice(b"tmp_midx_");
    let (name, mut file) = tempfile::create(&prefix).map_err(|error| {
        let path_buf = PathBuf::from(OsString::from_vec(prefix.clone()));
        Error::io("unable to create temporary MIDX layer", &path_buf, &error)
    })?;
    let temp_path = PathBuf::from(OsString::from_vec(name));
    file.write_all(bytes).map_err(|error| Error::io("unable to write", &temp_path, &error))?;
    durability
        .sync(Component::PackMetadata, &file)
        .map_err(|error| Error::io("unable to write", &temp_path, &error))?;
    drop(file);
    sharing
        .apply(&temp_path)
        .map_err(|error| Error::io("unable to chmod", &temp_path, &error))?;
    crate::interrupt::finish_temporary(&temp_path, || fs::rename(&temp_path, path))
        .map_err(|error| Error::io("unable to rename new multi-pack-index layer to", path, &error))
}

fn clear_matching(directory: &Path, ext: &str, keep: &HashSet<Vec<u8>>) -> Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::io("unable to open directory", directory, &error)),
    };
    let suffix = format!(".{ext}");
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let bytes = name.as_bytes();
        if !bytes.starts_with(b"multi-pack-index-") || !bytes.ends_with(suffix.as_bytes()) {
            continue;
        }
        if keep.contains(bytes) {
            continue;
        }
        let path = entry.path();
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::io("failed to remove", &path, &error)),
        }
    }
    Ok(())
}

fn clear_midx_files(ctx: &Context<'_>, keep_hashes: &[String], incremental: bool) -> Result<()> {
    let chain_dir = midx_chain_dirname(&ctx.objects_dir);
    let pack_dir = ctx.objects_dir.join("pack");
    for ext in ["bitmap", "rev", "midx"] {
        let chain_keep: HashSet<Vec<u8>> = keep_hashes
            .iter()
            .map(|hash| format!("multi-pack-index-{hash}.{ext}").into_bytes())
            .collect();
        clear_matching(&chain_dir, ext, &chain_keep)?;
        let root_keep: HashSet<Vec<u8>> = if keep_hashes.len() == 1 {
            std::iter::once(format!("multi-pack-index-{}.{ext}", keep_hashes[0]).into_bytes()).collect()
        } else {
            HashSet::new()
        };
        clear_matching(&pack_dir, ext, &root_keep)?;
    }
    let remove = if incremental { midx_filename(&ctx.objects_dir) } else { midx_chain_filename(&ctx.objects_dir) };
    match fs::remove_file(&remove) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(Error::io("failed to clear multi-pack-index at", &remove, &error)),
    }
    Ok(())
}

fn link_root_to_chain(ctx: &Context<'_>, existing: &MultiPackIndex) -> Result<()> {
    if existing.has_chain {
        return Ok(());
    }
    let Some(layer) = existing.tip() else { return Ok(()) };
    let dir = midx_chain_dirname(&ctx.objects_dir);
    fs::create_dir_all(&dir)
        .map_err(|error| Error::io("unable to create leading directories of", &dir, &error))?;
    let from_midx = midx_filename(&ctx.objects_dir);
    let to_midx = split_midx_filename_ext(&ctx.objects_dir, &layer.checksum, "midx");
    if from_midx.exists() {
        link_or_copy(&from_midx, &to_midx)
            .map_err(|error| Error::io("unable to link", &from_midx, &error))?;
    }
    for ext in ["bitmap", "rev"] {
        let from = midx_filename_ext(&ctx.objects_dir, &layer.checksum, ext);
        let to = split_midx_filename_ext(&ctx.objects_dir, &layer.checksum, ext);
        if from.exists() {
            link_or_copy(&from, &to)
                .map_err(|error| Error::io("unable to link", &from, &error))?;
        }
    }
    Ok(())
}

fn midx_needs_update(midx: &MultiPackIndex, version: u8, incremental: bool, compact: bool, infos: &[PackInfo]) -> bool {
    if !midx.layers.iter().all(|layer| super::checksum_valid(layer.checksum.kind(), &layer.data)) {
        return true;
    }
    if midx.tip().map(|layer| layer.version) != Some(version) {
        return true;
    }
    if incremental || compact {
        return true;
    }
    if infos.len() as u32 != midx.num_packs() {
        return true;
    }
    let mut wanted: HashSet<&[u8]> = HashSet::new();
    for info in infos {
        if info.expired {
            continue;
        }
        let stem = info.name.strip_suffix(b".idx").unwrap_or(&info.name);
        wanted.insert(stem);
    }
    let mut seen = 0usize;
    for layer in &midx.layers {
        for name in &layer.pack_names {
            let stem = name.strip_suffix(b".idx").unwrap_or(name);
            if !wanted.contains(stem) {
                return true;
            }
            seen += 1;
        }
    }
    seen != wanted.len()
}

fn checksum_oid(hex: &str, hash: crate::oid::HashKind) -> crate::oid::Oid {
    crate::oid::Oid::from_hex(hash, hex.as_bytes()).unwrap_or_else(|| crate::oid::Oid::null(hash))
}

#[allow(clippy::too_many_arguments)]
fn write_sidecars(
    ctx: &Context<'_>,
    options: &WriteOptions,
    incremental: bool,
    checksum: crate::oid::Oid,
    checksum_hex: &str,
    infos: &[PackInfo],
    entries: &[Entry],
    perm: &[u32],
    pack_order: &[u32],
    revindex_bytes: &[u8],
) -> Result<()> {
    if !options.bitmap {
        return Ok(());
    }
    let rev_target = if incremental {
        split_midx_filename_ext(&ctx.objects_dir, &checksum, "rev")
    } else {
        midx_filename_ext(&ctx.objects_dir, &checksum, "rev")
    };
    if ctx.environment.flag("GIT_TEST_MIDX_WRITE_REV", false)? {
        write_layer_file(ctx, &rev_target, revindex_bytes)?;
    }
    let base = if incremental {
        load_multi_pack_index(&ctx.objects_dir, ctx.hash, ctx.notices)?
    } else {
        None
    };
    let base_objects = base.as_ref().map_or(0, MultiPackIndex::num_objects);
    let hash_cache = ctx.repository.config.flag("pack.writebitmaphashcache")?.unwrap_or(true);
    let lookup_table = ctx.repository.config.flag("pack.writebitmaplookuptable")?.unwrap_or(false);
    let _ = (checksum_hex, infos);
    let target = midx_sidecar_path(&ctx.objects_dir, &checksum, incremental, "bitmap");
    crate::bitmap::write_midx_bitmap(crate::bitmap::BitmapInput {
        repository: ctx.repository,
        environment: ctx.environment,
        directory: ctx.directory,
        hash: ctx.hash,
        notices: ctx.notices,
        target,
        checksum,
        entries: entries
            .iter()
            .map(|entry| (entry.oid, perm[entry.pack_int_id as usize], entry.offset))
            .collect(),
        pack_order: pack_order.to_vec(),
        base_objects,
        base: base.as_ref(),
        refs_snapshot: options.refs_snapshot.as_deref(),
        commits: None,
        hash_cache,
        lookup_table,
    })
}

pub fn write(
    ctx: &Context<'_>,
    options: &WriteOptions,
    stderr: &mut dyn Write,
    out: &mut dyn Write,
) -> Result<u8> {
    write_impl(ctx, options, &[], stderr, out)
}

fn write_impl(
    ctx: &Context<'_>,
    options: &WriteOptions,
    packs_to_drop: &[Vec<u8>],
    stderr: &mut dyn Write,
    out: &mut dyn Write,
) -> Result<u8> {
    let mut options = options.clone();
    if let Some(list) = &mut options.stdin_packs {
        list.sort();
    }
    let version = read_version(ctx, false)?;
    if options.incremental {
        let dir = midx_chain_dirname(&ctx.objects_dir);
        fs::create_dir_all(&dir)
            .map_err(|error| Error::io("unable to create leading directories of", &dir, &error))?;
    }
    let loaded = load_multi_pack_index(&ctx.objects_dir, ctx.hash, ctx.notices)?;
    let disk_midx = loaded.clone();
    let mut existing = loaded;
    if let Some(midx) = &existing
        && midx.tip().is_some_and(|layer| !super::checksum_valid(ctx.hash, &layer.data))
    {
        ctx.notices.warning("ignoring existing multi-pack-index; checksum mismatch");
        existing = None;
    }
    let mut progress = options
        .progress
        .then(|| Progress::start_delayed(ctx.environment, "Adding packfiles to multi-pack-index", None));
    let mut progress = match progress.take() {
        Some(result) => Some(result?),
        None => None,
    };
    let mut checked = 0u64;
    let mut infos: Vec<PackInfo> = if !options.incremental && options.stdin_packs.is_none() {
        match &existing {
            Some(midx) => match infos_from_existing(ctx, midx, &mut progress, stderr, &mut checked)? {
                Some(infos) => infos,
                None => return Ok(1),
            },
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let existing_ref = if options.stdin_packs.is_none() { existing.as_ref() } else { None };
    scan_new_packs(
        ctx,
        &mut infos,
        existing_ref,
        options.incremental,
        options.stdin_packs.as_deref(),
        &mut progress,
        &mut checked,
        stderr,
    )?;
    if let Some(bar) = progress {
        bar.stop(stderr);
    }
    if options.incremental && infos.is_empty() {
        return Ok(0);
    }
    if packs_to_drop.is_empty()
        && let Some(disk) = &disk_midx
        && !midx_needs_update(disk, version, options.incremental, false, &infos)
    {
        let bitmap_exists = disk
            .tip()
            .is_some_and(|layer| crate::bitmap::midx_bitmap_exists(&ctx.objects_dir, disk.has_chain, &layer.checksum));
        let want_bitmap = options.bitmap;
        if bitmap_exists || !want_bitmap {
            if !want_bitmap {
                let pack_dir = ctx.objects_dir.join("pack");
                clear_matching(&pack_dir, "bitmap", &HashSet::new())?;
            }
            return Ok(0);
        }
    }
    let preferred_idx = match select_preferred(ctx, &mut infos, &options)? {
        Some(value) => value,
        None => return Ok(1),
    };
    let start_pack = if !options.incremental && options.stdin_packs.is_none() {
        existing.as_ref().map_or(0, MultiPackIndex::num_packs) as usize
    } else {
        0
    };
    let include_existing = if !options.incremental && options.stdin_packs.is_none() {
        existing.as_ref()
    } else {
        None
    };
    let skip_oids = if options.incremental { existing.as_ref() } else { None };
    let entries = collect_entries(
        ctx,
        &infos,
        preferred_idx,
        EntrySources { include_existing, skip_oids, start_pack, compact_layers: None },
    )?;
    let mut kept_infos: Vec<PackInfo> = infos.into_iter().collect();
    kept_infos.sort_by(|a, b| a.name.cmp(&b.name));
    if !packs_to_drop.is_empty() {
        let drops: HashSet<&[u8]> = packs_to_drop.iter().map(Vec::as_slice).collect();
        let mut found: HashSet<Vec<u8>> = HashSet::new();
        for info in &mut kept_infos {
            if drops.contains(info.name.as_slice()) {
                info.expired = true;
                found.insert(info.name.clone());
            }
        }
        for name in packs_to_drop {
            if !found.contains(name) {
                ctx.notices.error(message([
                    &"did not see pack-file " as _,
                    &name.as_slice() as _,
                    &" to drop" as _,
                ]));
                return Ok(1);
            }
        }
        if let Some(preferred) = options.preferred_pack.as_deref() {
            let expired = kept_infos.iter().any(|info| {
                info.expired && cmp_idx_or_pack_name(preferred, &info.name).is_eq()
            });
            if expired {
                let mut text = b"preferred pack '".to_vec();
                text.extend_from_slice(preferred);
                text.extend_from_slice(b"' is expired");
                ctx.notices.warning(text);
            }
        }
    }
    let base_chain_hashes: Vec<String> = if options.incremental {
        existing
            .as_ref()
            .map(|midx| midx.layers.iter().map(|layer| layer.checksum.to_string()).collect())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let base_objects = if options.incremental {
        existing.as_ref().map_or(0, MultiPackIndex::num_objects)
    } else {
        0
    };
    let live_count = kept_infos.iter().filter(|info| !info.expired).count();
    if live_count == 0 {
        ctx.notices.error("no pack files to index.");
        return Ok(1);
    }
    let mut perm = vec![u32::MAX; kept_infos.len()];
    let mut next_id = 0u32;
    for info in &kept_infos {
        if !info.expired {
            perm[info.orig_id as usize] = next_id;
            next_id += 1;
        }
    }
    let built = build_layer(ctx, version, false, options.bitmap, base_objects, &mut kept_infos, &perm, &entries)?;
    if entries.is_empty() {
        return Ok(0);
    }
    if options.incremental {
        let checksum = checksum_oid(&built.checksum_hex, ctx.hash);
        let layer_path = split_midx_filename_ext(&ctx.objects_dir, &checksum, "midx");
        write_sidecars(
            ctx,
            &options,
            true,
            checksum,
            &built.checksum_hex,
            &kept_infos,
            &entries,
            &perm,
            &built.pack_order,
            &built.revindex_bytes,
        )?;
        if let Some(midx) = &existing {
            link_root_to_chain(ctx, midx)?;
        }
        write_layer_file(ctx, &layer_path, &built.bytes)?;
        if options.no_chain {
            out.write_all(built.checksum_hex.as_bytes())
                .and_then(|()| out.write_all(b"\n"))
                .map_err(|error| Error::io("write failure on standard output", Path::new("stdout"), &error))?;
            return Ok(0);
        }
        let chain = midx_chain_filename(&ctx.objects_dir);
        if let Some(parent) = chain.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| Error::io("unable to create leading directories of", parent, &error))?;
        }
        let mut text = Vec::new();
        for hash in base_chain_hashes.iter().chain(std::iter::once(&built.checksum_hex)) {
            text.extend_from_slice(hash.as_bytes());
            text.push(b'\n');
        }
        write_locked(ctx, &chain, &text)?;
        let mut keep = base_chain_hashes;
        keep.push(built.checksum_hex.clone());
        clear_midx_files(ctx, &keep, true)?;
        return Ok(0);
    }
    let checksum = checksum_oid(&built.checksum_hex, ctx.hash);
    let root = midx_filename(&ctx.objects_dir);
    write_sidecars(
        ctx,
        &options,
        false,
        checksum,
        &built.checksum_hex,
        &kept_infos,
        &entries,
        &perm,
        &built.pack_order,
        &built.revindex_bytes,
    )?;
    write_locked(ctx, &root, &built.bytes)?;
    clear_midx_files(ctx, &[built.checksum_hex.clone()], false)?;
    Ok(0)
}

fn unlink_pack(objects_dir: &Path, idx_name: &[u8]) {
    let stem = idx_name.strip_suffix(b".idx").unwrap_or(idx_name);
    let pack_dir = objects_dir.join("pack");
    for ext in ["idx", "pack", "rev", "keep", "bitmap", "promisor", "mtimes"] {
        let mut name = stem.to_vec();
        name.push(b'.');
        name.extend_from_slice(ext.as_bytes());
        let _ = fs::remove_file(pack_dir.join(std::ffi::OsStr::from_bytes(&name)));
    }
}

pub fn expire(
    ctx: &Context<'_>,
    options: &ExpireOptions,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let loaded = load_multi_pack_index(&ctx.objects_dir, ctx.hash, ctx.notices)?;
    let Some(midx) = loaded else { return Ok(0) };
    if midx.layers.len() > 1 {
        return Err(Error::fatal("cannot expire packs from an incremental multi-pack-index"));
    }
    let Some(layer) = midx.tip() else { return Ok(0) };
    let mut count = vec![0u64; layer.num_packs as usize];
    let mut progress = options
        .progress
        .then(|| Progress::start_delayed(ctx.environment, "Counting referenced objects", Some(u64::from(layer.num_objects))));
    let mut progress = match progress.take() {
        Some(result) => Some(result?),
        None => None,
    };
    for pos in 0..layer.num_objects {
        if let Some(pack_id) = layer.pack_int_id_at(pos)? {
            if let Some(slot) = count.get_mut(pack_id as usize) {
                *slot += 1;
            }
        }
        if let Some(bar) = progress.as_mut() {
            bar.update(stderr, u64::from(pos) + 1);
        }
    }
    if let Some(bar) = progress {
        bar.stop(stderr);
    }
    let mut progress = options.progress.then(|| {
        Progress::start_delayed(
            ctx.environment,
            "Finding and deleting unreferenced packfiles",
            Some(u64::from(layer.num_packs)),
        )
    });
    let mut progress = match progress.take() {
        Some(result) => Some(result?),
        None => None,
    };
    let mut drops: Vec<Vec<u8>> = Vec::new();
    for index in 0..layer.num_packs {
        if let Some(bar) = progress.as_mut() {
            bar.update(stderr, u64::from(index) + 1);
        }
        if count[index as usize] != 0 {
            continue;
        }
        let name = &layer.pack_names[index as usize];
        let (idx_path, pack_path) = pack_paths(&ctx.objects_dir, name);
        if !pack_path.is_file() {
            continue;
        }
        if pack_path.with_extension("keep").exists() || pack_path.with_extension("mtimes").exists() {
            continue;
        }
        let _ = idx_path;
        drops.push(name.clone());
    }
    if let Some(bar) = progress {
        bar.stop(stderr);
    }
    if drops.is_empty() {
        return Ok(0);
    }
    drops.sort();
    let mut sink = Vec::new();
    let write_options = WriteOptions { progress: options.progress, ..WriteOptions::default() };
    let status = write_impl(ctx, &write_options, &drops, stderr, &mut sink)?;
    if status != 0 {
        return Ok(status);
    }
    for name in &drops {
        unlink_pack(&ctx.objects_dir, name);
    }
    Ok(0)
}

fn config_flag_default(ctx: &Context<'_>, key: &str, default: bool) -> bool {
    ctx.repository.config.flag(key).ok().flatten().unwrap_or(default)
}

fn run_pack_objects_for_repack(
    ctx: &Context<'_>,
    base: &Path,
    oids: &[crate::oid::Oid],
    progress: bool,
) -> Result<()> {
    let delta_base_offset = config_flag_default(ctx, "repack.usedeltabaseoffset", true);
    let delta_islands = config_flag_default(ctx, "repack.usedeltaislands", false);
    let exe = crate::run_command::git_executable()
        .map_err(|error| Error::fatal(format!("could not locate git: {error}")))?;
    let mut command = std::process::Command::new(exe);
    command.arg("pack-objects").arg(base);
    if delta_base_offset {
        command.arg("--delta-base-offset");
    }
    if delta_islands {
        command.arg("--delta-islands");
    }
    if progress {
        command.arg("--progress");
    } else {
        command.arg("-q");
    }
    command.stdin(std::process::Stdio::piped());
    command.stdout(std::process::Stdio::null());
    command.current_dir(ctx.directory);
    let mut child = command.spawn().map_err(|_| Error::fatal("could not start pack-objects"))?;
    let write_result = (|| -> Result<()> {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::fatal("could not start pack-objects"))?;
        for oid in oids {
            writeln!(stdin, "{oid}").map_err(|_| Error::fatal("could not finish pack-objects"))?;
        }
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let status = child.wait().map_err(|_| Error::fatal("could not finish pack-objects"))?;
    if !status.success() {
        return Err(Error::fatal("could not finish pack-objects"));
    }
    Ok(())
}

pub fn repack(
    ctx: &Context<'_>,
    options: &RepackOptions,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let loaded = load_multi_pack_index(&ctx.objects_dir, ctx.hash, ctx.notices)?;
    let Some(midx) = loaded else { return Ok(0) };
    if midx.layers.len() > 1 {
        return Err(Error::fatal("cannot repack an incremental multi-pack-index"));
    }
    if options.progress {
        let mut bar = Progress::start_delayed(ctx.environment, "Selecting packs to repack", Some(1))?;
        bar.update(stderr, 1);
        bar.stop(stderr);
    }
    let Some(layer) = midx.tip() else { return Ok(0) };
    let pack_kept_objects = config_flag_default(ctx, "repack.packkeptobjects", false);
    let mut indices: Vec<Option<(PathBuf, u32)>> = Vec::with_capacity(layer.num_packs as usize);
    let mut sizes: Vec<u64> = Vec::with_capacity(layer.num_packs as usize);
    let mut mtimes: Vec<i64> = Vec::with_capacity(layer.num_packs as usize);
    for index in 0..layer.num_packs {
        let name = &layer.pack_names[index as usize];
        let (idx_path, pack_path) = pack_paths(&ctx.objects_dir, name);
        let pack_meta = fs::metadata(&pack_path).ok().filter(|meta| meta.is_file());
        let usable = if pack_meta.is_none() {
            None
        } else if !pack_kept_objects && pack_path.with_extension("keep").exists() {
            None
        } else if pack_path.with_extension("mtimes").exists() {
            None
        } else {
            match PackIndex::open(&idx_path, ctx.hash) {
                Ok(index) if !index.is_empty() => Some((pack_path.clone(), index.len())),
                _ => None,
            }
        };
        indices.push(usable);
        sizes.push(pack_meta.as_ref().map_or(0, |meta| meta.len()));
        mtimes.push(pack_meta.as_ref().map_or(0, |meta| {
            meta.modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_secs() as i64)
        }));
    }
    let mut include = vec![false; layer.num_packs as usize];
    if options.batch_size == 0 {
        for (index, entry) in indices.iter().enumerate() {
            include[index] = entry.is_some();
        }
    } else {
        let mut referenced = vec![0u64; layer.num_packs as usize];
        for pos in 0..layer.num_objects {
            if let Some(pack_id) = layer.pack_int_id_at(pos)?
                && let Some(slot) = referenced.get_mut(pack_id as usize)
            {
                *slot += 1;
            }
        }
        let mut order: Vec<usize> = (0..layer.num_packs as usize).collect();
        order.sort_by_key(|&index| mtimes[index]);
        let mut total = 0u128;
        for index in order {
            if total >= u128::from(options.batch_size) {
                break;
            }
            let Some((_, num_objects)) = &indices[index] else { continue };
            if *num_objects == 0 {
                continue;
            }
            let expected = (u128::from(referenced[index]) << 14) / u128::from(*num_objects);
            let expected = expected.saturating_mul(u128::from(sizes[index]));
            let expected = (expected + (1u128 << 13)) >> 14;
            if expected >= u128::from(options.batch_size) {
                continue;
            }
            total = total.saturating_add(expected);
            include[index] = true;
        }
    }
    let included = include.iter().filter(|&&included| included).count();
    if included <= 1 {
        return Ok(0);
    }
    let mut oids = Vec::new();
    for pos in 0..layer.num_objects {
        let Some(pack_id) = layer.pack_int_id_at(pos)? else { continue };
        if include[pack_id as usize]
            && let Some(oid) = layer.oid_at(pos)
        {
            oids.push(oid);
        }
    }
    let base = ctx.objects_dir.join("pack").join("pack");
    run_pack_objects_for_repack(ctx, &base, &oids, options.progress)?;
    let write_options = WriteOptions { progress: options.progress, ..WriteOptions::default() };
    let mut sink = Vec::new();
    write_impl(ctx, &write_options, &[], stderr, &mut sink)
}

pub fn compact(
    ctx: &Context<'_>,
    options: &CompactOptions,
    from: &[u8],
    to: &[u8],
    _stderr: &mut dyn Write,
    out: &mut dyn Write,
) -> Result<u8> {
    let loaded = load_multi_pack_index(&ctx.objects_dir, ctx.hash, ctx.notices)?;
    let Some(midx) = loaded else {
        return Err(Error::fatal(message([&"could not find MIDX: " as _, &from as _])));
    };
    let Some(from_index) =
        midx.layers.iter().position(|layer| layer.checksum.to_string().as_bytes() == from)
    else {
        return Err(Error::fatal(message([&"could not find MIDX: " as _, &from as _])));
    };
    let to_index = midx.layers.iter().position(|layer| layer.checksum.to_string().as_bytes() == to);
    let Some(to_index) = to_index else {
        return Err(Error::fatal(message([&"could not find MIDX: " as _, &to as _])));
    };
    if from_index == to_index {
        return Err(Error::fatal("MIDX compaction endpoints must be unique"));
    }
    if to_index < from_index {
        return Err(Error::fatal(message([
            &"MIDX " as _,
            &from as _,
            &" must be an ancestor of " as _,
            &to as _,
        ])));
    }
    let version = read_version(ctx, true)?;
    if version != MIDX_VERSION_V2 {
        return Err(Error::fatal("cannot perform MIDX compaction with v1 format"));
    }
    let prefix_len = match options.base.as_deref() {
        Some(b"none") => 0usize,
        Some(hash) => {
            let found = midx.layers[..from_index]
                .iter()
                .position(|layer| layer.checksum.to_string().as_bytes() == hash);
            let Some(found) = found else {
                ctx.notices.error(message([
                    &"could not find base MIDX '" as _,
                    &hash as _,
                    &"'" as _,
                ]));
                return Ok(1);
            };
            found + 1
        }
        None => from_index,
    };
    let base_packs = midx.layers[from_index].num_packs_in_base;
    let mut infos: Vec<PackInfo> = Vec::new();
    for layer_index in from_index..=to_index {
        let layer = &midx.layers[layer_index];
        let preferred_local = if options.bitmap {
            let value = layer.revindex_first();
            let local_pos = value.and_then(|value| value.checked_sub(layer.num_objects_in_base));
            let local_pack = local_pos.and_then(|pos| layer.pack_int_id_at(pos).ok().flatten());
            match local_pack {
                Some(local) => local,
                None => return Err(Error::fatal("could not determine preferred pack")),
            }
        } else {
            0
        };
        let mut order: Vec<u32> = Vec::with_capacity(layer.num_packs as usize);
        if preferred_local < layer.num_packs {
            order.push(preferred_local);
        }
        for local in 0..layer.num_packs {
            if local != preferred_local {
                order.push(local);
            }
        }
        for local in order {
            let name = layer.pack_names[local as usize].clone();
            let (idx_path, pack_path) = pack_paths(&ctx.objects_dir, &name);
            let orig_id = (layer.num_packs_in_base + local - base_packs) as u32;
            infos.push(PackInfo {
                name,
                idx_path,
                pack_path,
                orig_id,
                mtime: 0,
                num_objects: 0,
                index: None,
                expired: false,
                bitmap_pos: None,
                bitmap_nr: 0,
            });
        }
    }
    let mut perm = vec![u32::MAX; infos.len()];
    for (slot, info) in infos.iter().enumerate() {
        if info.orig_id as usize >= perm.len() {
            return Err(Error::fatal("bad pack-int-id during compaction"));
        }
        perm[info.orig_id as usize] = slot as u32;
    }
    let layers: Vec<&Layer> = midx.layers[from_index..=to_index].iter().collect();
    let base_subset;
    let skip_oids = if options.incremental && prefix_len > 0 {
        base_subset = MultiPackIndex {
            layers: midx.layers[..prefix_len].to_vec(),
            hash: ctx.hash,
            has_chain: true,
        };
        Some(&base_subset)
    } else {
        None
    };
    let entries = collect_entries(
        ctx,
        &infos,
        None,
        EntrySources {
            include_existing: None,
            skip_oids,
            start_pack: infos.len(),
            compact_layers: Some((&layers, base_packs)),
        },
    )?;
    let base_objects = if options.incremental && prefix_len > 0 {
        midx.layers[..prefix_len].iter().map(|layer| layer.num_objects).sum()
    } else {
        0
    };
    let built = build_layer(ctx, version, true, options.bitmap, base_objects, &mut infos, &perm, &entries)?;
    if entries.is_empty() {
        return Ok(0);
    }
    let checksum = checksum_oid(&built.checksum_hex, ctx.hash);
    let side_options = WriteOptions {
        bitmap: options.bitmap,
        incremental: options.incremental,
        ..WriteOptions::default()
    };
    let prefix_hashes: Vec<String> =
        midx.layers[..prefix_len].iter().map(|layer| layer.checksum.to_string()).collect();
    if options.incremental {
        let layer_path = split_midx_filename_ext(&ctx.objects_dir, &checksum, "midx");
        write_layer_file(ctx, &layer_path, &built.bytes)?;
        write_sidecars(
            ctx,
            &side_options,
            true,
            checksum,
            &built.checksum_hex,
            &infos,
            &entries,
            &perm,
            &built.pack_order,
            &built.revindex_bytes,
        )?;
        if options.no_chain {
            out.write_all(built.checksum_hex.as_bytes())
                .and_then(|()| out.write_all(b"\n"))
                .map_err(|error| Error::io("write failure on standard output", Path::new("stdout"), &error))?;
            return Ok(0);
        }
        let mut chain_hashes = prefix_hashes;
        chain_hashes.push(built.checksum_hex.clone());
        for layer in &midx.layers[to_index + 1..] {
            chain_hashes.push(layer.checksum.to_string());
        }
        let chain = midx_chain_filename(&ctx.objects_dir);
        if let Some(parent) = chain.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| Error::io("unable to create leading directories of", parent, &error))?;
        }
        let mut text = Vec::new();
        for hash in &chain_hashes {
            text.extend_from_slice(hash.as_bytes());
            text.push(b'\n');
        }
        write_locked(ctx, &chain, &text)?;
        clear_midx_files(ctx, &chain_hashes, true)?;
        return Ok(0);
    }
    let root = midx_filename(&ctx.objects_dir);
    write_locked(ctx, &root, &built.bytes)?;
    write_sidecars(
        ctx,
        &side_options,
        false,
        checksum,
        &built.checksum_hex,
        &infos,
        &entries,
        &perm,
        &built.pack_order,
        &built.revindex_bytes,
    )?;
    clear_midx_files(ctx, &[built.checksum_hex.clone()], false)?;
    Ok(0)
}
