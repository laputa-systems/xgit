//! Line fingerprints and fuzzy matching for ignored revisions, ported from upstream `blame.c`.

use std::collections::HashMap;

pub type Fingerprint = HashMap<u16, i32>;

fn is_blame_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// Upstream `find_line_starts`: where each line starts, plus a final entry at `data.len()`.
pub fn line_starts(data: &[u8]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut at = 0usize;
    while at < data.len() {
        starts.push(at);
        match data[at..].iter().position(|&byte| byte == b'\n') {
            Some(offset) => at += offset + 1,
            None => at = data.len(),
        }
    }
    starts.push(data.len());
    starts
}

fn get_fingerprint(line: &[u8]) -> Fingerprint {
    let mut result = Fingerprint::new();
    let mut previous: u16 = 0;
    for index in 0..=line.len() {
        let next = if index == line.len() || is_blame_space(line[index]) {
            0
        } else {
            u16::from(line[index].to_ascii_lowercase())
        };
        let hash = previous | (next << 8);
        previous = next;
        if hash == 0 {
            continue;
        }
        *result.entry(hash).or_insert(0) += 1;
    }
    result
}

pub fn build(data: &[u8]) -> Vec<Fingerprint> {
    let starts = line_starts(data);
    let count = starts.len().saturating_sub(1);
    (0..count).map(|line| get_fingerprint(&data[starts[line]..starts[line + 1]])).collect()
}

pub fn similarity(a: &Fingerprint, b: &Fingerprint) -> i32 {
    let mut intersection = 0;
    for (hash, count_a) in a {
        if let Some(count_b) = b.get(hash) {
            intersection += (*count_a).min(*count_b);
        }
    }
    intersection
}

fn subtract(a: &mut Fingerprint, b: &Fingerprint) {
    for (hash, count_b) in b {
        if let Some(count_a) = a.get_mut(hash) {
            if *count_a <= *count_b {
                a.remove(hash);
            } else {
                *count_a -= *count_b;
            }
        }
    }
}

struct LineNumberMapping {
    destination_start: i64,
    destination_length: i64,
    source_start: i64,
    source_length: i64,
}

impl LineNumberMapping {
    fn map(&self, line_number: i64) -> i64 {
        ((line_number - self.source_start) * 2 + 1) * self.destination_length
            / (self.source_length * 2)
            + self.destination_start
    }
}

const CERTAIN_NOTHING_MATCHES: i32 = -2;
const CERTAINTY_NOT_CALCULATED: i32 = -1;

/// Upstream `scan_parent_range`: a parent line from `from..from+nr_lines` similar to target
/// line `t_idx`, at least 10 shared byte pairs.
pub fn scan_parent_range(
    parent: &[Fingerprint],
    target: &[Fingerprint],
    t_idx: usize,
    from: usize,
    nr_lines: usize,
) -> Option<usize> {
    let mut best_sim = 10;
    let mut best_idx: Option<usize> = None;
    for p_idx in from..from + nr_lines {
        let sim = similarity(&target[t_idx], &parent[p_idx]);
        if sim < best_sim {
            continue;
        }
        if sim == best_sim
            && let Some(current) = best_idx
            && (current as i64 - t_idx as i64).unsigned_abs()
                < (p_idx as i64 - t_idx as i64).unsigned_abs()
        {
            continue;
        }
        best_sim = sim;
        best_idx = Some(p_idx);
    }
    best_idx
}

struct MatchState<'a> {
    fingerprints_a: &'a mut [Fingerprint],
    fingerprints_b: &'a [Fingerprint],
    /// One row per target line of the original range, indexed from its start.
    similarities: Vec<i64>,
    certainties: Vec<i32>,
    second_best: Vec<i64>,
    result: Vec<i64>,
    max_search_distance_a: i64,
    max_search_distance_b: i64,
    map: LineNumberMapping,
    initial_start_b: i64,
}

