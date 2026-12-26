//! Sparse directory entries in the index, and converting between full and sparse indexes.
//!
//! Ported from upstream Git `sparse-index.c` and the sparse parts of `read-cache.c`:
//! `is_sparse_index_allowed`, `convert_to_sparse`, `convert_to_sparse_rec`,
//! `expand_index`, `add_path_to_index`, `ensure_full_index`, `ensure_correct_sparsity`,
//! `clear_skip_worktree_from_present_files`.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use super::{CACHE_TREE, Entry, Index, Stage};
use crate::error::message;
use crate::cache_tree::{CacheTree, WriteFlags};
use crate::environment::Environment;
use crate::loose;
use crate::odb::{Notices, Odb};
use crate::repository::Repository;
use crate::sparse::{PatternList, SparseSettings};
use crate::trace2::{self, Region};
use crate::tree::{self, Mode};
use crate::{Error, Result};

/// Upstream `enum sparse_index_mode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Sparsity {
    /// Upstream `INDEX_EXPANDED`: no sparse directories, or a full index kept in memory.
    #[default]
    Expanded,
    /// Upstream `INDEX_COLLAPSED`: sparse directories stand for everything outside the cone.
    Collapsed,
    /// Upstream `INDEX_PARTIALLY_SPARSE`: expanded along a new cone, still sparse elsewhere.
    PartiallySparse,
}

/// How a command reads the index: upstream `command_requires_full_index`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullIndex {
    /// The command expands a sparse index while reading it.
    Required,
    /// The command keeps a sparse index sparse, as `ls-files` and `read-tree` do.
    NotRequired,
}

/// Whether a write may collapse the index to sparse directories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SparseWrite {
    /// Check `core.sparseCheckout`, `core.sparseCheckoutCone` and `index.sparse`.
    Config,
    /// Collapse in memory without consulting `index.sparse`.
    MemoryOnly,
    /// Never collapse; the caller controls the index shape itself.
    Forbidden,
}

static GIVE_ADVICE_ON_EXPANSION: AtomicBool = AtomicBool::new(true);

const ADVICE_MSG: &[u8] = b"The sparse index is expanding to a full index, a slow operation.
Your working directory likely has contents that are outside of
your sparse-checkout patterns. Use 'git sparse-checkout list' to
see your sparse-checkout definition and compare it to your working
directory contents. Cleaning up any merge conflicts or staged
changes before running 'git sparse-checkout clean' or 'git
sparse-checkout reapply' may assist in this cleanup.";

/// Clears upstream's `give_advice_on_expansion`, as `sparse-checkout disable` does.
pub(crate) fn suppress_expansion_advice() {
    GIVE_ADVICE_ON_EXPANSION.store(false, AtomicOrdering::Relaxed);
}

fn region<'a>(repository: &Repository, label: &'a str) -> Region<'a> {
    Region::new("index", label, Some(trace2::RepositoryId::of(repository)))
}

fn writer<'a>(
    repository: &'a Repository,
    environment: &Environment,
    odb: &'a Odb,
) -> Result<loose::Writer<'a>> {
    loose::Writer::open(odb, &repository.config, environment)
}

/// Recomputes the cache tree of `index` and stores it in the `TREE` extension. Returns whether
/// the tree is valid afterwards.
pub(crate) fn refresh_cache_tree(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    flags: WriteFlags,
) -> Result<bool> {
    index.remove_extension(CACHE_TREE);
    let hash = odb.hash();
    let mut root = CacheTree::empty(hash);
    let tree_writer = writer(repository, environment, odb)?;
    if !root.update(index, odb, &tree_writer, flags)? {
        return Ok(false);
    }
    let mut data = Vec::new();
    root.write(&mut data)?;
    index.set_cache_tree(data);
    Ok(true)
}

fn cached_tree(index: &Index, odb: &Odb) -> Result<Option<CacheTree>> {
    let hash = odb.hash();
    index
        .extension(CACHE_TREE)
        .map(|data| CacheTree::read(data, hash))
        .transpose()
        .map(Option::flatten)
}

struct TreeEntry {
    mode: Mode,
    oid: crate::oid::Oid,
    name: Vec<u8>,
}

