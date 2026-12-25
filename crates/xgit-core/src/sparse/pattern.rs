//! Sparse-checkout patterns: parsing `info/sparse-checkout`, cone-mode hashsets, and matching.
//!
//! Ported from upstream Git `dir.c` (`parse_path_pattern`, `add_pattern`,
//! `add_pattern_to_hashsets`, `add_patterns_from_buffer`, `path_matches_pattern_list`,
//! `path_in_sparse_checkout`) and `builtin/sparse-checkout.c`
//! (`insert_recursive_pattern`, `strbuf_to_cone_pattern`, `write_cone_to_file`,
//! `add_patterns_from_input`).

use std::fs;
use std::path::Path;

use crate::odb::Notices;
use crate::quote;
use crate::wildmatch::{self, Flags};
use crate::{Error, Result};

/// Upstream `PATTERN_MAX_FILE_SIZE`.
const PATTERN_MAX_FILE_SIZE: u64 = 100 * 1024 * 1024;

/// Upstream `enum pattern_match_result`, in its numeric order: values above zero match.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Match {
    Undecided = -1,
    NotMatched = 0,
    Matched = 1,
    MatchedRecursive = 2,
}

impl Match {
    pub(crate) fn is_matched(self) -> bool {
        self as i8 > 0
    }
}

/// One non-cone pattern. Upstream `struct path_pattern` with an empty base.
#[derive(Clone, Debug)]
struct Rule {
    pattern: Vec<u8>,
    negative: bool,
    must_be_dir: bool,
    nodir: bool,
    endswith: bool,
    nowildcard_len: usize,
}

fn is_glob_special(byte: u8) -> bool {
    matches!(byte, b'*' | b'?' | b'[' | b'\\')
}

fn simple_length(text: &[u8]) -> usize {
    text.iter().position(|&byte| is_glob_special(byte)).unwrap_or(text.len())
}

fn no_wildcard(text: &[u8]) -> bool {
    simple_length(text) == text.len()
}

