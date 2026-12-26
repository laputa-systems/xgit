//! Change compaction for the histogram workaround, ported from upstream
//! `xdiff/xdiffi.c`.

use super::raw_engine;
use super::script::recmatch;

#[derive(Clone, Copy)]
struct Group {
    start: isize,
    end: isize,
}

fn is_changed(changed: &[bool], at: isize) -> bool {
    at >= 0 && (at as usize) < changed.len() && changed[at as usize]
}

fn set_changed(changed: &mut [bool], at: isize, value: bool) {
    if at >= 0 && (at as usize) < changed.len() {
        changed[at as usize] = value;
    }
}

fn group_init(changed: &[bool]) -> Group {
    let mut end = 0isize;
    while is_changed(changed, end) {
        end += 1;
    }
    Group { start: 0, end }
}

fn group_next(changed: &[bool], group: &mut Group) -> bool {
    if group.end == changed.len() as isize {
        return false;
    }
    group.start = group.end + 1;
    group.end = group.start;
    while is_changed(changed, group.end) {
        group.end += 1;
    }
    true
}

fn group_previous(changed: &[bool], group: &mut Group) -> bool {
    if group.start == 0 {
        return false;
    }
    group.end = group.start - 1;
    group.start = group.end;
    while is_changed(changed, group.start - 1) {
        group.start -= 1;
    }
    true
}

fn rec_match(lines: &[&[u8]], first: isize, second: isize, flags: u32) -> bool {
    recmatch(lines[first as usize], lines[second as usize], flags)
}

fn group_slide_down(
    lines: &[&[u8]],
    changed: &mut [bool],
    group: &mut Group,
    flags: u32,
) -> bool {
    if group.end < lines.len() as isize && rec_match(lines, group.start, group.end, flags) {
        let old_start = group.start;
        let old_end = group.end;
        set_changed(changed, old_start, false);
        group.start = old_start + 1;
        set_changed(changed, old_end, true);
        group.end = old_end + 1;
        while is_changed(changed, group.end) {
            group.end += 1;
        }
        true
    } else {
        false
    }
}

fn group_slide_up(
    lines: &[&[u8]],
    changed: &mut [bool],
    group: &mut Group,
    flags: u32,
) -> bool {
    if group.start > 0 && rec_match(lines, group.start - 1, group.end - 1, flags) {
        set_changed(changed, group.start - 1, true);
        group.start -= 1;
        set_changed(changed, group.end - 1, false);
        group.end -= 1;
        while is_changed(changed, group.start - 1) {
            group.start -= 1;
        }
        true
    } else {
        false
    }
}

/// Upstream `xdl_change_compact`.
pub(super) fn change_compact(
    lines: &[&[u8]],
    changed: &mut [bool],
    other_lines: &[&[u8]],
    other_changed: &mut [bool],
    flags: u32,
) {
    let mut group = group_init(changed);
    let mut other = group_init(other_changed);
    loop {
        if group.end != group.start {
            let original = group;
            let mut earliest_end;
            let mut end_matching_other;
            loop {
                let groupsize = group.end - group.start;
                end_matching_other = -1;
                while group_slide_up(lines, changed, &mut group, flags) {
                    if !group_previous(other_changed, &mut other) {
                        return;
                    }
                }
                earliest_end = group.end;
                if other.end > other.start {
                    end_matching_other = group.end;
                }
                loop {
                    if !group_slide_down(lines, changed, &mut group, flags) {
                        break;
                    }
                    if !group_next(other_changed, &mut other) {
                        return;
                    }
                    if other.end > other.start {
                        end_matching_other = group.end;
                    }
                }
                if group.end - group.start == groupsize {
                    break;
                }
            }
            if group.end == earliest_end {
            } else if end_matching_other != -1 {
                while other.end == other.start {
                    if !group_slide_up(lines, changed, &mut group, flags) {
                        return;
                    }
                    if !group_previous(other_changed, &mut other) {
                        return;
                    }
                }
            }
            if other.end != other.start
                && flags & crate::xdiff::XDF_DIFF_ALGORITHM_MASK
                    == crate::xdiff::XDF_HISTOGRAM_DIFF
                && (group.start != original.start || group.end != original.end)
            {
                let first: Vec<u8> = lines[group.start as usize..group.end as usize].concat();
                let second: Vec<u8> = other_lines[other.start as usize..other.end as usize].concat();
                let (first_changed, second_changed) = raw_engine::changed_flags(
                    &first,
                    &second,
                    flags & !crate::xdiff::XDF_DIFF_ALGORITHM_MASK,
                );
                changed[group.start as usize..group.end as usize]
                    .copy_from_slice(&first_changed);
                other_changed[other.start as usize..other.end as usize]
                    .copy_from_slice(&second_changed);
            }
        }
        if !group_next(changed, &mut group) {
            break;
        }
        if !group_next(other_changed, &mut other) {
            break;
        }
    }
}
