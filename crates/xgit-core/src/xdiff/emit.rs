//! Hunk grouping and line emission, ported from upstream `xdiff/xemit.c` and
//! `xdiff/xutils.c`.

use super::Change;
use super::{is_xdl_space, EmitOptions, Hunk, HunkLine, LineKind};

fn get_hunk(
    changes: &[Change],
    pos: &mut usize,
    ctxlen: isize,
    interhunkctxlen: isize,
) -> Option<(usize, usize)> {
    let max_common = ctxlen.saturating_add(ctxlen).saturating_add(interhunkctxlen);
    let max_ignorable = ctxlen;
    let mut xchp = *pos;
    while xchp < changes.len() && changes[xchp].ignore {
        let xch = xchp + 1;
        if xch >= changes.len()
            || changes[xch].i1 as isize - (changes[xchp].i1 + changes[xchp].chg1) as isize
                >= max_ignorable
        {
            *pos = xch;
        }
        xchp = xch;
    }
    if *pos >= changes.len() {
        return None;
    }
    let mut lxch = *pos;
    let mut ignored: isize = 0;
    let mut xchp = *pos;
    let mut xch = xchp + 1;
    while xch < changes.len() {
        let distance =
            changes[xch].i1 as isize - (changes[xchp].i1 + changes[xchp].chg1) as isize;
        if distance > max_common {
            break;
        }
        if distance < max_ignorable && (!changes[xch].ignore || lxch == xchp) {
            lxch = xch;
            ignored = 0;
        } else if distance < max_ignorable && changes[xch].ignore {
            ignored += changes[xch].chg2 as isize;
        } else if lxch != xchp
            && changes[xch].i1 as isize + ignored
                - (changes[lxch].i1 + changes[lxch].chg1) as isize
                > max_common
        {
            break;
        } else if !changes[xch].ignore {
            lxch = xch;
            ignored = 0;
        } else {
            ignored += changes[xch].chg2 as isize;
        }
        xchp = xch;
        xch += 1;
    }
    Some((*pos, lxch))
}

fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < data.len() {
        let end = data[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| start + offset + 1);
        out.push(&data[start..end]);
        start = end;
    }
    out
}

fn default_find_func(line: &[u8]) -> Option<Vec<u8>> {
    let first = *line.first()?;
    if first.is_ascii_alphabetic() || first == b'_' || first == b'$' {
        Some(line.to_vec())
    } else {
        None
    }
}

fn match_func_rec(line: &[u8], emit: &EmitOptions<'_>) -> Option<Vec<u8>> {
    match emit.find_func {
        Some(find) => find(line),
        None => default_find_func(line),
    }
}

fn clip_and_trim(mut found: Vec<u8>, size: usize) -> Vec<u8> {
    if found.len() > size {
        found.truncate(size);
    }
    while found.last().is_some_and(|&byte| is_xdl_space(byte)) {
        found.pop();
    }
    found
}

fn get_func_line(
    recs: &[&[u8]],
    emit: &EmitOptions<'_>,
    func_line: Option<&mut Vec<u8>>,
    start: isize,
    limit: isize,
) -> Option<isize> {
    let nrec = recs.len() as isize;
    let step: isize = if start > limit { -1 } else { 1 };
    let mut l = start;
    let mut target = func_line;
    while l != limit && l >= 0 && l < nrec {
        if let Some(found) = match_func_rec(recs[l as usize], emit) {
            if let Some(buf) = target.take() {
                *buf = clip_and_trim(found, 80);
            }
            return Some(l);
        }
        l += step;
    }
    None
}

fn line_of(line: &[u8], kind: LineKind) -> HunkLine {
    HunkLine { kind, text: line.to_vec() }
}

pub(crate) fn hunks(
    old: &[u8],
    new: &[u8],
    changes: Vec<Change>,
    _flags: u32,
    emit: &EmitOptions<'_>,
) -> Vec<Hunk> {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let ctxlen = emit.ctxlen as isize;
    let interhunkctxlen = emit.interhunkctxlen as isize;
    let mut hunks = Vec::new();
    let mut xch_idx = 0usize;
    let mut funclineprev: isize = -1;
    let mut func_line: Vec<u8> = Vec::new();

    while xch_idx < changes.len() {
        let mut pos = xch_idx;
        let Some((first, last)) = get_hunk(&changes, &mut pos, ctxlen, interhunkctxlen) else {
            break;
        };
        let xch = first;
        let xche = last;
        let s1 = (changes[xch].i1 as isize - ctxlen).max(0);
        let s2 = (changes[xch].i2 as isize - ctxlen).max(0);
        let lctx = {
            let nrec1 = old_lines.len() as isize;
            let nrec2 = new_lines.len() as isize;
            ctxlen
                .min(nrec1 - (changes[xche].i1 as isize + changes[xche].chg1 as isize))
                .min(nrec2 - (changes[xche].i2 as isize + changes[xche].chg2 as isize))
        };
        let e1 = changes[xche].i1 as isize + changes[xche].chg1 as isize + lctx;
        let e2 = changes[xche].i2 as isize + changes[xche].chg2 as isize + lctx;

        if emit.funcnames {
            let start = s1 - 1;
            get_func_line(&old_lines, emit, Some(&mut func_line), start, funclineprev);
            funclineprev = start;
        }

        let mut full = Vec::new();
        for i in s2..changes[xch].i2 as isize {
            full.push(line_of(new_lines[i as usize], LineKind::Context));
        }
        let mut line_old = changes[xch].i1 as isize;
        let mut line_new = changes[xch].i2 as isize;
        for index in xch..=xche {
            let change = &changes[index];
            while line_old < change.i1 as isize && line_new < change.i2 as isize {
                full.push(line_of(new_lines[line_new as usize], LineKind::Context));
                line_old += 1;
                line_new += 1;
            }
            for i in change.i1..change.i1 + change.chg1 {
                full.push(line_of(old_lines[i], LineKind::Delete));
            }
            for i in change.i2..change.i2 + change.chg2 {
                full.push(line_of(new_lines[i], LineKind::Insert));
            }
            line_old = (change.i1 + change.chg1) as isize;
            line_new = (change.i2 + change.chg2) as isize;
        }
        let after = changes[xche].i2 as isize + changes[xche].chg2 as isize;
        for i in after..e2 {
            full.push(line_of(new_lines[i as usize], LineKind::Context));
        }

        let old_count = (e1 - s1).max(0) as usize;
        let new_count = (e2 - s2).max(0) as usize;
        let old_start = if old_count > 0 { (s1 + 1) as usize } else { s1.max(0) as usize };
        let new_start = if new_count > 0 { (s2 + 1) as usize } else { s2.max(0) as usize };
        hunks.push(Hunk {
            old_start,
            old_count,
            new_start,
            new_count,
            func: func_line.clone(),
            lines: full,
        });
        xch_idx = last + 1;
    }
    hunks
}
