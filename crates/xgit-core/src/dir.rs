//! Walking the worktree to find untracked and ignored paths.
//!
//! Ported from upstream Git `dir.c` (`fill_directory`, `read_directory`, `treat_path`,
//! `treat_directory`, `treat_leading_path`, `read_directory_recursive`, `simplify_away`) and
//! `setup.c` (`is_nonbare_repository_dir`, `read_gitfile_gently`, `is_git_directory`), with
//! the exclude pattern groups in `xgit_core::ignore`.

use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::Access;

use crate::convert::Precompose;
use crate::ctype;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::ignore::{Dtype, Excludes};
use crate::index::{Entry, Index, Stage};
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::pathspec::{AttrLookup, Item as PathspecItem, Magic, Match, Pathspec};
use crate::repository::Repository;
use crate::tree::Mode;
use crate::{Error, Result};

/// The flags of upstream `dir_struct.flags` that this traversal uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags(u32);

impl Flags {
    /// Upstream `DIR_SHOW_IGNORED`: return ignored paths in the entries list.
    pub const SHOW_IGNORED: Self = Self(1 << 0);
    /// Upstream `DIR_SHOW_OTHER_DIRECTORIES`: show untracked directories as names only.
    pub const SHOW_OTHER_DIRECTORIES: Self = Self(1 << 1);
    /// Upstream `DIR_HIDE_EMPTY_DIRECTORIES`: leave out empty untracked directories.
    pub const HIDE_EMPTY_DIRECTORIES: Self = Self(1 << 2);
    /// Upstream `DIR_COLLECT_KILLED_ONLY`: only paths that the index would replace.
    pub const COLLECT_KILLED_ONLY: Self = Self(1 << 3);

    /// Whether every flag of `other` is set.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Sets the flags of `other`.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// Clears the flags of `other`.
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// Sets or clears the flags of `other`.
    pub fn set(&mut self, other: Self, on: bool) {
        if on {
            self.insert(other);
        } else {
            self.remove(other);
        }
    }
}

/// One path that the traversal found. A directory ends in `/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// Path relative to the worktree root.
    pub name: Vec<u8>,
}

