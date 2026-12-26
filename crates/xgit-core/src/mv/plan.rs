//! Move rules shared by `git mv`: path prefixes, destination modes, sparse checks and the
//! index ranges of a moved directory. Ported from upstream Git `builtin/mv.c`.

use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::advice::{Advice, Topic};
use crate::environment::Environment;
use crate::error::message;
use crate::index::{Entry, Index, Stage};
use crate::odb::{Notice, Notices};
use crate::repository::Repository;
use crate::sparse::{PatternList, SparseSettings};
use crate::{Error, Result};

/// Upstream `enum update_mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Mode(u8);

impl Mode {
    pub(super) const WORKING_DIRECTORY: Self = Self(1 << 1);
    pub(super) const INDEX: Self = Self(1 << 2);
    pub(super) const SPARSE: Self = Self(1 << 3);
    pub(super) const SKIP_WORKTREE_DIR: Self = Self(1 << 4);
    pub(super) const MOVE_VIA_PARENT_DIR: Self = Self(1 << 5);

    pub(super) fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub(super) fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl std::ops::BitOr for Mode {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone, Debug)]
pub(super) struct MoveItem {
    pub(super) src: Vec<u8>,
    pub(super) dst: Vec<u8>,
    pub(super) mode: Mode,
    pub(super) submodule_gitfile: Option<SubmoduleGitfile>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SubmoduleGitfile {
    /// The submodule's `.git` file names another directory. Upstream `SUBMODULE_WITH_GITDIR`.
    WithGitdir,
    /// The absolute git directory named by the submodule's `.git` file.
    Path(PathBuf),
}

pub(super) struct SparsePaths {
    pub(super) settings: SparseSettings,
    patterns: Option<PatternList>,
}

impl SparsePaths {
    pub(super) fn load(
        repository: &Repository,
        environment: &Environment,
        notices: &Notices,
    ) -> Result<Self> {
        let settings = SparseSettings::from_config(repository, environment)?;
        if !settings.apply_sparse_checkout {
            return Ok(Self { settings, patterns: None });
        }
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        let path = repository.git_dir.join("info/sparse-checkout");
        let patterns =
            PatternList::from_file(&path, settings.core_sparse_checkout_cone, ignore_case, notices)?;
        Ok(Self { settings, patterns })
    }

    pub(super) fn in_sparse(&self, path: &[u8]) -> bool {
        if !self.settings.apply_sparse_checkout || path.is_empty() {
            return true;
        }
        match &self.patterns {
            Some(patterns) => patterns.path_in_sparse_checkout(path),
            None => true,
        }
    }

