//! `.gitignore` and exclude files: parsing patterns and deciding whether a path is ignored.
//!
//! Ported from upstream Git `dir.c` (`parse_path_pattern`, `match_basename`, `match_pathname`,
//! `last_matching_pattern`, `prep_exclude`, `add_patterns`, `setup_standard_excludes`) and
//! `builtin/check-ignore.c`, with the per-directory state shaped like Grit `ignore.rs`.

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
    /// One-based line number in the source file; 0 for command-line patterns.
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

/// What `lstat` or the index says a path is. Upstream `DT_*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dtype {
    Unknown,
    File,
    Dir,
    Symlink,
}

impl Dtype {
    /// Upstream `ce_to_dtype`: what an index entry's mode stands for.
    pub fn from_mode(mode: Mode) -> Self {
        if matches!(mode, Mode::FILE | Mode::EXECUTABLE) {
            Self::File
        } else if mode.is_directory() || mode == Mode::GITLINK {
            Self::Dir
        } else if mode.is_symlink() {
            Self::Symlink
        } else {
            Self::Unknown
        }
    }
}

/// Pattern lists of the three upstream groups; a list holds the rules of one source.
#[derive(Clone, Debug, Default)]
struct PatternLists {
    cmdl: Vec<Vec<Rule>>,
    dirs: Vec<Vec<Rule>>,
    file: Vec<Vec<Rule>>,
}

#[derive(Clone, Copy, Debug)]
struct StackEntry {
    baselen: usize,
    exclude_ix: usize,
}

enum Loaded {
    Empty,
    Content(Vec<u8>),
    Failed,
}

/// Evaluates exclude rules for paths relative to one worktree, with the three groups of
/// pattern lists and the per-directory state upstream `dir_struct` keeps.
pub(crate) struct Excludes<'a> {
    work_tree: Option<PathBuf>,
    ignore_case: bool,
    global_excludes: Option<(Vec<u8>, PathBuf)>,
    info_exclude: (Vec<u8>, PathBuf),
    index: Option<&'a Index>,
    odb: Option<&'a Odb>,
    notices: Notices,
    lists: PatternLists,
    exclude_per_dir: Option<Vec<u8>>,
    exclude_stack: Vec<StackEntry>,
    basebuf: Vec<u8>,
    pattern: Option<IgnoreMatch>,
}

impl<'a> Excludes<'a> {
    pub(crate) fn new(
        environment: &Environment,
        repository: &Repository,
        index: Option<&'a Index>,
        odb: Option<&'a Odb>,
        notices: &Notices,
    ) -> Result<Self> {
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        let global_excludes = global_excludes_path(environment, repository)?;
        let info_display = repository.setup.common_dir.join("info/exclude");
        let info_exclude = (
            info_display.as_os_str().as_bytes().to_vec(),
            repository.common_dir.join("info/exclude"),
        );
        Ok(Self {
            work_tree: repository.work_tree.clone(),
            ignore_case,
            global_excludes,
            info_exclude,
            index,
            odb,
            notices: notices.clone(),
            lists: PatternLists::default(),
            exclude_per_dir: None,
            exclude_stack: Vec::new(),
            basebuf: Vec::new(),
            pattern: None,
        })
    }

    pub(crate) fn set_exclude_per_directory(&mut self, name: Option<Vec<u8>>) {
        self.exclude_per_dir = name;
    }

    pub(crate) fn exclude_per_directory(&self) -> Option<&[u8]> {
        self.exclude_per_dir.as_deref()
    }

    /// Upstream `add_pattern(list, EXC_CMDL, "--exclude option")` and `add_pattern` for each
    /// command-line `--exclude` pattern.
    pub(crate) fn add_command_line_pattern(&mut self, pattern: &[u8]) {
        if self.lists.cmdl.is_empty() {
            self.lists.cmdl.push(Vec::new());
        }
        let list = &mut self.lists.cmdl[0];
        list.push(parse_pattern(pattern, b"--exclude option".to_vec(), Vec::new(), 0));
    }

