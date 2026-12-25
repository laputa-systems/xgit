//! `.gitignore` and exclude files: parsing patterns and finding the rule that matches a path.
//!
//! Ported from upstream Git `dir.c` (`parse_path_pattern`, `match_basename`, `match_pathname`,
//! `last_matching_pattern`, `prep_exclude`, `add_patterns`, `setup_standard_excludes`) and
//! `builtin/check-ignore.c`, with the per-directory state cache shaped like Grit `ignore.rs`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::Access;

use crate::config::xdg_config_home;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::index::{Index, Stage};
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb};
use crate::repository::Repository;
use crate::tree::Mode;
use crate::wildmatch::{self, Flags as WildFlags};
use crate::{Error, Result};

/// Upstream `PATTERN_MAX_FILE_SIZE`.
const MAX_PATTERN_FILE_SIZE: u64 = 100 * 1024 * 1024;

/// The pattern that decided a query: where it came from, which line, and what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IgnoreMatch {
    /// Source file as upstream names it: tree-relative for `.gitignore` and `info/exclude`,
    /// the configured path for `core.excludesFile`.
    pub source: Vec<u8>,
    /// One-based line number in the source file.
    pub line_number: usize,
    /// Pattern bytes after a leading `!` and a trailing `/`, as written.
    pub pattern: Vec<u8>,
    /// The pattern starts with `!` and re-includes a path.
    pub negative: bool,
    /// The pattern ended in `/` and matches directories only.
    pub directory_only: bool,
}

impl IgnoreMatch {
    /// The pattern as `check-ignore -v` prints it: `!` and `/` restored in front and behind.
    pub fn displayed_pattern(&self) -> Vec<u8> {
        let mut text = Vec::with_capacity(self.pattern.len() + 2);
        if self.negative {
            text.push(b'!');
        }
        text.extend_from_slice(&self.pattern);
        if self.directory_only {
            text.push(b'/');
        }
        text
    }
}

#[derive(Clone, Debug)]
struct Rule {
    source: Vec<u8>,
    line_number: usize,
    pattern: Vec<u8>,
    /// Directory of the pattern file, without a trailing slash; empty at the root.
    base: Vec<u8>,
    negative: bool,
    must_be_dir: bool,
    nodir: bool,
    endswith: bool,
    nowildcard_len: usize,
}

impl From<&Rule> for IgnoreMatch {
    fn from(rule: &Rule) -> Self {
        Self {
            source: rule.source.clone(),
            line_number: rule.line_number,
            pattern: rule.pattern.clone(),
            negative: rule.negative,
            directory_only: rule.must_be_dir,
        }
    }
}

#[derive(Clone, Debug)]
struct DirState {
    /// Per-directory rule sets that apply below this directory, root first.
    stack: Vec<Vec<u8>>,
    /// The pattern excluding this directory or an ancestor; everything below inherits it.
    excluded: Option<IgnoreMatch>,
}

/// Evaluates ignore rules for paths relative to one worktree, caching per-directory files.
pub struct IgnoreMatcher<'a> {
    work_tree: PathBuf,
    ignore_case: bool,
    /// `.git/info/exclude`, which precedes `core.excludesFile` in upstream's file group.
    info_rules: Vec<Rule>,
    global_rules: Vec<Rule>,
    per_dir_rules: Vec<Vec<Rule>>,
    per_dir_ids: HashMap<Vec<u8>, usize>,
    states: Vec<DirState>,
    state_ids: HashMap<Vec<u8>, usize>,
    index: Option<&'a Index>,
    odb: Option<&'a Odb>,
    notices: Notices,
}

