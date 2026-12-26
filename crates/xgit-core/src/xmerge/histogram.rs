//! Histogram diff for merges, ported from upstream `xdiff/xhistogram.c`.
//!
//! The shared `xdiff` module does not expose raw edit scripts or the histogram algorithm
//! yet; this keeps merge-file's `--diff-algorithm=histogram` behavior until it does.

use std::collections::HashMap;

use super::compact::change_compact;
use super::raw_engine;
use super::script::{self, recmatch};
use super::ScriptChange;
use crate::xdiff;

const MAX_CHAIN_LENGTH: u32 = 64;

#[derive(Clone, Copy)]
struct Lcs {
    begin1: usize,
    end1: usize,
    begin2: usize,
    end2: usize,
}

#[derive(Clone)]
struct Record {
    ptr: usize,
    cnt: u32,
    next: Option<usize>,
}

fn table_bits(size: usize) -> u32 {
    let mut value: u32 = 1;
    let mut bits: u32 = 0;
    let size = size.min(u32::MAX as usize) as u32;
    while value < size && bits < 31 {
        value <<= 1;
        bits += 1;
    }
    if bits == 0 { 1 } else { bits }
}

fn table_hash(class: u32, bits: u32) -> usize {
    let value = u64::from(class);
    let mask = (1u64 << bits) - 1;
    ((value + (value >> bits)) & mask) as usize
}

struct Index<'a> {
    old_cls: &'a [u32],
    new_cls: &'a [u32],
    start1: usize,
    end1: usize,
    start2: usize,
    end2: usize,
    bits: u32,
    heads: Vec<Option<usize>>,
    records: Vec<Record>,
    line_map: Vec<Option<usize>>,
    next_ptrs: Vec<Option<usize>>,
    cnt: u32,
    has_common: bool,
    lcs: Option<Lcs>,
}

impl<'a> Index<'a> {
    fn new(old_cls: &'a [u32], new_cls: &'a [u32], start1: usize, count1: usize, start2: usize, count2: usize) -> Self {
        let bits = table_bits(count1);
        Self {
            old_cls,
            new_cls,
            start1,
            end1: start1 + count1 - 1,
            start2,
            end2: start2 + count2 - 1,
            bits,
            heads: vec![None; 1usize << bits],
            records: Vec::new(),
            line_map: vec![None; count1],
            next_ptrs: vec![None; count1],
            cnt: MAX_CHAIN_LENGTH + 1,
            has_common: false,
            lcs: None,
        }
    }

    fn line_cnt(&self, line: usize) -> u32 {
        self.line_map[line - self.start1].map_or(1, |id| self.records[id].cnt)
    }

    /// Upstream `scanA`. `false` means the bucket chain was longer than the limit.
    fn scan_a(&mut self) -> bool {
        let mut line = self.end1;
        loop {
            let bucket = table_hash(self.old_cls[line], self.bits);
            let mut chain = self.heads[bucket];
            let mut chain_len = 0u32;
            let mut found = None;
            while let Some(id) = chain {
                if self.old_cls[self.records[id].ptr] == self.old_cls[line] {
                    self.next_ptrs[line - self.start1] = Some(self.records[id].ptr);
                    self.records[id].ptr = line;
                    self.records[id].cnt = self.records[id].cnt.saturating_add(1);
                    self.line_map[line - self.start1] = Some(id);
                    found = Some(id);
                    break;
                }
                chain = self.records[id].next;
                chain_len += 1;
            }
            if found.is_none() {
                if chain_len == MAX_CHAIN_LENGTH {
                    return false;
                }
                let id = self.records.len();
                self.records.push(Record { ptr: line, cnt: 1, next: self.heads[bucket] });
                self.heads[bucket] = Some(id);
                self.line_map[line - self.start1] = Some(id);
            }
            if line == self.start1 {
                return true;
            }
            line -= 1;
        }
    }