fn tree_entries(odb: &Odb, oid: crate::oid::Oid) -> Result<Vec<TreeEntry>> {
    let Some(object) = odb.read(&oid)? else {
        return Err(Error::failed(format!("Could not read {oid}")));
    };
    if object.kind != crate::object::ObjectKind::Tree {
        return Err(Error::failed(format!("Object {oid} not a tree")));
    }
    let mut out = Vec::new();
    for entry in tree::entries(&object.data, oid.kind()) {
        let entry = entry?;
        out.push(TreeEntry { mode: entry.mode, oid: entry.oid, name: entry.name.to_vec() });
    }
    Ok(out)
}

fn sparse_entry(path: Vec<u8>, mode: Mode, oid: crate::oid::Oid) -> Entry {
    Entry { skip_worktree: true, ..Entry::new(path, Stage::Merged, mode, oid) }
}

/// Upstream `read_tree_at` with `add_path_to_index`. `base` ends in `/` unless empty.
fn expand_tree(
    odb: &Odb,
    oid: crate::oid::Oid,
    base: &mut Vec<u8>,
    patterns: Option<&PatternList>,
    out: &mut Vec<Entry>,
) -> Result<()> {
    for child in tree_entries(odb, oid)? {
        let len = base.len();
        base.extend_from_slice(&child.name);
        if child.mode.is_directory() {
            if let Some(patterns) = patterns {
                let mut probe = base.clone();
                probe.extend_from_slice(b"/-");
                if patterns.probe_matches(&probe) {
                    base.push(b'/');
                    expand_tree(odb, child.oid, base, Some(patterns), out)?;
                    base.truncate(len);
                    continue;
                }
                base.push(b'/');
                out.push(sparse_entry(base.clone(), Mode::DIRECTORY, child.oid));
                base.truncate(len);
                continue;
            }
            base.push(b'/');
            expand_tree(odb, child.oid, base, patterns, out)?;
            base.truncate(len);
            continue;
        }
        out.push(sparse_entry(base.clone(), child.mode, child.oid));
        base.truncate(len);
    }
    Ok(())
}

fn should_expand(patterns: Option<&PatternList>, path: &[u8]) -> bool {
    match patterns {
        None => true,
        Some(patterns) => patterns.sparse_dir_matches(path),
    }
}

/// Upstream `expand_index` and `ensure_full_index`.
///
/// With cone `patterns`, only sparse directories the new cone reaches are expanded; other
/// sparse directories remain. Without them the whole index becomes full.
///
/// # Errors
///
/// Fails on a missing tree, an unreadable configuration value, or a cache tree that cannot be
/// written.
pub fn expand_index(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    patterns: Option<&PatternList>,
) -> Result<()> {
    if index.sparsity() == Sparsity::Expanded {
        return Ok(());
    }
    let notices = odb.notices();
    let mut patterns = patterns.filter(|patterns| patterns.use_cone_patterns());
    if patterns.is_some() {
        let task = refresh_cache_tree(index, repository, environment, odb, WriteFlags::default());
        match task {
            Ok(true) => {}
            Ok(false) => patterns = None,
            Err(error) => return Err(error),
        }
    }
    if patterns.is_none() && GIVE_ADVICE_ON_EXPANSION.swap(false, AtomicOrdering::Relaxed) {
        let advice = crate::advice::Advice::load(environment, &repository.config)?;
        advice.give(crate::advice::Topic::SparseIndexExpanded, ADVICE_MSG, notices);
    }
    let label = if patterns.is_some() { "expand_index" } else { "ensure_full_index" };
    let region = region(repository, label);
    trace2::region_enter(&region);
    let result = expand_entries(index, odb, patterns);
    match result {
        Ok(()) => {
            index.set_sparsity(if patterns.is_some() {
                Sparsity::PartiallySparse
            } else {
                Sparsity::Expanded
            });
            let _ = refresh_cache_tree(index, repository, environment, odb, WriteFlags::default());
            trace2::region_leave(&region);
            Ok(())
        }
        Err(error) => {
            trace2::region_leave(&region);
            Err(error)
        }
    }
}

fn expand_entries(index: &mut Index, odb: &Odb, patterns: Option<&PatternList>) -> Result<()> {
    let entries = index.entries().to_vec();
    let mut out = Vec::with_capacity(entries.len());
    let mut base = Vec::new();
    for entry in entries {
        if entry.mode.is_directory() {
            if !should_expand(patterns, &entry.path) {
                out.push(entry);
                continue;
            }
            if !entry.skip_worktree {
                odb.notices().warning(format!(
                    "index entry is a directory, but not sparse ({:08x})",
                    u32::from(entry.mode.bits())
                ));
            }
            base.clear();
            base.extend_from_slice(&entry.path);
            if !base.ends_with(b"/") {
                base.push(b'/');
            }
            expand_tree(odb, entry.oid, &mut base, patterns, &mut out)?;
        } else {
            out.push(entry);
        }
    }
    index.replace_entries(out);
    Ok(())
}

