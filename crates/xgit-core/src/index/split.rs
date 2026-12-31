//! Split index: a shared base index plus the entries that changed on top of it.
//!
//! Ported from upstream `split-index.c` and the split-index parts of `read-cache.c`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use super::read::{encode_ewah, parse_ewah};
use super::{Entry, Index, Worktree, WritePolicy};
use crate::error::errno_text;
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Split {
    pub(super) base_oid: Option<Oid>,
    pub(super) base: Vec<Entry>,
    pub(super) ordered: bool,
}

pub(super) struct Link {
    pub(super) base_oid: Oid,
    pub(super) delete: Vec<usize>,
    pub(super) replace: Vec<usize>,
}

pub(super) enum Prepared {
    Unified,
    Split { entries: Vec<Entry>, link: Vec<u8>, shared: Option<SharedIndex> },
}

pub(super) struct SharedIndex {
    pub(super) bytes: Vec<u8>,
    pub(super) oid: Oid,
}

pub(super) enum StoreOutcome {
    Written,
    CannotCreate,
}

impl Index {
    /// Upstream `add_split_index`: enable a split index and ask for a new shared base.
    pub fn add_split_index(&mut self) {
        if self.split.is_none() {
            self.split = Some(Split { base_oid: None, base: Vec::new(), ordered: true });
            self.changed = true;
        }
    }

    /// Upstream `cache_changed |= SPLIT_INDEX_ORDERED`.
    pub fn mark_split_index_ordered(&mut self) {
        if let Some(split) = self.split.as_mut() {
            split.ordered = true;
            self.changed = true;
        }
    }

    /// Upstream `remove_split_index`: fold the index back into one file.
    pub fn remove_split_index(&mut self) {
        if self.split.take().is_some() {
            self.changed = true;
        }
        self.remove_extension(super::SPLIT_INDEX);
    }

    pub fn is_split(&self) -> bool {
        self.split.is_some()
    }

    pub fn split_base_oid(&self) -> Option<&Oid> {
        self.split.as_ref().and_then(|split| split.base_oid.as_ref())
    }
}

pub(super) fn parse_link(content: &[u8], hash: HashKind) -> Result<Link> {
    let raw_len = hash.raw_len();
    let base_oid = content
        .get(..raw_len)
        .and_then(|raw| Oid::from_raw(hash, raw))
        .ok_or_else(|| Error::fatal("index file corrupt"))?;
    let rest = &content[raw_len..];
    if rest.is_empty() {
        return Ok(Link { base_oid, delete: Vec::new(), replace: Vec::new() });
    }
    let (delete, used) = parse_ewah(rest).ok_or_else(|| Error::fatal("index file corrupt"))?;
    let rest = rest.get(used..).ok_or_else(|| Error::fatal("index file corrupt"))?;
    let (replace, used) = parse_ewah(rest).ok_or_else(|| Error::fatal("index file corrupt"))?;
    if used != rest.len() {
        return Err(Error::fatal("index file corrupt"));
    }
    Ok(Link { base_oid, delete, replace })
}

pub(super) fn link_bytes(
    hash: HashKind,
    base_oid: Option<&Oid>,
    delete: &[usize],
    replace: &[usize],
) -> Vec<u8> {
    let mut out = base_oid
        .map_or_else(|| Oid::null(hash).as_raw().to_vec(), |oid| oid.as_raw().to_vec());
    out.extend_from_slice(&encode_ewah(delete));
    out.extend_from_slice(&encode_ewah(replace));
    out
}

fn entry_differs(current: &Entry, base: &Entry) -> bool {
    current.stage != base.stage
        || current.mode != base.mode
        || current.oid != base.oid
        || current.stat != base.stat
        || current.assume_valid != base.assume_valid
        || current.skip_worktree != base.skip_worktree
        || current.intent_to_add != base.intent_to_add
}

fn max_percent_change(policy: &WritePolicy<'_>) -> Result<i64> {
    match policy.repository().config.integer("splitindex.maxpercentchange")? {
        Some(value) if (0..=100).contains(&value) => Ok(value),
        Some(value) => Err(Error::fatal(format!(
            "splitIndex.maxPercentChange value '{value}' should be between 0 and 100"
        ))),
        None => Ok(-1),
    }
}

