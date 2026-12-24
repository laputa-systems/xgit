//! What the index remembers of `lstat`, and comparing it with a file.

use std::fs::Metadata;
use std::ops::{BitOr, BitOrAssign};
use std::os::unix::fs::MetadataExt as _;

use super::{Entry, Index, Settings};
use crate::tree::Mode;

/// What `lstat` said when the entry was last known to match its file. Each number is cut to 32
/// bits, as the file stores it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    /// Seconds and nanoseconds, as is `modified`.
    pub changed: (u32, u32),
    pub modified: (u32, u32),
    pub device: u32,
    pub inode: u32,
    pub user: u32,
    pub group: u32,
    /// 0 also marks an entry whose file must be read to know whether it matches.
    pub size: u32,
}

impl Stat {
    pub fn from_metadata(meta: &Metadata) -> Self {
        Self {
            changed: (meta.ctime() as u32, meta.ctime_nsec() as u32),
            modified: (meta.mtime() as u32, meta.mtime_nsec() as u32),
            device: meta.dev() as u32,
            inode: meta.ino() as u32,
            user: meta.uid(),
            group: meta.gid(),
            size: match meta.size() as u32 {
                0 if meta.size() != 0 => 0x8000_0000,
                size => size,
            },
        }
    }

    /// Upstream `match_stat_data`. The device is not compared: its number is not stable on
    /// network file systems, and upstream leaves it out unless built with `USE_STDEV`.
    pub(super) fn compare(&self, now: &Self, settings: &Settings) -> Changes {
        let mut changes = Changes::NONE;
        let mut note = |differs: bool, change: Changes| {
            if differs {
                changes |= change;
            }
        };
        let checks_ctime = settings.trust_ctime && settings.check_stat;
        note(self.modified.0 != now.modified.0, Changes::MODIFIED_TIME);
        note(checks_ctime && self.changed.0 != now.changed.0, Changes::CHANGED_TIME);
        if settings.use_nanosec {
            note(settings.check_stat && self.modified.1 != now.modified.1, Changes::MODIFIED_TIME);
            note(checks_ctime && self.changed.1 != now.changed.1, Changes::CHANGED_TIME);
        }
        if settings.check_stat {
            note((self.user, self.group) != (now.user, now.group), Changes::OWNER);
            note(self.inode != now.inode, Changes::INODE);
        }
        note(self.size != now.size, Changes::DATA);
        changes
    }
}

/// How a file differs from its entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Changes(u8);

impl Changes {
    pub(super) const NONE: Self = Self(0);
    const MODIFIED_TIME: Self = Self(1 << 0);
    const CHANGED_TIME: Self = Self(1 << 1);
    const OWNER: Self = Self(1 << 2);
    pub(super) const MODE: Self = Self(1 << 3);
    const INODE: Self = Self(1 << 4);
    pub(super) const DATA: Self = Self(1 << 5);
    pub(super) const TYPE: Self = Self(1 << 6);

    pub(super) fn any(self) -> bool {
        self != Self::NONE
    }

    pub(super) fn has(self, some: Self) -> bool {
        self.0 & some.0 != 0
    }
}

impl BitOr for Changes {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOrAssign for Changes {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

impl Index {
    /// Whether the file may have changed after the index was written without a visible change
    /// of its times. Upstream `is_racy_timestamp`.
    pub(super) fn is_racy(&self, entry: &Entry, settings: &Settings) -> bool {
        let written = self.timestamp;
        entry.mode != Mode::GITLINK
            && written.0 != 0
            && if settings.use_nanosec {
                written <= entry.stat.modified
            } else {
                written.0 <= entry.stat.modified.0
            }
    }

    /// Whether rewriting the index would save later commands from reading files.
    /// Upstream `has_racy_timestamp`.
    pub fn has_racy_entries(&self, settings: &Settings) -> bool {
        self.entries.iter().any(|entry| self.is_racy(entry, settings))
    }
}
