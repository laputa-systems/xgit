//! Rename and copy detection, ported from upstream `diffcore-rename.c`.

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::diff::patch::side_bytes;
use crate::diff::{
    FilePair, FileSpec, Options, DEFAULT_RENAME_SCORE, MAX_SCORE,
};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::Result;

use super::delta::count_changes;

const S_IFMT: u16 = 0o170_000;
const S_IFREG: u16 = 0o100_000;

pub fn is_regular(mode: u16) -> bool {
    mode & S_IFMT == S_IFREG
}

fn basename(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(pos) => &path[pos + 1..],
        None => path,
    }
}

fn basename_same(a: &[u8], b: &[u8]) -> bool {
    let mut si = a.len();
    let mut di = b.len();
    while si > 0 && di > 0 {
        si -= 1;
        di -= 1;
        if a[si] != b[di] {
            return false;
        }
        if a[si] == b'/' {
            return true;
        }
    }
    (si == 0 || a[si - 1] == b'/') && (di == 0 || b[di - 1] == b'/')
}

struct Src {
    pair: usize,
    score: i32,
}

struct Dst {
    pair: usize,
    is_rename: bool,
}

struct Score {
    src: usize,
    dst: i32,
    score: i32,
    name_score: i32,
}

fn score_compare(a: &Score, b: &Score) -> Ordering {
    if a.dst < 0 {
        return if b.dst >= 0 { Ordering::Greater } else { Ordering::Equal };
    }
    if b.dst < 0 {
        return Ordering::Less;
    }
    if a.score == b.score {
        return b.name_score.cmp(&a.name_score);
    }
    b.score.cmp(&a.score)
}

fn record_if_better(m: &mut [Score; 4], candidate: Score) {
    let mut worst = 0usize;
    for i in 1..4 {
        if score_compare(&m[i], &m[worst]) == Ordering::Greater {
            worst = i;
        }
    }
    if score_compare(&m[worst], &candidate) == Ordering::Greater {
        m[worst] = candidate;
    }
}

struct State {
    srcs: Vec<Src>,
    dsts: Vec<Dst>,
    used: Vec<i32>,
    matches: Vec<Vec<usize>>,
    dst_source: HashMap<usize, usize>,
}

impl State {
    fn record(
        &mut self,
        dst_index: usize,
        src_index: usize,
        score: i32,
        pairs: &mut [FilePair],
    ) {
        if self.dsts[dst_index].is_rename {
            return;
        }
        let dst_pair_idx = self.dsts[dst_index].pair;
        let src_pair_idx = self.srcs[src_index].pair;
        self.used[src_pair_idx] += 1;
        let source_one = pairs[src_pair_idx].one.clone();
        {
            let dst_pair = &mut pairs[dst_pair_idx];
            dst_pair.one = source_one;
            dst_pair.renamed_pair = true;
            dst_pair.score = if dst_pair.one.path == dst_pair.two.path {
                self.srcs[src_index].score
            } else {
                score
            };
        }
        self.dsts[dst_index].is_rename = true;
        self.matches[src_pair_idx].push(dst_pair_idx);
        self.dst_source.insert(dst_pair_idx, src_pair_idx);
    }

    fn cull_sources(&mut self, copies: bool, keep_breaks: bool, pairs: &[FilePair]) {
        if copies || keep_breaks {
            return;
        }
        let mut new_srcs = Vec::new();
        for src in std::mem::take(&mut self.srcs) {
            let _ = pairs;
            if self.used[src.pair] > 0 {
                continue;
            }
            new_srcs.push(src);
        }
        self.srcs = new_srcs;
    }
}

fn estimate_similarity(
    odb: &Odb,
    one: &FileSpec,
    two: &FileSpec,
    minimum_score: i32,
) -> Result<i32> {
    if !is_regular(one.mode) || !is_regular(two.mode) {
        return Ok(0);
    }
    let Ok(data1) = side_bytes(odb, one) else { return Ok(0) };
    let Ok(data2) = side_bytes(odb, two) else { return Ok(0) };
    let len1 = data1.len() as u64;
    let len2 = data2.len() as u64;
    let max_size = len1.max(len2);
    let base_size = len1.min(len2);
    let delta_size = max_size - base_size;
    let minimum = minimum_score as u64;
    if max_size * (MAX_SCORE as u64 - minimum) < delta_size * MAX_SCORE as u64 {
        return Ok(0);
    }
    let (src_copied, _literal_added) = count_changes(&data1, &data2);
    let score = if len2 == 0 { 0 } else { (src_copied * MAX_SCORE as u64 / max_size) as i32 };
    Ok(score)
}

fn diff_unmodified_pair(pair: &FilePair) -> bool {
    if pair.is_unmerged {
        return false;
    }
    if pair.one.is_valid() != pair.two.is_valid()
        || pair.one.mode != pair.two.mode
        || pair.one.path != pair.two.path
    {
        return false;
    }
    if pair.one.oid_valid && pair.two.oid_valid && pair.one.oid == pair.two.oid {
        return true;
    }
    !pair.one.oid_valid && !pair.two.oid_valid
}

