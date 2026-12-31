//! Encoding the index and replacing its file.

use std::fs::{self, File};
use std::io::Write as _;
use std::thread;

use super::{
    ASSUME_VALID, CACHE_TREE, END_OF_ENTRIES, ENTRY_OFFSETS, EXTENDED, Entry, FSMONITOR, INTENT_TO_ADD, Index,
    NAME_LENGTH, RESOLVE_UNDO, SKIP_WORKTREE, SPARSE_DIRECTORIES, SPLIT_INDEX, Stat, UNTRACKED_CACHE, WritePolicy,
    Worktree, resolve_undo,
};
use super::split::{self, Prepared, StoreOutcome};
use crate::durability::Component;
use crate::error::{errno_text, message};
use crate::lockfile::Lock;
use crate::odb::Notices;
use crate::oid::{Collision, Hasher};
use crate::{Error, Result};

const OFFSETS_VERSION: u32 = 1;
/// How many entries are worth a thread of their own to a reader.
const ENTRIES_PER_THREAD: usize = 10_000;

/// A run of entries that a reader can parse on its own.
struct Block {
    offset: u32,
    count: u32,
}

impl Index {
    /// Writes the index through its lock and replaces the file. Upstream `write_locked_index`.
    ///
    /// `worktree` serves to find entries whose file changed too soon after it was added for its
    /// times to show it. When the index cannot be written, the reason goes to `notices` and the
    /// result is `failure`: upstream callers each end with a message of their own.
    pub fn write(
        &mut self,
        mut lock: Lock,
        policy: &WritePolicy<'_>,
        worktree: &Worktree<'_>,
        notices: &Notices,
        failure: impl FnOnce() -> Error,
    ) -> Result<()> {
        let repository = policy.repository();
        let environment = policy.environment();
        let odb = worktree.odb();
        if environment.flag("GIT_TEST_CHECK_CACHE_TREE", false)?
            && !crate::cache_tree::verify(self, repository, environment, odb)?
        {
            return Err(failure());
        }
        self.flush_untracked_invalidations();
        let test_split = policy.environment().flag("GIT_TEST_SPLIT_INDEX", false)?;
        let split_active = self.split.is_some() || test_split;
        let was_expanded = self.sparsity == super::sparse::Sparsity::Expanded;
        super::sparse::convert_to_sparse(self, repository, environment, odb, policy.sparse_write())?;
        if split_active && self.sparsity != super::sparse::Sparsity::Expanded {
            return Err(Error::fatal("cannot use split index with a sparse index"));
        }
        self.reset_falsely_clean(worktree)?;
        let prepared = if split_active {
            match split::prepare(self, policy, worktree, notices, test_split) {
                Ok(prepared) => prepared,
                Err(error @ Error::Failed { .. }) => {
                    notices.report(error);
                    return Err(failure());
                }
                Err(error) => return Err(error),
            }
        } else {
            Prepared::Unified
        };
        let (encoded, mut shared) = match prepared {
            Prepared::Unified => (self.encode(policy, worktree, notices), None),
            Prepared::Split { entries, link, shared } => {
                let full = std::mem::take(&mut self.entries);
                self.entries = entries;
                let encoded = self.encode_with_link(policy, worktree, notices, Some(&link));
                self.entries = full;
                (encoded, shared)
            }
        };
        if was_expanded {
            super::sparse::ensure_full_index(self, repository, environment, odb)?;
        }
        let mut data = match encoded {
            Ok(data) => data,
            Err(error @ Error::Failed { .. }) => {
                notices.report(error);
                return Err(failure());
            }
            Err(error) => return Err(error),
        };
        let new_shared = shared.is_some();
        if let Some(shared) = shared.take() {
            let dir = repository.git_dir.as_path();
            if matches!(split::store_shared(dir, &shared, policy, notices)?, StoreOutcome::CannotCreate) {
                data = match self.encode_with_link(policy, worktree, notices, None) {
                    Ok(data) => data,
                    Err(error @ Error::Failed { .. }) => {
                        notices.report(error);
                        return Err(failure());
                    }
                    Err(error) => return Err(error),
                };
            }
        }
        let path = lock.path().to_owned();
        lock.write_all(&data).map_err(|error| {
            let reason = errno_text(&error);
            let parts = [&"sha1 file '" as _, &path.as_path() as _, &"' write error: " as _, &reason as _];
            Error::Fatal(message(parts))
        })?;
        File::open(&path)
            .and_then(|file| policy.durability.sync(Component::Index, &file))
            .map_err(|error| Error::io("fsync error on", &path, &error))?;
        let Ok(meta) = fs::metadata(&path) else { return Err(failure()) };
        let committed = lock.commit();
        policy.run_hook(std::mem::take(&mut self.updated_skip_worktree), notices)?;
        if committed.is_err() {
            return Err(failure());
        }
        self.timestamp = Stat::from_metadata(&meta).modified;
        self.changed = false;
        if !new_shared
            && let Some(base_oid) = self.split_base_oid().filter(|oid| !oid.is_null()).copied()
        {
            let shared = repository.git_dir.join(format!("sharedindex.{base_oid}"));
            if !split::freshen(&shared) {
                notices.warning(format!("could not freshen shared index '{}'", shared.display()));
            }
        }
        Ok(())
    }