impl MatchState<'_> {
    fn similarity_at(&mut self, line_a: i64, row: i64, closest_line_a: i64) -> &mut i64 {
        let width = self.max_search_distance_a * 2 + 1;
        let at = (line_a - closest_line_a) + self.max_search_distance_a + row * width;
        &mut self.similarities[at as usize]
    }

    fn find_best_line_matches(
        &mut self,
        start_a: i64,
        length_a: i64,
        start_b: i64,
        local_line_b: i64,
    ) {
        let abs_b = start_b + local_line_b;
        let row = abs_b - self.initial_start_b;
        if self.certainties[row as usize] != CERTAINTY_NOT_CALCULATED {
            return;
        }
        let mapped_a = self.map.map(abs_b);
        let closest_local_line_a = mapped_a - start_a;
        let search_start = (closest_local_line_a - self.max_search_distance_a).max(0);
        let search_end = (closest_local_line_a + self.max_search_distance_a + 1).min(length_a);

        let mut best_similarity = 0i64;
        let mut second_best_similarity = 0i64;
        let mut best_index = 0i64;
        let mut second_best_index = 0i64;

        for i in search_start..search_end {
            let line_a = start_a + i;
            let cached = *self.similarity_at(line_a, row, mapped_a);
            let value = if cached == -1 {
                let raw = similarity(
                    &self.fingerprints_b[abs_b as usize],
                    &self.fingerprints_a[line_a as usize],
                ) as i64;
                let value = raw * (1000 - (i - closest_local_line_a).abs());
                *self.similarity_at(line_a, row, mapped_a) = value;
                value
            } else {
                cached
            };
            if value > best_similarity {
                second_best_similarity = best_similarity;
                second_best_index = best_index;
                best_similarity = value;
                best_index = i;
            } else if value > second_best_similarity {
                second_best_similarity = value;
                second_best_index = i;
            }
        }

        if best_similarity == 0 {
            self.certainties[row as usize] = CERTAIN_NOTHING_MATCHES;
            self.result[row as usize] = -1;
        } else {
            self.certainties[row as usize] = (best_similarity * 2 - second_best_similarity) as i32;
            self.result[row as usize] = start_a + best_index;
            self.second_best[row as usize] = start_a + second_best_index;
        }
    }

    fn recurse(&mut self, start_a: i64, start_b: i64, length_a: i64, length_b: i64) {
        if length_b <= 0 {
            return;
        }
        let base_row = start_b - self.initial_start_b;
        let mut most_certain_local_line_b = -1i64;
        let mut most_certain_certainty = -1i32;
        for i in 0..length_b {
            self.find_best_line_matches(start_a, length_a, start_b, i);
            let certainty = self.certainties[(base_row + i) as usize];
            if certainty > most_certain_certainty {
                most_certain_certainty = certainty;
                most_certain_local_line_b = i;
            }
        }
        if most_certain_local_line_b == -1 {
            return;
        }
        let most_certain_row = base_row + most_certain_local_line_b;
        let most_certain_line_a = self.result[most_certain_row as usize];
        subtract(
            &mut self.fingerprints_a[(most_certain_line_a - start_a) as usize + start_a as usize],
            &self.fingerprints_b[(start_b + most_certain_local_line_b) as usize],
        );

        let invalidate_min = (most_certain_local_line_b - self.max_search_distance_b).max(0);
        let invalidate_max =
            (most_certain_local_line_b + self.max_search_distance_b + 1).min(length_b);

        for i in invalidate_min..invalidate_max {
            let abs_b = start_b + i;
            let mapped_a = self.map.map(abs_b);
            if (most_certain_line_a - mapped_a).abs() > self.max_search_distance_a {
                continue;
            }
            *self.similarity_at(most_certain_line_a, abs_b - self.initial_start_b, mapped_a) = -1;
        }

        let mut i = most_certain_local_line_b - 1;
        while i >= invalidate_min {
            let row = (base_row + i) as usize;
            if self.certainties[row] >= 0
                && (self.result[row] >= most_certain_line_a
                    || self.second_best[row] >= most_certain_line_a)
            {
                self.certainties[row] = CERTAINTY_NOT_CALCULATED;
            }
            i -= 1;
        }
        for i in (most_certain_local_line_b + 1)..invalidate_max {
            let row = (base_row + i) as usize;
            if self.certainties[row] >= 0
                && (self.result[row] <= most_certain_line_a
                    || self.second_best[row] <= most_certain_line_a)
            {
                self.certainties[row] = CERTAINTY_NOT_CALCULATED;
            }
        }

        if most_certain_local_line_b > 0 {
            self.recurse(
                start_a,
                start_b,
                most_certain_line_a + 1 - start_a,
                most_certain_local_line_b,
            );
        }
        if most_certain_local_line_b + 1 < length_b {
            let second_start_a = most_certain_line_a;
            let offset_b = most_certain_local_line_b + 1;
            let second_start_b = start_b + offset_b;
            let second_length_a = length_a + start_a - second_start_a;
            let second_length_b = length_b + start_b - second_start_b;
            self.recurse(second_start_a, second_start_b, second_length_a, second_length_b);
        }
    }
}

/// Upstream `fuzzy_find_matching_lines`: for target lines `tlno..same`, the best parent line
/// at or after `parent_slno` within `parent_len` lines, or `None`.
pub fn fuzzy_find_matching_lines(
    parent: &mut [Fingerprint],
    target: &[Fingerprint],
    parent_slno: usize,
    parent_len: usize,
    tlno: usize,
    same: usize,
) -> Option<Vec<i64>> {
    let start_a = parent_slno as i64;
    let length_a = parent_len as i64;
    let start_b = tlno as i64;
    let length_b = (same - tlno) as i64;
    if length_a <= 0 || length_b <= 0 {
        return None;
    }
    let mut max_search_distance_a = 10i64;
    if max_search_distance_a >= length_a {
        max_search_distance_a = length_a - 1;
    }
    let max_search_distance_b = ((2 * max_search_distance_a + 1) * length_b - 1) / length_a;
    let similarity_count = (length_b * (max_search_distance_a * 2 + 1)) as usize;
    let mut state = MatchState {
        fingerprints_a: parent,
        fingerprints_b: target,
        similarities: vec![-1; similarity_count],
        certainties: vec![CERTAINTY_NOT_CALCULATED; length_b as usize],
        second_best: vec![-1; length_b as usize],
        result: vec![-1; length_b as usize],
        max_search_distance_a,
        max_search_distance_b,
        map: LineNumberMapping {
            destination_start: start_a,
            destination_length: length_a,
            source_start: start_b,
            source_length: length_b,
        },
        initial_start_b: start_b,
    };
    state.recurse(start_a, start_b, length_a, length_b);
    Some(state.result)
}