/// Upstream `ensure_full_index`.
///
/// # Errors
///
/// As [`expand_index`].
pub fn ensure_full_index(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
) -> Result<()> {
    expand_index(index, repository, environment, odb, None)
}

fn sparse_index_allowed(
    repository: &Repository,
    environment: &Environment,
    notices: &Notices,
) -> Result<Option<PatternList>> {
    let settings = SparseSettings::from_config(repository, environment)?;
    if !settings.apply_sparse_checkout || !settings.core_sparse_checkout_cone {
        return Ok(None);
    }
    if environment.flag("GIT_TEST_SPLIT_INDEX", false)? {
        return Ok(None);
    }
    if !settings.sparse_index {
        return Ok(None);
    }
    let Some(patterns) = PatternList::from_repository(
        &repository.git_dir,
        settings.core_sparse_checkout_cone,
        crate::sparse::ignore_case(repository)?,
        notices,
    )?
    else {
        return Ok(None);
    };
    if !patterns.use_cone_patterns() {
        return Ok(None);
    }
    Ok(Some(patterns))
}

fn collapse_rec(
    entries: &[Entry],
    start: usize,
    end: usize,
    ct_path: &[u8],
    tree: &CacheTree,
    patterns: &PatternList,
    out: &mut Vec<Entry>,
) {
    let can_convert = !patterns.path_in_sparse_checkout(ct_path)
        && entries[start..end]
            .iter()
            .all(|entry| entry.stage == Stage::Merged && entry.mode != Mode::GITLINK && entry.skip_worktree);
    if can_convert {
        out.push(sparse_entry(ct_path.to_vec(), Mode::DIRECTORY, tree.oid()));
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
        let child = tree.children().find(|(name, _)| *name == &rest[..slash]).map(|(_, tree)| tree);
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
        collapse_rec(entries, at, at + span, &child_path, child, patterns, out);
        at += span;
    }
}

fn ensure_valid_cache_tree(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
) -> Result<bool> {
    if let Some(tree) = cached_tree(index, odb)?
        && tree.fully_valid(odb)?
    {
        return Ok(true);
    }
    refresh_cache_tree(
        index,
        repository,
        environment,
        odb,
        WriteFlags { missing_ok: true, ..WriteFlags::default() },
    )
}

/// Collapses a full index into sparse directories when it can. Returns whether it changed.
fn collapse_to_sparse(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    patterns: &PatternList,
) -> Result<bool> {
    if index.entries().is_empty() {
        return Ok(false);
    }
    if index.entries().iter().any(|entry| entry.stage != Stage::Merged) {
        return Ok(false);
    }
    let notices = odb.notices();
    if !ensure_valid_cache_tree(index, repository, environment, odb)? {
        return Ok(false);
    }
    let Some(tree) = cached_tree(index, odb)? else {
        return Ok(false);
    };
    let region = region(repository, "convert_to_sparse");
    trace2::region_enter(&region);
    let mut out = Vec::with_capacity(index.entries().len());
    collapse_rec(index.entries(), 0, index.entries().len(), b"", &tree, patterns, &mut out);
    index.replace_entries(out);
    index.set_sparsity(Sparsity::Collapsed);
    let _ = refresh_cache_tree(index, repository, environment, odb, WriteFlags::default());
    trace2::region_leave(&region);
    let _ = notices;
    Ok(true)
}

