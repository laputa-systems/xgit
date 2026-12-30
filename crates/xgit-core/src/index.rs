//! The index: versions 2 to 4, entries and stages, extensions, comparing entries with the
//! worktree, and replacing the file.
//!
//! A command that changes the index takes the lock, reads the index, calls
//! [`WritePolicy::prepare`], makes its changes and ends with [`Index::write`].

mod entries;
mod policy;
mod read;
mod refresh;
mod resolve_undo;
mod settings;
pub(crate) mod sparse;
mod split;
mod stat;
mod verify;
mod worktree;
mod write;

use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::{Error, Result};
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::tree::Mode;

pub(crate) use read::encode_fsmonitor_extension;
#[cfg(test)]
pub(crate) use read::parse_fsmonitor_extension;

/// Whether `core.fsmonitor` asks for a file system monitor.
pub(crate) fn fsmonitor_enabled(repository: &Repository, environment: &Environment) -> bool {
    let Some(entry) = repository.config.get("core.fsmonitor") else {
        return environment.get("GIT_TEST_FSMONITOR").is_some_and(|value| !value.is_empty());
    };
    match entry.value.as_deref().and_then(crate::config::parse_bool) {
        Some(flag) => flag,
        None => entry
            .value
            .as_deref()
            .is_some_and(|value| !value.is_empty() && !value.eq_ignore_ascii_case(b"false")),
    }
}

#[doc(inline)]
pub use entries::{AddOptions, Flag};
#[doc(inline)]
pub use policy::WritePolicy;
#[doc(inline)]
pub use resolve_undo::Record as ResolvedConflict;
#[doc(inline)]
pub use refresh::{RefreshOptions, Reason, Stale};
#[doc(inline)]
pub use settings::Settings;
#[doc(inline)]
pub use stat::Stat;
#[doc(inline)]
pub use verify::{entry_mode, verify_index_path, verify_path};
#[doc(inline)]
pub use worktree::{checked_out_commit, is_missing, Storage, Trust, Worktree};
pub(crate) use worktree::is_beyond_symlink;
#[doc(inline)]
pub use sparse::{
    FullIndex, MissingIndexPath, SparseIndexPath, SparseWrite, expand_index, ensure_full_index,
    mark_new_index_sparse,
    resolve_sparse_index_path,
};

const NAME_LENGTH: u16 = 0x0fff;
const EXTENDED: u16 = 0x4000;
const ASSUME_VALID: u16 = 0x8000;
const SKIP_WORKTREE: u16 = 0x4000;
const INTENT_TO_ADD: u16 = 0x2000;

const CACHE_TREE: [u8; 4] = *b"TREE";
const RESOLVE_UNDO: [u8; 4] = *b"REUC";
const SPLIT_INDEX: [u8; 4] = *b"link";
const UNTRACKED_CACHE: [u8; 4] = *b"UNTR";
const FSMONITOR: [u8; 4] = *b"FSMN";
const SPARSE_DIRECTORIES: [u8; 4] = *b"sdir";
const END_OF_ENTRIES: [u8; 4] = *b"EOIE";
const ENTRY_OFFSETS: [u8; 4] = *b"IEOT";

/// Where an entry stands in a merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    Merged = 0,
    Base = 1,
    Ours = 2,
    Theirs = 3,
}

impl Stage {
    /// The three stages of a conflict, in index order.
    pub const UNMERGED: [Self; 3] = [Self::Base, Self::Ours, Self::Theirs];