fn parse_path_pattern(line: &[u8]) -> Rule {
    let (negative, mut p) = match line.strip_prefix(b"!") {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    let mut len = p.len();
    let mut must_be_dir = false;
    if len > 0 && p[len - 1] == b'/' {
        len -= 1;
        must_be_dir = true;
    }
    p = &p[..len];
    let nodir = !p.contains(&b'/');
    let mut nowildcard_len = simple_length(p);
    if nowildcard_len > len {
        nowildcard_len = len;
    }
    let endswith = p.first() == Some(&b'*') && no_wildcard(&p[1..]);
    Rule {
        pattern: p.to_vec(),
        negative,
        must_be_dir,
        nodir,
        endswith,
        nowildcard_len,
    }
}

/// Upstream `trim_trailing_spaces` in `dir.c`.
fn trim_trailing_spaces(bytes: &[u8]) -> &[u8] {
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

/// Upstream `dup_and_filter_pattern`.
fn dup_and_filter_pattern(pattern: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pattern.len());
    let mut at = 0usize;
    while at < pattern.len() {
        if pattern[at] == b'\\' {
            at += 1;
            if at >= pattern.len() {
                break;
            }
        }
        out.push(pattern[at]);
        at += 1;
    }
    if out.len() > 2 && out.ends_with(b"/*") {
        out.truncate(out.len() - 2);
    }
    out
}

/// Sparse-checkout patterns in file order, with the cone-mode directory sets.
#[derive(Clone, Debug, Default)]
pub struct PatternList {
    rules: Vec<Rule>,
    use_cone: bool,
    full_cone: bool,
    recursive: std::collections::BTreeSet<Vec<u8>>,
    parent: std::collections::BTreeSet<Vec<u8>>,
    ignore_case: bool,
}

impl PatternList {
    /// An empty list in cone or non-cone mode.
    pub fn new(cone: bool) -> Self {
        Self { use_cone: cone, ..Self::default() }
    }

    /// Whether the list uses cone-mode directory matching.
    pub fn use_cone_patterns(&self) -> bool {
        self.use_cone
    }

    /// Selects cone-mode matching for a list whose directory sets were filled by hand.
    pub fn set_use_cone_patterns(&mut self, cone: bool) {
        self.use_cone = cone;
    }

    /// Upstream `get_sparse_checkout_patterns`. Returns `None` when the file cannot be read.
    pub(crate) fn from_repository(
        git_dir: &Path,
        use_cone: bool,
        ignore_case: bool,
        notices: &Notices,
    ) -> Result<Option<Self>> {
        let path = git_dir.join("info/sparse-checkout");
        Self::from_file(&path, use_cone, ignore_case, notices)
    }

    /// Upstream `add_patterns_from_file_to_list`: `None` when the file cannot be read.
    ///
    /// # Errors
    ///
    /// Fails only when configuration cannot be read.
    pub fn from_file(
        path: &Path,
        use_cone: bool,
        ignore_case: bool,
        notices: &Notices,
    ) -> Result<Option<Self>> {
        let mut list = Self { use_cone, ignore_case, ..Self::default() };
        if !list.add_file(path, notices)? {
            return Ok(None);
        }
        Ok(Some(list))
    }

    /// Reads lines into an existing list. Returns false when the file is missing or unreadable.
    pub(crate) fn add_file(&mut self, path: &Path, notices: &Notices) -> Result<bool> {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(_) => return Ok(false),
        };
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(_) => return Ok(false),
        };
        if meta.len() > PATTERN_MAX_FILE_SIZE {
            notices.warning(format!("ignoring excessively large pattern file: {}", path.display()));
            return Ok(false);
        }
        use std::io::Read as _;
        let mut content = Vec::new();
        {
            let mut file = file;
            if file.read_to_end(&mut content).is_err() {
                return Ok(false);
            }
        }
        if content.len() as u64 > PATTERN_MAX_FILE_SIZE {
            notices.warning(format!("ignoring excessively large pattern file: {}", path.display()));
            return Ok(false);
        }
        let content = content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&content);
        let mut start = 0usize;
        for (at, &byte) in content.iter().enumerate() {
            if byte == b'\n' {
                let line = &content[start..at];
                if !line.is_empty() && line[0] != b'#' {
                    let line = line.strip_suffix(b"\r").unwrap_or(line);
                    let line = trim_trailing_spaces(line);
                    self.add_pattern(line, notices);
                }
                start = at + 1;
            }
        }
        Ok(true)
    }

    /// Upstream `add_pattern` with an empty base.
    pub fn add_pattern(&mut self, string: &[u8], notices: &Notices) {
        let rule = parse_path_pattern(string);
        self.add_pattern_to_hashsets(&rule, notices);
        self.rules.push(rule);
    }

    fn warning(&self, notices: &Notices, text: &[u8]) {
        notices.warning(text.to_vec());
    }

    /// Upstream `add_pattern_to_hashsets`.
    fn add_pattern_to_hashsets(&mut self, given: &Rule, notices: &Notices) {
        if !self.use_cone {
            return;
        }
        let pattern = given.pattern.as_slice();
        if given.negative && given.must_be_dir && pattern == b"/*" {
            self.full_cone = false;
            return;
        }
        if !given.negative && !given.must_be_dir && !given.nodir && !given.endswith && pattern == b"/*" {
            self.full_cone = true;
            return;
        }
        let unrecognized = |this: &Self| {
            let mut text = b"unrecognized pattern: '".to_vec();
            text.extend_from_slice(pattern);
            text.push(b'\'');
            this.warning(notices, &text);
        };
        if pattern.len() < 2 || pattern[0] != b'/' || pattern.windows(2).any(|pair| pair == b"**") {
            unrecognized(self);
            self.clear_hashmaps(notices);
            return;
        }
        if !given.must_be_dir && pattern != b"/*" {
            unrecognized(self);
            self.clear_hashmaps(notices);
            return;
        }
        let at_byte = |index: usize| pattern.get(index).copied().unwrap_or(0);
        let mut cur = 1usize;
        while cur < pattern.len() {
            let c = pattern[cur];
            if is_glob_special(c) {
                let prev_byte = at_byte(cur - 1);
                let next = at_byte(cur + 1);
                let allowed = prev_byte == b'\\'
                    || (c == b'\\' && is_glob_special(next))
                    || (prev_byte == b'/' && c == b'*' && next == 0);
                if !allowed {
                    unrecognized(self);
                    self.clear_hashmaps(notices);
                    return;
                }
            }
            cur += 1;
        }
        if pattern.len() > 2 && pattern.ends_with(b"/*") {
            if !given.negative {
                unrecognized(self);
                self.clear_hashmaps(notices);
                return;
            }
            let translated = dup_and_filter_pattern(pattern);
            if !self.recursive.contains(&translated) {
                let mut text = b"unrecognized negative pattern: '".to_vec();
                text.extend_from_slice(pattern);
                text.push(b'\'');
                self.warning(notices, &text);
                self.clear_hashmaps(notices);
                return;
            }
            self.recursive.remove(&translated);
            self.parent.insert(translated);
            return;
        }
        if given.negative {
            let mut text = b"unrecognized negative pattern: '".to_vec();
            text.extend_from_slice(pattern);
            text.push(b'\'');
            self.warning(notices, &text);
            self.clear_hashmaps(notices);
            return;
        }
        let translated = dup_and_filter_pattern(pattern);
        self.recursive.insert(translated.clone());
        if self.parent.contains(&translated) {
            let mut text = b"your sparse-checkout file may have issues: pattern '".to_vec();
            text.extend_from_slice(pattern);
            text.extend_from_slice(b"' is repeated");
            self.warning(notices, &text);
            self.clear_hashmaps(notices);
        }
    }

    fn clear_hashmaps(&mut self, notices: &Notices) {
        self.warning(notices, b"disabling cone pattern matching");
        self.recursive.clear();
        self.parent.clear();
        self.use_cone = false;
    }

    /// Upstream `insert_recursive_pattern`: `path` starts with `/` and has no trailing slash.
    pub(crate) fn insert_recursive_pattern(&mut self, path: &[u8]) {
        self.recursive.insert(path.to_vec());
        let mut end = path.len();
        while end > 0 {
            let Some(slash) = path[..end].iter().rposition(|&byte| byte == b'/') else { break };
            if slash == 0 {
                break;
            }
            self.parent.insert(path[..slash].to_vec());
            end = slash;
        }
    }

    /// One line of cone-mode input: C-style quoted when it starts with a quote, then
    /// normalized like an argument.
    ///
    /// # Errors
    ///
    /// Fails when a quoted line is not a valid C-style string or the path cannot be
    /// normalized.
    pub fn add_cone_line(&mut self, line: &[u8]) -> Result<()> {
        if line.first() == Some(&b'"') {
            let Some((unquoted, _)) = quote::unquote_c_style(line) else {
                let mut text = b"unable to unquote C-style string '".to_vec();
                text.extend_from_slice(line);
                text.push(b'\'');
                return Err(Error::Fatal(text));
            };
            return self.add_cone_pattern(&unquoted);
        }
        self.add_cone_pattern(line)
    }

    /// One line of non-cone input, added exactly as written.
    pub fn add_plain_line(&mut self, line: &[u8], notices: &Notices) {
        self.add_pattern(line, notices);
    }

    /// Upstream `strbuf_to_cone_pattern`: trims, normalizes and inserts one directory argument.
    pub(crate) fn add_cone_pattern(&mut self, line: &[u8]) -> Result<()> {
        let line = crate::ctype::trim(line);
        let mut end = line.len();
        while end > 0 && line[end - 1] == b'/' {
            end -= 1;
        }
        let line = &line[..end];
        let normalized = normalize_path(line).ok_or_else(|| {
            let mut text = b"could not normalize path ".to_vec();
            text.extend_from_slice(line);
            Error::Fatal(text)
        })?;
        if normalized.is_empty() {
            return Ok(());
        }
        let mut with_slash = Vec::with_capacity(normalized.len() + 1);
        if normalized[0] != b'/' {
            with_slash.push(b'/');
        }
        with_slash.extend_from_slice(&normalized);
        self.insert_recursive_pattern(&with_slash);
        Ok(())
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

    pub(crate) fn matches(&self, pathname: &[u8], is_dir: bool, basename: &[u8]) -> Match {
        if !self.use_cone {
            return match self.last_match(pathname, is_dir, basename) {
                Some(rule) if rule.negative => Match::NotMatched,
                Some(_) => Match::Matched,
                None => Match::Undecided,
            };
        }
        if self.full_cone {
            return Match::Matched;
        }
        let mut parent_pathname = Vec::with_capacity(pathname.len() + 2);
        parent_pathname.push(b'/');
        parent_pathname.extend_from_slice(pathname);
        let slash_pos = if parent_pathname.last() == Some(&b'/') {
            let at = parent_pathname.len() - 1;
            parent_pathname.push(b'-');
            at
        } else {
            parent_pathname.iter().rposition(|&byte| byte == b'/').unwrap_or(0)
        };
        if self.recursive.contains(&parent_pathname) {
            return Match::MatchedRecursive;
        }
        if slash_pos == 0 {
            return Match::Matched;
        }
        parent_pathname.truncate(slash_pos);
        if self.parent.contains(&parent_pathname) {
            return Match::Matched;
        }
        if self.contains_parent_recursive(pathname) {
            return Match::MatchedRecursive;
        }
        Match::NotMatched
    }

    fn contains_parent_recursive(&self, pathname: &[u8]) -> bool {
        let mut buffer = Vec::new();
        if pathname.first() != Some(&b'/') {
            buffer.push(b'/');
        }
        buffer.extend_from_slice(pathname);
        while let Some(slash) = buffer.iter().rposition(|&byte| byte == b'/') {
            if slash == 0 {
                break;
            }
            buffer.truncate(slash);
            if self.recursive.contains(&buffer) {
                return true;
            }
        }
        false
    }

    /// Upstream `path_in_sparse_checkout_1`: whether the worktree holds `path`.
    pub fn path_in_sparse_checkout(&self, path: &[u8]) -> bool {
        if path.is_empty() {
            return true;
        }
        let mut dtype_dir = false;
        let mut end = path.len();
        let mut result = Match::Undecided;
        while end > 0 && result == Match::Undecided {
            let mut slash = end - 1;
            while slash > 0 && path[slash] != b'/' {
                slash -= 1;
            }
            let basename = if slash > 0 { &path[slash + 1..end] } else { &path[..end] };
            result = self.matches(&path[..end], dtype_dir, basename);
            dtype_dir = true;
            end = slash;
        }
        result.is_matched()
    }

    /// Upstream `add_path_to_index`: whether expanding into the directory named by a
    /// `dir/-` probe stays inside the cone.
    pub(crate) fn probe_matches(&self, probe: &[u8]) -> bool {
        self.matches(probe, false, b"").is_matched()
    }

    /// Upstream `path_matches_pattern_list` for a sparse directory entry name ending in `/`.
    /// True when the new cone reaches the directory and it must be expanded.
    pub(crate) fn sparse_dir_matches(&self, path: &[u8]) -> bool {
        self.matches(path, true, b"").is_matched()
    }

    /// Upstream `path_in_cone_mode_sparse_checkout`: a non-cone list accepts every path.
    pub(crate) fn path_in_cone_mode_sparse_checkout(&self, path: &[u8]) -> bool {
        !self.use_cone_patterns() || self.path_in_sparse_checkout(path)
    }

    /// Upstream `write_cone_to_file`, appending to `out`.
    pub fn write_cone(&self, out: &mut Vec<u8>) {
        let mut parents: Vec<&[u8]> = self
            .parent
            .iter()
            .map(Vec::as_slice)
            .filter(|pattern: &&[u8]| !self.recursive.contains(*pattern))
            .filter(|pattern| !contains_parent_in(&self.recursive, pattern))
            .collect();
        parents.sort_unstable();
        out.extend_from_slice(b"/*\n!/*/\n");
        for pattern in parents {
            let escaped = escaped_pattern(pattern);
            if escaped.is_empty() {
                continue;
            }
            out.extend_from_slice(&escaped);
            out.extend_from_slice(b"/\n!");
            out.extend_from_slice(&escaped);
            out.extend_from_slice(b"/*/\n");
        }
        let mut recursive: Vec<&[u8]> = self
            .recursive
            .iter()
            .map(Vec::as_slice)
            .filter(|pattern| !contains_parent_in(&self.recursive, pattern))
            .collect();
        recursive.sort_unstable();
        for pattern in recursive {
            let escaped = escaped_pattern(pattern);
            out.extend_from_slice(&escaped);
            out.extend_from_slice(b"/\n");
        }
    }

    /// Upstream `write_patterns_to_file`.
    pub fn write_plain(&self, out: &mut Vec<u8>) {
        for rule in &self.rules {
            if rule.negative {
                out.push(b'!');
            }
            out.extend_from_slice(&rule.pattern);
            if rule.must_be_dir {
                out.push(b'/');
            }
            out.push(b'\n');
        }
    }

    /// Upstream `sparse_checkout_list` output.
    pub fn list(&self, out: &mut Vec<u8>) {
        if !self.use_cone {
            self.write_plain(out);
            return;
        }
        let mut entries: Vec<&[u8]> = self
            .recursive
            .iter()
            .map(|pattern| pattern.strip_prefix(b"/").unwrap_or(pattern))
            .collect();
        entries.sort_unstable();
        entries.dedup();
        for entry in entries {
            let mut quoted = Vec::new();
            quote::quote_c_style(entry, false, &mut quoted);
            out.extend_from_slice(&quoted);
            out.push(b'\n');
        }
    }

    /// The cone directories merged from another list (`add_patterns_cone_mode`).
    pub fn merge_existing(&mut self, existing: &PatternList) {
        let mut patterns: Vec<Vec<u8>> = existing.recursive.iter().cloned().collect();
        patterns.sort();
        for pattern in patterns {
            let in_recursive = contains_parent_in(&self.recursive, &pattern);
            let in_parent = contains_parent_in(&self.parent, &pattern);
            if !in_recursive || !in_parent {
                self.insert_recursive_pattern(&pattern);
            }
        }
    }
}

