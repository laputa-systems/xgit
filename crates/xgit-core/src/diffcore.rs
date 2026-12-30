//! Diff core transformations: statuses, renames, breaks, pickaxe and ordering, ported from
//! upstream `diffcore-rename.c`, `diffcore-break.c`, `diffcore-pickaxe.c`,
//! `diffcore-order.c`, `diffcore-rotate.c` and the diffcore parts of `diff.c`.

mod break_pairs;
pub mod delta;
mod pickaxe;
mod rename;

pub(crate) use rename::diff_unmodified_pair;

use std::collections::BTreeMap;
use std::os::unix::ffi::OsStrExt as _;

use crate::diff::patch::{GITLINK, S_IFMT};
use crate::diff::{
    FilePair, FileSpec, Options, STATUS_ADDED, STATUS_COPIED, STATUS_DELETED, STATUS_MODIFIED,
    STATUS_RENAMED, STATUS_TYPE_CHANGED, STATUS_UNKNOWN, STATUS_UNMERGED,
};
use crate::merge_dir_rename::DirRenameMap;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::{Error, Result};

fn filter_letters() -> [u8; 10] {
    *b"ACDMRTXU*B"
}

pub fn filter_bit(status: u8) -> u32 {
    match filter_letters().iter().position(|&letter| letter == status) {
        Some(index) => 1 << index,
        None => 0,
    }
}

/// Upstream `diff_resolve_rename_copy`: decide every pair's status letter.
pub fn resolve_rename_copy(pairs: &mut [FilePair]) {
    for pair in pairs.iter_mut() {
        pair.status = 0;
        if pair.is_unmerged {
            pair.status = STATUS_UNMERGED;
        } else if !pair.one.is_valid() {
            pair.status = STATUS_ADDED;
        } else if !pair.two.is_valid() {
            pair.status = STATUS_DELETED;
        } else if pair.type_changed() {
            pair.status = STATUS_TYPE_CHANGED;
        } else if pair.is_rename() {
            if pair.one.path == pair.two.path {
                pair.status = STATUS_MODIFIED;
            } else {
                let used = pair.one.rename_used.get() - 1;
                pair.one.rename_used.set(used);
                if used > 0 {
                    pair.status = STATUS_COPIED;
                } else {
                    pair.status = STATUS_RENAMED;
                }
            }
        } else if pair.one.oid != pair.two.oid
            || pair.one.mode != pair.two.mode
            || pair.one.oid.is_null()
            || pair.one_dirty_submodule != 0
            || pair.two_dirty_submodule != 0
        {
            pair.status = STATUS_MODIFIED;
        } else {
            pair.status = STATUS_UNKNOWN;
        }
    }
}

fn match_filter(filter: u32, pair: &FilePair) -> bool {
    let bit = |letter: u8| filter & filter_bit(letter) != 0;
    if pair.status == STATUS_MODIFIED {
        if pair.score != 0 {
            bit(b'B')
        } else {
            bit(STATUS_MODIFIED)
        }
    } else {
        bit(pair.status)
    }
}

/// Upstream `diffcore_apply_filter`.
pub fn apply_filter(options: &Options, pairs: &mut Vec<FilePair>) {
    let Some(filter) = options.filter else { return };
    let bits = filter.bits();
    if bits == 0 {
        return;
    }
    if bits & filter_bit(b'*') != 0 {
        if !pairs.iter().any(|pair| match_filter(bits, pair)) {
            pairs.clear();
        }
        return;
    }
    pairs.retain(|pair| match_filter(bits, pair));
}