/// Upstream `convert_to_sparse`. Returns whether the index became sparse.
///
/// # Errors
///
/// Fails on an invalid configuration value, an unreadable sparse-checkout file, or a cache
/// tree that cannot be written.
pub fn convert_to_sparse(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    write: SparseWrite,
) -> Result<bool> {
    if write == SparseWrite::Forbidden || index.sparsity() == Sparsity::Collapsed {
        return Ok(false);
    }
    if index.entries().is_empty() {
        return Ok(false);
    }
    let notices = odb.notices();
    let patterns = match write {
        SparseWrite::MemoryOnly => {
            let settings = SparseSettings::from_config(repository, environment)?;
            if !settings.apply_sparse_checkout || !settings.core_sparse_checkout_cone {
                return Ok(false);
            }
            let patterns = PatternList::from_repository(
                &repository.git_dir,
                true,
                crate::sparse::ignore_case(repository)?,
                notices,
            )?;
            match patterns {
                Some(patterns) if patterns.use_cone_patterns() => patterns,
                _ => return Ok(false),
            }
        }
        SparseWrite::Config => match sparse_index_allowed(repository, environment, notices)? {
            Some(patterns) => patterns,
            None => return Ok(false),
        },
        SparseWrite::Forbidden => return Ok(false),
    };
    GIVE_ADVICE_ON_EXPANSION.store(false, AtomicOrdering::Relaxed);
    collapse_to_sparse(index, repository, environment, odb, &patterns)
}

/// Upstream `ensure_correct_sparsity`, plus `repo_read_index`'s clearing of skip-worktree
/// marks for files that exist in the worktree.
pub(crate) fn after_read(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    full: FullIndex,
    fresh: bool,
) -> Result<()> {
    match full {
        FullIndex::Required => ensure_full_index(index, repository, environment, odb)?,
        FullIndex::NotRequired => {
            let notices = odb.notices();
            if let Some(patterns) = sparse_index_allowed(repository, environment, notices)? {
                if fresh {
                    index.set_sparsity(Sparsity::Collapsed);
                } else if index.sparsity() != Sparsity::Collapsed && !index.entries().is_empty() {
                    GIVE_ADVICE_ON_EXPANSION.store(false, AtomicOrdering::Relaxed);
                    collapse_to_sparse(index, repository, environment, odb, &patterns)?;
                }
            } else if !fresh {
                ensure_full_index(index, repository, environment, odb)?;
            }
        }
    }
    clear_skip_worktree_from_present_files(repository, environment, odb, index)?;
    Ok(())
}

/// Upstream `clear_skip_worktree_from_present_files`: after an index is read, a file that is
/// marked skip-worktree but exists in the worktree gets its mark cleared, unless
/// `sparse.expectFilesOutsideOfPatterns` says to keep it.
///
/// # Errors
///
/// Fails when the settings are invalid or a sparse directory cannot be expanded.
pub fn clear_skip_worktree_from_present_files(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
) -> Result<()> {
    let settings = SparseSettings::from_config(repository, environment)?;
    if !settings.apply_sparse_checkout {
        return Ok(());
    }
    if repository.config.flag("sparse.expectfilesoutsideofpatterns")?.unwrap_or(false) {
        return Ok(());
    }
    let Some(root) = repository.work_tree.as_deref() else { return Ok(()) };
    let exists = |path: &[u8]| fs::symlink_metadata(root.join(OsStr::from_bytes(path))).is_ok();
    if index.sparsity() != Sparsity::Expanded {
        let present = index.entries().iter().any(|entry| {
            entry.mode.is_directory() && exists(entry.path.strip_suffix(b"/").unwrap_or(&entry.path))
        });
        if present {
            ensure_full_index(index, repository, environment, odb)?;
        }
    }
    let paths: Vec<Vec<u8>> = index
        .entries()
        .iter()
        .filter(|entry| entry.skip_worktree && !entry.mode.is_directory())
        .filter(|entry| exists(&entry.path))
        .map(|entry| entry.path.clone())
        .collect();
    for path in paths {
        index.clear_skip_worktree(&path);
    }
    Ok(())
}

/// Collapses `index` using `patterns`, as `git sparse-checkout` does when it rewrites the
/// index after applying them. Returns whether the index is sparse afterwards.
pub(crate) fn collapse_with_patterns(
    index: &mut Index,
    patterns: &PatternList,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
) -> Result<bool> {
    collapse_to_sparse(index, repository, environment, odb, patterns)
}

/// Upstream `expand_to_path`: expands the whole index when `path` is absent but lies below
/// a sparse directory entry.
pub(crate) fn expand_to_path(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    path: &[u8],
    icase: bool,
) -> Result<()> {
    if index.sparsity() == Sparsity::Expanded {
        return Ok(());
    }
    let matches_name = |name: &[u8], wanted: &[u8]| {
        if icase {
            name.eq_ignore_ascii_case(wanted)
        } else {
            name == wanted
        }
    };
    if index.entries().iter().any(|entry| matches_name(&entry.path, path)) {
        return Ok(());
    }
    let mut end = 0usize;
    while let Some(slash) = path[end..].iter().position(|&byte| byte == b'/') {
        end += slash + 1;
        let prefix = &path[..end];
        let parent = index
            .entries()
            .iter()
            .any(|entry| entry.mode.is_directory() && matches_name(&entry.path, prefix));
        if parent {
            ensure_full_index(index, repository, environment, odb)?;
            return Ok(());
        }
    }
    Ok(())
}