impl<'a> IgnoreMatcher<'a> {
    /// Loads `core.excludesFile` and `.git/info/exclude`. Per-directory `.gitignore` files are
    /// read when a path below them is queried.
    pub fn new(
        environment: &Environment,
        repository: &Repository,
        index: Option<&'a Index>,
        odb: Option<&'a Odb>,
        notices: &Notices,
    ) -> Result<Self> {
        let Some(work_tree) = repository.work_tree.clone() else {
            return Err(Error::fatal("this operation must be run in a work tree"));
        };
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        let mut matcher = Self {
            work_tree,
            ignore_case,
            info_rules: Vec::new(),
            global_rules: Vec::new(),
            per_dir_rules: Vec::new(),
            per_dir_ids: HashMap::new(),
            states: Vec::new(),
            state_ids: HashMap::new(),
            index,
            odb,
            notices: notices.clone(),
        };
        matcher.load_file_group(environment, repository)?;
        Ok(matcher)
    }

    /// The last pattern matching `path`, relative to the worktree root, including a negated
    /// one. `None` when no rule matches.
    pub fn last_matching_pattern(&mut self, path: &[u8]) -> Result<Option<IgnoreMatch>> {
        let parent = parent_dir(path);
        let state_id = self.state_for(parent)?;
        let state = &self.states[state_id];
        if let Some(excluded) = &state.excluded {
            return Ok(Some(excluded.clone()));
        }
        let is_dir = self.resolve_is_dir(path);
        Ok(self.last_match_in_stack(path, is_dir, &state.stack))
    }

    /// Whether `path` is ignored: a matching rule decides and is not negated.
    pub fn is_excluded(&mut self, path: &[u8]) -> Result<bool> {
        Ok(self.last_matching_pattern(path)?.is_some_and(|matched| !matched.negative))
    }

    fn load_file_group(&mut self, environment: &Environment, repository: &Repository) -> Result<()> {
        if let Some((display, path)) = global_excludes_path(environment, repository)?
            && accessible(&path, &display, &self.notices)
        {
            let rules = load_external_file(&path, &display, &self.notices).map_err(|()| {
                Error::fatal(message([&"cannot use " as _, &display as _, &" as an exclude file" as _]))
            })?;
            self.global_rules = rules;
        }
        let display = repository.setup.common_dir.join("info/exclude").as_os_str().as_bytes().to_vec();
        let path = repository.common_dir.join("info/exclude");
        if accessible(&path, &display, &self.notices) {
            let rules = load_external_file(&path, &display, &self.notices).map_err(|()| {
                Error::fatal(message([&"cannot use " as _, &display as _, &" as an exclude file" as _]))
            })?;
            self.info_rules = rules;
        }
        Ok(())
    }

    fn load_dir_rules(&mut self, dir: &[u8]) -> Result<()> {
        if self.per_dir_ids.contains_key(dir) {
            return Ok(());
        }
        let mut source = dir.to_vec();
        if !source.is_empty() {
            source.push(b'/');
        }
        source.extend_from_slice(b".gitignore");
        let path = self.work_tree.join(OsStr::from_bytes(&source));
        let rules = load_in_tree_file(
            &path,
            &source,
            dir,
            self.index,
            self.odb,
            &self.notices,
        )?;
        let id = self.per_dir_rules.len();
        self.per_dir_rules.push(rules);
        self.per_dir_ids.insert(dir.to_vec(), id);
        Ok(())
    }

    /// Builds the exclude state of directory `dir`, loading its per-directory file only when
    /// no ancestor or the directory itself is already excluded.
    fn state_for(&mut self, dir: &[u8]) -> Result<usize> {
        if let Some(&id) = self.state_ids.get(dir) {
            return Ok(id);
        }
        if dir.is_empty() {
            self.load_dir_rules(b"")?;
            let id = self.states.len();
            self.states.push(DirState { stack: vec![Vec::new()], excluded: None });
            self.state_ids.insert(Vec::new(), id);
            return Ok(id);
        }
        let parent = parent_dir(dir);
        let parent_id = self.state_for(parent)?;
        let (mut stack, mut excluded) = {
            let parent_state = &self.states[parent_id];
            (parent_state.stack.clone(), parent_state.excluded.clone())
        };
        if excluded.is_none() {
            if let Some(matched) = self.last_match_in_stack(dir, true, &stack).filter(|m| !m.negative) {
                excluded = Some(matched);
            }
            if excluded.is_none() {
                self.load_dir_rules(dir)?;
                stack.push(dir.to_vec());
            }
        }
        let id = self.states.len();
        self.states.push(DirState { stack, excluded });
        self.state_ids.insert(dir.to_vec(), id);
        Ok(id)
    }