    /// Upstream `add_patterns_from_file`: a file named by `-X`, whose failure is fatal.
    pub(crate) fn add_exclude_file(&mut self, fname: &[u8]) -> Result<()> {
        let display = fname.to_vec();
        let path = self.join_work_tree(fname);
        let loaded = self.read_pattern_file(&path, &display, false, false);
        match loaded {
            Loaded::Failed => Err(Error::fatal(message([
                &"cannot use " as _,
                &display as _,
                &" as an exclude file" as _,
            ]))),
            Loaded::Empty => {
                self.lists.file.push(Vec::new());
                Ok(())
            }
            Loaded::Content(content) => {
                self.lists.file.push(parse_rules(&content, display, Vec::new()));
                Ok(())
            }
        }
    }

    /// Upstream `setup_standard_excludes`: `core.excludesFile` then `.git/info/exclude` as
    /// fallback files, and `.gitignore` per directory.
    pub(crate) fn setup_standard_excludes(&mut self) -> Result<()> {
        self.exclude_per_dir = Some(b".gitignore".to_vec());
        if let Some((display, path)) = self.global_excludes.clone()
            && accessible(&path, &display, &self.notices)
        {
            self.push_standard_file(&path, &display)?;
        }
        let (display, path) = self.info_exclude.clone();
        if accessible(&path, &display, &self.notices) {
            self.push_standard_file(&path, &display)?;
        }
        Ok(())
    }

    fn push_standard_file(&mut self, path: &Path, display: &[u8]) -> Result<()> {
        match self.read_pattern_file(path, display, false, false) {
            Loaded::Failed => Err(Error::fatal(message([
                &"cannot use " as _,
                &display as _,
                &" as an exclude file" as _,
            ]))),
            Loaded::Empty => {
                self.lists.file.push(Vec::new());
                Ok(())
            }
            Loaded::Content(content) => {
                self.lists.file.push(parse_rules(&content, display.to_vec(), Vec::new()));
                Ok(())
            }
        }
    }

    fn join_work_tree(&self, path: &[u8]) -> PathBuf {
        match &self.work_tree {
            Some(root) => root.join(OsStr::from_bytes(path)),
            None => PathBuf::from(OsStr::from_bytes(path)),
        }
    }

    /// Upstream `dir_struct.exclude_stack` and `prep_exclude`.
    fn prep_exclude(&mut self, base: &[u8], baselen: usize) -> Result<()> {
        while let Some(&stk) = self.exclude_stack.last() {
            let matches = stk.baselen <= baselen
                && base.len() >= stk.baselen
                && self.basebuf.starts_with(&base[..stk.baselen]);
            if matches {
                break;
            }
            if self.exclude_stack.pop().is_none() {
                break;
            }
            self.pattern = None;
            if self.lists.dirs.len() > stk.exclude_ix {
                self.lists.dirs.truncate(stk.exclude_ix);
            }
        }
        if self.pattern.is_some() {
            return Ok(());
        }
        let mut current: i64 = self.exclude_stack.last().map_or(-1, |stk| stk.baselen as i64);
        self.basebuf.truncate(if current < 0 { 0 } else { current as usize });
        while current < baselen as i64 {
            let stk_baselen = if current < 0 {
                0
            } else {
                let current_len = current as usize;
                let start = current_len + 1;
                let Some(slash) = base.get(start..).and_then(|rest| rest.iter().position(|&byte| byte == b'/'))
                else {
                    return Err(Error::fatal("oops in prep_exclude"));
                };
                let end = start + slash + 1;
                self.basebuf.extend_from_slice(&base[current_len..end]);
                end
            };
            let exclude_ix = self.lists.dirs.len();
            self.lists.dirs.push(Vec::new());
            if stk_baselen > 0 {
                let dir = self.basebuf[..stk_baselen - 1].to_vec();
                let mut dtype = Dtype::Dir;
                if let Some(matched) = self.last_match_from_lists(&dir, &mut dtype)
                    && !matched.negative
                {
                    self.pattern = Some(matched);
                    self.exclude_stack.push(StackEntry { baselen: stk_baselen, exclude_ix });
                    return Ok(());
                }
            }
            if let Some(name) = self.exclude_per_dir.clone() {
                let mut source = self.basebuf[..stk_baselen].to_vec();
                source.extend_from_slice(&name);
                let dir_base = if stk_baselen == 0 {
                    Vec::new()
                } else {
                    self.basebuf[..stk_baselen - 1].to_vec()
                };
                let path = self.join_work_tree(&source);
                let rules = match self.read_pattern_file(&path, &source, true, true) {
                    Loaded::Empty | Loaded::Failed => Vec::new(),
                    Loaded::Content(content) => parse_rules(&content, source.clone(), dir_base),
                };
                self.lists.dirs[exclude_ix] = rules;
            }
            self.exclude_stack.push(StackEntry { baselen: stk_baselen, exclude_ix });
            current = stk_baselen as i64;
        }
        self.basebuf.truncate(baselen);
        Ok(())
    }

