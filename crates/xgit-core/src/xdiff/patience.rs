//! The patience diff algorithm with optional anchors, ported from upstream
//! `xdiff/xpatience.c`.

use super::engine::{self, XdfFile};
use super::XDF_DIFF_ALGORITHM_MASK;

const NON_UNIQUE: u32 = u32::MAX;

struct Entry {
    class: usize,
    line1: u32,
    line2: u32,
    next: Option<usize>,
    previous: Option<usize>,
}

struct HashMapDiff {
    alloc: usize,
    table: Vec<Option<usize>>,
    entries: Vec<Entry>,
    first: Option<usize>,
    last: Option<usize>,
    has_matches: bool,
}

fn is_anchor(anchors: &[Vec<u8>], line: &[u8]) -> bool {
    anchors.iter().any(|anchor| line.starts_with(anchor))
}

impl HashMapDiff {
    fn new(count1: usize) -> Self {
        Self {
            alloc: (count1 * 2).max(1),
            table: vec![None; (count1 * 2).max(1)],
            entries: Vec::new(),
            first: None,
            last: None,
            has_matches: false,
        }
    }

    fn insert(&mut self, file: &XdfFile, line: usize, pass: u32) {
        let class = file.class_at(line - 1);
        let mut index = (class << 1) % self.alloc;
        loop {
            let slot = self.table[index];
            match slot {
                Some(entry_index) => {
                    if self.entries[entry_index].class != class {
                        index += 1;
                        if index >= self.alloc {
                            index = 0;
                        }
                        continue;
                    }
                    if pass == 2 {
                        self.has_matches = true;
                        let entry = &mut self.entries[entry_index];
                        if entry.line2 != 0 {
                            entry.line2 = NON_UNIQUE;
                        } else {
                            entry.line2 = line as u32;
                        }
                    } else {
                        self.entries[entry_index].line2 = NON_UNIQUE;
                    }
                    return;
                }
                None => {
                    if pass == 2 {
                        return;
                    }
                    let entry_index = self.entries.len();
                    let previous = self.last;
                    self.entries.push(Entry {
                        class,
                        line1: line as u32,
                        line2: 0,
                        next: None,
                        previous,
                    });
                    if let Some(last) = self.last {
                        self.entries[last].next = Some(entry_index);
                    }
                    if self.first.is_none() {
                        self.first = Some(entry_index);
                    }
                    self.last = Some(entry_index);
                    self.table[index] = Some(entry_index);
                    return;
                }
            }
        }
    }

    fn binary_search(&self, sequence: &[usize], longest: usize, entry: usize) -> isize {
        let target = self.entries[entry].line2;
        let mut left: isize = -1;
        let mut right = longest as isize;
        while left + 1 < right {
            let middle = left + (right - left) / 2;
            if self.entries[sequence[middle as usize]].line2 > target {
                right = middle;
            } else {
                left = middle;
            }
        }
        left
    }

    /// Upstream `find_longest_common_sequence`: returns the head of the chain of common lines.
    fn longest_common_sequence(
        &mut self,
        file2: &XdfFile,
        anchors: &[Vec<u8>],
    ) -> Option<usize> {
        let mut sequence: Vec<usize> = Vec::new();
        let mut longest = 0usize;
        let mut anchor_i: isize = -1;
        let mut current = self.first;
        while let Some(entry_index) = current {
            let entry = &self.entries[entry_index];
            if entry.line2 == 0 || entry.line2 == NON_UNIQUE {
                current = entry.next;
                continue;
            }
            let line2 = entry.line2 as usize;
            let i: isize = if longest == 0
                || self.entries[entry_index].line2 > self.entries[sequence[longest - 1]].line2
            {
                longest as isize - 1
            } else {
                self.binary_search(&sequence, longest, entry_index)
            };
            let previous = if i < 0 { None } else { Some(sequence[i as usize]) };
            self.entries[entry_index].previous = previous;
            let at = i + 1;
            let next = self.entries[entry_index].next;
            if at as isize > anchor_i {
                let at = at as usize;
                if at >= sequence.len() {
                    sequence.resize(at + 1, 0);
                }
                sequence[at] = entry_index;
                if is_anchor(anchors, file2.line(line2 - 1)) {
                    anchor_i = at as isize;
                    longest = at + 1;
                } else if at == longest {
                    longest += 1;
                }
            }
            current = next;
        }
        if longest == 0 {
            return None;
        }
        let mut entry = sequence[longest - 1];
        self.entries[entry].next = None;
        while let Some(previous) = self.entries[entry].previous {
            self.entries[previous].next = Some(entry);
            entry = previous;
        }
        Some(entry)
    }
}