fn contains_parent_in(set: &std::collections::BTreeSet<Vec<u8>>, path: &[u8]) -> bool {
    let mut buffer = Vec::new();
    if path.first() != Some(&b'/') {
        buffer.push(b'/');
    }
    buffer.extend_from_slice(path);
    while let Some(slash) = buffer.iter().rposition(|&byte| byte == b'/') {
        if slash == 0 {
            break;
        }
        buffer.truncate(slash);
        if set.contains(&buffer) {
            return true;
        }
    }
    false
}

fn escaped_pattern(pattern: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pattern.len());
    for &byte in pattern {
        if is_glob_special(byte) {
            out.push(b'\\');
        }
        out.push(byte);
    }
    out
}

/// Upstream `normalize_path_copy`: collapses `.`, `..` and repeated slashes.
fn normalize_path(src: &[u8]) -> Option<Vec<u8>> {
    let mut dst = Vec::with_capacity(src.len());
    let first = usize::from(src.first() == Some(&b'/'));
    dst.extend_from_slice(&src[..first]);
    let dst0 = dst.len();
    let mut index = first;
    while src.get(index) == Some(&b'/') {
        index += 1;
    }
    loop {
        let mut current = src.get(index).copied().unwrap_or(0);
        if current == b'.' {
            let next = src.get(index + 1).copied().unwrap_or(0);
            if next == 0 {
                index += 1;
            } else if next == b'/' {
                index += 2;
                while src.get(index) == Some(&b'/') {
                    index += 1;
                }
                continue;
            } else if next == b'.' {
                let third = src.get(index + 2).copied().unwrap_or(0);
                if third == 0 {
                    index += 2;
                    up_one(&mut dst, dst0)?;
                    continue;
                } else if third == b'/' {
                    index += 3;
                    while src.get(index) == Some(&b'/') {
                        index += 1;
                    }
                    up_one(&mut dst, dst0)?;
                    continue;
                }
            }
        }
        loop {
            current = src.get(index).copied().unwrap_or(0);
            index += 1;
            if current == 0 || current == b'/' {
                break;
            }
            dst.push(current);
        }
        if current == b'/' {
            dst.push(b'/');
            let mut next = src.get(index).copied().unwrap_or(0);
            index += 1;
            while next == b'/' {
                next = src.get(index).copied().unwrap_or(0);
                index += 1;
            }
            index -= 1;
            continue;
        }
        if current == 0 {
            break;
        }
    }
    Some(dst)
}