/// A directory traversal over one worktree, with the exclude rules in effect.
#[derive(Debug)]
pub struct Dir<'a> {
    pub flags: Flags,
    entries: Vec<DirEntry>,
    excludes: Excludes<'a>,
    index: &'a Index,
    work_tree: Option<PathBuf>,
    git_dir: PathBuf,
    ignore_case: bool,
    precompose: Precompose,
    notices: Notices,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PathTreatment {
    None,
    Recurse,
    Excluded,
    Untracked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExistStatus {
    Nonexistent,
    Directory,
    Gitdir,
}

impl<'a> Dir<'a> {
    /// A traversal with no flags and no exclude rules yet.
    pub fn new(
        environment: &Environment,
        repository: &Repository,
        index: &'a Index,
        odb: Option<&'a Odb>,
        notices: &Notices,
    ) -> Result<Self> {
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        Ok(Self {
            flags: Flags::default(),
            entries: Vec::new(),
            excludes: Excludes::new(environment, repository, Some(index), odb, notices)?,
            index,
            work_tree: repository.work_tree.clone(),
            git_dir: repository.git_dir.clone(),
            ignore_case,
            precompose: Precompose::from_config(&repository.config)?,
            notices: notices.clone(),
        })
    }

    /// Upstream `add_pattern(list, EXC_CMDL, "--exclude option")` for a `-x` pattern.
    pub fn add_command_line_pattern(&mut self, pattern: &[u8]) {
        self.excludes.add_command_line_pattern(pattern);
    }

    /// Upstream `add_patterns_from_file`: the file of `-X`, whose failure is fatal.
    pub fn add_exclude_file(&mut self, fname: &[u8]) -> Result<()> {
        self.excludes.add_exclude_file(fname)
    }

    /// Upstream `setup_standard_excludes`: `core.excludesFile`, `info/exclude` and `.gitignore`.
    pub fn setup_standard_excludes(&mut self) -> Result<()> {
        self.excludes.setup_standard_excludes()
    }

    /// Sets the per-directory exclude file name, or clears it.
    pub fn set_exclude_per_directory(&mut self, name: Option<Vec<u8>>) {
        self.excludes.set_exclude_per_directory(name);
    }

    /// The per-directory exclude file name in effect, if any.
    pub fn exclude_per_directory(&self) -> Option<&[u8]> {
        self.excludes.exclude_per_directory()
    }

    /// Upstream `is_excluded` for a path relative to the worktree root.
    pub fn is_excluded(&mut self, pathname: &[u8], dtype: Dtype) -> Result<bool> {
        self.excludes.is_excluded(pathname, dtype)
    }

    /// The paths found by [`Self::fill_directory`], sorted by name.
    pub fn entries(&self) -> &[DirEntry] {
        &self.entries
    }

    fn join_work_tree(&self, path: &[u8]) -> PathBuf {
        match &self.work_tree {
            Some(root) => root.join(std::ffi::OsStr::from_bytes(path)),
            None => PathBuf::from(std::ffi::OsStr::from_bytes(path)),
        }
    }

    fn index_file_exists(&self, path: &[u8], ignore_case: bool) -> Option<&Entry> {
        index_file_exists(self.index, path, ignore_case)
    }

    fn index_dir_exists(&self, dirname: &[u8]) -> bool {
        self.index.entries().iter().any(|entry| {
            entry.path.len() > dirname.len()
                && entry.path[dirname.len()] == b'/'
                && entry.path[..dirname.len()].eq_ignore_ascii_case(dirname)
        })
    }

    fn directory_exists_in_index(&self, dirname: &[u8]) -> ExistStatus {
        if self.ignore_case {
            if self.index_dir_exists(dirname) {
                return ExistStatus::Directory;
            }
            if self.index_file_exists(dirname, true).is_some_and(|entry| entry.mode == Mode::GITLINK) {
                return ExistStatus::Gitdir;
            }
            return ExistStatus::Nonexistent;
        }
        let entries = self.index.entries();
        let mut position = partition_point(entries, dirname);
        while position < entries.len() {
            let entry = &entries[position];
            position += 1;
            if entry.path.len() < dirname.len() || &entry.path[..dirname.len()] != dirname {
                break;
            }
            let endchar = entry.path.get(dirname.len()).copied().unwrap_or(0);
            if endchar > b'/' {
                break;
            }
            if endchar == b'/' {
                return ExistStatus::Directory;
            }
            if endchar == 0 && entry.mode == Mode::GITLINK {
                return ExistStatus::Gitdir;
            }
        }
        ExistStatus::Nonexistent
    }

    fn is_directory(&self, path: &[u8]) -> bool {
        fs::metadata(self.join_work_tree(path)).is_ok_and(|meta| meta.is_dir())
    }

    fn has_symlink_leading_path(&self, path: &[u8]) -> bool {
        for (at, _) in path.iter().enumerate().filter(|&(at, &byte)| at > 0 && byte == b'/') {
            match fs::symlink_metadata(self.join_work_tree(&path[..at])) {
                Ok(meta) if meta.is_dir() => {}
                Ok(meta) => return meta.is_symlink(),
                Err(_) => return false,
            }
        }
        false
    }

    fn dir_match(&self, pathspec: &Pathspec, dirname: &[u8], attrs: Option<AttrLookup<'_>>) -> Result<Match> {
        pathspec.match_leading_pathspec_with_attrs(dirname, 0, None, false, attrs)
    }

    fn only_directories(&self, pathspec: Option<&Pathspec>, path: &[u8]) -> bool {
        let Some(pathspec) = pathspec else { return false };
        if pathspec.items.is_empty() {
            return false;
        }
        for item in &pathspec.items {
            let len = item.nowildcard_len.min(path.len());
            if ps_prefix_equal(item, &item.pattern, path, len) {
                return false;
            }
        }
        true
    }

    /// Upstream `fill_directory`: walks from the pathspec's common prefix and returns that
    /// prefix's length.
    pub fn fill_directory(&mut self, pathspec: &Pathspec) -> Result<usize> {
        self.fill_directory_with_attrs(pathspec, None)
    }

    /// Like [`Self::fill_directory`], testing `:(attr:...)` pathspec conditions against `attrs`.
    pub fn fill_directory_with_attrs(
        &mut self,
        pathspec: &Pathspec,
        attrs: Option<AttrLookup<'_>>,
    ) -> Result<usize> {
        let prefix = pathspec.common_prefix();
        let prefix_len = prefix.map_or(0, <[u8]>::len);
        let path = prefix.unwrap_or(&[]).to_vec();
        self.read_directory(&path, prefix_len, Some(pathspec), attrs)?;
        Ok(prefix_len)
    }

    /// Upstream `read_directory`.
    fn read_directory(
        &mut self,
        path: &[u8],
        len: usize,
        pathspec: Option<&Pathspec>,
        attrs: Option<AttrLookup<'_>>,
    ) -> Result<usize> {
        let path = &path[..len];
        if self.has_symlink_leading_path(path) {
            return Ok(self.entries.len());
        }
        if len == 0 || self.treat_leading_path(path, pathspec, attrs)? {
            self.read_directory_recursive(path, len, false, false, pathspec, attrs)?;
        }
        self.entries.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(self.entries.len())
    }

    fn read_directory_recursive(
        &mut self,
        base: &[u8],
        baselen: usize,
        check_only: bool,
        stop_at_first_file: bool,
        pathspec: Option<&Pathspec>,
        attrs: Option<AttrLookup<'_>>,
    ) -> Result<PathTreatment> {
        let mut dir_state = PathTreatment::None;
        let base_path = base[..baselen].to_vec();
        let fs_path = self.join_work_tree(&base_path);
        let shown = if baselen == 0 { b".".to_vec() } else { base_path.clone() };
        let listing = match fs::read_dir(&fs_path) {
            Ok(listing) => listing,
            Err(error) => {
                let reason = errno_text(&error);
                self.notices.warning(message([
                    &"could not open directory '" as _,
                    &shown as _,
                    &format!("': {reason}") as _,
                ]));
                return Ok(dir_state);
            }
        };
        for entry in listing {
            let Ok(entry) = entry else { continue };
            let name = self.precompose.bytes(entry.file_name().as_bytes());
            if name == b"." || name == b".." {
                continue;
            }
            let raw_dtype = match entry.file_type() {
                Ok(kind) if kind.is_dir() => Dtype::Dir,
                Ok(kind) if kind.is_file() => Dtype::File,
                Ok(kind) if kind.is_symlink() => Dtype::Symlink,
                _ => Dtype::Unknown,
            };
            let (mut state, path) =
                self.treat_path(&name, raw_dtype, &base_path, baselen, pathspec, attrs)?;
            if state > dir_state {
                dir_state = state;
            }
            if state == PathTreatment::Recurse {
                let subdir_state = self.read_directory_recursive(
                    &path,
                    path.len(),
                    check_only,
                    stop_at_first_file,
                    pathspec,
                    attrs,
                )?;
                if subdir_state > dir_state {
                    dir_state = subdir_state;
                }
                if let Some(pathspec) = pathspec
                    && !pathspec
                        .match_pathspec_with_attrs(&path, 0, None, false, attrs)?
                        .is_matched()
                {
                    state = PathTreatment::None;
                }
            }
            if check_only {
                if stop_at_first_file && dir_state >= PathTreatment::Excluded {
                    dir_state = PathTreatment::Excluded;
                    break;
                }
                if dir_state == PathTreatment::Untracked {
                    break;
                }
                continue;
            }
            self.add_path_to_appropriate_result_list(&path, state);
        }
        Ok(dir_state)
    }

    fn add_path_to_appropriate_result_list(&mut self, path: &[u8], state: PathTreatment) {
        match state {
            PathTreatment::Excluded if self.flags.contains(Flags::SHOW_IGNORED) => self.dir_add_name(path),
            PathTreatment::Untracked if !self.flags.contains(Flags::SHOW_IGNORED) => self.dir_add_name(path),
            _ => {}
        }
    }

    fn dir_add_name(&mut self, pathname: &[u8]) {
        if self.index_file_exists(pathname, self.ignore_case).is_some() {
            return;
        }
        self.entries.push(DirEntry { name: pathname.to_vec() });
    }
}

/// Upstream `read-cache.c` `index_name_is_other`: whether the index has nothing at `name`,
/// neither as an entry nor as a directory with entries below. A trailing slash is ignored.
pub fn index_name_is_other(index: &Index, name: &[u8]) -> Result<bool> {
    let name = name.strip_suffix(b"/").unwrap_or(name);
    Ok(index.stages(name)?.is_empty())
}

fn partition_point(entries: &[Entry], path: &[u8]) -> usize {
    entries.partition_point(|entry| (entry.path.as_slice(), entry.stage) < (path, Stage::Merged))
}

fn index_file_exists<'a>(index: &'a Index, path: &[u8], ignore_case: bool) -> Option<&'a Entry> {
    index.entries().iter().find(|entry| {
        if ignore_case {
            entry.path.eq_ignore_ascii_case(path)
        } else {
            entry.path == path
        }
    })
}

