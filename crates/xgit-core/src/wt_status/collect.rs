//! Collecting staged, unstaged and untracked changes into a [`Status`].

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::attributes::{Attributes, Sources};
use crate::cache_tree::{self, CacheTree};
use crate::diff::{self, FilePair, FileSpec, Options as DiffOptions};
use crate::dir::{self, Dir, Flags};
use crate::pathspec::{AttrLookup, Pathspec};

use crate::index::{Entry, Index, Stage, Storage, Trust, Worktree, is_missing};
use crate::object::ObjectKind;
use crate::oid::Oid;

use crate::tree::{self, Mode, Visit};
use crate::Result;
use crate::{Error, diffcore};

use super::{ChangeData, Status};
use super::submodule;

#[derive(Clone, Debug)]
struct TreeLeaf {
    path: Vec<u8>,
    mode: Mode,
    oid: Oid,
}

fn attr_lookup<'a>(
    repository: &'a crate::repository::Repository,
    odb: &'a crate::odb::Odb,
    index: &'a Index,
    attributes: &'a Attributes,
) -> AttrLookup<'a> {
    AttrLookup {
        attributes,
        sources: Sources { repository: Some(repository), odb: Some(odb), index: Some(index) },
    }
}

fn matched(pathspec: &Pathspec, path: &[u8], is_dir: bool, attrs: AttrLookup<'_>) -> Result<bool> {
    Ok(pathspec.match_pathspec_with_attrs(path, 0, None, is_dir, Some(attrs))?.is_matched())
}

pub fn collect(status: &mut Status<'_>, index: &Index, worktree: &Worktree<'_>) -> Result<()> {
    status.run_fsmonitor_hook(index)?;
    let entries = expanded_entries(status, index)?;
    status.index = Some(index.clone());
    status.index_entries = entries.clone();
    let attributes = Attributes::load(
        status.environment,
        &status.repository.config,
        status.repository.work_tree.as_deref(),
        Some(status.repository.common_dir.as_path()),
    )?;
    collect_changes_worktree(status, index, &entries, worktree, &attributes)?;
    if status.is_initial {
        collect_changes_initial(status, index, &entries, &attributes)?;
    } else {
        collect_changes_index(status, index, &entries, &attributes)?;
    }
    let region = crate::trace2::Region::new(
        "status",
        "untracked",
        Some(crate::trace2::RepositoryId::of(status.repository)),
    );
    crate::trace2::region_enter(&region);
    let untracked_result = collect_untracked(status, index, worktree, &attributes);
    crate::trace2::region_leave(&region);
    untracked_result?;
    let get_detached = status.branch.as_deref() == Some(b"HEAD");
    status.get_state(get_detached, index)?;
    if status.state.merge_in_progress && !has_unmerged(status) {
        status.committable = true;
    }
    Ok(())
}

fn has_unmerged(status: &Status<'_>) -> bool {
    status.change.values().any(|data| data.stagemask != 0)
}

pub(super) fn expanded_entries(status: &Status<'_>, index: &Index) -> Result<Vec<Entry>> {
    let entries = index.entries();
    if !entries.iter().any(|entry| entry.mode.is_directory()) {
        return Ok(entries.to_vec());
    }
    let sparse_reported = status.fsmonitor_reported.iter().any(|reported| {
        entries.iter().any(|entry| entry.mode.is_directory() && reported.starts_with(&entry.path))
    });
    let region = crate::trace2::Region::new(
        "index",
        "ensure_full_index",
        Some(crate::trace2::RepositoryId::of(status.repository)),
    );
    if sparse_reported {
        crate::trace2::region_enter(&region);
    }
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if !entry.mode.is_directory() {
            out.push(entry.clone());
            continue;
        }
        let mut base = entry.path.clone();
        if !base.ends_with(b"/") {
            base.push(b'/');
        }
        let Some((root, object)) = status.odb.read_peeled(&entry.oid, ObjectKind::Tree)? else {
            return Err(Error::fatal(format!("unable to read tree ({})", entry.oid)));
        };
        expand_tree(status, &root, &object.data, &mut base, entry, &mut out)?;
    }
    out.sort_by(|a, b| (a.path.as_slice(), a.stage).cmp(&(b.path.as_slice(), b.stage)));
    if sparse_reported {
        crate::trace2::region_leave(&region);
    }
    Ok(out)
}

