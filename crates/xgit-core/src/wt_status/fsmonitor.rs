//! The file system monitor's contribution to `git status` and `ls-files -f`.
//!
//! The query and its invalidation happen when the index is read, in `crate::fsmonitor`;
//! this module only carries that result into [`Status`].

use std::collections::HashSet;

use crate::config::parse_bool;
use crate::environment::Environment;
use crate::index::{Index, Stage};
use crate::odb::Odb;
use crate::repository::Repository;
use crate::tree::Mode;
use crate::Result;

use super::Status;

/// Whether `core.fsmonitor` asks for a file system monitor.
pub fn enabled(repository: &Repository, environment: &Environment) -> bool {
    crate::fsmonitor::enabled(repository, environment)
}

impl Status<'_> {
    pub fn run_fsmonitor_hook(&mut self, index: &Index) -> Result<()> {
        self.fsmonitor_valid.clear();
        self.fsmonitor_active = index.fsmonitor_active();
        self.fsmonitor_token = index.fsmonitor_token().map(<[u8]>::to_vec);
        self.fsmonitor_reported = index.fsmonitor_reported().to_vec();
        for entry in index.entries() {
            if entry.fsmonitor_valid && entry.mode != Mode::GITLINK {
                self.fsmonitor_valid.insert(entry.path.clone());
            }
        }
        self.fsmonitor_trusted = index.fsmonitor_apply() && current_untracked_cache_true(self);
        self.fsmonitor_suppress_untracked = self.fsmonitor_trusted && self.fsmonitor_reported.is_empty();
        Ok(())
    }

    /// The `FSMN` extension to store: the new token with a bit for every entry not known valid.
    pub fn fsmonitor_extension(&self, index: &Index) -> Option<Vec<u8>> {
        if !self.fsmonitor_active {
            return None;
        }
        let token = self.fsmonitor_token.as_deref()?;
        let dirty: Vec<usize> = index
            .entries()
            .iter()
            .enumerate()
            .filter(|(_, entry)| !self.fsmonitor_valid.contains(&entry.path))
            .map(|(at, _)| at)
            .collect();
        Some(crate::index::encode_fsmonitor_extension(token, &dirty))
    }
}

fn current_untracked_cache_true(status: &Status<'_>) -> bool {
    let Some(entry) = status.repository.config.get("core.untrackedcache") else { return false };
    match entry.value.as_deref() {
        None => true,
        Some(value) => parse_bool(value).unwrap_or(false),
    }
}

/// The entries the monitor knows to be unchanged, by index position.
pub fn valid_positions(
    _repository: &Repository,
    _environment: &Environment,
    _odb: &Odb,
    index: &Index,
) -> Result<HashSet<usize>> {
    Ok(index
        .entries()
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.stage == Stage::Merged && entry.fsmonitor_valid && entry.mode != Mode::GITLINK)
        .map(|(at, _)| at)
        .collect())
}
