//! The histogram diff algorithm, ported from upstream `xdiff/xhistogram.c`.

use super::engine::{self, XdfFile};
use super::XDF_DIFF_ALGORITHM_MASK;

const MAX_CNT: u32 = u32::MAX;
const MAX_CHAIN_LENGTH: u32 = 64;

struct HistRecord {
    ptr: u32,
    cnt: u32,
    next: Option<usize>,
}

struct Hist<'a> {
    file1: &'a XdfFile,
    file2: &'a XdfFile,
    table_bits: u32,
    records: Vec<Option<usize>>,
    recs: Vec<HistRecord>,
    line_map: Vec<Option<usize>>,
    next_ptrs: Vec<u32>,
    ptr_shift: u32,
    cnt: u32,
    has_common: bool,
}

fn hashbits(size: u32) -> u32 {
    let mut val = 1u32;
    let mut bits = 0u32;
    while val < size && bits < 32 {
        val <<= 1;
        bits += 1;
    }
    if bits == 0 { 1 } else { bits }
}

impl<'a> Hist<'a> {
    fn new(file1: &'a XdfFile, file2: &'a XdfFile, line1: u32, count1: u32) -> Self {
        let table_bits = hashbits(count1);
        let records_size = 1usize << table_bits;
        Self {
            file1,
            file2,
            table_bits,
            records: vec![None; records_size],
            recs: Vec::new(),
            line_map: vec![None; count1 as usize],
            next_ptrs: vec![0; count1 as usize],
            ptr_shift: line1,
            cnt: MAX_CHAIN_LENGTH + 1,
            has_common: false,
        }
    }

    fn cmp(&self, side1: u32, l1: u32, side2: u32, l2: u32) -> bool {
        let class = |side: u32, line: u32| {
            let file = if side == 1 { self.file1 } else { self.file2 };
            file.class_at((line - 1) as usize)
        };
        class(side1, l1) == class(side2, l2)
    }

    fn table_hash(&self, side: u32, line: u32) -> usize {
        let file = if side == 1 { self.file1 } else { self.file2 };
        let value = file.class_at((line - 1) as usize) as u64;
        let bits = self.table_bits;
        ((value + (value >> bits)) & ((1u64 << bits) - 1)) as usize
    }

    fn line_map(&self, line: u32) -> usize {
        self.line_map[(line - self.ptr_shift) as usize].unwrap_or(0)
    }

    fn cnt(&self, line: u32) -> u32 {
        self.recs[self.line_map(line)].cnt
    }

    fn next_ptr(&self, line: u32) -> u32 {
        self.next_ptrs[(line - self.ptr_shift) as usize]
    }

    fn set_next_ptr(&mut self, line: u32, value: u32) {
        self.next_ptrs[(line - self.ptr_shift) as usize] = value;
    }

    fn set_line_map(&mut self, line: u32, record: usize) {
        self.line_map[(line - self.ptr_shift) as usize] = Some(record);
    }