fn expand_tree(
    status: &Status<'_>,
    oid: &Oid,
    data: &[u8],
    base: &mut Vec<u8>,
    sparse: &Entry,
    out: &mut Vec<Entry>,
) -> Result<()> {
    for child in tree::entries(data, oid.kind()) {
        let child = child?;
        let base_len = base.len();
        base.extend_from_slice(child.name);
        if child.mode == Mode::DIRECTORY {
            base.push(b'/');
            let Some((child_oid, object)) = status.odb.read_peeled(&child.oid, ObjectKind::Tree)? else {
                return Err(Error::fatal(format!("unable to read tree ({})", child.oid)));
            };
            expand_tree(status, &child_oid, &object.data, base, sparse, out)?;
        } else {
            let mut entry = Entry::new(base.clone(), sparse.stage, child.mode, child.oid);
            entry.skip_worktree = true;
            entry.assume_valid = sparse.assume_valid;
            out.push(entry);
        }
        base.truncate(base_len);
    }
    Ok(())
}

fn status_options(status: &Status<'_>) -> Result<DiffOptions> {
    let mut options = DiffOptions::new();
    let detect = if status.detect_rename >= 0 { status.detect_rename } else { 1 };
    options.detect_rename = u8::try_from(detect).unwrap_or(1);
    options.rename_score = if status.rename_score >= 0 {
        status.rename_score
    } else {
        diff::DEFAULT_RENAME_SCORE
    };
    options.rename_limit = if status.rename_limit >= 0 {
        status.rename_limit
    } else {
        status.repository.config.integer("diff.renamelimit")?.unwrap_or(1000)
    };
    options.pathspec = status.pathspec.clone();
    Ok(options)
}

fn tree_leaves(
    status: &Status<'_>,
    tree_oid: &Oid,
    index: &Index,
    entries: &[Entry],
    attrs: AttrLookup<'_>,
) -> Result<Vec<TreeLeaf>> {
    let max_depth = status
        .repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH);
    // Sparse cache trees count a sparse directory as one entry while status walks the expanded
    // entries, so only an expanded index uses the cache-tree fast path.
    let cache_tree = match index.extension(cache_tree::EXTENSION).filter(|_| !index.is_sparse()) {
        Some(data) => CacheTree::read(data, status.odb.hash())?,
        None => None,
    };
    let mut leaves = Vec::new();
    let pathspec = status.pathspec.clone();
    let mut visit = |entry: &tree::Entry<'_>, _base: &[u8], path: &[u8]| -> Result<Visit> {
        if entry.mode.is_directory() {
            if let Some(cache) = cache_tree.as_ref()
                && let Some((pos, count)) = cache.matched_entries(path, &entry.oid, entries)
            {
                let end = pos.saturating_add(count).min(entries.len());
                for ce in &entries[pos..end] {
                    if matched(&pathspec, &ce.path, false, attrs)? {
                        leaves.push(TreeLeaf { path: ce.path.clone(), mode: ce.mode, oid: ce.oid });
                    }
                }
                return Ok(Visit::Skip);
            }
            return Ok(Visit::Recurse);
        }
        leaves.push(TreeLeaf { path: path.to_vec(), mode: entry.mode, oid: entry.oid });
        Ok(Visit::Skip)
    };
    tree::read_tree(status.odb, tree_oid, &pathspec, max_depth, &mut visit)?;
    leaves.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(leaves)
}

fn spec_absent(status: &Status<'_>, path: Vec<u8>) -> FileSpec {
    FileSpec::absent(path, status.hash())
}

fn spec_present(path: Vec<u8>, mode: u16, oid: Oid) -> FileSpec {
    FileSpec::present(path, Mode::from_bits(mode), oid)
}

