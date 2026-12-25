//! Line records and the edit script behind one side of a merge, from upstream
//! `xdiff/xutils.c` and `xdiff/xdiffi.c`.

use crate::{xdiff, xmerge::ScriptChange};

/// Splits a buffer into records that end at a newline, keeping the newline. Upstream
/// `xdl_prepare_ctx`.
pub(crate) fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < data.len() {
        let end = data[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| start + offset + 1);
        lines.push(&data[start..end]);
        start = end;
    }
    lines
}

/// Upstream `xdl_recmatch` from `xdiff/xutils.c`.
pub(crate) fn recmatch(l1: &[u8], l2: &[u8], flags: u32) -> bool {
    if l1 == l2 {
        return true;
    }
    if flags & xdiff::XDF_WHITESPACE_FLAGS == 0 {
        return false;
    }
    let mut i1 = 0usize;
    let mut i2 = 0usize;
    if flags & xdiff::XDF_IGNORE_WHITESPACE != 0 {
        while i1 < l1.len() && xdiff::is_xdl_space(l1[i1]) {
            i1 += 1;
        }
        while i2 < l2.len() && xdiff::is_xdl_space(l2[i2]) {
            i2 += 1;
        }
        while i1 < l1.len() && i2 < l2.len() {
            if l1[i1] != l2[i2] {
                return false;
            }
            i1 += 1;
            i2 += 1;
            while i1 < l1.len() && xdiff::is_xdl_space(l1[i1]) {
                i1 += 1;
            }
            while i2 < l2.len() && xdiff::is_xdl_space(l2[i2]) {
                i2 += 1;
            }
        }
    } else if flags & xdiff::XDF_IGNORE_WHITESPACE_CHANGE != 0 {
        while i1 < l1.len() && i2 < l2.len() {
            if xdiff::is_xdl_space(l1[i1]) && xdiff::is_xdl_space(l2[i2]) {
                while i1 < l1.len() && xdiff::is_xdl_space(l1[i1]) {
                    i1 += 1;
                }
                while i2 < l2.len() && xdiff::is_xdl_space(l2[i2]) {
                    i2 += 1;
                }
                continue;
            }
            if l1[i1] != l2[i2] {
                return false;
            }
            i1 += 1;
            i2 += 1;
        }
    } else if flags & xdiff::XDF_IGNORE_WHITESPACE_AT_EOL != 0 {
        while i1 < l1.len() && i2 < l2.len() && l1[i1] == l2[i2] {
            i1 += 1;
            i2 += 1;
        }
    } else if flags & xdiff::XDF_IGNORE_CR_AT_EOL != 0 {
        while i1 < l1.len() && i2 < l2.len() && l1[i1] == l2[i2] {
            i1 += 1;
            i2 += 1;
        }
        return ends_with_optional_cr(l1, i1) && ends_with_optional_cr(l2, i2);
    }
    if i1 < l1.len() {
        while i1 < l1.len() && xdiff::is_xdl_space(l1[i1]) {
            i1 += 1;
        }
        if l1.len() != i1 {
            return false;
        }
    }
    if i2 < l2.len() {
        while i2 < l2.len() && xdiff::is_xdl_space(l2[i2]) {
            i2 += 1;
        }
        return l2.len() == i2;
    }
    true
}

fn ends_with_optional_cr(line: &[u8], at: usize) -> bool {
    let complete = !line.is_empty() && line[line.len() - 1] == b'\n';
    let mut end = line.len();
    if complete {
        end -= 1;
    }
    if end == at {
        return true;
    }
    complete && end == at + 1 && line[at] == b'\r'
}

/// The edit script of `new` against `old`, as `xdl_do_diff`, both compactions and
/// `xdl_build_script` produce it.
pub(crate) fn changes(old: &[u8], new: &[u8], flags: u32) -> Vec<ScriptChange> {
    if flags & xdiff::XDF_DIFF_ALGORITHM_MASK == xdiff::XDF_HISTOGRAM_DIFF {
        return super::histogram::changes(old, new, flags);
    }
    classic_changes(old, new, flags)
}

pub(super) fn classic_changes(old: &[u8], new: &[u8], flags: u32) -> Vec<ScriptChange> {
    let emit = xdiff::EmitOptions {
        ctxlen: 0,
        interhunkctxlen: 0,
        funcnames: false,
        funccontext: false,
        find_func: None,
    };
    let hunks = if flags & xdiff::XDF_WHITESPACE_FLAGS == 0 {
        let marked_old = mark_lines(old);
        let marked_new = mark_lines(new);
        xdiff::diff(&marked_old, &marked_new, flags, &emit)
    } else {
        xdiff::diff(old, new, flags, &emit)
    };
    hunks
        .into_iter()
        .map(|hunk| ScriptChange {
            i1: if hunk.old_count == 0 { hunk.old_start } else { hunk.old_start - 1 },
            i2: if hunk.new_count == 0 { hunk.new_start } else { hunk.new_start - 1 },
            chg1: hunk.old_count,
            chg2: hunk.new_count,
        })
        .collect()
}

/// Re-encodes records so that no record counts as blank to the hunk emitter, whose
/// ignored-change skipping is not part of a merge. Equality and record boundaries are
/// unchanged.
fn mark_lines(data: &[u8]) -> Vec<u8> {
    let mut marked = Vec::with_capacity(data.len() + data.len() / 8 + 1);
    for line in split_lines(data) {
        match line.strip_suffix(b"\n") {
            Some(body) => {
                marked.extend_from_slice(body);
                marked.push(b'X');
                marked.push(b'\n');
            }
            None => {
                marked.extend_from_slice(line);
                marked.push(b'X');
            }
        }
    }
    marked
}