fn is_broken_delete(pair: &FilePair) -> bool {
    pair.broken_pair && pair.one.is_valid() && !pair.two.is_valid()
}

pub fn detect(options: &mut Options, pairs: &mut Vec<FilePair>, odb: &Odb) -> Result<()> {
    let want_copies = options.detect_rename == 2;
    let mut minimum_score = options.rename_score;
    if minimum_score == 0 {
        minimum_score = DEFAULT_RENAME_SCORE;
    }
    let empty_oid = crate::object::hash_object(odb.hash(), crate::object::ObjectKind::Blob, b"")?;
    let mut state = State {
        srcs: Vec::new(),
        dsts: Vec::new(),
        used: vec![0; pairs.len()],
        matches: vec![Vec::new(); pairs.len()],
        dst_source: HashMap::new(),
    };
    for (index, pair) in pairs.iter().enumerate() {
        if !pair.one.is_valid() {
            if !pair.two.is_valid() {
                continue;
            }
            if !options.rename_empty && pair.two.oid == empty_oid {
                continue;
            }
            state.dsts.push(Dst { pair: index, is_rename: false });
        } else if !options.rename_empty && pair.one.oid == empty_oid {
            continue;
        } else if !pair.is_unmerged && !pair.two.is_valid() {
            if pair.broken_pair && pair.score == 0 {
                state.used[index] += 1;
            }
            state.srcs.push(Src { pair: index, score: pair.score });
        } else if want_copies {
            state.used[index] += 1;
            state.srcs.push(Src { pair: index, score: pair.score });
        }
    }
    if state.dsts.is_empty() || state.srcs.is_empty() {
        return Ok(());
    }
    let has_break = pairs.iter().any(|pair| pair.broken_pair);

    let mut by_oid: HashMap<Oid, Vec<usize>> = HashMap::new();
    for (index, src) in state.srcs.iter().enumerate() {
        by_oid.entry(pairs[src.pair].one.oid).or_default().push(index);
    }
    let mut rename_count = 0usize;
    for dst_index in 0..state.dsts.len() {
        if state.dsts[dst_index].is_rename {
            continue;
        }
        let target_pair = state.dsts[dst_index].pair;
        let target = pairs[target_pair].two.clone();
        let Some(candidates) = by_oid.get(&target.oid) else { continue };
        let mut best: Option<usize> = None;
        let mut best_score = -1i32;
        let mut tries = 100usize;
        for &src_index in candidates {
            let source_pair = state.srcs[src_index].pair;
            let source = &pairs[source_pair].one;
            if !is_regular(source.mode) || !is_regular(target.mode) {
                if source.mode != target.mode {
                    continue;
                }
            }
            if state.used[source_pair] > 0 && !want_copies {
                continue;
            }
            let mut score = if state.used[source_pair] == 0 { 1 } else { 0 };
            if basename_same(&source.path, &target.path) {
                score += 1;
            }
            if score > best_score {
                best = Some(src_index);
                best_score = score;
                if score == 2 {
                    break;
                }
            }
            tries -= 1;
            if tries == 0 {
                break;
            }
        }
        if let Some(src_index) = best {
            state.record(dst_index, src_index, MAX_SCORE, pairs);
            rename_count += 1;
        }
    }
    if minimum_score == MAX_SCORE {
        return write_back(options, pairs, &mut state);
    }

    if want_copies || has_break {
        if !has_break {
            state.cull_sources(want_copies, has_break, pairs);
        }
    } else {
        let min_basename_score = minimum_score + (MAX_SCORE - minimum_score) / 2;
        state.cull_sources(false, has_break, pairs);
        let mut source_names: HashMap<Vec<u8>, i32> = HashMap::new();
        for (index, src) in state.srcs.iter().enumerate() {
            let base = basename(&pairs[src.pair].one.path).to_vec();
            if source_names.contains_key(&base) {
                source_names.insert(base, -1);
            } else {
                source_names.insert(base, index as i32);
            }
        }
        let mut dest_names: HashMap<Vec<u8>, i32> = HashMap::new();
        for (index, dst) in state.dsts.iter().enumerate() {
            if dst.is_rename {
                continue;
            }
            let base = basename(&pairs[dst.pair].two.path).to_vec();
            if dest_names.contains_key(&base) {
                dest_names.insert(base, -1);
            } else {
                dest_names.insert(base, index as i32);
            }
        }
        for index in 0..state.srcs.len() {
            let filename = pairs[state.srcs[index].pair].one.path.clone();
            let base = basename(&filename).to_vec();
            let src_index = *source_names.get(&base).unwrap_or(&-1);
            let Some(&dest_index_value) = dest_names.get(&base) else { continue };
            let mut src_choice = src_index;
            let mut dst_choice = dest_index_value;
            if src_choice == -1 || dst_choice == -1 {
                src_choice = index as i32;
                dst_choice = -1;
            }
            if dst_choice == -1 {
                continue;
            }
            let dst_index = dst_choice as usize;
            if state.dsts[dst_index].is_rename {
                continue;
            }
            let src_choice = src_choice as usize;
            let one = pairs[state.srcs[src_choice].pair].one.clone();
            let two = pairs[state.dsts[dst_index].pair].two.clone();
            let score = estimate_similarity(odb, &one, &two, min_basename_score)?;
            if score < min_basename_score {
                continue;
            }
            state.record(dst_index, src_choice, score, pairs);
            rename_count += 1;
        }
        state.cull_sources(false, has_break, pairs);
    }

    let num_destinations = state.dsts.len() - rename_count;
    let num_sources = state.srcs.len();
    if num_destinations == 0 || num_sources == 0 {
        return write_back(options, pairs, &mut state);
    }
    let rename_limit = options.rename_limit;
    let mut skip_unmodified = false;
    if rename_limit > 0 {
        let limit = rename_limit as i128;
        if num_destinations as i128 * num_sources as i128 > limit * limit {
            options.needed_rename_limit = num_sources.max(num_destinations);
            if !options.find_copies_harder {
                return write_back(options, pairs, &mut state);
            }
            let limited_sources = state
                .srcs
                .iter()
                .filter(|src| !diff_unmodified_pair(&pairs[src.pair]))
                .count();
            if num_destinations as i128 * limited_sources as i128 <= limit * limit {
                options.degraded_cc_to_c = true;
                skip_unmodified = true;
            } else {
                return write_back(options, pairs, &mut state);
            }
        }
    }

    let mut mx: Vec<Score> = Vec::new();
    for dst_index in 0..state.dsts.len() {
        if state.dsts[dst_index].is_rename {
            continue;
        }
        let two = pairs[state.dsts[dst_index].pair].two.clone();
        let mut m = [
            Score { src: 0, dst: -1, score: 0, name_score: 0 },
            Score { src: 0, dst: -1, score: 0, name_score: 0 },
            Score { src: 0, dst: -1, score: 0, name_score: 0 },
            Score { src: 0, dst: -1, score: 0, name_score: 0 },
        ];
        for src_index in 0..state.srcs.len() {
            let source_pair = state.srcs[src_index].pair;
            if skip_unmodified && diff_unmodified_pair(&pairs[source_pair]) {
                continue;
            }
            let one = pairs[source_pair].one.clone();
            let score = estimate_similarity(odb, &one, &two, minimum_score)?;
            let name_score = i32::from(basename_same(&one.path, &two.path));
            record_if_better(
                &mut m,
                Score { src: src_index, dst: dst_index as i32, score, name_score },
            );
        }
        mx.extend(m);
    }
    mx.sort_by(score_compare);
    for copies in [false, want_copies] {
        if copies && !want_copies {
            continue;
        }
        for entry in &mx {
            if entry.dst < 0 || entry.score < minimum_score {
                break;
            }
            let dst_index = entry.dst as usize;
            let src_index = entry.src;
            if state.dsts[dst_index].is_rename {
                continue;
            }
            let source_pair = state.srcs[src_index].pair;
            if !copies && state.used[source_pair] > 0 {
                continue;
            }
            if copies && !want_copies {
                continue;
            }
            state.record(dst_index, src_index, entry.score, pairs);
        }
    }
    write_back(options, pairs, &mut state)
}