    fn last_match_in_stack(&self, path: &[u8], is_dir: bool, stack: &[Vec<u8>]) -> Option<IgnoreMatch> {
        let fold = self.ignore_case;
        for dir in stack.iter().rev() {
            if let Some(&id) = self.per_dir_ids.get(dir)
                && let Some(rule) = last_match_in(&self.per_dir_rules[id], path, is_dir, fold)
            {
                return Some(rule.into());
            }
        }
        // Upstream adds `info/exclude` after `core.excludesFile` and scans the group in reverse.
        last_match_in(&self.info_rules, path, is_dir, fold)
            .or_else(|| last_match_in(&self.global_rules, path, is_dir, fold))
            .map(IgnoreMatch::from)
    }

    /// Upstream `resolve_dtype(...) == DT_DIR`, using the index when entries are up to date.
    fn resolve_is_dir(&self, path: &[u8]) -> bool {
        if let Some(index) = self.index {
            let entries = index.entries();
            if let Some(entry) = entries.iter().find(|entry| entry.path.as_slice() == path) {
                if entry.uptodate {
                    return entry.mode == Mode::GITLINK;
                }
            } else {
                let start = entries.partition_point(|entry| entry.path.as_slice() < path);
                for entry in &entries[start..] {
                    if !entry.path.starts_with(path) {
                        break;
                    }
                    match entry.path.get(path.len()) {
                        Some(&b'/') => {
                            if !entry.uptodate {
                                break;
                            }
                            return true;
                        }
                        Some(&byte) if byte > b'/' => break,
                        _ => {}
                    }
                }
            }
        }
        fs::symlink_metadata(self.work_tree.join(OsStr::from_bytes(path)))
            .is_ok_and(|meta| meta.is_dir())
    }
}

fn resolve_against(root: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() || path.as_os_str().is_empty() {
        path
    } else {
        root.join(path)
    }
}

fn global_excludes_path(environment: &Environment, repository: &Repository) -> Result<Option<(Vec<u8>, PathBuf)>> {
    let configured = match repository.config.get("core.excludesfile") {
        Some(entry) => entry.path(environment)?,
        None => None,
    };
    if let Some(path) = configured {
        let display = path.as_os_str().as_bytes().to_vec();
        let root = repository.work_tree.as_deref().unwrap_or(Path::new(""));
        return Ok(Some((display, resolve_against(root, path))));
    }
    Ok(xdg_config_home(environment, b"ignore")
        .map(|path| (path.as_os_str().as_bytes().to_vec(), path)))
}

fn accessible(path: &Path, display: &[u8], notices: &Notices) -> bool {
    match rustix::fs::access(path, Access::READ_OK) {
        Ok(()) => true,
        Err(error) => {
            if !matches!(error, rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) {
                let reason = errno_text(&error.into());
                notices.warning(message([
                    &"unable to access '" as _,
                    &display as _,
                    &format!("': {reason}") as _,
                ]));
            }
            false
        }
    }
}