    /// The content of the file, as upstream `do_write_index` writes it.
    pub(super) fn encode(
        &mut self,
        policy: &WritePolicy<'_>,
        worktree: &Worktree<'_>,
        notices: &Notices,
    ) -> Result<Vec<u8>> {
        self.encode_with_link(policy, worktree, notices, None)
    }

    pub(super) fn encode_with_link(
        &mut self,
        policy: &WritePolicy<'_>,
        worktree: &Worktree<'_>,
        notices: &Notices,
        link: Option<&[u8]>,
    ) -> Result<Vec<u8>> {
        self.reset_falsely_clean(worktree)?;
        let has_null_id = self.check_null_ids(policy, notices)?;
        if self.version == 0 {
            self.version = policy.default_version(notices);
        }
        if self.version < 4 {
            let is_extended = self.entries.iter().any(|entry| extended_flags(entry) != 0);
            self.version = if is_extended { 3 } else { 2 };
        }

        let mut out = b"DIRC".to_vec();
        out.extend_from_slice(&self.version.to_be_bytes());
        out.extend_from_slice(&length(self.entries.len())?.to_be_bytes());
        let block_count = self.block_count(policy);
        let block_length = self.entries.len().div_ceil(block_count.max(1)).max(1);
        let mut blocks = Vec::new();
        for block in self.entries.chunks(block_length) {
            blocks.push(Block { offset: length(out.len())?, count: length(block.len())? });
            // The first entry of a block shares nothing with the one before it, but still says
            // how long that name was, for readers that do not know of blocks.
            let mut before = name_before(&self.entries, blocks.len() - 1, block_length);
            let mut shares = false;
            for entry in block {
                self.encode_entry(entry, before, shares, &mut out);
                before = &entry.path;
                shares = true;
            }
        }

        let mut extensions = Extensions {
            end_of_entries: length(out.len())?,
            headers: policy.records_end_of_entries.then(|| self.hash.hasher()),
            out,
        };
        if block_count > 1 {
            let mut content = OFFSETS_VERSION.to_be_bytes().to_vec();
            for Block { offset, count } in blocks {
                content.extend_from_slice(&offset.to_be_bytes());
                content.extend_from_slice(&count.to_be_bytes());
            }
            extensions.push(ENTRY_OFFSETS, &content)?;
        }
        if let Some(content) = link {
            extensions.push(SPLIT_INDEX, content)?;
        }
        if let Some(content) = self.extension(CACHE_TREE).filter(|_| !has_null_id && !self.drop_cache_tree) {
            extensions.push(CACHE_TREE, content)?;
        }
        if let Some(records) = &self.resolve_undo {
            extensions.push(RESOLVE_UNDO, &resolve_undo::encode(records))?;
        }
        if self.extension(UNTRACKED_CACHE).is_some()
            && self.fsmonitor_token().is_some()
            && !self.fsmonitor_apply()
        {
            let work_tree = policy.repository().work_tree.clone();
            let hash_len = self.hash.raw_len();
            crate::fsmonitor::invalidate_stale_untracked(self, work_tree.as_deref(), hash_len);
        }
        if let Some(content) = self.extension(UNTRACKED_CACHE) {
            extensions.push(UNTRACKED_CACHE, content)?;
        }
        if let Some(content) = self.extension(FSMONITOR) {
            extensions.push(FSMONITOR, content)?;
        }
        if self.sparsity != super::sparse::Sparsity::Expanded {
            extensions.push(SPARSE_DIRECTORIES, &[])?;
        }
        let mut out = extensions.finish()?;

        if policy.skip_hash {
            out.resize(out.len() + self.hash.raw_len(), 0);
        } else {
            let mut hasher = self.hash.hasher();
            hasher.update(&out);
            let checksum = hasher.finish().map_err(collision)?;
            out.extend_from_slice(checksum.as_raw());
        }
        Ok(out)
    }

    /// Makes later commands read the files that changed without a visible change of status.
    fn reset_falsely_clean(&mut self, worktree: &Worktree<'_>) -> Result<()> {
        for at in 0..self.entries.len() {
            let entry = &self.entries[at];
            if !entry.uptodate
                && self.is_racy(entry, worktree.settings())
                && worktree.is_falsely_clean(self, entry)?
            {
                self.entries[at].stat.size = 0;
            }
        }
        Ok(())
    }