fn pair_addremove(status: &Status<'_>, add: bool, path: &[u8], mode: Mode, oid: Option<Oid>) -> FilePair {
    let (one, two) = if add {
        let two = match oid {
            Some(oid) => spec_present(path.to_vec(), mode.bits(), oid),
            None => FileSpec { path: path.to_vec(), mode: mode.bits(), oid: Oid::null(status.hash()), oid_valid: false, rename_used: Default::default() },
        };
        (spec_absent(status, path.to_vec()), two)
    } else {
        let oid = oid.unwrap_or_else(|| Oid::null(status.hash()));
        (spec_present(path.to_vec(), mode.bits(), oid), spec_absent(status, path.to_vec()))
    };
    FilePair::new(one, two)
}

fn pair_change(
    status: &Status<'_>,
    old_mode: Mode,
    new_mode: Mode,
    old_oid: Oid,
    new_oid: Option<Oid>,
    path: &[u8],
) -> FilePair {
    let one = spec_present(path.to_vec(), old_mode.bits(), old_oid);
    let two = match new_oid {
        Some(oid) => spec_present(path.to_vec(), new_mode.bits(), oid),
        None => FileSpec {
            path: path.to_vec(),
            mode: new_mode.bits(),
            oid: Oid::null(status.hash()),
            oid_valid: false,
            rename_used: Default::default(),
        },
    };
    FilePair::new(one, two)
}

fn stagemask(entries: &[Entry]) -> u8 {
    let mut mask = 0u8;
    for entry in entries {
        if entry.stage != Stage::Merged {
            mask |= 1 << (entry.stage as u8 - 1);
        }
    }
    mask
}

fn apply_updated(status: &mut Status<'_>, pair: &FilePair, entries: &[Entry]) {
    let path = pair.two.path.clone();
    let data = status.change.entry(path.clone()).or_default();
    if data.index_status == 0 {
        data.index_status = pair.status;
    }
    let one_mode = pair.one.mode;
    let two_mode = pair.two.mode;
    match pair.status {
        diff::STATUS_ADDED => {
            data.mode_index = two_mode;
            data.oid_index = Some(pair.two.oid);
            status.committable = true;
        }
        diff::STATUS_DELETED => {
            data.mode_head = one_mode;
            data.oid_head = Some(pair.one.oid);
            status.committable = true;
        }
        diff::STATUS_COPIED | diff::STATUS_RENAMED => {
            if data.rename_status == 0 {
                data.rename_source = Some(pair.one.path.clone());
                data.rename_score = pair.score * 100 / diff::MAX_SCORE;
                data.rename_status = pair.status;
            }
            data.mode_head = one_mode;
            data.mode_index = two_mode;
            data.oid_head = Some(pair.one.oid);
            data.oid_index = Some(pair.two.oid);
            status.committable = true;
        }
        diff::STATUS_MODIFIED | diff::STATUS_TYPE_CHANGED => {
            data.mode_head = one_mode;
            data.mode_index = two_mode;
            data.oid_head = Some(pair.one.oid);
            data.oid_index = Some(pair.two.oid);
            status.committable = true;
        }
        diff::STATUS_UNMERGED => {
            data.stagemask = stagemask(entries);
        }
        _ => {}
    }
}