fn ps_prefix_equal(item: &PathspecItem, left: &[u8], right: &[u8], count: usize) -> bool {
    let ignore_case = item.magic.contains(Magic::ICASE);
    for index in 0..count {
        let left = left.get(index).copied().unwrap_or(0);
        let right = right.get(index).copied().unwrap_or(0);
        if left == right {
            continue;
        }
        if ignore_case && left.eq_ignore_ascii_case(&right) {
            continue;
        }
        return false;
    }
    true
}

impl<'a> Dir<'a> {
    /// Upstream `treat_leading_path`: checks each directory component of a common prefix and
    /// says whether the traversal may start recursively below it.
    fn treat_leading_path(
        &mut self,
        path: &[u8],
        pathspec: Option<&Pathspec>,
        attrs: Option<AttrLookup<'_>>,
    ) -> Result<bool> {
        let mut len = path.len();
        while len > 0 && path[len - 1] == b'/' {
            len -= 1;
        }
        if len == 0 {
            return Ok(true);
        }
        let mut state = PathTreatment::None;
        let mut baselen = 0usize;
        let mut current: Vec<u8>;
        loop {
            let prevlen = baselen + usize::from(baselen != 0);
            let start = prevlen.min(len);
            let slash = path[start..len].iter().position(|&byte| byte == b'/');
            baselen = match slash {
                Some(offset) => start + offset,
                None => len,
            };
            let candidate = path[..baselen].to_vec();
            if !self.is_directory(&candidate) {
                current = candidate;
                break;
            }
            let subdir_start = prevlen.min(baselen);
            let subdir = path[subdir_start..baselen].to_vec();
            let (tstate, tpath) = self.treat_path(
                &subdir,
                Dtype::Dir,
                &path[..prevlen.min(len)],
                prevlen.min(len),
                pathspec,
                attrs,
            )?;
            state = tstate;
            current = tpath;
            if state != PathTreatment::Recurse {
                break;
            }
            if len <= baselen {
                break;
            }
        }
        self.add_path_to_appropriate_result_list(&current, state);
        Ok(state == PathTreatment::Recurse)
    }

