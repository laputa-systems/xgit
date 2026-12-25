//! Finding, adding and removing entries.

use super::{CACHE_TREE, Entry, Index, Settings, Stage, UNTRACKED_CACHE, verify};
use crate::error::message;
use crate::tree::Mode;
use crate::{Error, Result};

/// What adding an entry may do besides replacing the entry with its path and stage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AddOptions {
    /// Add a path that the index does not have.
    pub add: bool,
    /// Remove a file where a directory must be, and the reverse.
    pub replace: bool,
}

/// A mark that keeps an entry apart from its file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flag {
    AssumeValid,
    SkipWorktree,
}

impl Index {
    pub fn find(&self, path: &[u8], stage: Stage) -> Result<Option<&Entry>> {
        Ok(self.stages(path)?.iter().find(|entry| entry.stage == stage))
    }

    /// All entries for one path: one merged entry, or up to three stages of a conflict.
    pub fn stages(&self, path: &[u8]) -> Result<&[Entry]> {
        let start = self.entries.partition_point(|entry| entry.path.as_slice() < path);
        let before = start.checked_sub(1).map(|at| &self.entries[at]);
        if before.is_some_and(|entry| entry.mode.is_directory() && path.starts_with(&entry.path)) {
            return Err(Error::unsupported("looking up a path inside a sparse index directory"));
        }
        let length = self.entries[start..].iter().take_while(|entry| entry.path == path).count();
        Ok(&self.entries[start..start + length])
    }

    /// Whether the index holds a path below the directory `path`.
    pub fn has_below(&self, path: &[u8]) -> bool {
        let directory = [path, b"/"].concat();
        let start = self.entries.partition_point(|entry| entry.path < directory);
        self.entries.get(start).is_some_and(|entry| entry.path.starts_with(&directory))
    }

    /// The position of an entry, or the one where it belongs. Upstream `index_name_stage_pos`.
    pub(super) fn position(&self, path: &[u8], stage: Stage) -> std::result::Result<usize, usize> {
        self.entries.binary_search_by(|entry| (entry.path.as_slice(), entry.stage).cmp(&(path, stage)))
    }

    /// Fails when the set of paths may not change because the untracked cache would have to
    /// learn of it. Call it before writing an object for a new path.
    pub fn check_paths_may_change(&self) -> Result<()> {
        match self.extension(UNTRACKED_CACHE) {
            Some(_) => Err(Error::unsupported("changing the paths of an index with an untracked cache")),
            None => Ok(()),
        }
    }

    /// Adds an entry or replaces the one with its path and stage. A merged entry also ends a
    /// conflict at its path. Returns false when the path is new and `options` do not allow that.
    /// Upstream `add_index_entry`.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] for a bad path and for a file where the index has a directory or the
    /// reverse. The index may have lost its cache tree and the stages of a conflict by then.
    pub fn add(&mut self, entry: Entry, options: AddOptions, settings: &Settings) -> Result<bool> {
        if entry.mode.is_directory() {
            return Err(Error::unsupported("adding a sparse directory to the index"));
        }
        let mut position = match self.position(&entry.path, entry.stage) {
            Ok(at) => {
                self.invalidate_trees(&entry.path);
                self.entries[at] = entry;
                self.changed = true;
                return Ok(true);
            }
            Err(at) => at,
        };
        self.check_paths_may_change()?;
        self.invalidate_trees(&entry.path);
        let mut may_add = options.add;
        if entry.stage == Stage::Merged {
            let count = self.entries[position..].iter().take_while(|other| other.path == entry.path).count();
            may_add |= count > 0;
            self.remove_range(position..position + count, |_| true);
        }
        if !may_add {
            return Ok(false);
        }
        if verify::check_path(&entry.path, entry.mode.bits().into(), settings) == verify::Verdict::Bad {
            return Err(Error::failed(message([&"invalid path '" as _, &entry.path as _, &"'" as _])));
        }
        if self.resolve_conflicts(&entry, position, options.replace) {
            if !options.replace {
                let text = "' appears as both a file and as a directory";
                return Err(Error::failed(message([&"'" as _, &entry.path as _, &text as _])));
            }
            position = self.position(&entry.path, entry.stage).unwrap_or_else(|at| at);
        }
        self.entries.insert(position, entry);
        self.changed = true;
        Ok(true)
    }