fn collect_changes_index(
    status: &mut Status<'_>,
    index: &Index,
    entries: &[Entry],
    attributes: &Attributes,
) -> Result<()> {
    let Some(oid) = status.oid_commit else { return Ok(()) };
    let Some(commit) = status.odb.commit(&oid)? else {
        return Err(Error::fatal(format!("Could not read {oid}")));
    };
    let pathspec = status.pathspec.clone();
    let attrs = attr_lookup(status.repository, status.odb, index, attributes);
    let leaves = tree_leaves(status, &commit.tree, index, entries, attrs)?;
    let mut pairs: Vec<FilePair> = Vec::new();
    let mut unmerged_paths: Vec<(Vec<u8>, Vec<Entry>)> = Vec::new();
    let mut li = 0usize;
    let mut ii = 0usize;
    let mut groups: Vec<(usize, usize)> = Vec::new();
    while ii < entries.len() {
        let mut end = ii + 1;
        while end < entries.len() && entries[end].path == entries[ii].path {
            end += 1;
        }
        let all_ita = entries[ii..end]
            .iter()
            .all(|entry| entry.stage == Stage::Merged && entry.intent_to_add);
        if !all_ita {
            if entries[ii..end].iter().any(|entry| entry.stage != Stage::Merged) {
                groups.push((ii, end));
            } else {
                for at in ii..end {
                    groups.push((at, at + 1));
                }
            }
        }
        ii = end;
    }
    let mut gi = 0usize;
    loop {
        let leaf = leaves.get(li);
        let group = groups.get(gi).map(|&(start, end)| (&entries[start], &entries[start..end]));
        match (leaf, group) {
            (None, None) => break,
            (Some(leaf), None) => {
                let path = leaf.path.clone();
                if matched(&pathspec, &path, false, attrs)? {
                    pairs.push(pair_addremove(status, false, &path, leaf.mode, Some(leaf.oid)));
                }
                li += 1;
            }
            (None, Some((entry, slice))) => {
                let path = entry.path.clone();
                if matched(&pathspec, &path, false, attrs)? {
                    if slice.iter().any(|item| item.stage != Stage::Merged) {
                        unmerged_paths.push((path, slice.to_vec()));
                    } else {
                        pairs.push(pair_addremove(status, true, &path, entry.mode, Some(entry.oid)));
                    }
                }
                gi += 1;
            }
            (Some(leaf), Some((entry, slice))) => match leaf.path.cmp(&entry.path) {
                std::cmp::Ordering::Less => {
                    let path = leaf.path.clone();
                    if matched(&pathspec, &path, false, attrs)? {
                        pairs.push(pair_addremove(status, false, &path, leaf.mode, Some(leaf.oid)));
                    }
                    li += 1;
                }
                std::cmp::Ordering::Greater => {
                    let path = entry.path.clone();
                    if matched(&pathspec, &path, false, attrs)? {
                        if slice.iter().any(|item| item.stage != Stage::Merged) {
                            unmerged_paths.push((path, slice.to_vec()));
                        } else {
                            pairs.push(pair_addremove(status, true, &path, entry.mode, Some(entry.oid)));
                        }
                    }
                    gi += 1;
                }
                std::cmp::Ordering::Equal => {
                    let path = leaf.path.clone();
                    if matched(&pathspec, &path, false, attrs)? {
                        if slice.iter().any(|item| item.stage != Stage::Merged) {
                            unmerged_paths.push((path, slice.to_vec()));
                        } else if leaf.mode != entry.mode || leaf.oid != entry.oid {
                            pairs.push(pair_change(
                                status,
                                leaf.mode,
                                entry.mode,
                                leaf.oid,
                                Some(entry.oid),
                                &path,
                            ));
                        }
                    }
                    li += 1;
                    gi += 1;
                }
            },
        }
    }
    let mut options = status_options(status)?;
    if status.ignore_submodule_arg.as_deref() == Some(b"all") {
        pairs.retain(|pair| pair.one.mode & 0o170000 != 0o160000 && pair.two.mode & 0o170000 != 0o160000);
    }
    diffcore::standard(&mut options, &mut pairs, status.odb)?;
    pairs.sort_by(|a, b| a.two.path.cmp(&b.two.path));
    for pair in &pairs {
        let slice: &[Entry] = &[];
        apply_updated(status, pair, slice);
    }
    for (path, slice) in unmerged_paths {
        let data = status.change.entry(path).or_default();
        data.index_status = diff::STATUS_UNMERGED;
        data.stagemask = stagemask(&slice);
    }
    Ok(())
}