fn load_external_file(path: &Path, display: &[u8], notices: &Notices) -> std::result::Result<Vec<Rule>, ()> {
    let mut file = fs::File::open(path).map_err(|_| ())?;
    let metadata = file.metadata().map_err(|_| ())?;
    if metadata.len() == 0 {
        return Ok(Vec::new());
    }
    if metadata.len() > MAX_PATTERN_FILE_SIZE {
        notices.warning(message([
            &"ignoring excessively large pattern file: " as _,
            &display as _,
        ]));
        return Err(());
    }
    if !metadata.is_file() {
        return Err(());
    }
    let mut content = Vec::new();
    if file.read_to_end(&mut content).is_err() {
        return Err(());
    }
    Ok(parse_rules(&content, display.to_vec(), Vec::new()))
}

fn load_in_tree_file(
    path: &Path,
    display: &[u8],
    base: &[u8],
    index: Option<&Index>,
    odb: Option<&Odb>,
    notices: &Notices,
) -> Result<Vec<Rule>> {
    let mut options = fs::OpenOptions::new();
    options.read(true).custom_flags(libc::O_NOFOLLOW);
    match options.open(path) {
        Ok(mut file) => {
            let Ok(metadata) = file.metadata() else {
                return Ok(Vec::new());
            };
            if metadata.len() == 0 {
                return Ok(Vec::new());
            }
            if metadata.len() > MAX_PATTERN_FILE_SIZE {
                notices.warning(message([
                    &"ignoring excessively large pattern file: " as _,
                    &display as _,
                ]));
                return Ok(Vec::new());
            }
            if !metadata.is_file() {
                return Ok(Vec::new());
            }
            let mut content = Vec::new();
            if file.read_to_end(&mut content).is_err() {
                return Ok(Vec::new());
            }
            Ok(parse_rules(&content, display.to_vec(), base.to_vec()))
        }
        Err(error) => {
            if !matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
                let reason = errno_text(&error);
                notices.warning(message([
                    &"unable to access '" as _,
                    &display as _,
                    &format!("': {reason}") as _,
                ]));
            }
            load_skip_worktree_patterns(display, base, index, odb, notices)
        }
    }
}

/// Upstream `read_skip_worktree_file_from_index`: an in-tree exclude file absent from the
/// worktree (for example in a sparse checkout) is read from the index when marked skip-worktree.
fn load_skip_worktree_patterns(
    display: &[u8],
    base: &[u8],
    index: Option<&Index>,
    odb: Option<&Odb>,
    notices: &Notices,
) -> Result<Vec<Rule>> {
    let (Some(index), Some(odb)) = (index, odb) else {
        return Ok(Vec::new());
    };
    let Some(entry) = index.find(display, Stage::Merged)? else {
        return Ok(Vec::new());
    };
    if !entry.skip_worktree {
        return Ok(Vec::new());
    }
    let object = match odb.read(&entry.oid) {
        Ok(Some(object)) => object,
        Ok(None) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    if object.kind != ObjectKind::Blob || object.data.is_empty() {
        return Ok(Vec::new());
    }
    let mut content = object.data;
    if content.last() != Some(&b'\n') {
        content.push(b'\n');
    }
    if content.len() as u64 > MAX_PATTERN_FILE_SIZE {
        notices.warning(message([
            &"ignoring excessively large pattern file: " as _,
            &display as _,
        ]));
        return Ok(Vec::new());
    }
    Ok(parse_rules(&content, display.to_vec(), base.to_vec()))
}

fn parse_rules(content: &[u8], source: Vec<u8>, base: Vec<u8>) -> Vec<Rule> {
    let content = content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(content);
    let mut rules = Vec::new();
    let mut line_number = 1usize;
    let mut start = 0usize;
    while start < content.len() {
        let (end, terminated) = match content[start..].iter().position(|&byte| byte == b'\n') {
            Some(offset) => (start + offset, true),
            None => (content.len(), false),
        };
        if end > start && content[start] != b'#' {
            let line_end = if content[end - 1] == b'\r' { end - 1 } else { end };
            let trimmed = trim_trailing_spaces(&content[start..line_end]);
            rules.push(parse_pattern(trimmed, source.clone(), base.clone(), line_number));
        }
        line_number += 1;
        if !terminated {
            break;
        }
        start = end + 1;
    }
    rules
}

/// Upstream `trim_trailing_spaces`: spaces not escaped by a backslash.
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

fn parse_pattern(line: &[u8], source: Vec<u8>, base: Vec<u8>, line_number: usize) -> Rule {
    let mut pattern = line;
    let negative = pattern.first() == Some(&b'!');
    if negative {
        pattern = &pattern[1..];
    }
    let mut must_be_dir = false;
    if pattern.last() == Some(&b'/') {
        pattern = &pattern[..pattern.len() - 1];
        must_be_dir = true;
    }
    let nodir = !pattern.contains(&b'/');
    let nowildcard_len = simple_length(pattern).min(pattern.len());
    let endswith = pattern.first() == Some(&b'*') && no_wildcard(&pattern[1..]);
    Rule {
        source,
        line_number,
        pattern: pattern.to_vec(),
        base,
        negative,
        must_be_dir,
        nodir,
        endswith,
        nowildcard_len,
    }
}

fn simple_length(text: &[u8]) -> usize {
    text.iter()
        .position(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\'))
        .unwrap_or(text.len())
}

fn no_wildcard(text: &[u8]) -> bool {
    simple_length(text) == text.len()
}

fn last_match_in<'r>(
    rules: &'r [Rule],
    path: &[u8],
    is_dir: bool,
    ignore_case: bool,
) -> Option<&'r Rule> {
    if rules.is_empty() {
        return None;
    }
    let basename = path.rsplit(|&byte| byte == b'/').next().unwrap_or(path);
    rules.iter().rev().find(|rule| {
        if rule.must_be_dir && !is_dir {
            return false;
        }
        if rule.nodir {
            match_basename(rule, basename, ignore_case)
        } else {
            match_pathname(path, &rule.base, rule, ignore_case)
        }
    })
}