    /// Upstream `try_lcs`, returning the next new-side line to scan.
    fn try_lcs(&mut self, b_ptr: usize) -> usize {
        let mut b_next = b_ptr + 1;
        let bucket = table_hash(self.new_cls[b_ptr], self.bits);
        let mut current = self.heads[bucket];
        while let Some(id) = current {
            let rec_ptr = self.records[id].ptr;
            let rec_cnt = self.records[id].cnt;
            current = self.records[id].next;
            if rec_cnt > self.cnt {
                if !self.has_common {
                    self.has_common = self.old_cls[rec_ptr] == self.new_cls[b_ptr];
                }
                continue;
            }
            let mut as_ = rec_ptr;
            if self.old_cls[as_] != self.new_cls[b_ptr] {
                continue;
            }
            self.has_common = true;
            'inner: loop {
                let np = self.next_ptrs[as_ - self.start1];
                let mut bs = b_ptr;
                let mut ae = as_;
                let mut be = bs;
                let mut rc = rec_cnt;
                while as_ > self.start1
                    && bs > self.start2
                    && self.old_cls[as_ - 1] == self.new_cls[bs - 1]
                {
                    as_ -= 1;
                    bs -= 1;
                    if rc > 1 {
                        rc = rc.min(self.line_cnt(as_));
                    }
                }
                while ae < self.end1
                    && be < self.end2
                    && self.old_cls[ae + 1] == self.new_cls[be + 1]
                {
                    ae += 1;
                    be += 1;
                    if rc > 1 {
                        rc = rc.min(self.line_cnt(ae));
                    }
                }
                if b_next <= be {
                    b_next = be + 1;
                }
                let previous_len = self.lcs.map_or(0, |lcs| lcs.end1 - lcs.begin1);
                if previous_len < ae - as_ || rc < self.cnt {
                    self.lcs = Some(Lcs { begin1: as_, end1: ae, begin2: bs, end2: be });
                    self.cnt = rc;
                }
                let Some(mut next) = np else {
                    break 'inner;
                };
                let mut should_break = false;
                while next <= ae {
                    match self.next_ptrs[next - self.start1] {
                        Some(value) => next = value,
                        None => {
                            should_break = true;
                            break;
                        }
                    }
                }
                if should_break {
                    break 'inner;
                }
                as_ = next;
            }
        }
        b_next
    }
}

enum Outcome {
    Found(Lcs),
    None,
    Fallback,
}

fn find_lcs(
    old_cls: &[u32],
    new_cls: &[u32],
    start1: usize,
    count1: usize,
    start2: usize,
    count2: usize,
) -> Outcome {
    let mut index = Index::new(old_cls, new_cls, start1, count1, start2, count2);
    if !index.scan_a() {
        return Outcome::Fallback;
    }
    let mut b = start2;
    while b <= index.end2 {
        b = index.try_lcs(b);
    }
    if index.has_common && MAX_CHAIN_LENGTH < index.cnt {
        return Outcome::Fallback;
    }
    match index.lcs {
        Some(lcs) => Outcome::Found(lcs),
        None => Outcome::None,
    }
}

fn classify<'a>(old: &[&'a [u8]], new: &[&'a [u8]], flags: u32) -> (Vec<u32>, Vec<u32>) {
    let mut old_cls = Vec::with_capacity(old.len());
    let mut new_cls = Vec::with_capacity(new.len());
    if flags & xdiff::XDF_WHITESPACE_FLAGS == 0 {
        let mut ids: HashMap<&'a [u8], u32> = HashMap::new();
        let mut next = 0u32;
        for &line in old {
            let id = match ids.get(line) {
                Some(&id) => id,
                None => {
                    let id = next;
                    next += 1;
                    ids.insert(line, id);
                    id
                }
            };
            old_cls.push(id);
        }
        for &line in new {
            let id = match ids.get(line) {
                Some(&id) => id,
                None => {
                    let id = next;
                    next += 1;
                    ids.insert(line, id);
                    id
                }
            };
            new_cls.push(id);
        }
        return (old_cls, new_cls);
    }
    let mut unique: Vec<&'a [u8]> = Vec::new();
    let mut classify_line = |line: &'a [u8]| -> u32 {
        if let Some(at) = unique.iter().position(|&known| recmatch(known, line, flags)) {
            return at as u32;
        }
        let id = unique.len() as u32;
        unique.push(line);
        id
    };
    for &line in old {
        old_cls.push(classify_line(line));
    }
    for &line in new {
        new_cls.push(classify_line(line));
    }
    (old_cls, new_cls)
}

#[allow(clippy::too_many_arguments)]
fn classic_fallback(
    old_lines: &[&[u8]],
    new_lines: &[&[u8]],
    changed1: &mut [bool],
    changed2: &mut [bool],
    start1: usize,
    count1: usize,
    start2: usize,
    count2: usize,
    flags: u32,
) {
    let old_bytes: Vec<u8> = old_lines[start1..start1 + count1].concat();
    let new_bytes: Vec<u8> = new_lines[start2..start2 + count2].concat();
    let (first, second) =
        raw_engine::changed_flags(&old_bytes, &new_bytes, flags & !xdiff::XDF_DIFF_ALGORITHM_MASK);
    changed1[start1..start1 + count1].copy_from_slice(&first);
    changed2[start2..start2 + count2].copy_from_slice(&second);
}