/// A `:path` or `:stage:path` name resolved against a sparse index.
#[derive(Clone, Debug)]
pub enum SparseIndexPath {
    /// The index has no sparse directories, or the name is not an index path: the caller's
    /// normal resolver handles it.
    NotApplicable,
    Found { oid: crate::oid::Oid, mode: Mode, path: Vec<u8> },
    Missing(MissingIndexPath),
}

/// Why an index path lookup found nothing, in the shape the diagnosis needs.
#[derive(Clone, Debug)]
pub struct MissingIndexPath {
    path: Vec<u8>,
    stage: Stage,
    other_stage: Option<Stage>,
    full_path: Vec<u8>,
    full_other_stage: Option<Stage>,
    on_disk: Option<bool>,
}

fn colon_stage(name: &[u8]) -> Option<(&[u8], Stage)> {
    match name {
        [b':', b'0', b':', path @ ..] => Some((path, Stage::Merged)),
        [b':', b'1', b':', path @ ..] => Some((path, Stage::Base)),
        [b':', b'2', b':', path @ ..] => Some((path, Stage::Ours)),
        [b':', b'3', b':', path @ ..] => Some((path, Stage::Theirs)),
        [b':', path @ ..] => Some((path, Stage::Merged)),
        _ => None,
    }
}

pub(crate) fn index_path_from_top(
    repository: &Repository,
    directory: &Path,
    prefix: Option<&[u8]>,
    path: &[u8],
) -> Result<Vec<u8>> {
    if !path.starts_with(b"./") && !path.starts_with(b"../") {
        return Ok(path.to_vec());
    }
    let Some(root) = repository.work_tree.as_deref() else {
        return Err(Error::fatal("relative path syntax can't be used outside working tree"));
    };
    let repo_prefix = repository.prefix(directory);
    if repo_prefix.is_none() && prefix.is_none() {
        return Err(Error::fatal("relative path syntax can't be used outside working tree"));
    }
    let effective = match prefix {
        Some(prefix) => prefix.to_vec(),
        None => repo_prefix.map(|prefix| prefix.as_os_str().as_bytes().to_vec()).unwrap_or_default(),
    };
    let joined = [&effective[..], path].concat();
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in joined.split(|&byte| byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                if parts.pop().is_none() {
                    let root = root.as_os_str().as_bytes();
                    return Err(Error::fatal(message([
                        &"'" as _,
                        &path as _,
                        &"' is outside repository at '" as _,
                        &root as _,
                        &"'" as _,
                    ])));
                }
            }
            _ => parts.push(part),
        }
    }
    let is_directory = [&b"/"[..], b"/.", b"/.."].iter().any(|end| joined.ends_with(end));
    let mut normal = parts.join(&b'/');
    if is_directory && !normal.is_empty() {
        normal.push(b'/');
    }
    Ok(normal)
}

fn path_on_disk(repository: &Repository, directory: &Path, path: &[u8]) -> Option<bool> {
    if path.is_empty() {
        return Some(false);
    }
    let root = repository.work_tree.as_deref().unwrap_or(directory);
    match std::fs::symlink_metadata(root.join(OsStr::from_bytes(path))) {
        Ok(_) => Some(true),
        Err(error)
            if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) =>
        {
            Some(false)
        }
        Err(_) => None,
    }
}