    /// Upstream `last_matching_pattern`: the pattern that decides `pathname`, including a
    /// negated one, or `None` when no rule matches.
    pub(crate) fn last_matching_pattern(&mut self, pathname: &[u8], dtype: Dtype) -> Result<Option<IgnoreMatch>> {
        let baselen = pathname.iter().rposition(|&byte| byte == b'/').map_or(0, |at| at + 1);
        self.prep_exclude(pathname, baselen)?;
        if let Some(pattern) = &self.pattern {
            return Ok(Some(pattern.clone()));
        }
        let mut dtype = dtype;
        Ok(self.last_match_from_lists(pathname, &mut dtype))
    }

    /// Upstream `is_excluded`.
    pub(crate) fn is_excluded(&mut self, pathname: &[u8], dtype: Dtype) -> Result<bool> {
        Ok(self.last_matching_pattern(pathname, dtype)?.is_some_and(|matched| !matched.negative))
    }

    fn last_match_from_lists(&self, pathname: &[u8], dtype: &mut Dtype) -> Option<IgnoreMatch> {
        for group in [&self.lists.cmdl, &self.lists.dirs, &self.lists.file] {
            for rules in group.iter().rev() {
                if let Some(rule) = self.last_rule(rules, pathname, dtype) {
                    return Some(IgnoreMatch::from(rule));
                }
            }
        }
        None
    }

