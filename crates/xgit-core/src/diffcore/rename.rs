//! Rename and copy detection, ported from upstream `diffcore-rename.c`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

use crate::diff::patch::{side_bytes, side_size};
use crate::diff::{
    FilePair, FileSpec, Options, DEFAULT_RENAME_SCORE, MAX_SCORE,
};
use crate::merge_dir_rename::{
    update_dir_rename_counts, DirRenameMap, NOT_RELEVANT, RELEVANT_FOR_ANCESTOR,
    RELEVANT_FOR_SELF,
};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::Result;

use super::delta::count_changes;
use super::{
    add_missing_object, missing_for_prefetch, RenameContext, RELEVANT_LOCATION,
    RELEVANT_NO_MORE,
};

const S_IFMT: u16 = 0o170_000;
const S_IFREG: u16 = 0o100_000;

/// Upstream `UNKNOWN_DIR`: a placeholder for a source directory whose rename target is not
/// yet known, used with the majority rule.
const UNKNOWN_DIR: &[u8] = b"/";

fn dirname(path: &[u8]) -> Vec<u8> {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(at) => path[..at].to_vec(),
        None => Vec::new(),
    }
}

/// Upstream `struct dir_rename_info`: the lookup tables `find_basename_matches` uses to
/// guess a destination for a non-unique basename, and the counters directory renames use.
struct DirInfo {
    setup: bool,
    idx_map: BTreeMap<Vec<u8>, usize>,
    dir_rename_guess: BTreeMap<Vec<u8>, Vec<u8>>,
    relevant_sources: Option<BTreeMap<Vec<u8>, u8>>,
    dirs_removed: Option<BTreeMap<Vec<u8>, u8>>,
    dir_rename_count: DirRenameMap,
}

impl DirInfo {
    fn none() -> Self {
        Self {
            setup: false,
            idx_map: BTreeMap::new(),
            dir_rename_guess: BTreeMap::new(),
            relevant_sources: None,
            dirs_removed: None,
            dir_rename_count: BTreeMap::new(),
        }
    }

    fn from_context(context: &mut RenameContext<'_>) -> Self {
        Self {
            setup: true,
            idx_map: BTreeMap::new(),
            dir_rename_guess: BTreeMap::new(),
            relevant_sources: Some(std::mem::take(context.relevant_sources)),
            dirs_removed: Some(std::mem::take(context.dirs_removed)),
            dir_rename_count: std::mem::take(context.dir_rename_count),
        }
    }

    fn update_counts(&mut self, oldname: &[u8], newname: &[u8]) {
        if !self.setup {
            return;
        }
        let Some(dirs_removed) = &self.dirs_removed else { return };
        update_dir_rename_counts(dirs_removed, oldname, newname, &mut self.dir_rename_count);
    }

    /// Upstream `initialize_dir_rename_info`: maps every still-unpaired destination path to
    /// its index, counts the directory pairs of the exact renames found so far, and chooses
    /// each source directory's most frequent destination.
    fn initialize(&mut self, state: &State, pairs: &[FilePair]) {
        if !self.setup {
            return;
        }
        for (index, dst) in state.dsts.iter().enumerate() {
            let pair = &pairs[dst.pair];
            if !dst.is_rename {
                self.idx_map.insert(pair.two.path.clone(), index);
            } else {
                let (old, new) = (pair.one.path.clone(), pair.two.path.clone());
                self.update_counts(&old, &new);
            }
        }
        for (source_dir, targets) in &self.dir_rename_count {
            let mut highest = 0;
            let mut best: Option<Vec<u8>> = None;
            for (target_dir, count) in targets {
                if *count > highest {
                    highest = *count;
                    best = Some(target_dir.clone());
                }
            }
            if let Some(best) = best {
                self.dir_rename_guess.insert(source_dir.clone(), best);
            }
        }
    }

    /// Upstream `idx_possible_rename`: the destination a removed source directory's rename
    /// guess puts `filename` at, when that path is still an unpaired destination.
    fn idx_possible_rename(&self, filename: &[u8]) -> Option<usize> {
        if !self.setup {
            return None;
        }
        let old_dir = dirname(filename);
        let new_dir = self.dir_rename_guess.get(&old_dir)?;
        let mut new_path = new_dir.clone();
        new_path.push(b'/');
        new_path.extend_from_slice(basename(filename));
        self.idx_map.get(&new_path).copied()
    }