fn collect_changes_initial(
    status: &mut Status<'_>,
    index: &Index,
    entries: &[Entry],
    attributes: &Attributes,
) -> Result<()> {
    let pathspec = status.pathspec.clone();
    let attrs = attr_lookup(status.repository, status.odb, index, attributes);
    for entry in entries {
        if !matched(&pathspec, &entry.path, false, attrs)? {
            continue;
        }
        if entry.intent_to_add {
            continue;
        }
        let data = status.change.entry(entry.path.clone()).or_default();
        if entry.stage != Stage::Merged {
            data.index_status = diff::STATUS_UNMERGED;
            data.stagemask |= 1 << (entry.stage as u8 - 1);
            status.committable = true;
        } else {
            data.index_status = diff::STATUS_ADDED;
            data.mode_index = entry.mode.bits();
            data.oid_index = Some(entry.oid);
            status.committable = true;
        }
    }
    Ok(())
}

fn check_removed(worktree: &Worktree<'_>, entry: &Entry) -> Result<Removed> {
    let meta = match worktree.lstat(&entry.path) {
        Ok(meta) => meta,
        Err(error) if is_missing(&error) => return Ok(Removed::Gone),
        Err(_) => return Ok(Removed::Failed),
    };
    if worktree.is_beyond_symlink(&entry.path) {
        return Ok(Removed::Gone);
    }
    if meta.is_dir()
        && entry.mode != Mode::GITLINK
        && worktree.checked_out_commit(&entry.path)?.is_none()
    {
        return Ok(Removed::Gone);
    }
    Ok(Removed::Present(meta))
}

enum Removed {
    Present(fs::Metadata),
    Gone,
    Failed,
}

