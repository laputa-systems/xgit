use std::fs::Metadata;
use std::io::ErrorKind;

use super::stat::Changes;
use super::worktree::Trust;
use super::{Entry, Index, Settings, Stage, Stat, Worktree};
use crate::Result;
use crate::tree::Mode;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefreshOptions {
    /// Also look at files whose entries are assumed valid.
    pub really: bool,
    /// Accept paths in conflict.
    pub unmerged: bool,
    /// Accept missing files.
    pub ignore_missing: bool,
    pub ignore_submodules: bool,
}

/// A path that a refresh could not bring up to date.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stale {
    pub path: Vec<u8>,
    pub reason: Reason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Unmerged,
    Deleted,
    /// Marked with intent-to-add.
    Added,
    TypeChanged,
    Modified,
}

enum Refreshed {
    /// Nothing to record, not even in memory.
    Same,
    UpToDate,
    Updated(Entry),
    Stale { reason: Reason, is_modified: bool },
}

impl Index {
    /// Brings the status data of unmodified files up to date, so that later comparisons need
    /// not read them, and returns the other paths. Upstream `refresh_index`.
    pub fn refresh(&mut self, worktree: &Worktree<'_>, options: RefreshOptions) -> Result<Vec<Stale>> {
        let mut stale: Vec<Stale> = Vec::new();
        for at in 0..self.entries.len() {
            let entry = &self.entries[at];
            if entry.mode.is_directory() || options.ignore_submodules && entry.mode == Mode::GITLINK {
                continue;
            }
            if entry.stage != Stage::Merged {
                let is_first = at == 0 || self.entries[at - 1].path != entry.path;
                if is_first && !options.unmerged {
                    stale.push(Stale { path: entry.path.clone(), reason: Reason::Unmerged });
                }
                continue;
            }
            match self.refresh_entry(entry, worktree, options)? {
                Refreshed::Same => {}
                Refreshed::UpToDate => {
                    self.entries[at].uptodate = true;
                    let entry = &mut self.entries[at];
                    if self.fsmonitor_active
                        && entry.mode != Mode::GITLINK
                        && !entry.skip_worktree
                        && !entry.assume_valid
                        && !entry.fsmonitor_valid
                    {
                        entry.fsmonitor_valid = true;
                        self.changed = true;
                    }
                }
                Refreshed::Updated(mut entry) => {
                    entry.fsmonitor_valid = false;
                    entry.update_in_base = true;
                    self.entries[at] = entry;
                    self.changed = true;
                }
                Refreshed::Stale { reason, is_modified } => {
                    stale.push(Stale { path: entry.path.clone(), reason });
                    if options.really && is_modified {
                        self.entries[at].assume_valid = false;
                        self.changed = true;
                    }
                }
            }
        }
        if self.fsmonitor_active {
            self.refresh_fsmonitor_extension();
        }
        Ok(stale)
    }

    /// Takes the status data of a file just written from `entry`. Upstream
    /// `update_ce_after_write`.
    pub fn record_written(&mut self, entry: &Entry, meta: &Metadata, settings: &Settings) {
        self.write_stat(entry, Stat::from_metadata(meta), meta.is_file(), settings);
    }

    /// [`Self::record_written`] with the status a checkout worker reported as its own
    /// `struct stat`; the worker wrote a regular file, so it is up to date.
    pub(crate) fn record_written_stat(&mut self, entry: &Entry, stat: Stat, settings: &Settings) {
        self.write_stat(entry, stat, true, settings);
    }

    fn write_stat(&mut self, entry: &Entry, stat: Stat, uptodate: bool, settings: &Settings) {
        let Ok(at) = self.position(&entry.path, entry.stage) else { return };
        let entry = &mut self.entries[at];
        entry.stat = stat;
        entry.assume_valid |= settings.assume_unchanged;
        entry.uptodate = uptodate;
        entry.update_in_base = true;
        self.changed = true;
    }

    /// Upstream `refresh_cache_ent`.
    fn refresh_entry(&self, entry: &Entry, worktree: &Worktree<'_>, options: RefreshOptions) -> Result<Refreshed> {
        if entry.uptodate {
            return Ok(Refreshed::Same);
        }
        if entry.skip_worktree || entry.assume_valid && !options.really {
            return Ok(Refreshed::UpToDate);
        }
        if entry.fsmonitor_valid {
            return Ok(Refreshed::UpToDate);
        }
        let file = if worktree.is_beyond_symlink(&entry.path) {
            Err(ErrorKind::NotFound.into())
        } else {
            worktree.lstat(&entry.path)
        };
        let meta = match file {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(if options.ignore_missing {
                    Refreshed::Same
                } else {
                    Refreshed::Stale { reason: Reason::Deleted, is_modified: false }
                });
            }
            Err(_) => return Ok(Refreshed::Stale { reason: reason(entry, Changes::NONE), is_modified: false }),
        };

        let trust = if options.really { Trust::Files } else { Trust::Marks };
        let changes = worktree.compare(self, entry, &meta, trust)?;
        let assume_unchanged = worktree.settings().assume_unchanged;
        if !changes.any() && !(options.really && assume_unchanged && !entry.assume_valid) {
            return Ok(if entry.mode == Mode::GITLINK { Refreshed::Same } else { Refreshed::UpToDate });
        }
        if worktree.is_modified(self, entry, &meta, changes)? {
            return Ok(Refreshed::Stale { reason: reason(entry, changes), is_modified: true });
        }
        Ok(Refreshed::Updated(Entry {
            stat: Stat::from_metadata(&meta),
            assume_valid: entry.assume_valid || options.really && assume_unchanged,
            uptodate: meta.is_file(),
            ..entry.clone()
        }))
    }
}

fn reason(entry: &Entry, changes: Changes) -> Reason {
    if entry.intent_to_add {
        Reason::Added
    } else if changes.has(Changes::TYPE) {
        Reason::TypeChanged
    } else {
        Reason::Modified
    }
}