    /// Finds entries of the same stage that need `entry` to be a directory, or that are a file
    /// where `entry` needs a directory, and removes them if `replace` is set. Upstream
    /// `check_file_directory_conflict`.
    fn resolve_conflicts(&mut self, entry: &Entry, position: usize, replace: bool) -> bool {
        let (path, stage) = (entry.path.as_slice(), entry.stage);
        let is_longer = |other: &&Entry| other.path.len() > path.len() && other.path.starts_with(path);
        let count = self.entries[position..].iter().take_while(is_longer).count();
        let is_below = |other: &Entry| other.stage == stage && other.path.get(path.len()) == Some(&b'/');
        let mut found = self.entries[position..position + count].iter().any(is_below);
        if found && !replace {
            return true;
        }
        if found {
            self.remove_range(position..position + count, is_below);
        }

        for (length, _) in path.iter().enumerate().rev().filter(|&(at, &byte)| at > 0 && byte == b'/') {
            let parent = &path[..length];
            match self.position(parent, stage) {
                Ok(at) => {
                    found = true;
                    if !replace {
                        return true;
                    }
                    self.remove_at(at);
                }
                Err(at) => {
                    let mut inside = self.entries[at..].iter().take_while(|other| {
                        other.path.starts_with(parent) && other.path.get(length) == Some(&b'/')
                    });
                    if inside.any(|other| other.stage == stage) {
                        return found;
                    }
                }
            }
        }
        found
    }

    /// Removes every stage of a path. Upstream `remove_file_from_index`.
    pub fn remove(&mut self, path: &[u8]) -> Result<()> {
        self.check_paths_may_change()?;
        let start = self.entries.partition_point(|entry| entry.path.as_slice() < path);
        let count = self.entries[start..].iter().take_while(|entry| entry.path == path).count();
        if count == 0 {
            self.invalidate_trees(path);
        } else {
            self.remove_range(start..start + count, |_| true);
        }
        Ok(())
    }

    pub(super) fn remove_at(&mut self, position: usize) {
        self.remove_range(position..position + 1, |_| true);
    }

    fn remove_range(&mut self, range: std::ops::Range<usize>, is_removed: impl Fn(&Entry) -> bool) {
        let removed: Vec<Entry> = self.entries.extract_if(range, |entry| is_removed(entry)).collect();
        for entry in &removed {
            self.record_resolved(entry);
            self.invalidate_trees(&entry.path);
        }
        self.changed |= !removed.is_empty();
    }

    /// Changes a mark of the merged entry at `path`. Returns false without such an entry.
    pub fn set_flag(&mut self, path: &[u8], flag: Flag, value: bool) -> bool {
        let Ok(at) = self.position(path, Stage::Merged) else { return false };
        match flag {
            Flag::AssumeValid => self.entries[at].assume_valid = value,
            Flag::SkipWorktree => self.entries[at].skip_worktree = value,
        }
        self.invalidate_trees(path);
        self.changed = true;
        true
    }

    /// Changes the executable bit of the merged entry at `path`. Returns false when there is
    /// none or it is not a regular file. Upstream `chmod_index_entry`.
    pub fn set_executable(&mut self, path: &[u8], executable: bool) -> bool {
        let Ok(at) = self.position(path, Stage::Merged) else { return false };
        if !matches!(self.entries[at].mode, Mode::FILE | Mode::EXECUTABLE) {
            return false;
        }
        self.entries[at].mode = if executable { Mode::EXECUTABLE } else { Mode::FILE };
        self.invalidate_trees(path);
        self.changed = true;
        true
    }

    /// Makes stale the cache-tree entries of every directory on the way to `path`, keeping
    /// those of the directories that did not change. Upstream `cache_tree_invalidate_path`.
    fn invalidate_trees(&mut self, path: &[u8]) {
        let Some(data) = self.extension(CACHE_TREE) else { return };
        let Ok(Some(mut tree)) = crate::cache_tree::CacheTree::read(data, self.hash) else {
            self.remove_extension(CACHE_TREE);
            return;
        };
        tree.invalidate_path(path);
        let mut data = Vec::new();
        if tree.write(&mut data).is_err() {
            self.remove_extension(CACHE_TREE);
            return;
        }
        self.set_cache_tree(data);
    }
}