pub(super) fn prepare(
    index: &mut Index,
    policy: &WritePolicy<'_>,
    worktree: &Worktree<'_>,
    notices: &Notices,
    test_split: bool,
) -> Result<Prepared> {
    if test_split {
        match index.split.as_mut() {
            None => {
                index.split = Some(Split { base_oid: None, base: Vec::new(), ordered: true });
                index.changed = true;
            }
            Some(split) => {
                let first = split.base_oid.as_ref().map_or(0, |oid| oid.as_raw()[0]);
                if first & 15 < 6 {
                    split.ordered = true;
                    index.changed = true;
                }
            }
        }
    }
    let Some(split) = index.split.as_ref() else { return Ok(Prepared::Unified) };
    if index.sparsity != super::sparse::Sparsity::Expanded {
        return Err(Error::fatal("cannot use split index with a sparse index"));
    }
    let max = max_percent_change(policy)?;
    let not_shared = index.entries.iter().filter(|entry| entry.base_index == 0).count();
    let too_many = match max {
        0 => true,
        100 => false,
        _ => {
            let limit = if max < 0 { 20 } else { max };
            let total = i64::try_from(index.entries.len()).unwrap_or(i64::MAX);
            let not = i64::try_from(not_shared).unwrap_or(i64::MAX);
            total.saturating_mul(limit) < not.saturating_mul(100)
        }
    };
    let new_shared = split.ordered || too_many;
    let mut shared_out = None;
    if new_shared {
        let mut shared = Index::empty(index.hash);
        shared.version = index.version;
        shared.timestamp = index.timestamp;
        shared.entries = index.entries.clone();
        for entry in &mut shared.entries {
            entry.base_index = 0;
            entry.update_in_base = false;
        }
        let mut shared_policy = policy.clone();
        shared_policy.skip_hash = false;
        let bytes = shared.encode(&shared_policy, worktree, notices)?;
        let hash = index.hash;
        let trailer = bytes
            .get(bytes.len() - hash.raw_len()..)
            .and_then(|raw| Oid::from_raw(hash, raw))
            .ok_or_else(|| Error::fatal("cannot hash shared index"))?;
        if index.version == 0 {
            index.version = shared.version();
        }
        let base: Vec<Entry> = index
            .entries
            .iter()
            .cloned()
            .map(|mut entry| {
                entry.base_index = 0;
                entry.update_in_base = false;
                entry
            })
            .collect();
        let Some(split) = index.split.as_mut() else {
            return Err(Error::fatal("split index disappeared while writing it"));
        };
        split.base = base;
        split.base_oid = Some(trailer);
        split.ordered = false;
        for (at, entry) in index.entries.iter_mut().enumerate() {
            entry.base_index =
                u32::try_from(at + 1).map_err(|_| Error::unsupported("an index with too many entries"))?;
            entry.update_in_base = false;
        }
        shared_out = Some(SharedIndex { bytes, oid: trailer });
    }
    if index
        .split
        .as_ref()
        .is_some_and(|split| split.base.iter().any(|entry| entry.oid.is_null()))
    {
        index.drop_cache_tree = true;
    }
    let (entries, link) = split_plan(index, worktree)?;
    Ok(Prepared::Split { entries, link, shared: shared_out })
}

fn split_plan(index: &mut Index, worktree: &Worktree<'_>) -> Result<(Vec<Entry>, Vec<u8>)> {
    let hash = index.hash;
    let settings = worktree.settings();
    let Some(split) = index.split.as_ref() else {
        return Ok((Vec::new(), link_bytes(hash, None, &[], &[])));
    };
    let mut clear = Vec::new();
    for (at, entry) in index.entries.iter().enumerate() {
        let position = entry.base_index as usize;
        if position == 0 {
            continue;
        }
        match split.base.get(position - 1) {
            Some(base) if base.path == entry.path && base.stage == entry.stage => {}
            _ => clear.push(at),
        }
    }
    for at in clear {
        index.entries[at].base_index = 0;
        index.entries[at].update_in_base = false;
    }
    let Some(split) = index.split.as_ref() else {
        return Ok((Vec::new(), link_bytes(hash, None, &[], &[])));
    };
    let base = &split.base;
    let mut matched: Vec<Option<usize>> = vec![None; base.len()];
    for (at, entry) in index.entries.iter().enumerate() {
        if entry.base_index > 0 {
            matched[entry.base_index as usize - 1] = Some(at);
        }
    }
    let mut delete = Vec::new();
    let mut replace = Vec::new();
    let mut replacements = Vec::new();
    for pos in 0..base.len() {
        match matched[pos] {
            Some(at) => {
                let entry = &index.entries[at];
                let differs = entry_differs(entry, &base[pos]) || entry.update_in_base;
                let racy = !entry.uptodate && index.is_racy(entry, settings);
                if differs || racy {
                    replace.push(pos);
                    let mut stripped = entry.clone();
                    stripped.path.clear();
                    stripped.base_index = 0;
                    stripped.update_in_base = false;
                    replacements.push(stripped);
                }
            }
            None => delete.push(pos),
        }
    }
    let additions: Vec<Entry> = index
        .entries
        .iter()
        .filter(|entry| entry.base_index == 0)
        .cloned()
        .collect();
    let mut entries = replacements;
    entries.extend(additions);
    let link = link_bytes(hash, split.base_oid.as_ref(), &delete, &replace);
    Ok((entries, link))
}

