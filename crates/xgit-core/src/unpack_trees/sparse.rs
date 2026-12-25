//! Sparse-checkout patterns and marking index entries outside the checkout area.
//!
//! Ported from upstream `dir.c` (`path_matches_pattern_list`, `match_basename`,
//! `match_pathname`) and `unpack-trees.c` (`mark_new_skip_worktree`, `clear_ce_flags`).

use std::fs;

use super::{Pending, Source};
use crate::repository::Repository;
use crate::wildmatch::{self, Flags};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Match {
    Undecided,
    NotMatched,
    Matched,
}

#[derive(Clone, Debug)]
struct Rule {
    pattern: Vec<u8>,
    negative: bool,
    must_be_dir: bool,
    nodir: bool,
    endswith: bool,
    nowildcard_len: usize,
}

#[derive(Clone, Debug)]
pub(super) struct Patterns {
    rules: Vec<Rule>,
    ignore_case: bool,
}

fn simple_length(text: &[u8]) -> usize {
    text.iter()
        .position(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\'))
        .unwrap_or(text.len())
}

pub(super) fn trim_trailing_spaces(bytes: &[u8]) -> &[u8] {
    let mut last_space = None;
    let mut at = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b' ' => {
                if last_space.is_none() {
                    last_space = Some(at);
                }
                at += 1;
            }
            b'\\' => {
                last_space = None;
                at += 2;
            }
            _ => {
                last_space = None;
                at += 1;
            }
        }
    }
    last_space.map_or(bytes, |start| &bytes[..start])
}

impl Patterns {
    /// Reads `.git/info/sparse-checkout`. `None` when the file cannot be read, as upstream
    /// treats a repository without a sparse-checkout file.
    pub(super) fn load(repository: &Repository) -> Result<Option<Self>> {
        let path = repository.git_dir.join("info/sparse-checkout");
        let content = match fs::read(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Ok(None),
        };
        if content.len() as u64 > 100 * 1024 * 1024 {
            return Err(Error::fatal("sparse-checkout file is too large"));
        }
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        let content = content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&content);
        let mut rules = Vec::new();
        for line in content.split(|&byte| byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let trimmed = trim_trailing_spaces(line);
            let mut pattern = trimmed;
            let negative = pattern.first() == Some(&b'!');
            if negative {
                pattern = &pattern[1..];
            }
            if pattern.is_empty() {
                continue;
            }
            let mut must_be_dir = false;
            if pattern.last() == Some(&b'/') {
                pattern = &pattern[..pattern.len() - 1];
                must_be_dir = true;
            }
            if pattern.is_empty() {
                continue;
            }
            let nodir = !pattern.contains(&b'/');
            let endswith = pattern.first() == Some(&b'*') && simple_length(&pattern[1..]) == pattern.len() - 1;
            let nowildcard_len = simple_length(pattern).min(pattern.len());
            rules.push(Rule {
                pattern: pattern.to_vec(),
                negative,
                must_be_dir,
                nodir,
                endswith,
                nowildcard_len,
            });
        }
        Ok(Some(Self { rules, ignore_case }))
    }

    fn same_prefix(&self, left: &[u8], right: &[u8], count: usize) -> bool {
        for index in 0..count {
            let a = left.get(index).copied().unwrap_or(0);
            let b = right.get(index).copied().unwrap_or(0);
            if a == b {
                continue;
            }
            if self.ignore_case && a.eq_ignore_ascii_case(&b) {
                continue;
            }
            return false;
        }
        true
    }

    fn match_basename(&self, rule: &Rule, basename: &[u8]) -> bool {
        let pattern = rule.pattern.as_slice();
        if rule.nowildcard_len == pattern.len() {
            pattern.len() == basename.len() && self.same_prefix(pattern, basename, basename.len())
        } else if rule.endswith {
            let count = pattern.len() - 1;
            count <= basename.len()
                && self.same_prefix(&pattern[1..], &basename[basename.len() - count..], count)
        } else {
            wildmatch::matches(pattern, basename, Flags { ignore_case: self.ignore_case, pathname: false })
        }
    }

    fn match_pathname(&self, pathname: &[u8], rule: &Rule) -> bool {
        let mut pattern = rule.pattern.as_slice();
        let mut patternlen = pattern.len();
        let mut prefix = rule.nowildcard_len;
        if pattern.first() == Some(&b'/') {
            pattern = &pattern[1..];
            patternlen -= 1;
            prefix = prefix.saturating_sub(1);
        }
        let mut namelen = pathname.len();
        let mut name = pathname;
        if prefix > 0 {
            if prefix > namelen || !self.same_prefix(pattern, name, prefix) {
                return false;
            }
            if patternlen == prefix && namelen == prefix {
                return true;
            }
            prefix -= 1;
            pattern = &pattern[prefix..];
            patternlen -= prefix;
            name = &name[prefix..];
            namelen -= prefix;
        }
        wildmatch::matches(&pattern[..patternlen], &name[..namelen], Flags {
            ignore_case: self.ignore_case,
            pathname: true,
        })
    }

    fn last_match(&self, path: &[u8], is_dir: bool, basename: &[u8]) -> Option<&Rule> {
        self.rules.iter().rev().find(|rule| {
            if rule.must_be_dir && !is_dir {
                return false;
            }
            if rule.nodir {
                self.match_basename(rule, basename)
            } else {
                self.match_pathname(path, rule)
            }
        })
    }

    /// Upstream `path_matches_pattern_list` without cone patterns.
    pub(super) fn matches(&self, path: &[u8], is_dir: bool, basename: &[u8]) -> Match {
        match self.last_match(path, is_dir, basename) {
            Some(rule) if rule.negative => Match::NotMatched,
            Some(_) => Match::Matched,
            None => Match::Undecided,
        }
    }
}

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
        false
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
        false
    }
    fn sparse_basename(&self, name: &[u8]) -> Vec<u8> {
        name.to_vec()
    }
}

/// Upstream `clear_ce_flags_1`. Returns the number of entries handled.
fn clear_ce_flags_1<T: SparseEntry>(
    items: &mut [T],
    prefix: &[u8],
    patterns: &Patterns,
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
        if decided == Match::Matched {
            items[at].sparse_clear();
        }
        at += 1;
    }
    at
}

pub(super) fn clear_flags<T: SparseEntry>(items: &mut [T], patterns: &Patterns) {
    clear_ce_flags_1(items, b"", patterns, Match::NotMatched);
}

/// Upstream `mark_new_skip_worktree` for loop 1 on the source index.
pub(super) fn mark_source(sources: &mut [Source]) {
    for source in sources {
        source.new_skip_worktree = source.entry.stage == crate::index::Stage::Merged && !source.conflicted;
    }
}

pub(super) fn mark_source_clear(sources: &mut [Source], patterns: &Patterns) {
    clear_flags(sources, patterns);
}

pub(super) fn mark_result(result: &mut [Pending], patterns: &Patterns) {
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