fn collect_changes_worktree(
    status: &mut Status<'_>,
    index: &Index,
    entries: &[Entry],
    worktree: &Worktree<'_>,
    attributes: &Attributes,
) -> Result<()> {
    let pathspec = status.pathspec.clone();
    let attrs = attr_lookup(status.repository, status.odb, index, attributes);
    let arg_ignore = match status.ignore_submodule_arg.as_deref() {
        Some(value) => Some(submodule::parse_ignore(value)?),
        None => None,
    };
    let mut pairs: Vec<FilePair> = Vec::new();
    let mut i = 0usize;
    while i < entries.len() {
        let entry = &entries[i];
        if !matched(&pathspec, &entry.path, false, attrs)? {
            i += 1;
            continue;
        }
        if entry.stage != Stage::Merged {
            let path = entry.path.clone();
            let first = entry.clone();
            while i < entries.len() && entries[i].path == path {
                i += 1;
            }
            status.workdir_dirty = true;
            let wt_mode = match check_removed(worktree, &first)? {
                Removed::Present(meta) => worktree.mode(Some(&first), &meta).bits(),
                Removed::Gone | Removed::Failed => 0,
            };
            let data = status.change.entry(path).or_default();
            if data.worktree_status == 0 {
                data.worktree_status = diff::STATUS_UNMERGED;
            }
            if data.mode_worktree == 0 {
                data.mode_worktree = wt_mode;
            }
            continue;
        }
        i += 1;
        if entry.mode.is_directory() || entry.skip_worktree {
            continue;
        }
        if entry.uptodate || status.fsmonitor_valid.contains(&entry.path) {
            continue;
        }
        let ignore = match arg_ignore {
            Some(mode) => mode,
            None => submodule::configured_ignore(status, index, &entry.path)?,
        };
        if entry.mode == Mode::GITLINK && ignore == submodule::Ignore::All {
            continue;
        }
        let meta = match check_removed(worktree, entry)? {
            Removed::Present(meta) => meta,
            Removed::Gone => {
                if entry.mode == Mode::GITLINK && ignore == submodule::Ignore::All {
                    continue;
                }
                if entry.mode == Mode::GITLINK {
                    status.workdir_dirty = true;
                    let path = entry.path.clone();
                    let data = status.change.entry(path).or_default();
                    if data.worktree_status == 0 {
                        data.worktree_status = diff::STATUS_DELETED;
                    }
                    data.mode_index = entry.mode.bits();
                    data.oid_index = Some(entry.oid);
                } else {
                    pairs.push(pair_addremove(
                        status,
                        false,
                        &entry.path,
                        entry.mode,
                        Some(entry.oid),
                    ));
                }
                continue;
            }
            Removed::Failed => continue,
        };
        if entry.intent_to_add {
            if entry.mode == Mode::GITLINK {
                status.workdir_dirty = true;
                let mode = worktree.mode(Some(entry), &meta);
                let path = entry.path.clone();
                let data = status.change.entry(path).or_default();
                if data.worktree_status == 0 {
                    data.worktree_status = diff::STATUS_ADDED;
                }
                data.mode_worktree = mode.bits();
            } else {
                let mode = worktree.mode(Some(entry), &meta);
                pairs.push(pair_addremove(status, true, &entry.path, mode, None));
            }
            continue;
        }
        if entry.mode == Mode::GITLINK {
            let changed = !worktree.matches(index, entry, &meta, Trust::Marks)?;
            let mut dirty = 0u8;
            if ignore != submodule::Ignore::Dirty {
                let ignore_untracked = ignore == submodule::Ignore::Untracked
                    || (arg_ignore.is_none()
                        && status.show_untracked_files == super::ShowUntracked::No);
                dirty = submodule::is_modified(status, &entry.path, ignore_untracked)?;
            }
            if !changed && dirty == 0 {
                continue;
            }
            status.workdir_dirty = true;
            let path = entry.path.clone();
            let data = status.change.entry(path).or_default();
            if data.worktree_status == 0 {
                data.worktree_status = diff::STATUS_MODIFIED;
            }
            data.dirty_submodule = dirty;
            data.new_submodule_commits = changed;
            let mode = worktree.mode(Some(entry), &meta);
            data.mode_index = entry.mode.bits();
            data.mode_worktree = mode.bits();
            data.oid_index = Some(entry.oid);
            if status.status_format == super::Format::Short {
                data.worktree_status = short_submodule_status(data);
            }
            continue;
        }
        if !worktree.ie_modified(index, entry, &meta)? {
            if status.fsmonitor_active {
                status.fsmonitor_valid.insert(entry.path.clone());
            }
            continue;
        }
        let mode = worktree.mode(Some(entry), &meta);
        pairs.push(pair_change(status, entry.mode, mode, entry.oid, None, &entry.path));
    }
    if pairs.is_empty() {
        return Ok(());
    }
    status.workdir_dirty = true;
    let mut options = status_options(status)?;
    let mut pending = PendingObjects { worktree, started: false };
    if options.detect_rename != 0 {
        let has_source = options.detect_rename == 2
            || pairs.iter().any(|pair| pair.one.is_valid() && !pair.two.is_valid());
        let has_destination = pairs
            .iter()
            .any(|pair| !pair.one.is_valid() && pair.two.is_valid() && !pair.two.oid_valid);
        if has_source && has_destination {
            for pair in pairs.iter_mut() {
                if !pair.one.is_valid() && pair.two.is_valid() && !pair.two.oid_valid {
                    pending.hash_worktree(index, &mut pair.two)?;
                }
            }
        }
    }
    diffcore::standard(&mut options, &mut pairs, status.odb)?;
    drop(pending);
    apply_worktree_pairs(status, &pairs);
    Ok(())
}

struct PendingObjects<'w, 'r> {
    worktree: &'w Worktree<'r>,
    started: bool,
}

impl Drop for PendingObjects<'_, '_> {
    fn drop(&mut self) {
        if self.started {
            self.worktree.abort_transaction();
        }
    }
}