    /// Upstream `scanA`: records the positions of each line of the first side.
    fn scan_a(&mut self, line1: u32, count1: u32) -> bool {
        let end = line1 + count1 - 1;
        let mut ptr = end;
        loop {
            let tbl_idx = self.table_hash(1, ptr);
            let mut chain_len = 0u32;
            let mut rec = self.records[tbl_idx];
            let mut found = false;
            while let Some(rec_index) = rec {
                if self.cmp(1, self.recs[rec_index].ptr, 1, ptr) {
                    let old_ptr = self.recs[rec_index].ptr;
                    self.set_next_ptr(ptr, old_ptr);
                    self.recs[rec_index].ptr = ptr;
                    self.recs[rec_index].cnt = MAX_CNT.min(self.recs[rec_index].cnt + 1);
                    self.set_line_map(ptr, rec_index);
                    found = true;
                    break;
                }
                rec = self.recs[rec_index].next;
                chain_len += 1;
            }
            if !found {
                if chain_len == MAX_CHAIN_LENGTH {
                    return false;
                }
                let rec_index = self.recs.len();
                let next = self.records[tbl_idx];
                self.recs.push(HistRecord { ptr, cnt: 1, next });
                self.records[tbl_idx] = Some(rec_index);
                self.set_line_map(ptr, rec_index);
            }
            if ptr == line1 {
                break;
            }
            ptr -= 1;
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn try_lcs(
        &mut self,
        lcs: &mut Region,
        b_ptr: u32,
        line1: u32,
        count1: u32,
        line2: u32,
        count2: u32,
    ) -> u32 {
        let mut b_next = b_ptr + 1;
        let end1 = line1 + count1 - 1;
        let end2 = line2 + count2 - 1;
        let head = self.records[self.table_hash(2, b_ptr)];
        let mut rec = head;
        while let Some(rec_index) = rec {
            let rec_ptr = self.recs[rec_index].ptr;
            let rec_cnt = self.recs[rec_index].cnt;
            if rec_cnt > self.cnt {
                if !self.has_common {
                    self.has_common = self.cmp(1, rec_ptr, 2, b_ptr);
                }
                rec = self.recs[rec_index].next;
                continue;
            }
            let mut as_ = rec_ptr;
            if !self.cmp(1, as_, 2, b_ptr) {
                rec = self.recs[rec_index].next;
                continue;
            }
            self.has_common = true;
            loop {
                let mut should_break = false;
                let mut np = self.next_ptr(as_);
                let mut bs = b_ptr;
                let mut ae = as_;
                let mut be = bs;
                let mut rc = rec_cnt;
                while line1 < as_ && line2 < bs && self.cmp(1, as_ - 1, 2, bs - 1) {
                    as_ -= 1;
                    bs -= 1;
                    if 1 < rc {
                        rc = rc.min(self.cnt(as_));
                    }
                }
                while ae < end1 && be < end2 && self.cmp(1, ae + 1, 2, be + 1) {
                    ae += 1;
                    be += 1;
                    if 1 < rc {
                        rc = rc.min(self.cnt(ae));
                    }
                }
                if b_next <= be {
                    b_next = be + 1;
                }
                if lcs.end1.wrapping_sub(lcs.begin1) < ae - as_ || rc < self.cnt {
                    lcs.begin1 = as_;
                    lcs.begin2 = bs;
                    lcs.end1 = ae;
                    lcs.end2 = be;
                    self.cnt = rc;
                }
                if np == 0 {
                    break;
                }
                while np <= ae {
                    np = self.next_ptr(np);
                    if np == 0 {
                        should_break = true;
                        break;
                    }
                }
                if should_break {
                    break;
                }
                as_ = np;
            }
            rec = self.recs[rec_index].next;
        }
        b_next
    }
}

#[derive(Clone, Copy, Default)]
struct Region {
    begin1: u32,
    end1: u32,
    begin2: u32,
    end2: u32,
}

struct Histogram<'a> {
    file1: &'a mut XdfFile,
    file2: &'a mut XdfFile,
    flags: u32,
}

impl Histogram<'_> {
    /// Upstream `find_lcs`: `Ok(true)` when the chains were too long for a region, meaning the
    /// classic algorithm must do it.
    fn find_lcs(
        &self,
        lcs: &mut Region,
        line1: u32,
        count1: u32,
        line2: u32,
        count2: u32,
    ) -> bool {
        let mut index = Hist::new(self.file1, self.file2, line1, count1);
        if !index.scan_a(line1, count1) {
            return true;
        }
        let end2 = line2 + count2 - 1;
        let mut b_ptr = line2;
        while b_ptr <= end2 {
            b_ptr = index.try_lcs(lcs, b_ptr, line1, count1, line2, count2);
        }
        index.has_common && MAX_CHAIN_LENGTH < index.cnt
    }

    fn fall_back(&mut self, line1: u32, count1: u32, line2: u32, count2: u32) {
        let flags = self.flags & !XDF_DIFF_ALGORITHM_MASK;
        engine::classic_diff(
            self.file1,
            (line1 - 1) as isize,
            (line1 - 1 + count1) as isize,
            self.file2,
            (line2 - 1) as isize,
            (line2 - 1 + count2) as isize,
            flags,
        );
    }

    fn diff(&mut self, mut line1: u32, mut count1: u32, mut line2: u32, mut count2: u32) {
        loop {
            if count1 == 0 && count2 == 0 {
                return;
            }
            if count1 == 0 {
                for at in line2..line2 + count2 {
                    self.file2.set_changed((at - 1) as isize, true);
                }
                return;
            }
            if count2 == 0 {
                for at in line1..line1 + count1 {
                    self.file1.set_changed((at - 1) as isize, true);
                }
                return;
            }
            let mut lcs = Region::default();
            if self.find_lcs(&mut lcs, line1, count1, line2, count2) {
                self.fall_back(line1, count1, line2, count2);
                return;
            }
            if lcs.begin1 == 0 && lcs.begin2 == 0 {
                for at in line1..line1 + count1 {
                    self.file1.set_changed((at - 1) as isize, true);
                }
                for at in line2..line2 + count2 {
                    self.file2.set_changed((at - 1) as isize, true);
                }
                return;
            }
            self.diff(line1, lcs.begin1 - line1, line2, lcs.begin2 - line2);
            let end1 = line1 + count1 - 1;
            let end2 = line2 + count2 - 1;
            count1 = end1 - lcs.end1;
            line1 = lcs.end1 + 1;
            count2 = end2 - lcs.end2;
            line2 = lcs.end2 + 1;
        }
    }
}

/// Upstream `xdl_do_histogram_diff`.
pub(crate) fn do_histogram_diff(
    file1: &mut XdfFile,
    file2: &mut XdfFile,
    flags: u32,
) {
    let start1 = file1.dstart + 1;
    let count1 = file1.dend - file1.dstart + 1;
    let start2 = file2.dstart + 1;
    let count2 = file2.dend - file2.dstart + 1;
    if count1 > 0 && count2 > 0 {
        let mut histogram = Histogram { file1, file2, flags };
        histogram.diff(start1 as u32, count1 as u32, start2 as u32, count2 as u32);
    } else if count1 > 0 {
        for at in start1..start1 + count1 {
            file1.set_changed(at - 1, true);
        }
    } else if count2 > 0 {
        for at in start2..start2 + count2 {
            file2.set_changed(at - 1, true);
        }
    }
}