    /// Upstream `cleanup_dir_rename_info` keeping the counts: drops every source directory
    /// that is not relevantly removed and the unknown destination placeholder.
    fn cleanup(&mut self) {
        if !self.setup {
            return;
        }
        let Some(dirs_removed) = &self.dirs_removed else { return };
        let mut to_remove = Vec::new();
        for (source_dir, targets) in self.dir_rename_count.iter_mut() {
            let relevance = dirs_removed.get(source_dir).copied().unwrap_or(NOT_RELEVANT);
            if relevance == NOT_RELEVANT {
                to_remove.push(source_dir.clone());
            } else {
                targets.remove(UNKNOWN_DIR);
            }
        }
        for source_dir in to_remove {
            self.dir_rename_count.remove(&source_dir);
        }
    }
}

fn increment_count(counts: &mut DirRenameMap, old_dir: &[u8], new_dir: &[u8]) {
    counts
        .entry(old_dir.to_vec())
        .or_default()
        .entry(new_dir.to_vec())
        .and_modify(|count| *count += 1)
        .or_insert(1);
}

/// Upstream `dir_rename_already_determinable`: whether one destination already has a
/// majority that no remaining potential rename could overturn.
fn dir_rename_already_determinable(counts: &BTreeMap<Vec<u8>, i32>) -> bool {
    let mut first = 0i32;
    let mut second = 0i32;
    let mut unknown = 0i32;
    for (destination_dir, count) in counts {
        let count = *count;
        if destination_dir.as_slice() == UNKNOWN_DIR {
            unknown = count;
        } else if count >= first {
            second = first;
            first = count;
        } else if count >= second {
            second = count;
        }
    }
    first > second + unknown
}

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
    break_idx: HashMap<Vec<u8>, usize>,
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
        let source_one = pairs[src_pair_idx].one.clone();
        source_one.rename_used.set(source_one.rename_used.get() + 1);
        let dst_score = if source_one.path == pairs[dst_pair_idx].two.path {
            self.srcs[src_index].score
        } else {
            score
        };
        let dst_pair = &mut pairs[dst_pair_idx];
        dst_pair.one = source_one;
        dst_pair.renamed_pair = true;
        dst_pair.score = dst_score;
        self.dsts[dst_index].is_rename = true;
    }

    /// Upstream `remove_unneeded_paths_from_src`: drops sources already used by a rename,
    /// and, when `interesting` is given, sources whose path is not relevant.
    fn remove_unneeded_paths_from_src(
        &mut self,
        detecting_copies: bool,
        break_present: bool,
        interesting: Option<&BTreeMap<Vec<u8>, u8>>,
        pairs: &[FilePair],
    ) {
        if break_present {
            return;
        }
        if detecting_copies && interesting.is_none() {
            return;
        }
        let mut new_srcs = Vec::new();
        for src in std::mem::take(&mut self.srcs) {
            let one = &pairs[src.pair].one;
            if !detecting_copies && one.rename_used.get() != 0 {
                continue;
            }
            if let Some(relevant) = interesting {
                if !relevant.contains_key(&one.path) {
                    continue;
                }
            }
            new_srcs.push(src);
        }
        self.srcs = new_srcs;
    }
}

impl DirInfo {
    /// Upstream `handle_early_known_dir_renames`: marks source directories whose majority is
    /// already certain, and drops location-only sources no longer needed for any of them.
    fn handle_early_known_dir_renames(&mut self, state: &mut State, pairs: &[FilePair]) {
        if !self.setup || self.dirs_removed.is_none() || self.relevant_sources.is_none() {
            return;
        }
        for src in &state.srcs {
            let path = &pairs[src.pair].one.path;
            let mut old_dir = dirname(path);
            while !old_dir.is_empty()
                && self.dirs_removed.as_ref().and_then(|map| map.get(&old_dir)).copied().unwrap_or(NOT_RELEVANT)
                    != NOT_RELEVANT
            {
                increment_count(&mut self.dir_rename_count, &old_dir, UNKNOWN_DIR);
                old_dir = dirname(&old_dir);
            }
        }
        let Some(dirs_removed) = self.dirs_removed.as_mut() else { return };
        for (source_dir, targets) in &self.dir_rename_count {
            if dirs_removed.get(source_dir) == Some(&RELEVANT_FOR_SELF)
                && dir_rename_already_determinable(targets)
            {
                dirs_removed.insert(source_dir.clone(), RELEVANT_FOR_ANCESTOR);
            }
        }
        let Some(relevant) = self.relevant_sources.as_mut() else { return };
        let Some(dirs_removed) = self.dirs_removed.as_ref() else { return };
        let mut kept = Vec::new();
        for src in std::mem::take(&mut state.srcs) {
            let path = pairs[src.pair].one.path.clone();
            let value = relevant.get(&path).copied().unwrap_or(255);
            if value == RELEVANT_LOCATION {
                let mut removable = true;
                let mut dir = dirname(&path);
                loop {
                    let res = dirs_removed.get(&dir).copied().unwrap_or(NOT_RELEVANT);
                    if res == NOT_RELEVANT {
                        break;
                    }
                    if res == RELEVANT_FOR_SELF {
                        removable = false;
                        break;
                    }
                    let next = dirname(&dir);
                    if next == dir {
                        break;
                    }
                    dir = next;
                }
                if removable {
                    relevant.insert(path, RELEVANT_NO_MORE);
                    continue;
                }
            }
            kept.push(src);
        }
        state.srcs = kept;
    }
}