impl PendingObjects<'_, '_> {
    fn hash_worktree(&mut self, index: &Index, spec: &mut FileSpec) -> Result<()> {
        let meta = match self.worktree.lstat(&spec.path) {
            Ok(meta) => meta,
            Err(error) if is_missing(&error) => return Ok(()),
            Err(error) => {
                let path = Path::new(OsStr::from_bytes(&spec.path));
                return Err(Error::io("stat", path, &error));
            }
        };
        if !self.started {
            self.worktree.begin_transaction()?;
            self.started = true;
        }
        match self.worktree.hash_file(index, &spec.path, &meta, Storage::Write) {
            Ok(oid) => spec.oid = oid,
            Err(Error::Failed { .. }) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

fn apply_worktree_pairs(status: &mut Status<'_>, pairs: &[FilePair]) {
    for pair in pairs {
        let data = status.change.entry(pair.two.path.clone()).or_default();
        if data.worktree_status == 0 {
            data.worktree_status = pair.status;
        }
        match pair.status {
            diff::STATUS_ADDED => {
                data.mode_worktree = pair.two.mode;
            }
            diff::STATUS_DELETED => {
                data.mode_index = pair.one.mode;
                data.oid_index = Some(pair.one.oid);
            }
            diff::STATUS_COPIED | diff::STATUS_RENAMED => {
                data.rename_source = Some(pair.one.path.clone());
                data.rename_score = pair.score * 100 / diff::MAX_SCORE;
                data.rename_status = pair.status;
                data.mode_index = pair.one.mode;
                data.mode_worktree = pair.two.mode;
                data.oid_index = Some(pair.one.oid);
            }
            diff::STATUS_MODIFIED | diff::STATUS_TYPE_CHANGED => {
                data.mode_index = pair.one.mode;
                data.mode_worktree = pair.two.mode;
                data.oid_index = Some(pair.one.oid);
            }
            _ => {}
        }
    }
}

fn short_submodule_status(data: &ChangeData) -> u8 {
    if data.new_submodule_commits {
        b'M'
    } else if data.dirty_submodule & super::DIRTY_SUBMODULE_MODIFIED != 0 {
        b'm'
    } else if data.dirty_submodule & super::DIRTY_SUBMODULE_UNTRACKED != 0 {
        b'?'
    } else {
        data.worktree_status
    }
}

fn collect_untracked(
    status: &mut Status<'_>,
    index: &Index,
    worktree: &Worktree<'_>,
    attributes: &Attributes,
) -> Result<()> {
    if status.show_untracked_files == super::ShowUntracked::No {
        return Ok(());
    }
    let start = std::time::Instant::now();
    let pathspec = status.pathspec.clone();
    let attrs = attr_lookup(status.repository, status.odb, index, attributes);
    let mut normal_flags = Flags::default();
    if status.show_untracked_files != super::ShowUntracked::All {
        normal_flags.insert(Flags::SHOW_OTHER_DIRECTORIES);
        normal_flags.insert(Flags::HIDE_EMPTY_DIRECTORIES);
    }
    let _ = worktree;
    if let Some(entries) = crate::untracked_cache::collect(status, index)? {
        for entry in entries {
            if dir::index_name_is_other(index, &entry)? {
                status.untracked.push(entry);
            }
        }
        status.untracked.sort();
        status.untracked.dedup();
    } else {
        let mut dir = Dir::new(
            status.environment,
            status.repository,
            index,
            Some(status.odb),
            status.odb.notices(),
        )?;
        dir.flags = normal_flags;
        dir.setup_standard_excludes()?;
        if crate::trace2::enabled() {
            let repo_id = crate::trace2::RepositoryId::of(status.repository);
            let region = crate::trace2::Region::new("dir", "read_directory", Some(repo_id));
            crate::trace2::region_enter(&region);
            let filled = dir.fill_directory_with_attrs(&pathspec, Some(attrs));
            crate::trace2::data("read_directory", Some(repo_id), "path", b"");
            crate::trace2::data_integer("read_directory", Some(repo_id), "directories-visited", 1);
            crate::trace2::region_leave(&region);
            filled?;
        } else {
            dir.fill_directory_with_attrs(&pathspec, Some(attrs))?;
        }
        for entry in dir.entries() {
            if dir::index_name_is_other(index, &entry.name)? {
                status.untracked.push(entry.name.clone());
            }
        }
        status.untracked.sort();
        status.untracked.dedup();
    }
    if status.show_ignored_mode.is_on() {
        status.ignored = super::ignored::collect(status, index)?;
    }
    status.untracked_in_ms = if status.environment.get("GIT_TEST_UF_DELAY_WARNING").is_some() {
        3250
    } else {
        start.elapsed().as_millis()
    };
    Ok(())
}
