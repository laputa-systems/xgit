use std::fs;
use std::io::Write;
use std::path::PathBuf;

use crate::odb::Notice;
use crate::packidx::PackIndex;
use crate::progress::Progress;
use crate::Result;

use super::file::{Layer, MultiPackIndex};
use super::{Context, midx_filename};

fn report(ctx: &Context<'_>, text: String, failed: &mut bool) {
    *failed = true;
    ctx.notices.push(Notice::Plain(text.into_bytes()));
}

fn pack_path(objects_dir: &std::path::Path, name: &[u8]) -> (PathBuf, PathBuf) {
    let name = std::ffi::OsStr::from_bytes(name);
    let idx = objects_dir.join("pack").join(name);
    let mut pack = idx.clone().into_os_string();
    if let Some(stem) = pack.to_str().and_then(|text| text.strip_suffix(".idx")) {
        pack = std::ffi::OsString::from(format!("{stem}.pack"));
    }
    (idx, PathBuf::from(pack))
}

use std::os::unix::ffi::OsStrExt as _;

struct PackTarget {
    layer: usize,
    local: u32,
}

fn pack_target(midx: &MultiPackIndex, global: u32) -> Option<PackTarget> {
    for (index, layer) in midx.layers.iter().enumerate() {
        if global >= layer.num_packs_in_base && global < layer.num_packs_in_base + layer.num_packs {
            return Some(PackTarget { layer: index, local: global - layer.num_packs_in_base });
        }
    }
    None
}

fn ensure_pack(ctx: &Context<'_>, midx: &MultiPackIndex, global: u32) -> bool {
    let Some(target) = pack_target(midx, global) else { return false };
    let layer = &midx.layers[target.layer];
    let Some(name) = layer.pack_names.get(target.local as usize) else { return false };
    if !name.ends_with(b".idx") {
        return false;
    }
    let (_, pack) = pack_path(&ctx.objects_dir, name);
    fs::metadata(&pack).is_ok_and(|meta| meta.is_file())
}

pub fn verify(ctx: &Context<'_>, progress_enabled: bool, stderr: &mut dyn Write) -> Result<u8> {
    let display = ctx.objects_dir.clone();
    verify_at(ctx, &display, progress_enabled, stderr)
}