    fn check_null_ids(&self, policy: &WritePolicy<'_>, notices: &Notices) -> Result<bool> {
        let mut found = false;
        for entry in self.entries.iter().filter(|entry| entry.oid.is_null()) {
            let text = message([&"cache entry has null sha1: " as _, &entry.path as _]);
            if !policy.allows_null_ids {
                return Err(Error::failed(text));
            }
            notices.warning(text);
            found = true;
        }
        Ok(found)
    }

    /// How many blocks the offset table lists; without one, all entries are one block.
    fn block_count(&self, policy: &WritePolicy<'_>) -> usize {
        let count = self.entries.len();
        match policy.threads {
            None | Some(1) => 1,
            Some(_) if !policy.records_entry_offsets => 1,
            Some(0) => {
                let processors = thread::available_parallelism().map_or(1, usize::from);
                (count / ENTRIES_PER_THREAD).min(processors - 1)
            }
            Some(threads) => usize::try_from(threads).unwrap_or(0).min(count),
        }
    }

    fn encode_entry(&self, entry: &Entry, before: &[u8], shares: bool, out: &mut Vec<u8>) {
        let start = out.len();
        let stat = &entry.stat;
        for field in [
            stat.changed.0,
            stat.changed.1,
            stat.modified.0,
            stat.modified.1,
            stat.device,
            stat.inode,
            entry.mode.bits().into(),
            stat.user,
            stat.group,
            stat.size,
        ] {
            out.extend_from_slice(&field.to_be_bytes());
        }
        out.extend_from_slice(entry.oid.as_raw());
        let more = extended_flags(entry);
        let mut flags = u16::try_from(entry.path.len()).unwrap_or(NAME_LENGTH).min(NAME_LENGTH);
        flags |= (entry.stage as u16) << 12;
        if entry.assume_valid {
            flags |= ASSUME_VALID;
        }
        if more != 0 {
            flags |= EXTENDED;
        }
        out.extend_from_slice(&flags.to_be_bytes());
        if more != 0 {
            out.extend_from_slice(&more.to_be_bytes());
        }
        if self.version == 4 {
            let shared = entry.path.iter().zip(before).take_while(|(a, b)| shares && a == b).count();
            encode_varint(before.len() - shared, out);
            out.extend_from_slice(&entry.path[shared..]);
            out.push(0);
        } else {
            out.extend_from_slice(&entry.path);
            out.push(0);
            out.resize(start + (out.len() - start).next_multiple_of(8), 0);
        }
    }
}

/// The path before the first entry of a block.
fn name_before(entries: &[Entry], block: usize, block_length: usize) -> &[u8] {
    match (block * block_length).checked_sub(1) {
        Some(last) => &entries[last].path,
        None => b"",
    }
}

fn extended_flags(entry: &Entry) -> u16 {
    let mut flags = 0;
    if entry.skip_worktree {
        flags |= SKIP_WORKTREE;
    }
    if entry.intent_to_add {
        flags |= INTENT_TO_ADD;
    }
    flags
}

/// A length or an offset as the format stores it.
fn length(value: usize) -> Result<u32> {
    u32::try_from(value).map_err(|_| Error::unsupported("writing an index of 4 GiB or more"))
}

fn collision(_: Collision) -> Error {
    Error::fatal("SHA-1 appears to be part of a collision attack")
}

/// Upstream `encode_varint`, the encoding that [`Index::parse`] reads.
fn encode_varint(mut value: usize, out: &mut Vec<u8>) {
    let start = out.len();
    out.push((value & 127) as u8);
    value >>= 7;
    while value != 0 {
        value -= 1;
        out.push(128 | (value & 127) as u8);
        value >>= 7;
    }
    out[start..].reverse();
}

struct Extensions {
    out: Vec<u8>,
    end_of_entries: u32,
    /// Hashes the signature and size of each extension, for `EOIE`.
    headers: Option<Hasher>,
}

impl Extensions {
    fn push(&mut self, signature: [u8; 4], content: &[u8]) -> Result<()> {
        let size = length(content.len())?.to_be_bytes();
        if let Some(headers) = &mut self.headers {
            headers.update(&signature);
            headers.update(&size);
        }
        self.out.extend_from_slice(&signature);
        self.out.extend_from_slice(&size);
        self.out.extend_from_slice(content);
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>> {
        if let Some(headers) = self.headers.take() {
            let digest = headers.finish().map_err(collision)?;
            let content = [&self.end_of_entries.to_be_bytes()[..], digest.as_raw()].concat();
            self.push(END_OF_ENTRIES, &content)?;
        }
        Ok(self.out)
    }
}
