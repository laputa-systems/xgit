//! Diff core transformations: statuses, renames, breaks, pickaxe and ordering, ported from
//! upstream `diffcore-rename.c`, `diffcore-break.c`, `diffcore-pickaxe.c`,
//! `diffcore-order.c`, `diffcore-rotate.c` and the diffcore parts of `diff.c`.

mod break_pairs;
pub mod delta;
mod pickaxe;
mod rename;

pub(crate) use rename::diff_unmodified_pair;

use crate::diff::{
    FilePair, Options, STATUS_ADDED, STATUS_COPIED, STATUS_DELETED, STATUS_MODIFIED,
    STATUS_RENAMED, STATUS_TYPE_CHANGED, STATUS_UNKNOWN, STATUS_UNMERGED,
};
use crate::odb::Odb;
use crate::Result;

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
    let mut bits = filter.include;
    if filter.exclude != 0 {
        if bits == 0 {
            bits = !filter_bit(b'*');
        }
        bits &= !filter.exclude;
    }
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
        if !options.rotate_to_strict && cmp.is_lt() {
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
    if options.skip_to.is_none() {
        out.append(pairs);
    }
    *pairs = out;
    Ok(())
}

pub fn count_changes(src: &[u8], dst: &[u8]) -> (u64, u64) {
    delta::count_changes(src, dst)
}

/// Upstream `diffcore_skip_stat_unmatch`: drops the pairs whose sides are the same bytes in
/// the same mode. Only `--no-index` and stat-only dirtiness set the option.
fn skip_stat_unmatch(options: &Options, pairs: &mut Vec<FilePair>, odb: &Odb) {
    use crate::diff::patch::side_bytes;
    pairs.retain(|pair| {
        if !pair.one.is_valid() || !pair.two.is_valid() || pair.one.mode != pair.two.mode {
            return true;
        }
        let Ok(one) = side_bytes(options, odb, &pair.one) else { return true };
        let Ok(two) = side_bytes(options, odb, &pair.two) else { return true };
        one != two
    });
}

/// The diffcore passes that run for every diff, in upstream `diffcore_std` order.
pub fn standard(options: &mut Options, pairs: &mut Vec<FilePair>, odb: &Odb) -> Result<()> {
    if options.skip_stat_unmatch {
        skip_stat_unmatch(options, pairs, odb);
    }
    if options.break_opt != -1 {
        break_pairs::diffcore_break(options, pairs, odb)?;
    }
    if options.detect_rename != 0 {
        rename::detect(options, pairs, odb)?;
    }
    if options.break_opt != -1 {
        let taken = std::mem::take(pairs);
        *pairs = break_pairs::diffcore_merge_broken(taken);
    }
    if options.pickaxe.is_some() || options.find_object.is_some() {
        pickaxe::diffcore_pickaxe(options, pairs, odb)?;
    }
    if options.rotate_to.is_some() {
        rotate(options, pairs)?;
    }
    resolve_rename_copy(pairs);
    apply_filter(options, pairs);
    options.has_changes = !pairs.is_empty() && !options.diff_from_contents;
    Ok(())
}