impl MissingIndexPath {
    /// Upstream `diagnose_invalid_index_path`.
    pub fn error(&self) -> Option<Error> {
        let digit = |stage: Stage| (stage as u8).to_string().into_bytes();
        if let Some(found) = self.other_stage {
            return Some(Error::fatal(message([
                &"path '" as _,
                &self.path as _,
                &"' is in the index, but not at stage " as _,
                &digit(self.stage) as _,
                &"\nhint: Did you mean ':" as _,
                &digit(found) as _,
                &":" as _,
                &self.path as _,
                &"'?" as _,
            ])));
        }
        if let Some(found) = self.full_other_stage {
            return Some(Error::fatal(message([
                &"path '" as _,
                &self.full_path as _,
                &"' is in the index, but not '" as _,
                &self.path as _,
                &"'\nhint: Did you mean ':" as _,
                &digit(found) as _,
                &":" as _,
                &self.full_path as _,
                &"' aka ':" as _,
                &digit(found) as _,
                &":./" as _,
                &self.path as _,
                &"'?" as _,
            ])));
        }
        match self.on_disk {
            None => None,
            Some(true) => Some(Error::fatal(message([
                &"path '" as _,
                &self.path as _,
                &"' exists on disk, but not in the index" as _,
            ]))),
            Some(false) => Some(Error::fatal(message([
                &"path '" as _,
                &self.path as _,
                &"' does not exist (neither on disk nor in the index)" as _,
            ]))),
        }
    }
}

/// Resolves `:path` and `:stage:path` names against a sparse index, expanding sparse
/// directories on demand. Returns [`SparseIndexPath::NotApplicable`] for other names and for
/// indexes without sparse directories, so callers keep their usual resolution for those.
///
/// # Errors
///
/// Fails when the index cannot be read or a sparse directory cannot be expanded.
pub fn resolve_sparse_index_path(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    directory: &Path,
    prefix: Option<&[u8]>,
    name: &[u8],
) -> Result<SparseIndexPath> {
    let Some(rest) = name.strip_prefix(b":") else { return Ok(SparseIndexPath::NotApplicable) };
    if rest.is_empty() || matches!(rest[0], b'/' | b'^' | b'!' | b'(' | b'%') {
        return Ok(SparseIndexPath::NotApplicable);
    }
    let Some((raw_path, stage)) = colon_stage(name) else { return Ok(SparseIndexPath::NotApplicable) };
    let index_path = Index::path(repository, environment, directory);
    let raw = Index::read(&index_path, odb.hash(), odb.notices())?;
    if !raw.has_sparse_directories() {
        return Ok(SparseIndexPath::NotApplicable);
    }
    let mut index = Index::read_with_sparsity(
        repository,
        environment,
        odb,
        &index_path,
        super::FullIndex::NotRequired,
    )?;
    let path = index_path_from_top(repository, directory, prefix, raw_path)?;
    let icase = repository.config.flag("core.ignorecase")?.unwrap_or(false);
    let found = match index.find(&path, stage) {
        Ok(Some(entry)) if !entry.mode.is_directory() => Some((entry.oid, entry.mode)),
        Ok(_) => None,
        Err(Error::Unsupported(_)) => {
            index.expand_to_path(repository, environment, odb, &path, icase)?;
            match index.find(&path, stage) {
                Ok(Some(entry)) if !entry.mode.is_directory() => Some((entry.oid, entry.mode)),
                Ok(_) | Err(Error::Unsupported(_)) => None,
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    if let Some((oid, mode)) = found {
        return Ok(SparseIndexPath::Found { oid, mode, path });
    }
    let other_stage = index
        .stages(&path)
        .map_err(|_| Error::fatal("index lookup failed"))?
        .iter()
        .find(|entry| !entry.mode.is_directory())
        .map(|entry| entry.stage);
    let effective = match prefix {
        Some(prefix) => prefix.to_vec(),
        None => repository
            .prefix(directory)
            .map(|prefix| prefix.as_os_str().as_bytes().to_vec())
            .unwrap_or_default(),
    };
    let full_path = [&effective[..], &path].concat();
    let full_other_stage = index
        .stages(&full_path)
        .map_err(|_| Error::fatal("index lookup failed"))?
        .iter()
        .find(|entry| !entry.mode.is_directory())
        .map(|entry| entry.stage);
    let on_disk = path_on_disk(repository, directory, &path);
    Ok(SparseIndexPath::Missing(MissingIndexPath {
        path,
        stage,
        other_stage,
        full_path,
        full_other_stage,
        on_disk,
    }))
}

/// Upstream `set_new_index_sparsity`: an index that is not read from a file starts out sparse
/// when the repository allows a sparse index.
///
/// # Errors
///
/// Fails when the configuration is invalid.
pub fn mark_new_index_sparse(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
) -> Result<()> {
    if index.sparsity() == Sparsity::Expanded
        && sparse_index_allowed(repository, environment, odb.notices())?.is_some()
    {
        index.set_sparsity(Sparsity::Collapsed);
    }
    Ok(())
}