    /// Upstream `treat_path`.
    fn treat_path(
        &mut self,
        name: &[u8],
        raw_dtype: Dtype,
        base: &[u8],
        baselen: usize,
        pathspec: Option<&Pathspec>,
        attrs: Option<AttrLookup<'_>>,
    ) -> Result<(PathTreatment, Vec<u8>)> {
        let mut path = base[..baselen].to_vec();
        if name == b"." || name == b".." || fspathcmp(name, b".git", self.ignore_case) {
            return Ok((PathTreatment::None, path));
        }
        path.extend_from_slice(name);
        if self.only_directories(pathspec, &path) {
            return Ok((PathTreatment::None, path));
        }
        let dtype = crate::ignore::resolve_dtype(
            Some(self.index),
            self.work_tree.as_deref(),
            raw_dtype,
            &path,
        );
        let has_path_in_index = self.index_file_exists(&path, self.ignore_case).is_some();
        if dtype != Dtype::Dir && has_path_in_index {
            return Ok((PathTreatment::None, path));
        }
        if self.flags.contains(Flags::COLLECT_KILLED_ONLY)
            && dtype == Dtype::Dir
            && !has_path_in_index
            && self.directory_exists_in_index(&path) == ExistStatus::Nonexistent
        {
            return Ok((PathTreatment::None, path));
        }
        let excluded = self.excludes.is_excluded(&path, dtype)?;
        if excluded && !self.flags.contains(Flags::SHOW_IGNORED) {
            return Ok((PathTreatment::Excluded, path));
        }
        match dtype {
            Dtype::Dir => {
                path.push(b'/');
                let state = self.treat_directory(&path, excluded, pathspec, attrs)?;
                Ok((state, path))
            }
            Dtype::File | Dtype::Symlink => {
                if let Some(pathspec) = pathspec
                    && !pathspec
                        .match_pathspec_with_attrs(&path, 0, None, false, attrs)?
                        .is_matched()
                {
                    return Ok((PathTreatment::None, path));
                }
                if excluded {
                    return Ok((PathTreatment::Excluded, path));
                }
                Ok((PathTreatment::Untracked, path))
            }
            Dtype::Unknown => Ok((PathTreatment::None, path)),
        }
    }