    fn last_rule<'r>(&self, rules: &'r [Rule], pathname: &[u8], dtype: &mut Dtype) -> Option<&'r Rule> {
        if rules.is_empty() {
            return None;
        }
        if *dtype == Dtype::Unknown && rules.iter().any(|rule| rule.must_be_dir) {
            *dtype = self.resolve_dtype(*dtype, pathname);
        }
        let is_dir = *dtype == Dtype::Dir;
        last_match_in(rules, pathname, is_dir, self.ignore_case)
    }

    /// Upstream `resolve_dtype`: the index when entries are up to date, then `lstat`.
    fn resolve_dtype(&self, dtype: Dtype, path: &[u8]) -> Dtype {
        resolve_dtype(self.index, self.work_tree.as_deref(), dtype, path)
    }

    /// Upstream `add_patterns`: read a pattern file, or, when `allow_index` is set and the file
    /// cannot be opened, the blob of a skip-worktree index entry of the same name.
    fn read_pattern_file(&self, path: &Path, display: &[u8], nofollow: bool, allow_index: bool) -> Loaded {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        if nofollow {
            options.custom_flags(libc::O_NOFOLLOW);
        }
        match options.open(path) {
            Ok(mut file) => {
                let Ok(metadata) = file.metadata() else {
                    return self.skip_worktree_patterns(display, allow_index);
                };
                if metadata.len() == 0 {
                    return Loaded::Empty;
                }
                if metadata.len() > MAX_PATTERN_FILE_SIZE {
                    self.notices.warning(message([
                        &"ignoring excessively large pattern file: " as _,
                        &display as _,
                    ]));
                    return Loaded::Failed;
                }
                if !metadata.is_file() {
                    return if allow_index { Loaded::Empty } else { Loaded::Failed };
                }
                let mut content = Vec::new();
                if file.read_to_end(&mut content).is_err() {
                    return Loaded::Failed;
                }
                Loaded::Content(content)
            }
            Err(error) => {
                if !matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
                    let reason = errno_text(&error);
                    self.notices.warning(message([
                        &"unable to access '" as _,
                        &display as _,
                        &format!("': {reason}") as _,
                    ]));
                }
                self.skip_worktree_patterns(display, allow_index)
            }
        }
    }

    /// Upstream `read_skip_worktree_file_from_index`: a pattern file that is not in the worktree
    /// is read from the index when marked skip-worktree.
    fn skip_worktree_patterns(&self, display: &[u8], allow_index: bool) -> Loaded {
        if !allow_index {
            return Loaded::Failed;
        }
        let (Some(index), Some(odb)) = (self.index, self.odb) else {
            return Loaded::Empty;
        };
        let entry = match index.find(display, Stage::Merged) {
            Ok(Some(entry)) => entry,
            _ => return Loaded::Empty,
        };
        if !entry.skip_worktree {
            return Loaded::Empty;
        }
        let object = match odb.read(&entry.oid) {
            Ok(Some(object)) => object,
            Ok(None) | Err(_) => return Loaded::Empty,
        };
        if object.kind != ObjectKind::Blob || object.data.is_empty() {
            return Loaded::Empty;
        }
        let mut content = object.data;
        if content.last() != Some(&b'\n') {
            content.push(b'\n');
        }
        if content.len() as u64 > MAX_PATTERN_FILE_SIZE {
            self.notices.warning(message([
                &"ignoring excessively large pattern file: " as _,
                &display as _,
            ]));
            return Loaded::Empty;
        }
        Loaded::Content(content)
    }
}

/// Upstream `resolve_dtype`: the index when entries are up to date, then `lstat`.
pub(crate) fn resolve_dtype(index: Option<&Index>, work_tree: Option<&Path>, dtype: Dtype, path: &[u8]) -> Dtype {
    if dtype != Dtype::Unknown {
        return dtype;
    }
    let dtype = get_index_dtype(index, path);
    if dtype != Dtype::Unknown {
        return dtype;
    }
    let full = match work_tree {
        Some(root) => root.join(OsStr::from_bytes(path)),
        None => PathBuf::from(OsStr::from_bytes(path)),
    };
    let Ok(meta) = fs::symlink_metadata(full) else {
        return Dtype::Unknown;
    };
    if meta.is_file() {
        Dtype::File
    } else if meta.is_dir() {
        Dtype::Dir
    } else if meta.is_symlink() {
        Dtype::Symlink
    } else {
        Dtype::Unknown
    }
}

/// Upstream `get_index_dtype`: a file entry at `path` when it is up to date, or an up-to-date
/// entry below it for a directory.
fn get_index_dtype(index: Option<&Index>, path: &[u8]) -> Dtype {
    let Some(index) = index else { return Dtype::Unknown };
    let entries = index.entries();
    if let Some(entry) = entries.iter().find(|entry| entry.path.as_slice() == path) {
        if !entry.uptodate {
            return Dtype::Unknown;
        }
        return if entry.mode == Mode::GITLINK { Dtype::Dir } else { Dtype::File };
    }
    let mut position = partition_point(entries, path);
    if position < entries.len()
        && entries[position].path.as_slice() == path
        && entries[position].stage == Stage::Merged
    {
        return Dtype::Unknown;
    }
    while position < entries.len() {
        let entry = &entries[position];
        position += 1;
        if entry.path.len() < path.len() || &entry.path[..path.len()] != path {
            break;
        }
        let byte = entry.path.get(path.len()).copied().unwrap_or(0);
        if byte > b'/' {
            break;
        }
        if byte < b'/' {
            continue;
        }
        if !entry.uptodate {
            break;
        }
        return Dtype::Dir;
    }
    Dtype::Unknown
}