/// Verifies the index, naming files relative to `display_dir` in diagnostics.
pub fn verify_at(
    ctx: &Context<'_>,
    display_dir: &std::path::Path,
    progress_enabled: bool,
    stderr: &mut dyn Write,
) -> Result<u8> {
    let loaded = super::file::load_multi_pack_index_at(
        &ctx.objects_dir,
        display_dir,
        ctx.hash,
        ctx.notices,
    )?;
    let Some(midx) = loaded else {
        if midx_filename(&ctx.objects_dir).exists() {
            ctx.notices.error("multi-pack-index file exists, but failed to parse");
            return Ok(1);
        }
        return Ok(0);
    };
    let mut failed = false;
    for layer in &midx.layers {
        if !super::checksum_valid(ctx.hash, &layer.data) {
            report(ctx, "incorrect checksum".to_owned(), &mut failed);
        }
    }
    let total_packs = midx.num_packs();
    let mut progress = progress_enabled
        .then(|| Progress::start_delayed(ctx.environment, "Looking for referenced packfiles", Some(u64::from(total_packs))));
    let mut progress = match progress.take() {
        Some(result) => Some(result?),
        None => None,
    };
    for global in 0..total_packs {
        if !ensure_pack(ctx, &midx, global) {
            report(ctx, format!("failed to load pack in position {global}"), &mut failed);
        }
        if let Some(bar) = progress.as_mut() {
            bar.update(stderr, u64::from(global) + 1);
        }
    }
    if let Some(bar) = progress {
        bar.stop(stderr);
    }
    let total_objects = midx.num_objects();
    if total_objects == 0 {
        report(ctx, "the midx contains no oid".to_owned(), &mut failed);
        return Ok(1);
    }
    let mut order_bar = progress_enabled.then(|| {
        Progress::start(
            ctx.environment,
            "Verifying OID order in multi-pack-index",
            Some(u64::from(total_objects.saturating_sub(1))),
        )
    });
    let mut checked = 0u64;
    for layer in &midx.layers {
        for index in 0..layer.num_objects.saturating_sub(1) {
            let Some(one) = layer.oid_at(index) else { break };
            let Some(two) = layer.oid_at(index + 1) else { break };
            if one.as_raw() >= two.as_raw() {
                report(
                    ctx,
                    format!(
                        "oid lookup out of order: oid[{}] = {} >= {} = oid[{}]",
                        index,
                        one,
                        two,
                        index + 1
                    ),
                    &mut failed,
                );
            }
            checked += 1;
            if let Some(bar) = order_bar.as_mut() {
                bar.update(stderr, checked);
            }
        }
    }
    if let Some(bar) = order_bar {
        bar.stop(stderr);
    }

    let mut pairs: Vec<(u32, u32)> = Vec::with_capacity(total_objects as usize);
    for pos in 0..total_objects {
        let Some(pack_id) = midx.object_pack_id(pos)? else {
            report(ctx, format!("failed to load pack entry for oid[{pos}]"), &mut failed);
            continue;
        };
        if pack_target(&midx, pack_id).is_none() {
            return Err(crate::Error::fatal(format!(
                "bad pack-int-id: {pack_id} ({} total packs)",
                midx.num_packs()
            )));
        }
        pairs.push((pos, pack_id));
    }
    pairs.sort_by(|a, b| b.1.cmp(&a.1));

    if progress_enabled {
        let mut bar = Progress::start(ctx.environment, "Sorting objects by packfile", Some(u64::from(total_objects)));
        bar.update(stderr, 0);
        bar.stop(stderr);
    }
    let mut bar = progress_enabled
        .then(|| Progress::start(ctx.environment, "Verifying object offsets", Some(u64::from(total_objects))));
    let mut open_indexes: Vec<Option<Option<PackIndex>>> =
        (0..total_packs as usize).map(|_| None).collect();
    for (index, &(pos, pack_id)) in pairs.iter().enumerate() {
        let Some(oid) = midx.object_oid(pos) else {
            report(ctx, format!("failed to load pack entry for oid[{pos}]"), &mut failed);
            continue;
        };
        let Some(target) = pack_target(&midx, pack_id) else {
            report(ctx, format!("failed to load pack entry for oid[{pos}] = {oid}"), &mut failed);
            continue;
        };
        let layer: &Layer = &midx.layers[target.layer];
        let Some(name) = layer.pack_names.get(target.local as usize) else {
            report(ctx, format!("failed to load pack entry for oid[{pos}] = {oid}"), &mut failed);
            continue;
        };
        let (idx_path, pack_file) = pack_path(&ctx.objects_dir, name);
        if open_indexes[pack_id as usize].is_none() {
            let loaded = PackIndex::open(&idx_path, ctx.hash).ok();
            open_indexes[pack_id as usize] = Some(loaded);
        }
        let Some(Some(index_file)) = &open_indexes[pack_id as usize] else {
            report(
                ctx,
                format!(
                    "failed to load pack-index for packfile {}",
                    pack_file.display()
                ),
                &mut failed,
            );
            break;
        };
        let Some(local_offset) = layer
            .offset_at(pos - layer.num_objects_in_base)
            .ok()
            .flatten()
        else {
            report(ctx, format!("failed to load pack entry for oid[{pos}] = {oid}"), &mut failed);
            continue;
        };
        let pack_offset = index_file.find(&oid).and_then(|at| index_file.offset(at).ok());
        if pack_offset != Some(local_offset) {
            report(
                ctx,
                format!(
                    "incorrect object offset for oid[{pos}] = {oid}: {local_offset:x} != {:x}",
                    pack_offset.unwrap_or(0)
                ),
                &mut failed,
            );
        }
        if let Some(bar) = bar.as_mut() {
            bar.update(stderr, index as u64 + 1);
        }
    }
    if let Some(bar) = bar {
        bar.stop(stderr);
    }
    Ok(u8::from(failed))
}

pub fn verify_layer(ctx: &Context<'_>, layer: &Layer, stderr: &mut dyn Write) -> Result<u8> {
    let mut single = MultiPackIndex { layers: vec![layer.clone()], hash: ctx.hash, has_chain: false };
    single.layers[0].num_objects_in_base = 0;
    single.layers[0].num_packs_in_base = 0;
    let _ = single;
    verify(ctx, false, stderr)
}
