//! Marking index entries outside the sparse-checkout cone.
//!
//! Ported from upstream `unpack-trees.c` (`mark_new_skip_worktree`, `clear_ce_flags`,
//! `clear_ce_flags_1`) and `dir.c` (`path_matches_pattern_list`).

use super::{Pending, Source};
use crate::sparse::{Match, PatternList};

pub(super) trait SparseEntry {
    fn sparse_path(&self) -> &[u8];
    fn sparse_selected(&self) -> bool;
    fn sparse_clear(&mut self);
    fn sparse_is_dir(&self) -> bool;
    fn sparse_basename(&self, name: &[u8]) -> Vec<u8>;
}

impl SparseEntry for Source {
    fn sparse_path(&self) -> &[u8] {
        &self.entry.path
    }
    fn sparse_selected(&self) -> bool {
        true
    }
    fn sparse_clear(&mut self) {
        self.new_skip_worktree = false;
    }
    fn sparse_is_dir(&self) -> bool {
        self.entry.mode.is_directory()
    }
    fn sparse_basename(&self, name: &[u8]) -> Vec<u8> {
        name.to_vec()
    }
}

impl SparseEntry for Pending {
    fn sparse_path(&self) -> &[u8] {
        &self.entry.path
    }
    fn sparse_selected(&self) -> bool {
        self.added
    }
    fn sparse_clear(&mut self) {
        self.new_skip_worktree = false;
        self.entry.skip_worktree = false;
    }
    fn sparse_is_dir(&self) -> bool {
        self.entry.mode.is_directory()
    }
    fn sparse_basename(&self, name: &[u8]) -> Vec<u8> {
        name.to_vec()
    }
}

/// Upstream `clear_ce_flags_1`. Returns the number of entries handled.
fn clear_ce_flags_1<T: SparseEntry>(
    items: &mut [T],
    prefix: &[u8],
    patterns: &PatternList,
    default_match: Match,
) -> usize {
    let mut at = 0usize;
    while at < items.len() {
        if !items[at].sparse_selected() {
            at += 1;
            continue;
        }
        let path = items[at].sparse_path();
        if !prefix.is_empty() && !path.starts_with(prefix) {
            break;
        }
        let name = &path[prefix.len()..];
        if let Some(slash) = name.iter().position(|&byte| byte == b'/') {
            let dir = name[..slash].to_vec();
            let mut dir_path = prefix.to_vec();
            dir_path.extend_from_slice(&dir);
            let mut dir_prefix = dir_path.clone();
            dir_prefix.push(b'/');
            let mut end = at;
            while end < items.len() {
                let next = items[end].sparse_path();
                if !next.starts_with(&dir_prefix) {
                    break;
                }
                end += 1;
            }
            let orig = patterns.matches(&dir_path, true, &dir);
            let inherited = if orig == Match::Undecided { default_match } else { orig };
            clear_ce_flags_1(&mut items[at..end], &dir_prefix, patterns, inherited);
            at = end.max(at + 1);
            continue;
        }
        let is_dir = items[at].sparse_is_dir();
        let basename = items[at].sparse_basename(name);
        let matched = patterns.matches(path, is_dir, &basename);
        let decided = if matched == Match::Undecided { default_match } else { matched };
        if decided.is_matched() {
            items[at].sparse_clear();
        }
        at += 1;
    }
    at
}

pub(super) fn clear_flags<T: SparseEntry>(items: &mut [T], patterns: &PatternList) {
    clear_ce_flags_1(items, b"", patterns, Match::NotMatched);
}

/// Upstream `mark_new_skip_worktree` for loop 1 on the source index.
pub(super) fn mark_source(sources: &mut [Source]) {
    for source in sources {
        source.new_skip_worktree = source.entry.stage == crate::index::Stage::Merged && !source.conflicted;
    }
}

pub(super) fn mark_source_clear(sources: &mut [Source], patterns: &PatternList) {
    clear_flags(sources, patterns);
}

pub(super) fn mark_result(result: &mut [Pending], patterns: &PatternList) {
    for pending in result.iter_mut() {
        if !pending.added {
            continue;
        }
        if pending.entry.stage == crate::index::Stage::Merged {
            pending.entry.skip_worktree = true;
            pending.new_skip_worktree = true;
        } else {
            pending.entry.skip_worktree = false;
            pending.new_skip_worktree = false;
        }
    }
    clear_flags(result, patterns);
}
