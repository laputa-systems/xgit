//! Break complete rewrites into delete/create pairs, ported from upstream `diffcore-break.c`.

use crate::diff::patch::{side_bytes, side_size};
use crate::diff::{
    FilePair, FileSpec, Options, DEFAULT_BREAK_SCORE, DEFAULT_MERGE_SCORE, MAX_SCORE,
    MINIMUM_BREAK_SIZE,
};
use crate::odb::Odb;
use crate::Result;

use super::delta::count_changes;
use super::{missing_for_prefetch, prefetch_queued};

const S_IFMT: u16 = 0o170_000;
const S_IFREG: u16 = 0o100_000;
const S_IFLNK: u16 = 0o120_000;

fn object_type_is_blob(mode: u16) -> bool {
    let kind = mode & S_IFMT;
    kind == S_IFREG || kind == S_IFLNK
}

fn is_regular(mode: u16) -> bool {
    mode & S_IFMT == S_IFREG
}

/// Whether `should_break` reads both blobs before deciding. Upstream `should_break` skips
/// the read when only one side is regular or the ids are equal.
fn reads_blobs(one: &FileSpec, two: &FileSpec) -> bool {
    is_regular(one.mode) == is_regular(two.mode)
        && !(one.oid_valid && two.oid_valid && one.oid == two.oid)
}

fn should_break(
    options: &Options,
    odb: &Odb,
    one: &FileSpec,
    two: &FileSpec,
    break_score: i32,
) -> (bool, i32) {
    if is_regular(one.mode) != is_regular(two.mode) {
        return (true, MAX_SCORE);
    }
    if one.oid_valid && two.oid_valid && one.oid == two.oid {
        return (false, 0);
    }
    let Ok(data1) = side_bytes(options, odb, one) else { return (false, 0) };
    let Ok(data2) = side_bytes(options, odb, two) else { return (false, 0) };
    let Ok(src_size) = side_size(options, odb, one) else { return (false, 0) };
    let Ok(dst_size) = side_size(options, odb, two) else { return (false, 0) };
    let max_size = src_size.max(dst_size);
    if max_size < MINIMUM_BREAK_SIZE as u64 {
        return (false, 0);
    }
    if data1.is_empty() {
        return (false, 0);
    }
    let (mut src_copied, mut literal_added) = count_changes(&data1, &data2);
    if src_size < src_copied {
        src_copied = src_size;
    }
    if dst_size < literal_added + src_copied {
        literal_added = dst_size.saturating_sub(src_copied);
    }
    let src_removed = src_size - src_copied;
    let merge_score = (src_removed * MAX_SCORE as u64 / src_size) as i32;
    if merge_score > break_score {
        return (true, merge_score);
    }
    let delta_size = src_removed + literal_added;
    if delta_size * (MAX_SCORE as u64) / max_size < (break_score as u64) {
        return (false, merge_score);
    }
    if src_size * (break_score as u64) < src_removed * (MAX_SCORE as u64)
        && literal_added * 20 < src_removed
        && literal_added * 20 < src_copied
    {
        return (false, merge_score);
    }
    (true, merge_score)
}

pub fn diffcore_break(
    options: &mut Options,
    pairs: &mut Vec<FilePair>,
    odb: &Odb,
) -> Result<()> {
    if options.break_opt == -1 {
        return Ok(());
    }
    let mut merge_score = (options.break_opt >> 16) & 0xFFFF;
    let mut break_score = options.break_opt & 0xFFFF;
    if break_score == 0 {
        break_score = DEFAULT_BREAK_SCORE;
    }
    if merge_score == 0 {
        merge_score = DEFAULT_MERGE_SCORE;
    }
    let hash = odb.hash();
    if odb.has_promisor_remote()
        && pairs.iter().any(|pair| {
            pair.one.is_valid()
                && pair.two.is_valid()
                && object_type_is_blob(pair.one.mode)
                && object_type_is_blob(pair.two.mode)
                && pair.one.path == pair.two.path
                && reads_blobs(&pair.one, &pair.two)
                && (missing_for_prefetch(odb, &pair.one)
                    || missing_for_prefetch(odb, &pair.two))
        })
    {
        prefetch_queued(odb, pairs)?;
    }
    let mut out = Vec::new();
    for pair in pairs.drain(..) {
        let breakable = pair.one.is_valid()
            && pair.two.is_valid()
            && object_type_is_blob(pair.one.mode)
            && object_type_is_blob(pair.two.mode)
            && pair.one.path == pair.two.path;
        if breakable {
            let (should, score) = should_break(options, odb, &pair.one, &pair.two, break_score);
            if should {
                let score = if score < merge_score { 0 } else { score };
                let mut delete = FilePair::new(
                    pair.one.clone(),
                    FileSpec::absent(pair.one.path.clone(), hash),
                );
                delete.score = score;
                delete.broken_pair = true;
                let mut create = FilePair::new(
                    FileSpec::absent(pair.two.path.clone(), hash),
                    pair.two.clone(),
                );
                create.score = score;
                create.broken_pair = true;
                out.push(delete);
                out.push(create);
                continue;
            }
        }
        out.push(pair);
    }
    *pairs = out;
    Ok(())
}

pub fn diffcore_merge_broken(pairs: Vec<FilePair>) -> Vec<FilePair> {
    let mut slots: Vec<Option<FilePair>> = pairs.into_iter().map(Some).collect();
    let mut out = Vec::new();
    for i in 0..slots.len() {
        let Some(pair) = slots[i].take() else { continue };
        if !(pair.broken_pair && pair.one.path == pair.two.path) {
            out.push(pair);
            continue;
        }
        let mut peer_index = None;
        for (j, slot) in slots.iter().enumerate().skip(i + 1) {
            if let Some(pp) = slot
                && pp.broken_pair
                && pp.one.path == pp.two.path
                && pair.one.path == pp.two.path
            {
                peer_index = Some(j);
                break;
            }
        }
        let Some(j) = peer_index else {
            out.push(pair);
            continue;
        };
        let Some(peer) = slots[j].take() else { out.push(pair); continue };
        let (delete, create) = if pair.one.is_valid() {
            (pair, peer)
        } else {
            (peer, pair)
        };
        if delete.one.is_valid() && !delete.two.is_valid() && !create.one.is_valid() && create.two.is_valid()
        {
            let mut merged = FilePair::new(delete.one.clone(), create.two.clone());
            merged.score = delete.score;
            merged.one.rename_used.set(merged.one.rename_used.get() + 1);
            out.push(merged);
        } else {
            out.push(delete);
            out.push(create);
        }
    }
    out
}