struct Patience<'a> {
    file1: &'a mut XdfFile,
    file2: &'a mut XdfFile,
    flags: u32,
    anchors: &'a [Vec<u8>],
}

impl Patience<'_> {
    fn match_lines(&self, line1: usize, line2: usize) -> bool {
        self.file1.class_at(line1 - 1) == self.file2.class_at(line2 - 1)
    }

    fn fall_back(&mut self, line1: usize, count1: usize, line2: usize, count2: usize) {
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

    #[allow(clippy::too_many_arguments)]
    fn walk_common_sequence(
        &mut self,
        map: &HashMapDiff,
        mut first: Option<usize>,
        mut line1: usize,
        count1: usize,
        mut line2: usize,
        count2: usize,
    ) {
        let end1 = line1 + count1;
        let end2 = line2 + count2;
        loop {
            let (next1, next2) = match first {
                Some(entry) => {
                    let mut next1 = map.entries[entry].line1 as usize;
                    let mut next2 = map.entries[entry].line2 as usize;
                    while next1 > line1 && next2 > line2 && self.match_lines(next1 - 1, next2 - 1)
                    {
                        next1 -= 1;
                        next2 -= 1;
                    }
                    (next1, next2)
                }
                None => (end1, end2),
            };
            while line1 < next1 && line2 < next2 && self.match_lines(line1, line2) {
                line1 += 1;
                line2 += 1;
            }
            if next1 > line1 || next2 > line2 {
                self.patience_diff(line1, next1 - line1, line2, next2 - line2);
            }
            let Some(entry) = first else { return };
            let mut entry = entry;
            while let Some(next) = map.entries[entry].next {
                if map.entries[next].line1 == map.entries[entry].line1 + 1
                    && map.entries[next].line2 == map.entries[entry].line2 + 1
                {
                    entry = next;
                } else {
                    break;
                }
            }
            line1 = map.entries[entry].line1 as usize + 1;
            line2 = map.entries[entry].line2 as usize + 1;
            first = map.entries[entry].next;
        }
    }

    fn patience_diff(&mut self, line1: usize, count1: usize, line2: usize, count2: usize) {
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
        let mut map = HashMapDiff::new(count1);
        for at in line1..line1 + count1 {
            map.insert(self.file1, at, 1);
        }
        for at in line2..line2 + count2 {
            map.insert(self.file2, at, 2);
        }
        if !map.has_matches {
            for at in line1..line1 + count1 {
                self.file1.set_changed((at - 1) as isize, true);
            }
            for at in line2..line2 + count2 {
                self.file2.set_changed((at - 1) as isize, true);
            }
            return;
        }
        let anchors = self.anchors;
        let first = map.longest_common_sequence(self.file2, anchors);
        match first {
            Some(entry) => {
                self.walk_common_sequence(&map, Some(entry), line1, count1, line2, count2);
            }
            None => self.fall_back(line1, count1, line2, count2),
        }
    }
}

/// Upstream `xdl_do_patience_diff`.
pub(crate) fn do_patience_diff(
    file1: &mut XdfFile,
    file2: &mut XdfFile,
    flags: u32,
    anchors: &[Vec<u8>],
) {
    let count1 = file1.line_count();
    let count2 = file2.line_count();
    if count1 == 0 {
        for at in 0..count2 {
            file2.set_changed(at as isize, true);
        }
    } else if count2 == 0 {
        for at in 0..count1 {
            file1.set_changed(at as isize, true);
        }
    } else {
        let mut patience = Patience { file1, file2, flags, anchors };
        patience.patience_diff(1, count1, 1, count2);
    }
}