    fn from_flags(flags: u16) -> Self {
        match (flags >> 12) & 3 {
            0 => Self::Merged,
            1 => Self::Base,
            2 => Self::Ours,
            _ => Self::Theirs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// From the worktree root. A sparse directory ends in a slash.
    pub path: Vec<u8>,
    pub stage: Stage,
    pub mode: Mode,
    pub oid: Oid,
    pub stat: Stat,
    pub assume_valid: bool,
    pub skip_worktree: bool,
    pub intent_to_add: bool,
    /// The worktree file was seen to match this entry. Not stored.
    pub uptodate: bool,
    /// The file system monitor knows the worktree file matches this entry. Kept in the `FSMN`
    /// extension. Upstream `CE_FSMONITOR_VALID`.
    pub fsmonitor_valid: bool,
    /// One plus the position in the shared index, or 0 for an entry added since. Upstream
    /// `cache_entry.index`.
    pub(crate) base_index: u32,
    /// Kept in the split index as a replacement of its shared base entry. Upstream
    /// `CE_UPDATE_IN_BASE`.
    pub(crate) update_in_base: bool,
}

impl Entry {
    /// An entry that has not been compared with a file.
    pub fn new(path: Vec<u8>, stage: Stage, mode: Mode, oid: Oid) -> Self {
        Self {
            path,
            stage,
            mode,
            oid,
            stat: Stat::default(),
            assume_valid: false,
            skip_worktree: false,
            intent_to_add: false,
            uptodate: false,
            fsmonitor_valid: false,
            base_index: 0,
            update_in_base: false,
        }
    }
}

/// An extension's content, not interpreted.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Extension {
    signature: [u8; 4],
    data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Index {
    hash: HashKind,
    /// 0 when there was no file.
    version: u32,
    entries: Vec<Entry>,
    /// Those that are kept as read: `TREE`, `UNTR`, `FSMN`, `link` and `sdir`.
    extensions: Vec<Extension>,
    /// `None` without the extension, which differs from one that holds no record.
    resolve_undo: Option<resolve_undo::Records>,
    /// The modification time of the index file when it was read or written.
    timestamp: (u32, u32),
    changed: bool,
    /// Whether the command may have changed marks of skip-worktree, which a hook is told.
    updated_skip_worktree: bool,
    /// Upstream `sparse_index`: whether entries stand for directories outside the cone.
    pub(crate) sparsity: sparse::Sparsity,
    /// The token of the `FSMN` extension, when the index has one. Upstream
    /// `fsmonitor_last_update`.
    fsmonitor_token: Option<Vec<u8>>,
    /// Whether a file system monitor was active for the refresh of this read.
    fsmonitor_active: bool,
    /// Paths the monitor reported changed since the saved token.
    fsmonitor_reported: Vec<Vec<u8>>,
    /// Whether the monitor answered with a complete list of changed paths.
    fsmonitor_apply: bool,
    /// Paths added and removed since the index was read, whose untracked cache entries are
    /// invalidated when the index is written.
    untracked_added: std::collections::BTreeSet<Vec<u8>>,
    untracked_removed: std::collections::BTreeMap<Vec<u8>, Option<Entry>>,
    /// The shared base of a split index, when one is active.
    split: Option<split::Split>,
    /// The next write drops the `TREE` extension, as a null object id in a base entry asks.
    pub(super) drop_cache_tree: bool,
}

impl Index {
    /// The index file of the current worktree: `GIT_INDEX_FILE`, or `index` in the Git directory.
    ///
    /// A relative `GIT_INDEX_FILE` starts at [`Repository::start_directory`].
    pub fn path(repository: &Repository, environment: &Environment, directory: &Path) -> PathBuf {
        let Some(path) = environment.get("GIT_INDEX_FILE") else { return repository.git_dir.join("index") };
        repository.start_directory(directory).join(path)
    }

    pub fn empty(hash: HashKind) -> Self {
        Self {
            hash,
            version: 0,
            entries: Vec::new(),
            extensions: Vec::new(),
            resolve_undo: None,
            timestamp: (0, 0),
            changed: false,
            updated_skip_worktree: false,
            sparsity: sparse::Sparsity::Expanded,
            fsmonitor_token: None,
            fsmonitor_active: false,
            fsmonitor_reported: Vec::new(),
            fsmonitor_apply: false,
            untracked_added: std::collections::BTreeSet::new(),
            untracked_removed: std::collections::BTreeMap::new(),
            split: None,
            drop_cache_tree: false,
        }
    }

    /// The format version of the file, or 0 when there was none.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Chooses the version to write. 2 and 3 mean the same: the one the entries need.
    pub fn set_version(&mut self, version: u32) {
        self.changed |= self.version != version;
        self.version = version;
    }

    /// Every entry, sorted by path and then by stage.
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Whether the index is in sparse-index mode, collapsed or partially expanded.
    pub fn is_sparse(&self) -> bool {
        self.sparsity != sparse::Sparsity::Expanded
    }

    /// Whether some entries stand for whole directories outside the sparse checkout.
    pub fn has_sparse_directories(&self) -> bool {
        self.entries.iter().any(|entry| entry.mode.is_directory())
    }

    pub(crate) fn sparsity(&self) -> sparse::Sparsity {
        self.sparsity
    }

    pub(crate) fn set_sparsity(&mut self, sparsity: sparse::Sparsity) {
        self.sparsity = sparsity;
    }

    pub(crate) fn replace_entries(&mut self, entries: Vec<Entry>) {
        self.entries = entries;
        self.changed = true;
    }

    /// Clears a skip-worktree mark without noting that the index changed, as upstream's
    /// `clear_skip_worktree_from_present_files` does.
    pub(crate) fn clear_skip_worktree(&mut self, path: &[u8]) {
        if let Ok(at) = self.position(path, Stage::Merged) {
            self.entries[at].skip_worktree = false;
        }
    }

    /// Reads the index the way a command does: upstream `repo_read_index`. A
    /// [`FullIndex::Required`] command expands a sparse index; [`FullIndex::NotRequired`]
    /// keeps it sparse when configuration allows. Files that exist in the worktree lose their
    /// skip-worktree marks either way.
    ///
    /// # Errors
    ///
    /// Fails when the index cannot be read, the settings are invalid, or a sparse directory
    /// cannot be expanded or collapsed.
    /// Upstream `expand_to_path`: expands the index when `path` lies below a sparse
    /// directory entry.
    ///
    /// # Errors
    ///
    /// Fails when a sparse directory cannot be expanded.
    pub fn expand_to_path(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        odb: &crate::odb::Odb,
        path: &[u8],
        icase: bool,
    ) -> Result<()> {
        sparse::expand_to_path(self, repository, environment, odb, path, icase)
    }

    pub fn read_with_sparsity(
        repository: &Repository,
        environment: &Environment,
        odb: &crate::odb::Odb,
        path: &Path,
        full: FullIndex,
    ) -> Result<Self> {
        let fresh = matches!(
            std::fs::metadata(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        );
        let mut index = Self::read_located(path, Some(&repository.git_dir), odb.hash(), odb.notices())?;
        match policy::configured_split(&repository.config) {
            policy::SplitSetting::Keep => {}
            policy::SplitSetting::Enable => {
                if index.is_sparse() {
                    return Err(Error::fatal("cannot use split index with a sparse index"));
                }
                index.add_split_index();
            }
            policy::SplitSetting::Disable => index.remove_split_index(),
        }
        sparse::after_read(&mut index, repository, environment, odb, full, fresh)?;
        crate::fsmonitor::refresh_index(&mut index, repository, environment, odb)?;
        Ok(index)
    }

    pub(crate) fn fsmonitor_entries_mut(&mut self) -> &mut [Entry] {
        &mut self.entries
    }

    pub(crate) fn fsmonitor_token(&self) -> Option<&[u8]> {
        self.fsmonitor_token.as_deref()
    }

    pub(crate) fn set_fsmonitor_token(&mut self, token: Option<Vec<u8>>) {
        self.fsmonitor_token = token;
    }

    pub(crate) fn set_fsmonitor_refresh(&mut self, active: bool, reported: Vec<Vec<u8>>, apply: bool) {
        self.fsmonitor_active = active;
        self.fsmonitor_reported = reported;
        self.fsmonitor_apply = apply;
    }

    pub(crate) fn fsmonitor_active(&self) -> bool {
        self.fsmonitor_active
    }

    pub(crate) fn fsmonitor_reported(&self) -> &[Vec<u8>] {
        &self.fsmonitor_reported
    }

    pub(crate) fn fsmonitor_apply(&self) -> bool {
        self.fsmonitor_apply
    }

    pub(crate) fn remove_fsmonitor_extension(&mut self) {
        self.remove_extension(FSMONITOR);
    }

    pub fn extension(&self, signature: [u8; 4]) -> Option<&[u8]> {
        let found = self.extensions.iter().find(|extension| extension.signature == signature);
        found.map(|extension| extension.data.as_slice())
    }

    /// Drops an extension. Its loss alone is a reason to write the index.
    fn remove_extension(&mut self, signature: [u8; 4]) {
        if signature == FSMONITOR {
            self.fsmonitor_token = None;
        }
        let count = self.extensions.len();
        self.extensions.retain(|extension| extension.signature != signature);
        self.changed |= self.extensions.len() != count;
    }

    /// Re-encodes the `FSMN` extension from the entries, as upstream `fill_fsmonitor_bitmap` does
    /// before the index is written.
    pub(crate) fn refresh_fsmonitor_extension(&mut self) {
        let Some(token) = self.fsmonitor_token.clone() else {
            self.remove_extension(FSMONITOR);
            return;
        };
        let dirty: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| !entry.fsmonitor_valid)
            .map(|(at, _)| at)
            .collect();
        let encoded = read::encode_fsmonitor_extension(&token, &dirty);
        match self.extensions.iter_mut().find(|extension| extension.signature == FSMONITOR) {
            Some(extension) => {
                if extension.data != encoded {
                    extension.data = encoded;
                    self.changed = true;
                }
            }
            None => {
                self.extensions.push(Extension { signature: FSMONITOR, data: encoded });
                self.changed = true;
            }
        }
    }

    /// Replaces the content of the `TREE` extension, which any later change to the entries drops.
    pub fn set_cache_tree(&mut self, data: Vec<u8>) {
        self.remove_extension(CACHE_TREE);
        self.extensions.push(Extension { signature: CACHE_TREE, data });
        self.changed = true;
    }

    /// Every conflict that was resolved, sorted by path, with the stages it held. `None` when
    /// the index has no `REUC` extension; `Some` with no records when it has an empty one.
    pub fn resolved_conflicts(&self) -> Option<impl Iterator<Item = (&[u8], &ResolvedConflict)>> {
        let records = self.resolve_undo.as_ref()?;
        Some(records.iter().map(|(path, record)| (path.as_slice(), record)))
    }

    /// Whether the index differs from the file it came from.
    pub fn is_changed(&self) -> bool {
        self.changed
    }

    /// Tells the hook that runs after the next write that marks of skip-worktree may have changed.
    pub fn mark_skip_worktree_updated(&mut self) {
        self.updated_skip_worktree = true;
    }

    pub fn mark_changed(&mut self) {
        self.changed = true;
    }

    /// Gives up the changes for the decision whether to write; the entries keep them.
    pub fn forget_changes(&mut self) {
        self.changed = false;
    }
}

#[cfg(test)]
pub(crate) mod tests;
