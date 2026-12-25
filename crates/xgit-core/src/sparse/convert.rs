//! Expanding and collapsing a sparse index, and writing it back.
//!
//! Ported from upstream Git `sparse-index.c` (`convert_to_sparse`, `convert_to_sparse_rec`,
//! `expand_index`, `add_path_to_index`) and the sparse parts of `read-cache.c`.

use crate::cache_tree::{self, CacheTree, WriteFlags};
use crate::environment::Environment;
use crate::index::{Entry, Index, Stage, WritePolicy, Worktree};
use crate::lockfile::Lock;
use crate::loose;
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::tree::{self, Mode};
use crate::{Error, Result};

use super::pattern::PatternList;

fn tree_entries(odb: &Odb, oid: Oid) -> Result<Vec<(Mode, Vec<u8>, Oid)>> {
    let Some(object) = odb.read(&oid)? else {
        return Err(Error::failed(format!("Could not read {oid}")));
    };
    let mut out = Vec::new();
    for entry in tree::entries(&object.data, oid.kind()) {
        let entry = entry?;
        out.push((entry.mode, entry.name.to_vec(), entry.oid));
    }
    Ok(out)
}

fn expand_tree(
    odb: &Odb,
    oid: Oid,
    base: &mut Vec<u8>,
    patterns: Option<&PatternList>,
    out: &mut Vec<Entry>,
) -> Result<()> {
    for (mode, name, child_oid) in tree_entries(odb, oid)? {
        let len = base.len();
        base.extend_from_slice(&name);
        if mode.is_directory() {
            if let Some(patterns) = patterns {
                let mut probe = base.clone();
                probe.extend_from_slice(b"/-");
                let matched = patterns.directory_probe_matches(&probe);
                if !matched {
                    base.push(b'/');
                    out.push(Entry {
                        skip_worktree: true,
                        ..Entry::new(base.clone(), Stage::Merged, Mode::DIRECTORY, child_oid)
                    });
                    base.truncate(len);
                    continue;
                }
            }
            base.push(b'/');
            expand_tree(odb, child_oid, base, patterns, out)?;
            base.truncate(len);
        } else {
            out.push(Entry {
                skip_worktree: true,
                ..Entry::new(base.clone(), Stage::Merged, mode, child_oid)
            });
            base.truncate(len);
        }
    }
    Ok(())
}

/// Expands every sparse directory entry of `index` into its files. `patterns` limits the
/// expansion the way upstream `expand_index` does: directories outside a cone stay sparse.
pub(crate) fn expand_index(
    index: &mut Index,
    odb: &Odb,
    patterns: Option<&PatternList>,
) -> Result<bool> {
    if !index.entries().iter().any(|entry| entry.mode.is_directory()) {
        return Ok(false);
    }
    let patterns = patterns.filter(|patterns| patterns.use_cone_patterns());
    let entries = index.entries().to_vec();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if !entry.mode.is_directory() {
            out.push(entry);
            continue;
        }
        let mut base = entry.path.clone();
        if !base.ends_with(b"/") {
            base.push(b'/');
        }
        expand_tree(odb, entry.oid, &mut base, patterns, &mut out)?;
    }
    let hash = odb.hash();
    let version = index_version(&out, index.version());
    *index = index_from_entries(&out, hash, version, odb.notices())?;
    Ok(true)
}

fn index_version(entries: &[Entry], current: u32) -> u32 {
    let needs_extended = entries.iter().any(|entry| entry.skip_worktree || entry.intent_to_add);
    let mut version = if current == 0 { 3 } else { current };
    if needs_extended && version < 3 {
        version = 3;
    }
    version
}

/// Rebuilds an in-memory index from `entries`.
pub(crate) fn index_from_entries(
    entries: &[Entry],
    hash: HashKind,
    version: u32,
    notices: &Notices,
) -> Result<Index> {
    let data = encode_index(entries, hash, version)?;
    let mut index = Index::parse(std::path::Path::new("index"), &data, hash, notices)?;
    index.set_version(version);
    index.forget_changes();
    Ok(index)
}

