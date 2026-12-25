//! Conflict markers and the merged byte stream from upstream `xdiff/xmerge.c`.

use super::merge::{MergeHunk, Sides};
use super::{ConflictStyle, MergeParams, DEFAULT_CONFLICT_MARKER_SIZE};

fn copy_recs(
    dest: &mut Vec<u8>,
    lines: &[&[u8]],
    at: isize,
    count: isize,
    needs_cr: bool,
    add_nl: bool,
) {
    if count < 1 {
        return;
    }
    let start = at as usize;
    let count = count as usize;
    for line in &lines[start..start + count] {
        dest.extend_from_slice(line);
    }
    if add_nl {
        let last = lines[start + count - 1];
        if last.last() != Some(&b'\n') {
            if needs_cr {
                dest.push(b'\r');
            }
            dest.push(b'\n');
        }
    }
}

fn is_eol_crlf(lines: &[&[u8]], at: isize) -> i32 {
    let nrec = lines.len() as isize;
    if at < nrec - 1 {
        let line = lines[at as usize];
        return i32::from(line.len() > 1 && line[line.len() - 2] == b'\r');
    }
    if nrec == 0 {
        return -1;
    }
    let line = lines[at as usize];
    if !line.is_empty() && line[line.len() - 1] == b'\n' {
        return i32::from(line.len() > 1 && line[line.len() - 2] == b'\r');
    }
    if at == 0 {
        return -1;
    }
    let previous = lines[(at - 1) as usize];
    i32::from(previous.len() > 1 && previous[previous.len() - 2] == b'\r')
}

fn is_cr_needed(sides: &Sides<'_>, m: &MergeHunk) -> bool {
    let mut needs_cr = is_eol_crlf(sides.ours, if m.i1 > 0 { m.i1 - 1 } else { 0 });
    if needs_cr != 0 {
        needs_cr = is_eol_crlf(sides.theirs, if m.i2 > 0 { m.i2 - 1 } else { 0 });
    }
    if needs_cr != 0 {
        needs_cr = is_eol_crlf(sides.orig, 0);
    }
    needs_cr > 0
}

fn push_marker(dest: &mut Vec<u8>, marker: u8, size: usize, label: &[u8], needs_cr: bool) {
    dest.extend(std::iter::repeat_n(marker, size));
    if !label.is_empty() {
        dest.push(b' ');
        dest.extend_from_slice(label);
    }
    if needs_cr {
        dest.push(b'\r');
    }
    dest.push(b'\n');
}

fn fill_conflict_hunk(
    dest: &mut Vec<u8>,
    sides: &Sides<'_>,
    cursor: isize,
    style: ConflictStyle,
    m: &MergeHunk,
    params: &MergeParams<'_>,
) {
    let mut marker_size = params.marker_size;
    if marker_size == 0 {
        marker_size = DEFAULT_CONFLICT_MARKER_SIZE;
    }
    let needs_cr = is_cr_needed(sides, m);
    copy_recs(dest, sides.ours, cursor, m.i1 - cursor, false, false);
    push_marker(dest, b'<', marker_size, params.file1, needs_cr);
    copy_recs(dest, sides.ours, m.i1, m.chg1, needs_cr, true);
    if matches!(style, ConflictStyle::Diff3 | ConflictStyle::ZealousDiff3) {
        push_marker(dest, b'|', marker_size, params.ancestor, needs_cr);
        copy_recs(dest, sides.orig, m.i0, m.chg0, needs_cr, true);
    }
    push_marker(dest, b'=', marker_size, b"", needs_cr);
    copy_recs(dest, sides.theirs, m.i2, m.chg2, needs_cr, true);
    push_marker(dest, b'>', marker_size, params.file2, needs_cr);
}

pub(crate) fn merge_buffer(
    sides: &Sides<'_>,
    changes: &mut [MergeHunk],
    params: &MergeParams<'_>,
    favor: u8,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cursor: isize = 0;
    for m in changes.iter_mut() {
        if favor != 0 && m.mode == 0 {
            m.mode = favor;
        }
        if m.mode == 0 {
            fill_conflict_hunk(&mut out, sides, cursor, params.style, m, params);
        } else if m.mode & 3 != 0 {
            copy_recs(&mut out, sides.ours, cursor, m.i1 - cursor, false, false);
            if m.mode & 1 != 0 {
                let needs_cr = is_cr_needed(sides, m);
                copy_recs(&mut out, sides.ours, m.i1, m.chg1, needs_cr, m.mode & 2 != 0);
            }
            if m.mode & 2 != 0 {
                copy_recs(&mut out, sides.theirs, m.i2, m.chg2, false, false);
            }
        } else {
            continue;
        }
        cursor = m.i1 + m.chg1;
    }
    copy_recs(
        &mut out,
        sides.ours,
        cursor,
        sides.ours.len() as isize - cursor,
        false,
        false,
    );
    out
}