    pub(super) fn in_cone_mode_sparse(&self, path: &[u8]) -> bool {
        if !self.settings.apply_sparse_checkout || path.is_empty() {
            return true;
        }
        match &self.patterns {
            Some(patterns) if patterns.use_cone_patterns() => patterns.path_in_sparse_checkout(path),
            _ => true,
        }
    }
}

pub(super) fn path_from_bytes(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

pub(super) fn join(root: &Path, path: &[u8]) -> PathBuf {
    if path.first() == Some(&b'/') {
        PathBuf::from(path_from_bytes(path))
    } else {
        root.join(path_from_bytes(path))
    }
}

pub(super) fn lstat_path(root: &Path, path: &[u8]) -> io::Result<Metadata> {
    if path.is_empty() {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    fs::symlink_metadata(join(root, path))
}

pub(super) fn add_slash(path: &[u8]) -> Vec<u8> {
    let mut with_slash = path.to_vec();
    if !with_slash.is_empty() && with_slash.last() != Some(&b'/') {
        with_slash.push(b'/');
    }
    with_slash
}

/// Upstream `gitbasename` from `compat/basename.c`.
fn basename(path: &[u8]) -> &[u8] {
    if path.is_empty() {
        return b".";
    }
    let mut end = path.len();
    while end > 0 && path[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 {
        return if path.first() == Some(&b'/') { &path[..1] } else { b"." };
    }
    let start = path[..end].iter().rposition(|&byte| byte == b'/').map_or(0, |at| at + 1);
    &path[start..end]
}

/// Upstream `internal_prefix_pathspec`: trim trailing slashes, optionally take the basename,
/// and resolve against the prefix of the current directory.
pub(super) fn internal_prefix_pathspec(
    repository: &Repository,
    prefix: &[u8],
    inputs: &[&[u8]],
    duplicate_basename: bool,
    keep_trailing_slash: bool,
) -> Result<Vec<Vec<u8>>> {
    let mut out = Vec::with_capacity(inputs.len());
    for input in inputs {
        let mut end = input.len();
        if !keep_trailing_slash {
            while end > 0 && input[end - 1] == b'/' {
                end -= 1;
            }
        }
        let trimmed = &input[..end];
        let name = if duplicate_basename { basename(trimmed) } else { trimmed };
        out.push(crate::path::prefix_path(repository, prefix, name)?);
    }
    Ok(out)
}

/// Whether an existing destination file is a different path from the source. On a
/// case-insensitive core the same name in another case is the source itself, not a collision.
pub(super) fn destination_is_distinct(src: &[u8], dst: &[u8], ignore_case: bool) -> bool {
    !ignore_case || !src.eq_ignore_ascii_case(dst)
}

/// Upstream `copy_cache_entry` with the new name: keeps stage, mode, object, stat and flags.
pub(super) fn renamed_entry(old: &Entry, new_path: &[u8]) -> Entry {
    let mut entry = old.clone();
    entry.path = new_path.to_vec();
    entry
}

/// Upstream `needs_worktree_rename`.
pub(super) fn needs_worktree_rename(mode: Mode, dst_mode: Mode) -> bool {
    !mode.intersects(Mode::INDEX | Mode::SPARSE | Mode::SKIP_WORKTREE_DIR)
        && !dst_mode.intersects(Mode::SKIP_WORKTREE_DIR | Mode::SPARSE)
}

/// Upstream `index_range_of_same_dir`: the index entries below `src/`, or an error when the
/// index holds `src/` itself.
pub(super) fn index_range_of_same_dir(index: &Index, src: &[u8]) -> Result<(usize, usize)> {
    let src_w_slash = add_slash(src);
    if index.find(&src_w_slash, Stage::Merged)?.is_some() {
        return Err(Error::fatal(message([&src_w_slash as _, &" is in index" as _])));
    }
    let first = index.entries().partition_point(|entry| entry.path.as_slice() < src_w_slash.as_slice());
    let mut last = first;
    while last < index.entries().len() && index.entries()[last].path.starts_with(&src_w_slash) {
        last += 1;
    }
    Ok((first, last))
}

/// Upstream `empty_dir_has_sparse_contents`.
pub(super) fn empty_dir_has_sparse_contents(index: &Index, name: &[u8]) -> Result<bool> {
    let with_slash = add_slash(name);
    if index.find(&with_slash, Stage::Merged)?.is_some() {
        return Ok(false);
    }
    let at = index.entries().partition_point(|entry| entry.path.as_slice() < with_slash.as_slice());
    let Some(entry) = index.entries().get(at) else { return Ok(false) };
    if !entry.path.starts_with(&with_slash) {
        return Ok(false);
    }
    Ok(entry.skip_worktree)
}

/// Upstream `index_range_of_same_dir` plus the entries that a moved directory carries into the
/// index. `destination` resolves a path relative to the destination directory.
pub(super) fn directory_move_entries(
    index: &Index,
    src: &[u8],
    destination: impl FnMut(&[u8]) -> Result<Vec<u8>>,
) -> Result<Vec<MoveItem>> {
    let (first, last) = index_range_of_same_dir(index, src)?;
    let mut destination = destination;
    let mut items = Vec::with_capacity(last.saturating_sub(first));
    for entry in &index.entries()[first..last] {
        let relative = entry.path.get(src.len() + 1..).unwrap_or_default();
        let dst = destination(relative)?;
        let mode = Mode::MOVE_VIA_PARENT_DIR
            | if entry.skip_worktree { Mode::SPARSE } else { Mode::INDEX };
        items.push(MoveItem { src: entry.path.clone(), dst, mode, submodule_gitfile: None });
    }
    Ok(items)
}

pub(super) fn write_parts(out: &mut dyn std::io::Write, parts: &[&[u8]]) -> Result<()> {
    for part in parts {
        out.write_all(part).map_err(|error| {
            if error.kind() == io::ErrorKind::BrokenPipe {
                Error::ClosedOutput
            } else {
                Error::fatal(format!(
                    "write failure on standard output: {}",
                    crate::error::errno_text(&error)
                ))
            }
        })?;
    }
    Ok(())
}

/// Upstream `advise_on_updating_sparse_paths`.
pub(super) fn sparse_advice(advice: &Advice, notices: &Notices, paths: &[Vec<u8>]) {
    if paths.is_empty() {
        return;
    }
    notices.push(Notice::Plain(
        b"The following paths and/or pathspecs matched paths that exist\n\
          outside of your sparse-checkout definition, so will not be\n\
          updated in the index:"
            .to_vec(),
    ));
    for path in paths {
        notices.push(Notice::Plain(path.clone()));
    }
    advice.give(
        Topic::UpdateSparsePath,
        b"If you intend to update such entries, try one of the following:\n\
          * Use the --sparse option.\n\
          * Disable or modify the sparsity rules.",
        notices,
    );
}

/// Upstream `advise_on_moving_dirty_path`.
pub(super) fn dirty_advice(advice: &Advice, notices: &Notices, paths: &[Vec<u8>]) {
    if paths.is_empty() {
        return;
    }
    notices.push(Notice::Plain(
        b"The following paths have been moved outside the\n\
          sparse-checkout definition but are not sparse due to local\n\
          modifications."
            .to_vec(),
    ));
    for path in paths {
        notices.push(Notice::Plain(path.clone()));
    }
    advice.give(
        Topic::UpdateSparsePath,
        b"To correct the sparsity of these paths, do the following:\n\
          * Use \"git add --sparse <paths>\" to update the index\n\
          * Use \"git sparse-checkout reapply\" to apply the sparsity rules",
        notices,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::index::{AddOptions, Flag, Settings};
    use crate::oid::{HashKind, Oid};
    use crate::tree::Mode as FileMode;

    fn entry(path: &str, mode: FileMode, stage: Stage) -> Entry {
        let oid = Oid::from_hex(HashKind::Sha1, b"1111111111111111111111111111111111111111").unwrap();
        Entry::new(path.as_bytes().to_vec(), stage, mode, oid)
    }

    #[test]
    fn directory_move_carries_nested_entries_and_flags() {
        let settings = Settings::from_config(&Config::default()).unwrap();
        let mut index = Index::empty(HashKind::Sha1);
        let mut nested = entry("dir/a/b", FileMode::FILE, Stage::Merged);
        nested.skip_worktree = true;
        index.add(entry("dir/a/c", FileMode::EXECUTABLE, Stage::Merged), AddOptions { add: true, replace: true }, &settings).unwrap();
        index.add(nested, AddOptions { add: true, replace: true }, &settings).unwrap();
        index.add(entry("other/file", FileMode::FILE, Stage::Merged), AddOptions { add: true, replace: true }, &settings).unwrap();
        let (first, last) = index_range_of_same_dir(&index, b"dir").unwrap();
        assert_eq!((first, last), (0, 2));
        let items = directory_move_entries(&index, b"dir", |relative| Ok([b"dest/".as_slice(), relative].concat())).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].src, b"dir/a/b");
        assert_eq!(items[0].dst, b"dest/a/b");
        assert_eq!(items[0].mode, Mode::MOVE_VIA_PARENT_DIR | Mode::SPARSE);
        assert_eq!(items[1].src, b"dir/a/c");
        assert_eq!(items[1].dst, b"dest/a/c");
        assert_eq!(items[1].mode, Mode::MOVE_VIA_PARENT_DIR | Mode::INDEX);
    }

    #[test]
    fn directory_move_rejects_empty_and_exact_entries() {
        let settings = Settings::from_config(&Config::default()).unwrap();
        let mut index = Index::empty(HashKind::Sha1);
        assert!(directory_move_entries(&index, b"empty", |relative| Ok(relative.to_vec())).unwrap().is_empty());
        index.add(entry("dir/", FileMode::DIRECTORY, Stage::Merged), AddOptions { add: true, replace: true }, &settings).unwrap();
        let error = directory_move_entries(&index, b"dir", |relative| Ok(relative.to_vec())).unwrap_err();
        assert_eq!(error, Error::fatal("dir/ is in index"));
    }

    #[test]
    fn case_only_rename_is_not_a_destination_collision() {
        assert!(!destination_is_distinct(b"README", b"readme", true));
        assert!(destination_is_distinct(b"README", b"readme", false));
        assert!(destination_is_distinct(b"foo", b"bar", true));
    }

    #[test]
    fn renamed_entry_keeps_flags_stage_and_stat() {
        let mut old = entry("README", FileMode::SYMLINK, Stage::Ours);
        old.assume_valid = true;
        old.skip_worktree = true;
        old.intent_to_add = true;
        old.fsmonitor_valid = true;
        old.stat.size = 7;
        let renamed = renamed_entry(&old, b"readme");
        assert_eq!(renamed.path, b"readme");
        assert_eq!(renamed.stage, Stage::Ours);
        assert_eq!(renamed.mode, FileMode::SYMLINK);
        assert_eq!(renamed.oid, old.oid);
        assert!(renamed.assume_valid && renamed.skip_worktree && renamed.intent_to_add && renamed.fsmonitor_valid);
        assert_eq!(renamed.stat.size, 7);
    }

    #[test]
    fn case_only_rename_updates_index_in_place() {
        let settings = Settings::from_config(&Config::default()).unwrap();
        let mut index = Index::empty(HashKind::Sha1);
        let mut old = entry("README", FileMode::FILE, Stage::Merged);
        old.assume_valid = true;
        index.add(old.clone(), AddOptions { add: true, replace: true }, &settings).unwrap();
        index.remove(b"README").unwrap();
        index.add(renamed_entry(&old, b"readme"), AddOptions { add: true, replace: true }, &settings).unwrap();
        assert!(index.find(b"README", Stage::Merged).unwrap().is_none());
        let found = index.find(b"readme", Stage::Merged).unwrap().unwrap();
        assert_eq!(found.oid, old.oid);
        assert!(found.assume_valid);
        assert!(index.set_flag(b"readme", Flag::SkipWorktree, true));
    }
}