/// The position where the merged entry of `path` is or would be, by path and stage.
fn partition_point(entries: &[crate::index::Entry], path: &[u8]) -> usize {
    entries.partition_point(|entry| (entry.path.as_slice(), entry.stage) < (path, Stage::Merged))
}

/// Evaluates ignore rules for paths relative to one worktree, caching per-directory files.
/// `check-ignore` reads paths through this wrapper.
pub struct IgnoreMatcher<'a> {
    excludes: Excludes<'a>,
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
        if repository.work_tree.is_none() {
            return Err(Error::fatal("this operation must be run in a work tree"));
        }
        let mut excludes = Excludes::new(environment, repository, index, odb, notices)?;
        excludes.setup_standard_excludes()?;
        Ok(Self { excludes })
    }

    /// The last pattern matching `path`, relative to the worktree root, including a negated
    /// one. `None` when no rule matches.
    pub fn last_matching_pattern(&mut self, path: &[u8]) -> Result<Option<IgnoreMatch>> {
        self.excludes.last_matching_pattern(path, Dtype::Unknown)
    }

    /// Whether `path` is ignored: a matching rule decides and is not negated.
    pub fn is_excluded(&mut self, path: &[u8]) -> Result<bool> {
        self.excludes.is_excluded(path, Dtype::Unknown)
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
    use crate::odb::tests::Fixture;
    use crate::oid::HashKind;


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
    #[test]
    fn excludes_follow_the_groups_and_per_directory_stack() {
        let fixture = Fixture::new("ignore-excludes", HashKind::Sha1);
        let root = fixture.root().to_owned();
        fixture.file("info/exclude", "*.tmp\n");
        fs::write(root.join(".gitignore"), "dir/\n*.log\n!keep.log\nbuild/\n").unwrap();
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("dir/.gitignore"), "!inner.txt\n").unwrap();
        fs::write(root.join("sub/.gitignore"), "!subkeep.log\n").unwrap();
        fs::write(root.join("sub/.myignore"), "hidden\n").unwrap();
        fs::write(root.join("excludes"), "!x.tmp\n").unwrap();
        let notices = Notices::default();
        let mut excludes =
            Excludes::new(&fixture.environment, &fixture.repository, None, None, &notices).unwrap();
        excludes.setup_standard_excludes().unwrap();
        excludes.add_exclude_file(b"excludes").unwrap();

        assert!(excludes.is_excluded(b"a.tmp", Dtype::File).unwrap());
        assert!(!excludes.is_excluded(b"x.tmp", Dtype::File).unwrap());
        assert!(excludes.is_excluded(b"a.log", Dtype::File).unwrap());
        assert!(!excludes.is_excluded(b"keep.log", Dtype::File).unwrap());
        assert!(!excludes.is_excluded(b"sub/subkeep.log", Dtype::File).unwrap());
        assert!(excludes.is_excluded(b"dir", Dtype::Dir).unwrap());
        assert!(!excludes.is_excluded(b"dir", Dtype::File).unwrap());
        assert!(excludes.is_excluded(b"build", Dtype::Dir).unwrap());
        assert!(!excludes.is_excluded(b"build", Dtype::File).unwrap());
        assert!(excludes.is_excluded(b"dir/inner.txt", Dtype::File).unwrap());

        excludes.add_command_line_pattern(b"!a.tmp");
        assert!(!excludes.is_excluded(b"a.tmp", Dtype::File).unwrap());

        excludes.set_exclude_per_directory(Some(b".myignore".to_vec()));
        assert!(excludes.is_excluded(b"sub/hidden", Dtype::File).unwrap());
        assert_eq!(
            excludes.add_exclude_file(b"nope").unwrap_err(),
            Error::fatal("cannot use nope as an exclude file")
        );
    }

}