fn hash_bytes(hash: HashKind, bytes: &[u8]) -> Result<Vec<u8>> {
    let mut hasher = hash.hasher();
    hasher.update(bytes);
    let oid = hasher.finish().map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
    Ok(oid.as_raw().to_vec())
}

/// Serializes entries into an index file the standard parser accepts, so that the sparse
/// entries can travel through the shared index writer.
fn encode_index(entries: &[Entry], hash: HashKind, version: u32) -> Result<Vec<u8>> {
    const EXTENDED: u16 = 0x4000;
    const ASSUME_VALID: u16 = 0x8000;
    const SKIP_WORKTREE: u16 = 0x4000;
    const INTENT_TO_ADD: u16 = 0x2000;
    const NAME_LENGTH: u16 = 0x0fff;
    let mut out = b"DIRC".to_vec();
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    let mut before: Vec<u8> = Vec::new();
    for entry in entries {
        let start = out.len();
        let stat = &entry.stat;
        for field in [
            stat.changed.0,
            stat.changed.1,
            stat.modified.0,
            stat.modified.1,
            stat.device,
            stat.inode,
            u32::from(entry.mode.bits()),
            stat.user,
            stat.group,
            stat.size,
        ] {
            out.extend_from_slice(&field.to_be_bytes());
        }
        out.extend_from_slice(entry.oid.as_raw());
        let mut more = 0u16;
        if entry.skip_worktree {
            more |= SKIP_WORKTREE;
        }
        if entry.intent_to_add {
            more |= INTENT_TO_ADD;
        }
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
        if version == 4 {
            let shared = entry.path.iter().zip(before.iter()).take_while(|(a, b)| a == b).count();
            encode_varint(before.len() - shared, &mut out);
            out.extend_from_slice(&entry.path[shared..]);
            out.push(0);
        } else {
            out.extend_from_slice(&entry.path);
            out.push(0);
            out.resize(start + (out.len() - start).next_multiple_of(8), 0);
        }
        before = entry.path.clone();
    }
    let checksum = hash_bytes(hash, &out)?;
    out.extend_from_slice(&checksum);
    Ok(out)
}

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

fn subtree<'a>(tree: &'a CacheTree, name: &[u8]) -> Option<&'a CacheTree> {
    tree.children().find(|(child, _)| *child == name).map(|(_, tree)| tree)
}

fn convert_rec(
    entries: &[Entry],
    start: usize,
    end: usize,
    ct_path: &[u8],
    tree: &CacheTree,
    patterns: &PatternList,
    out: &mut Vec<Entry>,
) {
    let can_convert = !patterns.path_in_sparse_checkout(ct_path)
        && entries[start..end].iter().all(|entry| {
            entry.stage == Stage::Merged && entry.mode != Mode::GITLINK && entry.skip_worktree
        });
    if can_convert {
        out.push(Entry {
            skip_worktree: true,
            ..Entry::new(ct_path.to_vec(), Stage::Merged, Mode::DIRECTORY, tree.oid())
        });
        return;
    }
    let ct_path_len = ct_path.len();
    let mut at = start;
    while at < end {
        let entry = &entries[at];
        let rest = &entry.path[ct_path_len.min(entry.path.len())..];
        let Some(slash) = rest.iter().position(|&byte| byte == b'/') else {
            out.push(entry.clone());
            at += 1;
            continue;
        };
        let child = subtree(tree, &rest[..slash]);
        let Some(child) = child else {
            out.push(entry.clone());
            at += 1;
            continue;
        };
        let span = child.entry_count();
        if span < 0 {
            out.push(entry.clone());
            at += 1;
            continue;
        }
        let span = usize::try_from(span).unwrap_or(0);
        if span == 0 || at + span > end {
            out.push(entry.clone());
            at += 1;
            continue;
        }
        let mut child_path = entry.path[..ct_path_len + slash + 1].to_vec();
        if !child_path.ends_with(b"/") {
            child_path.push(b'/');
        }
        convert_rec(entries, at, at + span, &child_path, child, patterns, out);
        at += span;
    }
}