    /// Upstream `treat_directory`: whether to ignore a directory, show it as a name, or
    /// descend into it.
    fn treat_directory(
        &mut self,
        dirname: &[u8],
        excluded: bool,
        pathspec: Option<&Pathspec>,
        attrs: Option<AttrLookup<'_>>,
    ) -> Result<PathTreatment> {
        let status = self.directory_exists_in_index(&dirname[..dirname.len() - 1]);
        if status == ExistStatus::Directory {
            return Ok(PathTreatment::Recurse);
        }
        if status == ExistStatus::Gitdir {
            return Ok(PathTreatment::None);
        }
        let mut matches_how = Match::NONE;
        if let Some(pathspec) = pathspec
            && !excluded
        {
            matches_how = self.dir_match(pathspec, dirname, attrs)?;
            if !matches_how.is_matched() {
                return Ok(PathTreatment::None);
            }
        }
        if is_nonbare_repository_dir(self, dirname) {
            let mut dot_git = dirname.to_vec();
            if dot_git.last() != Some(&b'/') {
                dot_git.push(b'/');
            }
            dot_git.extend_from_slice(b".git");
            let real_dirname = real_path(self.join_work_tree(&dot_git))?;
            let real_gitdir = real_path(self.git_dir.clone())?;
            if real_dirname != real_gitdir {
                if let Some(pathspec) = pathspec
                    && !matches_how.is_matched()
                {
                    matches_how = self.dir_match(pathspec, dirname, attrs)?;
                    if !matches_how.is_matched() {
                        return Ok(PathTreatment::None);
                    }
                }
                if matches_how == Match::RECURSIVELY_LEADING_PATHSPEC {
                    return Ok(PathTreatment::None);
                }
                return Ok(if excluded {
                    PathTreatment::Excluded
                } else {
                    PathTreatment::Untracked
                });
            }
        }
        if !self.flags.contains(Flags::SHOW_OTHER_DIRECTORIES) {
            return Ok(PathTreatment::Recurse);
        }
        if matches_how == Match::RECURSIVELY_LEADING_PATHSPEC {
            return Ok(PathTreatment::Recurse);
        }
        if excluded && !self.flags.contains(Flags::HIDE_EMPTY_DIRECTORIES) {
            return Ok(PathTreatment::Excluded);
        }
        if !excluded
            && !self
                .flags
                .contains(Flags::SHOW_IGNORED)
            && !self.flags.contains(Flags::HIDE_EMPTY_DIRECTORIES)
        {
            return Ok(PathTreatment::Untracked);
        }
        let check_only = self.flags.contains(Flags::HIDE_EMPTY_DIRECTORIES);
        let stop_early = check_only && excluded;
        let mut state = self.read_directory_recursive(
            dirname,
            dirname.len(),
            check_only,
            stop_early,
            pathspec,
            attrs,
        )?;
        if state == PathTreatment::None && !self.flags.contains(Flags::HIDE_EMPTY_DIRECTORIES) {
            state = if excluded {
                PathTreatment::Excluded
            } else {
                PathTreatment::Untracked
            };
        }
        Ok(state)
    }
}