/// Upstream `diffcore-order.c`: sorts the pairs by the patterns of an order file. A pattern
/// matches a path or any of its leading directories; pairs that match none keep their order at
/// the end.
fn order(options: &Options, pairs: &mut Vec<FilePair>) -> Result<()> {
    let Some(orderfile) = &options.orderfile else { return Ok(()) };
    if pairs.is_empty() {
        return Ok(());
    }
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(orderfile));
    let data = std::fs::read(path).map_err(|error| Error::io("failed to read orderfile", path, &error))?;
    let mut patterns: Vec<&[u8]> = Vec::new();
    for line in data.split(|&byte| byte == b'\n') {
        if line.first() == Some(&b'#') {
            continue;
        }
        if line.is_empty() {
            continue;
        }
        patterns.push(line);
    }
    let flags = crate::wildmatch::Flags::default();
    let match_order = |name: &[u8]| -> usize {
        for (index, pattern) in patterns.iter().enumerate() {
            let mut candidate = name.to_vec();
            loop {
                if crate::wildmatch::matches(pattern, &candidate, flags) {
                    return index;
                }
                match candidate.iter().rposition(|&byte| byte == b'/') {
                    Some(at) => candidate.truncate(at),
                    None => break,
                }
            }
        }
        patterns.len()
    };
    let mut ranked: Vec<(usize, usize)> = pairs
        .iter()
        .enumerate()
        .map(|(index, pair)| (match_order(&pair.two.path), index))
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let taken = std::mem::take(pairs);
    let mut slots: Vec<Option<FilePair>> = taken.into_iter().map(Some).collect();
    *pairs = ranked
        .into_iter()
        .filter_map(|(_, index)| slots[index].take())
        .collect();
    Ok(())
}

fn rotate(options: &Options, pairs: &mut Vec<FilePair>) -> Result<()> {
    let Some(path) = &options.rotate_to else { return Ok(()) };
    if pairs.is_empty() {
        return Ok(());
    }
    let mut at = pairs.len();
    for (index, pair) in pairs.iter().enumerate() {
        let cmp = pair.two.path.as_slice().cmp(path.as_slice());
        if cmp.is_eq() {
            at = index;
            break;
        }
        if !options.rotate_to_strict && cmp.is_gt() {
            at = index;
            break;
        }
    }
    if pairs.len() <= at {
        if options.rotate_to_strict {
            let mut text = b"No such path '".to_vec();
            text.extend_from_slice(path);
            text.extend_from_slice(b"' in the diff");
            return Err(crate::Error::fatal(text));
        }
        return Ok(());
    }
    let mut out = Vec::with_capacity(pairs.len());
    out.extend(pairs.drain(at..));
    if !options.skip_instead_of_rotate {
        out.append(pairs);
    }
    *pairs = out;
    Ok(())
}

pub fn count_changes(src: &[u8], dst: &[u8]) -> (u64, u64) {
    delta::count_changes(src, dst)
}

/// Whether `spec` is a non-gitlink object that `odb` does not hold. Upstream
/// `OBJECT_INFO_FOR_PREFETCH`.
pub(crate) fn missing_for_prefetch(odb: &Odb, spec: &FileSpec) -> bool {
    if !spec.oid_valid || spec.mode & S_IFMT == GITLINK {
        return false;
    }
    !matches!(odb.info_without_lazy_fetch(&spec.oid), Ok(Some(_)))
}

/// Adds `spec`'s object to `to_fetch` when it has an id, is not a gitlink and is absent
/// locally, without triggering a lazy fetch. Upstream `diff_add_if_missing`.
pub(crate) fn add_missing_object(odb: &Odb, to_fetch: &mut Vec<Oid>, spec: &FileSpec) {
    if missing_for_prefetch(odb, spec) {
        to_fetch.push(spec.oid);
    }
}

/// Fetches every missing blob of the queued pairs from the promisor remotes in one request.
/// Upstream `diff_queued_diff_prefetch`.
pub(crate) fn prefetch_queued(odb: &Odb, pairs: &[FilePair]) -> Result<()> {
    if !odb.has_promisor_remote() {
        return Ok(());
    }
    let mut to_fetch = Vec::new();
    for pair in pairs {
        add_missing_object(odb, &mut to_fetch, &pair.one);
        add_missing_object(odb, &mut to_fetch, &pair.two);
    }
    if !to_fetch.is_empty() {
        odb.fetch_promised(&to_fetch)?;
    }
    Ok(())
}