fn write_back(options: &mut Options, pairs: &mut Vec<FilePair>, state: &mut State) -> Result<()> {
    let _ = options;
    let mut outq: Vec<FilePair> = Vec::new();
    let mut rank: HashMap<usize, i32> = HashMap::new();
    for index in 0..pairs.len() {
        let pair = &pairs[index];
        let keep;
        if pair.is_unmerged {
            keep = true;
        } else if !pair.one.is_valid() && pair.two.is_valid() {
            keep = true;
        } else if pair.one.is_valid() && !pair.two.is_valid() {
            if is_broken_delete(pair) {
                let counterpart = state.dsts.iter().find(|dst| {
                    let other = &pairs[dst.pair];
                    other.broken_pair
                        && !other.one.is_valid()
                        && other.two.is_valid()
                        && other.two.path == pair.one.path
                });
                keep = !counterpart.is_some_and(|dst| dst.is_rename);
            } else {
                keep = state.used[index] == 0;
            }
        } else if !diff_unmodified_pair(pair) {
            keep = true;
        } else {
            keep = false;
        }
        if !keep {
            continue;
        }
        let mut pair = pairs[index].clone();
        if let Some(&src_pair) = state.dst_source.get(&index) {
            let position = *rank.get(&src_pair).unwrap_or(&0);
            let total = state.used[src_pair];
            pair.one.rename_used = total - position;
            rank.insert(src_pair, position + 1);
        }
        outq.push(pair);
    }
    *pairs = outq;
    Ok(())
}