/// Upstream `convert_to_sparse`: collapses entries outside the cone whose files are all
/// skipped. Returns `None` when the index cannot be sparse.
pub(crate) fn collapse_entries(
    entries: &[Entry],
    cache_tree: &CacheTree,
    patterns: &PatternList,
) -> Option<Vec<Entry>> {
    if entries.iter().any(|entry| entry.stage != Stage::Merged) {
        return None;
    }
    let mut out = Vec::with_capacity(entries.len());
    convert_rec(entries, 0, entries.len(), b"", cache_tree, patterns, &mut out);
    Some(out)
}

/// Ensures the index has a valid cache tree, writing missing tree objects. Upstream
/// `cache_tree_update` before a collapse.
pub(crate) fn ensure_cache_tree(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
) -> Result<Option<CacheTree>> {
    let hash = odb.hash();
    let stored = index
        .extension(cache_tree::EXTENSION)
        .map(|data| CacheTree::read(data, hash))
        .transpose()?
        .flatten();
    let valid = match &stored {
        Some(tree) => tree.fully_valid(odb)?,
        None => false,
    };
    if valid {
        return Ok(stored);
    }
    let writer = loose::Writer::open(odb, &repository.config, environment)?;
    let flags = WriteFlags { missing_ok: true, silent: true, ..WriteFlags::default() };
    match cache_tree::write_tree(index, odb, &writer, flags, None)? {
        cache_tree::Answer::Tree(_) => {}
        _ => return Ok(None),
    }
    let tree = index
        .extension(cache_tree::EXTENSION)
        .map(|data| CacheTree::read(data, hash))
        .transpose()?
        .flatten();
    match tree {
        Some(tree) if tree.fully_valid(odb)? => Ok(Some(tree)),
        _ => Ok(None),
    }
}

/// An environment that lets the shared writer write the sparse index this module converts.
/// Upstream lets `index.sparse` reach the writer; the shared policy still refuses it.
fn policy_environment(environment: &Environment) -> Environment {
    let mut environment = environment.clone();
    environment.set("GIT_TEST_SPARSE_INDEX", "false");
    environment
}

/// The policy used to write the index from this command.
pub(crate) fn write_policy<'a>(
    repository: &'a Repository,
    environment: &Environment,
    prefix: &std::ffi::OsStr,
    notices: &Notices,
) -> Result<WritePolicy<'a>> {
    let environment = policy_environment(environment);
    WritePolicy::load(repository, &environment, prefix, notices)
}

/// Writes `index` through its lock. When `sparse` is set, the entries are collapsed into
/// sparse directory entries first and the sparse index is written instead.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_index(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index_path: &std::path::Path,
    prefix: &std::ffi::OsStr,
    sparse_patterns: Option<&PatternList>,
    worktree_updated: bool,
    notices: &Notices,
) -> Result<()> {
    let policy = write_policy(repository, environment, prefix, notices)?;
    let lock = Lock::acquire(index_path, policy.lock_options())?;
    let worktree = Worktree::open(repository, environment, odb)?;
    if let Some(patterns) = sparse_patterns {
        let Some(tree) = ensure_cache_tree(index, repository, environment, odb)? else {
            return Err(Error::Status(1));
        };
        let Some(entries) = collapse_entries(index.entries(), &tree, patterns) else {
            return Err(Error::Status(1));
        };
        let hash = odb.hash();
        let version = index_version(&entries, index.version());
        let mut sparse_index = index_from_entries(&entries, hash, version, notices)?;
        let writer = loose::Writer::open(odb, &repository.config, environment)?;
        let flags = WriteFlags { missing_ok: true, silent: true, ..WriteFlags::default() };
        let mut root = CacheTree::empty(hash);
        if !root.update(&sparse_index, odb, &writer, flags)? {
            return Err(Error::Status(1));
        }
        let mut data = Vec::new();
        root.write(&mut data)?;
        sparse_index.set_cache_tree(data);
        if worktree_updated {
            sparse_index.mark_skip_worktree_updated();
        }
        return sparse_index.write(lock, &policy, &worktree, notices, || Error::Status(1));
    }
    if worktree_updated {
        index.mark_skip_worktree_updated();
    }
    index.write(lock, &policy, &worktree, notices, || Error::Status(1))
}