/// Upstream `diffcore_skip_stat_unmatch`: drops the pairs whose sides are the same bytes in
/// the same mode. Only `--no-index` and stat-only dirtiness set the option.
fn skip_stat_unmatch(options: &Options, pairs: &mut Vec<FilePair>, odb: &Odb) -> Result<()> {
    use crate::diff::patch::side_bytes;
    if odb.has_promisor_remote()
        && pairs.iter().any(|pair| {
            pair.one.is_valid()
                && pair.two.is_valid()
                && pair.one.mode == pair.two.mode
                && !(pair.one.oid_valid && pair.two.oid_valid)
                && (missing_for_prefetch(odb, &pair.one) || missing_for_prefetch(odb, &pair.two))
        })
    {
        prefetch_queued(odb, pairs)?;
    }
    pairs.retain(|pair| {
        if !pair.one.is_valid() || !pair.two.is_valid() || pair.one.mode != pair.two.mode {
            return true;
        }
        if pair.one.oid_valid && pair.two.oid_valid {
            return true;
        }
        let Ok(one) = side_bytes(options, odb, &pair.one) else { return true };
        let Ok(two) = side_bytes(options, odb, &pair.two) else { return true };
        one != two
    });
    Ok(())
}

/// Output formats whose bytes require blob content, so a partial clone fetches the blobs in
/// one batch before formatting. Upstream `diffcore_std`'s `output_formats_to_prefetch`.
const PREFETCH_OUTPUT_FORMATS: u32 = crate::diff::DIFF_FORMAT_DIFFSTAT
    | crate::diff::DIFF_FORMAT_NUMSTAT
    | crate::diff::DIFF_FORMAT_PATCH
    | crate::diff::DIFF_FORMAT_SHORTSTAT
    | crate::diff::DIFF_FORMAT_DIRSTAT;

/// Why a deleted path is wanted in rename detection. Upstream `enum relevance`.
pub(crate) const RELEVANT_NO_MORE: u8 = 0;
pub(crate) const RELEVANT_CONTENT: u8 = 1;
pub(crate) const RELEVANT_LOCATION: u8 = 2;

/// The merge-ort rename detection inputs and outputs that live beside the diff. Upstream
/// `diffcore_rename_extended`'s `relevant_sources`, `dirs_removed` and `dir_rename_count`.
pub(crate) struct RenameContext<'a> {
    pub(crate) relevant_sources: &'a mut BTreeMap<Vec<u8>, u8>,
    pub(crate) dirs_removed: &'a mut BTreeMap<Vec<u8>, u8>,
    pub(crate) dir_rename_count: &'a mut DirRenameMap,
}

/// The diffcore passes that run for every diff, in upstream `diffcore_std` order.
pub fn standard(options: &mut Options, pairs: &mut Vec<FilePair>, odb: &Odb) -> Result<()> {
    standard_with(options, pairs, odb, None)
}

/// The same passes with merge-ort's directory rename state carried through rename detection.
pub(crate) fn standard_with(
    options: &mut Options,
    pairs: &mut Vec<FilePair>,
    odb: &Odb,
    context: Option<&mut RenameContext<'_>>,
) -> Result<()> {
    if odb.has_promisor_remote()
        && (options.output_format & PREFETCH_OUTPUT_FORMATS != 0
            || options.pickaxe.is_some()
            || options.find_object.is_some())
    {
        prefetch_queued(odb, pairs)?;
    }
    if options.skip_stat_unmatch {
        skip_stat_unmatch(options, pairs, odb)?;
    }
    if options.break_opt != -1 {
        break_pairs::diffcore_break(options, pairs, odb)?;
    }
    if options.detect_rename != 0 {
        rename::detect_with(options, pairs, odb, context)?;
    }
    if options.break_opt != -1 {
        let taken = std::mem::take(pairs);
        *pairs = break_pairs::diffcore_merge_broken(taken);
    }
    if options.pickaxe.is_some() || options.find_object.is_some() {
        pickaxe::diffcore_pickaxe(options, pairs, odb)?;
    }
    if options.orderfile.is_some() {
        order(options, pairs)?;
    }
    if options.rotate_to.is_some() {
        rotate(options, pairs)?;
    }
    resolve_rename_copy(pairs);
    apply_filter(options, pairs);
    options.has_changes = !pairs.is_empty() && !options.diff_from_contents;
    Ok(())
}