fn parent_dir(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(at) => &path[..at],
        None => b"",
    }
}

fn same_prefix(left: &[u8], right: &[u8], count: usize, ignore_case: bool) -> bool {
    for index in 0..count {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        if a == b {
            continue;
        }
        if ignore_case && a.eq_ignore_ascii_case(&b) {
            continue;
        }
        return false;
    }
    true
}

fn match_basename(rule: &Rule, basename: &[u8], ignore_case: bool) -> bool {
    let pattern = rule.pattern.as_slice();
    if rule.nowildcard_len == pattern.len() {
        pattern.len() == basename.len() && same_prefix(pattern, basename, basename.len(), ignore_case)
    } else if rule.endswith {
        let count = pattern.len() - 1;
        count <= basename.len()
            && same_prefix(&pattern[1..], &basename[basename.len() - count..], count, ignore_case)
    } else {
        wildmatch::matches(pattern, basename, WildFlags { ignore_case, pathname: false })
    }
}

fn match_pathname(pathname: &[u8], base: &[u8], rule: &Rule, ignore_case: bool) -> bool {
    let mut pattern = rule.pattern.as_slice();
    let mut patternlen = pattern.len();
    let mut prefix = rule.nowildcard_len;
    if pattern.first() == Some(&b'/') {
        pattern = &pattern[1..];
        patternlen -= 1;
        prefix = prefix.saturating_sub(1);
    }
    let baselen = base.len();
    if pathname.len() < baselen + 1
        || (baselen > 0 && pathname[baselen] != b'/')
        || !same_prefix(pathname, base, baselen, ignore_case)
    {
        return false;
    }
    let mut namelen = if baselen > 0 { pathname.len() - baselen - 1 } else { pathname.len() };
    let mut name = &pathname[pathname.len() - namelen..];
    if prefix > 0 {
        if prefix > namelen || !same_prefix(pattern, name, prefix, ignore_case) {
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
    wildmatch::matches(&pattern[..patternlen], &name[..namelen], WildFlags {
        ignore_case,
        pathname: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(content: &[u8]) -> Vec<Rule> {
        parse_rules(content, b".gitignore".to_vec(), Vec::new())
    }

    fn matched<'a>(rules: &'a [Rule], path: &'a [u8], is_dir: bool) -> Option<&'a Rule> {
        last_match_in(rules, path, is_dir, false)
    }

    #[test]
    fn trailing_spaces_are_trimmed_unless_escaped() {
        assert_eq!(trim_trailing_spaces(b"foo   "), b"foo");
        assert_eq!(trim_trailing_spaces(b"foo\\ \\ "), b"foo\\ \\ ");
        assert_eq!(trim_trailing_spaces(b"foo\\ \\  "), b"foo\\ \\ ");
        assert_eq!(trim_trailing_spaces(b"foo \\"), b"foo \\");
    }

    #[test]
    fn basename_patterns_and_negation_follow_last_match() {
        let list = rules(b"*.log\n!keep.log\nbuild/\n");
        assert!(matched(&list, b"debug.log", false).is_some_and(|rule| !rule.negative));
        assert!(matched(&list, b"keep.log", false).is_some_and(|rule| rule.negative));
        assert!(matched(&list, b"build", true).is_some());
        assert!(matched(&list, b"build", false).is_none());
        assert!(matched(&list, b"a/debug.log", false).is_some());
        assert!(matched(&list, b"a/build", true).is_some());
        assert!(matched(&list, b"a/buildx", true).is_none());
    }

    #[test]
    fn anchored_patterns_match_from_the_file_directory() {
        let root = rules(b"/git/\n");
        assert!(matched(&root, b"git", true).is_some());
        assert!(matched(&root, b"git-foo", true).is_none());
        assert!(matched(&root, b"git-foo/bar", false).is_none());

        let unanchored = rules(b"git/\n");
        assert!(matched(&unanchored, b"git", true).is_some());
        assert!(matched(&unanchored, b"a/git", true).is_some());
        assert!(matched(&unanchored, b"gitx", true).is_none());

        let nested = parse_rules(b"*three\n", b"a/.gitignore".to_vec(), b"a".to_vec());
        assert!(matched(&nested, b"a/3-three", false).is_some());
        assert!(matched(&nested, b"a/three-not-this-one", false).is_none());
    }

    #[test]
    fn double_star_and_negated_subdirectories_decide_as_in_git() {
        let list = rules(b"data/**\n!data/**/\n!data/**/*.txt\n");
        assert!(matched(&list, b"data/file", false).is_some_and(|rule| !rule.negative));
        assert!(matched(&list, b"data/data1/file1", false).is_some_and(|rule| !rule.negative));
        assert!(matched(&list, b"data/data1/file1.txt", false).is_some_and(|rule| rule.negative));
        assert!(matched(&list, b"data/data1", true).is_some_and(|rule| rule.negative));

        let stars = rules(b"foo**/bar\n");
        assert!(matched(&stars, b"foo/bar", false).is_some());
        assert!(matched(&stars, b"foobar", false).is_none());
    }

    #[test]
    fn ignore_case_folds_ascii() {
        let list = rules(b"Build/\n*.LOG\n");
        assert!(last_match_in(&list, b"build", true, true).is_some());
        assert!(last_match_in(&list, b"build", true, false).is_none());
        assert!(last_match_in(&list, b"debug.log", false, true).is_some());
    }

    #[test]
    fn escapes_and_bom_are_handled() {
        let list = rules(b"\xef\xbb\xbfwhitespace/trailing\\ \\ \n");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].line_number, 1);
        assert!(matched(&list, b"whitespace/trailing  ", false).is_some());
        let comments = rules(b"# one\n\n!on*\n");
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].line_number, 3);
        assert_eq!(IgnoreMatch::from(&comments[0]).displayed_pattern(), b"!on*");
    }
}
