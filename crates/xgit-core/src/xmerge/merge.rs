//! The merge hunk list, conflict refinement and simplification from upstream
//! `xdiff/xmerge.c`.

use super::script::{self, recmatch};
use super::{ConflictStyle, Favor, Level, MergeParams, MergeResult, ScriptChange};
use super::render;

pub(crate) struct Sides<'a> {
    pub orig: &'a [&'a [u8]],
    pub ours: &'a [&'a [u8]],
    pub theirs: &'a [&'a [u8]],
    pub orig_len: usize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MergeHunk {
    pub mode: u8,
    pub i0: isize,
    pub chg0: isize,
    pub i1: isize,
    pub chg1: isize,
    pub i2: isize,
    pub chg2: isize,
}

#[allow(clippy::too_many_arguments)]
fn append_merge(
    changes: &mut Vec<MergeHunk>,
    mode: u8,
    i0: isize,
    chg0: isize,
    i1: isize,
    chg1: isize,
    i2: isize,
    chg2: isize,
) {
    if let Some(last) = changes.last_mut()
        && (i1 <= last.i1 + last.chg1 || i2 <= last.i2 + last.chg2)
    {
        if mode != last.mode {
            last.mode = 0;
        }
        last.chg0 = i0 + chg0 - last.i0;
        last.chg1 = i1 + chg1 - last.i1;
        last.chg2 = i2 + chg2 - last.i2;
        return;
    }
    changes.push(MergeHunk { mode, i0, chg0, i1, chg1, i2, chg2 });
}

fn lines_equal(
    first: &[&[u8]],
    at1: usize,
    second: &[&[u8]],
    at2: usize,
    count: usize,
    flags: u32,
) -> bool {
    (0..count).all(|i| recmatch(first[at1 + i], second[at2 + i], flags))
}

fn line_contains_alnum(line: &[u8]) -> bool {
    line.iter().any(u8::is_ascii_alphanumeric)
}

fn lines_contain_alnum(lines: &[&[u8]], start: isize, count: isize) -> bool {
    let start = start as usize;
    let count = count as usize;
    (start..start + count).any(|i| line_contains_alnum(lines[i]))
}

fn refine_zdiff3_conflicts(sides: &Sides<'_>, changes: &mut [MergeHunk], flags: u32) {
    for m in changes.iter_mut() {
        if m.mode != 0 {
            continue;
        }
        while m.chg1 > 0
            && m.chg2 > 0
            && recmatch(
                sides.ours[m.i1 as usize],
                sides.theirs[m.i2 as usize],
                flags,
            )
        {
            m.chg1 -= 1;
            m.chg2 -= 1;
            m.i1 += 1;
            m.i2 += 1;
        }
        while m.chg1 > 0
            && m.chg2 > 0
            && recmatch(
                sides.ours[(m.i1 + m.chg1 - 1) as usize],
                sides.theirs[(m.i2 + m.chg2 - 1) as usize],
                flags,
            )
        {
            m.chg1 -= 1;
            m.chg2 -= 1;
        }
    }
}

fn refine_conflicts(sides: &Sides<'_>, changes: &mut Vec<MergeHunk>, flags: u32) {
    let mut index = 0usize;
    while index < changes.len() {
        let m = changes[index];
        if m.mode != 0 || m.chg1 == 0 || m.chg2 == 0 {
            index += 1;
            continue;
        }
        let t1: Vec<u8> =
            sides.ours[m.i1 as usize..(m.i1 + m.chg1) as usize].concat();
        let t2: Vec<u8> =
            sides.theirs[m.i2 as usize..(m.i2 + m.chg2) as usize].concat();
        let script_changes = script::changes(&t1, &t2, flags);
        if script_changes.is_empty() {
            changes[index].mode = 4;
            index += 1;
            continue;
        }
        let replacements: Vec<MergeHunk> = script_changes
            .iter()
            .map(|change| MergeHunk {
                mode: 0,
                i0: 0,
                chg0: 0,
                i1: m.i1 + change.i1 as isize,
                chg1: change.chg1 as isize,
                i2: m.i2 + change.i2 as isize,
                chg2: change.chg2 as isize,
            })
            .collect();
        let count = replacements.len();
        changes.splice(index..=index, replacements);
        index += count;
    }
}

fn simplify_non_conflicts(ours: &[&[u8]], changes: &mut Vec<MergeHunk>, simplify_if_no_alnum: bool) {
    let mut index = 0usize;
    while index + 1 < changes.len() {
        let next = changes[index + 1];
        let m = changes[index];
        let begin = m.i1 + m.chg1;
        let end = next.i1;
        let keep = m.mode != 0
            || next.mode != 0
            || (end - begin > 3
                && (!simplify_if_no_alnum || lines_contain_alnum(ours, begin, end - begin)));
        if keep {
            index += 1;
        } else {
            let m = &mut changes[index];
            m.chg1 = next.i1 + next.chg1 - m.i1;
            m.chg2 = next.i2 + next.chg2 - m.i2;
            changes.remove(index + 1);
        }
    }
}