pub(super) fn store_shared(
    dir: &Path,
    shared: &SharedIndex,
    policy: &WritePolicy<'_>,
    notices: &Notices,
) -> Result<StoreOutcome> {
    let mut temp = None;
    for _ in 0..16384 {
        let path = dir.join(format!("sharedindex_{}", crate::tempfile::random_suffix()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true).mode(0o666);
        match options.open(&path) {
            Ok(mut file) => {
                let written = file.write_all(&shared.bytes).and_then(|()| file.sync_all());
                drop(file);
                if let Err(error) = written {
                    let _ = fs::remove_file(&path);
                    return Err(Error::io("unable to write", &path, &error));
                }
                temp = Some(path);
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Ok(StoreOutcome::CannotCreate),
        }
    }
    let Some(temp) = temp else { return Ok(StoreOutcome::CannotCreate) };
    if let Err(error) = policy.lock_options().sharing.apply(&temp) {
        let _ = fs::remove_file(&temp);
        return Err(Error::io("cannot fix permission bits on", &temp, &error));
    }
    let target = dir.join(format!("sharedindex.{}", shared.oid));
    if let Err(error) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(Error::io("unable to rename", &temp, &error));
    }
    clean_shared_index_files(dir, &shared.oid, policy, notices)?;
    Ok(StoreOutcome::Written)
}

/// Removes shared index files older than `splitIndex.sharedIndexExpire`, keeping the one just
/// written. Upstream `clean_shared_index_files`.
fn clean_shared_index_files(
    dir: &Path,
    current: &Oid,
    policy: &WritePolicy<'_>,
    notices: &Notices,
) -> Result<()> {
    let now = crate::date::now(policy.environment());
    let configured = policy.repository().config.string("splitindex.sharedindexexpire")?;
    let text = configured.unwrap_or(b"2.weeks.ago");
    if text != b"now" && crate::date::approxidate(text, now) >= now {
        let mut message = b"Invalid splitIndex.sharedIndexExpire: '".to_vec();
        message.extend_from_slice(text);
        message.push(b'\'');
        return Err(Error::fatal(message));
    }
    let expiration = crate::date::approxidate(text, now) as u64;
    if expiration == 0 {
        return Ok(());
    }
    let current_hex = current.to_string();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            notices.error(format!("unable to open git dir: {}: {}", dir.display(), errno_text(&error)));
            return Ok(());
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(hex) = name.as_os_str().as_bytes().strip_prefix(b"sharedindex.") else { continue };
        if hex == current_hex.as_bytes() {
            continue;
        }
        let path = entry.path();
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(error) => {
                notices.error(format!("could not stat '{}': {}", path.display(), errno_text(&error)));
                continue;
            }
        };
        if (meta.mtime() as u64) <= expiration
            && let Err(error) = fs::remove_file(&path)
        {
            notices.warning(format!("unable to unlink: {}: {}", path.display(), errno_text(&error)));
        }
    }
    Ok(())
}

/// Sets a file's access and modification times to now. Upstream `freshen_shared_index`.
pub(super) fn freshen(path: &Path) -> bool {
    const NOW: rustix::fs::Timespec = rustix::fs::Timespec { tv_sec: 0, tv_nsec: rustix::fs::UTIME_NOW };
    let times = rustix::fs::Timestamps { last_access: NOW, last_modification: NOW };
    rustix::fs::utimensat(rustix::fs::CWD, path, &times, rustix::fs::AtFlags::empty()).is_ok()
}