fn fspathcmp(left: &[u8], right: &[u8], ignore_case: bool) -> bool {
    if ignore_case {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn real_path(path: PathBuf) -> Result<PathBuf> {
    fs::canonicalize(&path).map_err(|error| {
        Error::fatal(message([
            &"unable to resolve " as _,
            &path.as_os_str() as _,
            &format!(": {error}") as _,
        ]))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitfileError {
    Missing,
    StatFailed,
    IsADirectory,
    NotAFile,
    TooLarge,
    OpenFailed,
    ReadFailed,
    InvalidFormat,
    NoPath,
    NotARepo,
}

/// Upstream `is_nonbare_repository_dir`: whether `dirname` holds a non-bare repository, either
/// as a `.git` directory that looks like one or as a `.git` file naming one.
fn is_nonbare_repository_dir(dir: &Dir<'_>, dirname: &[u8]) -> bool {
    let mut dot_git = dirname.to_vec();
    if dot_git.last() != Some(&b'/') {
        dot_git.push(b'/');
    }
    dot_git.extend_from_slice(b".git");
    let path = dir.join_work_tree(&dot_git);
    let read = read_gitfile_gently(&path);
    let valid_file = read.is_ok();
    let directory = !valid_file && is_git_directory(&path);
    let unreadable = matches!(read, Err(GitfileError::OpenFailed | GitfileError::ReadFailed));
    valid_file || directory || unreadable
}

/// Upstream `read_gitfile_gently`: the git directory that the `.git` file names, checked to
/// look like a repository.
fn read_gitfile_gently(path: &Path) -> std::result::Result<PathBuf, GitfileError> {
    let contents = read_gitfile_raw(path)?;
    let mut resolved = if contents.first() == Some(&b'/') {
        PathBuf::from(OsStr::from_bytes(&contents))
    } else {
        let path_bytes = path.as_os_str().as_bytes();
        match path_bytes.iter().rposition(|&byte| byte == b'/') {
            Some(slash) => {
                let mut joined = path_bytes[..=slash].to_vec();
                joined.extend_from_slice(&contents);
                PathBuf::from(OsStr::from_bytes(&joined))
            }
            None => PathBuf::from(OsStr::from_bytes(&contents)),
        }
    };
    if !is_git_directory(&resolved) {
        return Err(GitfileError::NotARepo);
    }
    resolved = fs::canonicalize(&resolved).map_err(|_| GitfileError::NotARepo)?;
    Ok(resolved)
}

/// Upstream `read_gitfile_raw`: the path after `gitdir: `, without resolving or checking it.
fn read_gitfile_raw(path: &Path) -> std::result::Result<Vec<u8>, GitfileError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Err(GitfileError::Missing);
        }
        Err(_) => return Err(GitfileError::StatFailed),
    };
    if metadata.is_dir() {
        return Err(GitfileError::IsADirectory);
    }
    if !metadata.is_file() {
        return Err(GitfileError::NotAFile);
    }
    if metadata.len() > 1 << 20 {
        return Err(GitfileError::TooLarge);
    }
    let mut file = fs::File::open(path).map_err(|_| GitfileError::OpenFailed)?;
    let mut buffer = Vec::new();
    if file.read_to_end(&mut buffer).is_err() {
        return Err(GitfileError::ReadFailed);
    }
    let expected = metadata.len() as usize;
    if buffer.len() < expected {
        return Err(GitfileError::ReadFailed);
    }
    buffer.truncate(expected);
    if !buffer.starts_with(b"gitdir: ") {
        return Err(GitfileError::InvalidFormat);
    }
    let mut len = buffer.len();
    while len > 0 && matches!(buffer[len - 1], b'\n' | b'\r') {
        len -= 1;
    }
    if len < 9 {
        return Err(GitfileError::NoPath);
    }
    Ok(buffer[8..len].to_vec())
}

/// Upstream `is_git_directory`: a plausible `HEAD`, an object store and `refs`.
fn is_git_directory(path: &Path) -> bool {
    if !is_valid_head(&path.join("HEAD")) {
        return false;
    }
    let common = git_common_dir(path);
    let searchable = |path: &Path| rustix::fs::access(path, Access::EXEC_OK).is_ok();
    searchable(&common.join("objects")) && searchable(&common.join("refs"))
}

/// Upstream `get_common_dir_noenv`: the shared directory that `commondir` names.
fn git_common_dir(git_dir: &Path) -> PathBuf {
    let pointer = git_dir.join("commondir");
    let Ok(text) = fs::read(&pointer) else {
        return git_dir.to_owned();
    };
    let mut end = text.len();
    while end > 0 && matches!(text[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    if end == 0 {
        return git_dir.to_owned();
    }
    let named = Path::new(OsStr::from_bytes(&text[..end]));
    if named.is_absolute() {
        named.to_owned()
    } else {
        git_dir.join(named)
    }
}

/// Upstream `validate_headref`: a symbolic ref to `refs/`, or a detached object id.
fn is_valid_head(path: &Path) -> bool {
    if let Ok(target) = fs::read_link(path) {
        return target.as_os_str().as_bytes().starts_with(b"refs/");
    }
    let mut text = Vec::new();
    let read = fs::File::open(path).and_then(|file| file.take(255).read_to_end(&mut text));
    if read.is_err() {
        return false;
    }
    if let Some(rest) = text.strip_prefix(b"ref:")
        && ctype::trim_start(rest).starts_with(b"refs/")
    {
        return true;
    }
    [HashKind::Sha256, HashKind::Sha1]
        .into_iter()
        .any(|kind| text.get(..kind.hex_len()).is_some_and(|hex| Oid::from_hex(kind, hex).is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::odb::tests::Fixture;
    use crate::oid::HashKind;

    fn names(dir: &Dir<'_>) -> Vec<Vec<u8>> {
        dir.entries().iter().map(|entry| entry.name.clone()).collect()
    }

    #[test]
    fn fill_directory_lists_untracked_paths_sorted_and_by_directories() {
        let fixture = Fixture::new("dir-basic", HashKind::Sha1);
        let root = fixture.root();
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();
        fs::write(root.join("b"), "b").unwrap();
        fs::write(root.join("a"), "a").unwrap();
        fs::write(root.join("dir/file"), "f").unwrap();
        let index = Index::empty(HashKind::Sha1);
        let notices = Notices::default();
        let pathspec = Pathspec::default();
        let mut dir =
            Dir::new(&fixture.environment, &fixture.repository, &index, None, &notices).unwrap();
        dir.fill_directory(&pathspec).unwrap();
        assert_eq!(names(&dir), [&b"a"[..], b"b", b"dir/file"]);

        let mut by_directory =
            Dir::new(&fixture.environment, &fixture.repository, &index, None, &notices).unwrap();
        by_directory.flags.insert(Flags::SHOW_OTHER_DIRECTORIES);
        by_directory.fill_directory(&pathspec).unwrap();
        assert_eq!(names(&by_directory), [&b"a"[..], b"b", b"dir/", b"empty/"]);

        by_directory.flags.insert(Flags::HIDE_EMPTY_DIRECTORIES);
        by_directory.entries.clear();
        by_directory.fill_directory(&pathspec).unwrap();
        assert_eq!(names(&by_directory), [&b"a"[..], b"b", b"dir/"]);
    }

    #[test]
    fn show_ignored_lists_only_paths_matching_excludes() {
        let fixture = Fixture::new("dir-ignored", HashKind::Sha1);
        let root = fixture.root();
        fs::write(root.join(".gitignore"), "dir/\n*.log\n").unwrap();
        fs::create_dir_all(root.join("dir")).unwrap();
        fs::write(root.join("secret.log"), "s").unwrap();
        fs::write(root.join("broken.log"), "b").unwrap();
        fs::write(root.join("dir/inside"), "i").unwrap();
        let index = Index::empty(HashKind::Sha1);
        let notices = Notices::default();
        let pathspec = Pathspec::default();
        let mut dir =
            Dir::new(&fixture.environment, &fixture.repository, &index, None, &notices).unwrap();
        dir.setup_standard_excludes().unwrap();
        dir.add_command_line_pattern(b"!broken.log");
        dir.flags.insert(Flags::SHOW_IGNORED);
        dir.fill_directory(&pathspec).unwrap();
        assert_eq!(names(&dir), [b"dir/inside".to_vec(), b"secret.log".to_vec()]);
    }
}