fn up_one(dst: &mut Vec<u8>, dst0: usize) -> Option<()> {
    dst.pop()?;
    if dst.len() <= dst0 {
        return None;
    }
    while dst.len() > dst0 && dst.last() != Some(&b'/') {
        dst.pop();
    }
    if dst.len() <= dst0 {
        return None;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cone_patterns_write_sorted_and_deduplicated() {
        let notices = Notices::default();
        let mut list = PatternList::new(true);
        list.add_cone_pattern(b"foo/bar/baz").unwrap();
        list.add_cone_pattern(b"a/b/c").unwrap();
        list.add_cone_pattern(b"foo/bar/baz").unwrap();
        list.add_cone_pattern(b"a/b").unwrap();
        let mut out = Vec::new();
        list.write_cone(&mut out);
        assert_eq!(
            out,
            b"/*\n!/*/\n/a/\n!/a/*/\n/foo/\n!/foo/*/\n/foo/bar/\n!/foo/bar/*/\n/a/b/\n/foo/bar/baz/\n"
        );
        let mut listed = Vec::new();
        list.list(&mut listed);
        assert_eq!(listed, b"a/b\na/b/c\nfoo/bar/baz\n");
        assert!(list.path_in_sparse_checkout(b"a/b/c"));
        assert!(list.path_in_sparse_checkout(b"a/x"));
        assert!(!list.path_in_sparse_checkout(b"foo/bar/qux/x"));
        assert!(list.path_in_sparse_checkout(b"toplevel"));
        let _ = notices;
    }

    #[test]
    fn non_cone_patterns_match_sizes_and_directories() {
        let notices = Notices::default();
        let mut list = PatternList::new(false);
        for line in [&b"/*"[..], b"!/*/", b"*folder*"] {
            list.add_pattern(line, &notices);
        }
        assert!(list.path_in_sparse_checkout(b"a"));
        assert!(list.path_in_sparse_checkout(b"folder1/a"));
        assert!(!list.path_in_sparse_checkout(b"deep/a"));
        let mut out = Vec::new();
        list.write_plain(&mut out);
        assert_eq!(out, b"/*\n!/*/\n*folder*\n");
    }

    #[test]
    fn bad_cone_pattern_disables_cone_mode() {
        let notices = Notices::default();
        let mut list = PatternList::new(true);
        list.add_pattern(b"/*", &notices);
        list.add_pattern(b"!/*/", &notices);
        list.add_pattern(b"\\*/deep/", &notices);
        assert!(!list.use_cone_patterns());
        let warnings = notices.take();
        assert!(warnings.len() >= 2);
    }
}