#[allow(clippy::too_many_arguments)]
fn histogram_diff(
    old_lines: &[&[u8]],
    new_lines: &[&[u8]],
    old_cls: &[u32],
    new_cls: &[u32],
    changed1: &mut [bool],
    changed2: &mut [bool],
    mut start1: usize,
    mut count1: usize,
    mut start2: usize,
    mut count2: usize,
    flags: u32,
) {
    loop {
        if count1 == 0 && count2 == 0 {
            return;
        }
        if count1 == 0 {
            for value in &mut changed2[start2..start2 + count2] {
                *value = true;
            }
            return;
        }
        if count2 == 0 {
            for value in &mut changed1[start1..start1 + count1] {
                *value = true;
            }
            return;
        }
        match find_lcs(old_cls, new_cls, start1, count1, start2, count2) {
            Outcome::None => {
                for value in &mut changed1[start1..start1 + count1] {
                    *value = true;
                }
                for value in &mut changed2[start2..start2 + count2] {
                    *value = true;
                }
                return;
            }
            Outcome::Fallback => {
                classic_fallback(
                    old_lines, new_lines, changed1, changed2, start1, count1, start2, count2, flags,
                );
                return;
            }
            Outcome::Found(lcs) => {
                let prefix1 = lcs.begin1 - start1;
                let prefix2 = lcs.begin2 - start2;
                if prefix1 > 0 || prefix2 > 0 {
                    histogram_diff(
                        old_lines, new_lines, old_cls, new_cls, changed1, changed2, start1,
                        prefix1, start2, prefix2, flags,
                    );
                }
                let next_start1 = lcs.end1 + 1;
                let next_count1 = (start1 + count1) - next_start1;
                let next_start2 = lcs.end2 + 1;
                let next_count2 = (start2 + count2) - next_start2;
                start1 = next_start1;
                count1 = next_count1;
                start2 = next_start2;
                count2 = next_count2;
            }
        }
    }
}

fn build_script(changed1: &[bool], changed2: &[bool]) -> Vec<ScriptChange> {
    let mut changes = Vec::new();
    let mut i1 = changed1.len() as isize;
    let mut i2 = changed2.len() as isize;
    while i1 >= 0 || i2 >= 0 {
        let first = i1 > 0 && changed1[(i1 - 1) as usize];
        let second = i2 > 0 && changed2[(i2 - 1) as usize];
        if first || second {
            let l1 = i1;
            let mut a1 = i1;
            while a1 > 0 && changed1[(a1 - 1) as usize] {
                a1 -= 1;
            }
            let l2 = i2;
            let mut a2 = i2;
            while a2 > 0 && changed2[(a2 - 1) as usize] {
                a2 -= 1;
            }
            changes.push(ScriptChange {
                i1: a1.max(0) as usize,
                i2: a2.max(0) as usize,
                chg1: (l1 - a1) as usize,
                chg2: (l2 - a2) as usize,
            });
            i1 = a1;
            i2 = a2;
        }
        i1 -= 1;
        i2 -= 1;
    }
    changes.reverse();
    changes
}

pub(crate) fn changes(old: &[u8], new: &[u8], flags: u32) -> Vec<ScriptChange> {
    let old_lines = script::split_lines(old);
    let new_lines = script::split_lines(new);
    if old_lines.is_empty() && new_lines.is_empty() {
        return Vec::new();
    }
    let (old_cls, new_cls) = classify(&old_lines, &new_lines, flags);
    let mut changed1 = vec![false; old_lines.len()];
    let mut changed2 = vec![false; new_lines.len()];
    histogram_diff(
        &old_lines,
        &new_lines,
        &old_cls,
        &new_cls,
        &mut changed1,
        &mut changed2,
        0,
        old_lines.len(),
        0,
        new_lines.len(),
        flags,
    );
    change_compact(&old_lines, &mut changed1, &new_lines, &mut changed2, flags);
    change_compact(&new_lines, &mut changed2, &old_lines, &mut changed1, flags);
    build_script(&changed1, &changed2)
}