fn favor_code(favor: Favor) -> u8 {
    match favor {
        Favor::None => 0,
        Favor::Ours => 1,
        Favor::Theirs => 2,
        Favor::Union => 3,
    }
}

pub(crate) fn run(
    sides: &Sides<'_>,
    ours_changes: &[ScriptChange],
    theirs_changes: &[ScriptChange],
    params: &MergeParams<'_>,
) -> MergeResult {
    let mut level = params.level;
    if matches!(params.style, ConflictStyle::Diff3 | ConflictStyle::ZealousDiff3)
        && level.rank() > Level::Eager.rank()
    {
        level = Level::Eager;
    }
    let mut changes: Vec<MergeHunk> = Vec::new();
    let mut first = 0usize;
    let mut second = 0usize;
    while first < ours_changes.len() && second < theirs_changes.len() {
        let a = &ours_changes[first];
        let b = &theirs_changes[second];
        if a.i1 + a.chg1 < b.i1 {
            append_merge(
                &mut changes,
                1,
                a.i1 as isize,
                a.chg1 as isize,
                a.i2 as isize,
                a.chg2 as isize,
                (b.i2 as isize - b.i1 as isize) + a.i1 as isize,
                a.chg1 as isize,
            );
            first += 1;
            continue;
        }
        if b.i1 + b.chg1 < a.i1 {
            append_merge(
                &mut changes,
                2,
                b.i1 as isize,
                b.chg1 as isize,
                (a.i2 as isize - a.i1 as isize) + b.i1 as isize,
                b.chg1 as isize,
                b.i2 as isize,
                b.chg2 as isize,
            );
            second += 1;
            continue;
        }
        if level == Level::Minimal
            || a.i1 != b.i1
            || a.chg1 != b.chg1
            || a.chg2 != b.chg2
            || !lines_equal(sides.ours, a.i2, sides.theirs, b.i2, a.chg2, params.flags)
        {
            let off = a.i1 as isize - b.i1 as isize;
            let ffo = off + a.chg1 as isize - b.chg1 as isize;
            let mut i0 = a.i1 as isize;
            let mut i1 = a.i2 as isize;
            let mut i2 = b.i2 as isize;
            if off > 0 {
                i0 -= off;
                i1 -= off;
            } else {
                i2 += off;
            }
            let mut chg0 = a.i1 as isize + a.chg1 as isize - i0;
            let mut chg1 = a.i2 as isize + a.chg2 as isize - i1;
            let mut chg2 = b.i2 as isize + b.chg2 as isize - i2;
            if ffo < 0 {
                chg0 -= ffo;
                chg1 -= ffo;
            } else {
                chg2 += ffo;
            }
            append_merge(&mut changes, 0, i0, chg0, i1, chg1, i2, chg2);
        }
        let end1 = a.i1 + a.chg1;
        let end2 = b.i1 + b.chg1;
        if end1 >= end2 {
            second += 1;
        }
        if end2 >= end1 {
            first += 1;
        }
    }
    while first < ours_changes.len() {
        let a = &ours_changes[first];
        append_merge(
            &mut changes,
            1,
            a.i1 as isize,
            a.chg1 as isize,
            a.i2 as isize,
            a.chg2 as isize,
            a.i1 as isize + sides.theirs.len() as isize - sides.orig_len as isize,
            a.chg1 as isize,
        );
        first += 1;
    }
    while second < theirs_changes.len() {
        let b = &theirs_changes[second];
        append_merge(
            &mut changes,
            2,
            b.i1 as isize,
            b.chg1 as isize,
            b.i1 as isize + sides.ours.len() as isize - sides.orig_len as isize,
            b.chg1 as isize,
            b.i2 as isize,
            b.chg2 as isize,
        );
        second += 1;
    }
    if params.style == ConflictStyle::ZealousDiff3 {
        refine_zdiff3_conflicts(sides, &mut changes, params.flags);
    } else if level.rank() >= Level::Zealous.rank() {
        refine_conflicts(sides, &mut changes, params.flags);
        simplify_non_conflicts(sides.ours, &mut changes, level.rank() > Level::Zealous.rank());
    }
    let favor = favor_code(params.favor);
    let data = render::merge_buffer(sides, &mut changes, params, favor);
    let conflicts = changes.iter().filter(|m| m.mode == 0).count();
    MergeResult { data, conflicts }
}