fn estimate_similarity(
    options: &Options,
    odb: &Odb,
    one: &FileSpec,
    two: &FileSpec,
    minimum_score: i32,
) -> Result<i32> {
    if !is_regular(one.mode) || !is_regular(two.mode) {
        return Ok(0);
    }
    let Ok(data1) = side_bytes(options, odb, one) else { return Ok(0) };
    let Ok(data2) = side_bytes(options, odb, two) else { return Ok(0) };
    let len1 = side_size(options, odb, one)?;
    let len2 = side_size(options, odb, two)?;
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

pub(crate) fn diff_unmodified_pair(pair: &FilePair) -> bool {
    if pair.is_unmerged {
        return false;
    }
    if pair.one.is_valid() != pair.two.is_valid()
        || pair.one.mode != pair.two.mode
        || pair.one.path != pair.two.path
    {
        return false;
    }
    if pair.one_dirty_submodule != 0 || pair.two_dirty_submodule != 0 {
        return false;
    }
    if pair.one.oid_valid && pair.two.oid_valid && pair.one.oid == pair.two.oid {
        return true;
    }
    !pair.one.oid_valid && !pair.two.oid_valid
}

/// Fetches the blobs of the basename-matched pairs in one request. Upstream
/// `basename_prefetch`.
fn prefetch_basename(
    odb: &Odb,
    pairs: &[FilePair],
    state: &State,
    candidates: &[(usize, usize)],
) -> Result<()> {
    let mut to_fetch = Vec::new();
    for &(src_choice, dst_index) in candidates {
        let one = &pairs[state.srcs[src_choice].pair].one;
        let two = &pairs[state.dsts[dst_index].pair].two;
        add_missing_object(odb, &mut to_fetch, two);
        add_missing_object(odb, &mut to_fetch, one);
    }
    if !to_fetch.is_empty() {
        odb.fetch_promised(&to_fetch)?;
    }
    Ok(())
}

/// Fetches the blobs of the remaining rename sources and destinations in one request.
/// Upstream `inexact_prefetch`.
fn prefetch_inexact(
    odb: &Odb,
    pairs: &[FilePair],
    state: &State,
    skip_unmodified: bool,
) -> Result<()> {
    let mut to_fetch = Vec::new();
    for dst in &state.dsts {
        if dst.is_rename {
            continue;
        }
        add_missing_object(odb, &mut to_fetch, &pairs[dst.pair].two);
    }
    for src in &state.srcs {
        if skip_unmodified && diff_unmodified_pair(&pairs[src.pair]) {
            continue;
        }
        add_missing_object(odb, &mut to_fetch, &pairs[src.pair].one);
    }
    if !to_fetch.is_empty() {
        odb.fetch_promised(&to_fetch)?;
    }
    Ok(())
}

pub fn detect_with(
    options: &mut Options,
    pairs: &mut Vec<FilePair>,
    odb: &Odb,
    context: Option<&mut RenameContext<'_>>,
) -> Result<()> {
    let mut context = context;
    let mut info = match context.as_mut() {
        Some(ctx) => DirInfo::from_context(ctx),
        None => DirInfo::none(),
    };
    let result = detect_inner(options, pairs, odb, &mut info);
    info.cleanup();
    if let Some(ctx) = context.as_mut() {
        if let Some(relevant) = info.relevant_sources.take() {
            *ctx.relevant_sources = relevant;
        }
        if let Some(dirs_removed) = info.dirs_removed.take() {
            *ctx.dirs_removed = dirs_removed;
        }
        *ctx.dir_rename_count = std::mem::take(&mut info.dir_rename_count);
    }
    result
}

fn detect_inner(
    options: &mut Options,
    pairs: &mut Vec<FilePair>,
    odb: &Odb,
    info: &mut DirInfo,
) -> Result<()> {
    let want_copies = options.detect_rename == 2;
    let mut minimum_score = options.rename_score;
    if minimum_score == 0 {
        minimum_score = DEFAULT_RENAME_SCORE;
    }
    let empty_oid = crate::object::hash_object(odb.hash(), crate::object::ObjectKind::Blob, b"")?;
    let mut state = State { srcs: Vec::new(), dsts: Vec::new(), break_idx: HashMap::new() };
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
            if pair.broken_pair {
                if pair.score == 0 {
                    pair.one.rename_used.set(pair.one.rename_used.get() + 1);
                }
                state.break_idx.insert(pair.one.path.clone(), state.dsts.len());
            }
            state.srcs.push(Src { pair: index, score: pair.score });
        } else if want_copies {
            pair.one.rename_used.set(pair.one.rename_used.get() + 1);
            state.srcs.push(Src { pair: index, score: pair.score });
        }
    }
    if state.dsts.is_empty() || state.srcs.is_empty() {
        return Ok(());
    }
    let mut hashes: Vec<(usize, bool, Oid)> = Vec::new();
    for src in &state.srcs {
        let spec = &pairs[src.pair].one;
        if !spec.oid_valid {
            if let Ok(data) = side_bytes(options, odb, spec)
                && let Ok(oid) = crate::object::hash_object(
                    odb.hash(),
                    crate::object::ObjectKind::Blob,
                    &data,
                )
            {
                hashes.push((src.pair, true, oid));
            }
        }
    }
    for dst in &state.dsts {
        let spec = &pairs[dst.pair].two;
        if !spec.oid_valid {
            if let Ok(data) = side_bytes(options, odb, spec)
                && let Ok(oid) = crate::object::hash_object(
                    odb.hash(),
                    crate::object::ObjectKind::Blob,
                    &data,
                )
            {
                hashes.push((dst.pair, false, oid));
            }
        }
    }
    for (index, source, oid) in hashes {
        if source {
            pairs[index].one.oid = oid;
        } else {
            pairs[index].two.oid = oid;
        }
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
            if (!is_regular(source.mode) || !is_regular(target.mode))
                && source.mode != target.mode
            {
                continue;
            }
            let used = pairs[source_pair].one.rename_used.get();
            if used != 0 && !want_copies {
                continue;
            }
            let mut score = i32::from(used == 0);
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
        state.remove_unneeded_paths_from_src(
            want_copies,
            has_break,
            info.relevant_sources.as_ref(),
            pairs,
        );
    } else {
        let min_basename_score = minimum_score + (MAX_SCORE - minimum_score) / 2;
        state.remove_unneeded_paths_from_src(false, has_break, None, pairs);
        info.initialize(&state, pairs);
        let mut source_names: HashMap<Vec<u8>, i32> = HashMap::new();
        for (index, src) in state.srcs.iter().enumerate() {
            let base = basename(&pairs[src.pair].one.path).to_vec();
            source_names
                .entry(base)
                .and_modify(|slot| *slot = -1)
                .or_insert(index as i32);
        }
        let mut dest_names: HashMap<Vec<u8>, i32> = HashMap::new();
        for (index, dst) in state.dsts.iter().enumerate() {
            if dst.is_rename {
                continue;
            }
            let base = basename(&pairs[dst.pair].two.path).to_vec();
            dest_names
                .entry(base)
                .and_modify(|slot| *slot = -1)
                .or_insert(index as i32);
        }
        let mut basename_candidates: Vec<(usize, usize)> = Vec::new();
        for index in 0..state.srcs.len() {
            let filename = pairs[state.srcs[index].pair].one.path.clone();
            if let Some(relevant) = &info.relevant_sources {
                if !relevant.contains_key(&filename) {
                    continue;
                }
            }
            let base = basename(&filename).to_vec();
            let src_index = *source_names.get(&base).unwrap_or(&-1);
            let Some(&dest_value) = dest_names.get(&base) else { continue };
            let (src_choice, dst_choice) = if src_index == -1 || dest_value == -1 {
                let guessed = info.idx_possible_rename(&filename).map_or(-1, |value| value as i32);
                (index, guessed)
            } else {
                (src_index as usize, dest_value)
            };
            if dst_choice < 0 {
                continue;
            }
            let dst_index = dst_choice as usize;
            if state.dsts[dst_index].is_rename {
                continue;
            }
            basename_candidates.push((src_choice, dst_index));
        }
        if odb.has_promisor_remote()
            && basename_candidates.iter().any(|&(src_choice, dst_index)| {
                let one = &pairs[state.srcs[src_choice].pair].one;
                let two = &pairs[state.dsts[dst_index].pair].two;
                is_regular(one.mode)
                    && is_regular(two.mode)
                    && (missing_for_prefetch(odb, one) || missing_for_prefetch(odb, two))
            })
        {
            prefetch_basename(odb, pairs, &state, &basename_candidates)?;
        }
        for (src_choice, dst_index) in basename_candidates {
            if state.dsts[dst_index].is_rename {
                continue;
            }
            let one = pairs[state.srcs[src_choice].pair].one.clone();
            let two = pairs[state.dsts[dst_index].pair].two.clone();
            let score = estimate_similarity(options, odb, &one, &two, min_basename_score)?;
            if score < min_basename_score {
                continue;
            }
            let one_path = one.path.clone();
            let two_path = two.path.clone();
            state.record(dst_index, src_choice, score, pairs);
            rename_count += 1;
            info.update_counts(&one_path, &two_path);
        }
        state.remove_unneeded_paths_from_src(false, has_break, info.relevant_sources.as_ref(), pairs);
        info.handle_early_known_dir_renames(&mut state, pairs);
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

    if odb.has_promisor_remote() {
        let mut has_regular_src = false;
        let mut missing_src = false;
        for src in &state.srcs {
            if skip_unmodified && diff_unmodified_pair(&pairs[src.pair]) {
                continue;
            }
            let one = &pairs[src.pair].one;
            if is_regular(one.mode) {
                has_regular_src = true;
                if missing_for_prefetch(odb, one) {
                    missing_src = true;
                    break;
                }
            }
        }
        let mut has_regular_dst = false;
        let mut missing_dst = false;
        for dst in &state.dsts {
            if dst.is_rename {
                continue;
            }
            let two = &pairs[dst.pair].two;
            if is_regular(two.mode) {
                has_regular_dst = true;
                if missing_for_prefetch(odb, two) {
                    missing_dst = true;
                    break;
                }
            }
        }
        if has_regular_src && has_regular_dst && (missing_src || missing_dst) {
            prefetch_inexact(odb, pairs, &state, skip_unmodified)?;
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
        for (src_index, src) in state.srcs.iter().enumerate() {
            let source_pair = src.pair;
            if skip_unmodified && diff_unmodified_pair(&pairs[source_pair]) {
                continue;
            }
            let one = pairs[source_pair].one.clone();
            let score = estimate_similarity(options, odb, &one, &two, minimum_score)?;
            let name_score = i32::from(basename_same(&one.path, &two.path));
            record_if_better(
                &mut m,
                Score { src: src_index, dst: dst_index as i32, score, name_score },
            );
        }
        mx.extend(m);
    }
    mx.sort_by(score_compare);
    let passes: &[bool] = if want_copies { &[false, true] } else { &[false] };
    for &copies in passes {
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
            if !copies && pairs[source_pair].one.rename_used.get() != 0 {
                continue;
            }
            let one_path = pairs[source_pair].one.path.clone();
            let two_path = pairs[state.dsts[dst_index].pair].two.path.clone();
            state.record(dst_index, src_index, entry.score, pairs);
            info.update_counts(&one_path, &two_path);
        }
    }
    write_back(options, pairs, &mut state)
}

fn write_back(options: &mut Options, pairs: &mut Vec<FilePair>, state: &mut State) -> Result<()> {
    let _ = options;
    let mut outq: Vec<FilePair> = Vec::new();
    for pair in pairs.iter() {
        let keep;
        if pair.is_unmerged || !pair.one.is_valid() {
            keep = true;
        } else if !pair.two.is_valid() {
            if pair.broken_pair {
                let dst = state.break_idx.get(&pair.one.path).map(|&index| &state.dsts[index]);
                keep = !dst.is_some_and(|dst| dst.is_rename);
            } else {
                keep = pair.one.rename_used.get() == 0;
            }
        } else {
            keep = !diff_unmodified_pair(pair);
        }
        if keep {
            outq.push(pair.clone());
        }
    }
    *pairs = outq;
    Ok(())
}
