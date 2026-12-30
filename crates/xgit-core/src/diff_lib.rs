//! Comparing the index and worktree with trees, ported from upstream `diff-lib.c` and the
//! stat-matching parts of `read-cache.c`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::Metadata;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use crate::cache_tree::{self, CacheTree};
use crate::diff::combine::{self, CombinedParent, CombinedPath};
use crate::config::TextEntry;
use crate::diff::options::handle_ignore_submodules_arg;
use crate::diff::{
    self, DiffEnv, FilePair, FileSpec, Options as DiffOptions,
};
use crate::environment::Environment;
use crate::index::{Entry, Index, Stage, Storage, Trust, Worktree, is_missing};
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::pathspec::{AttrLookup, Interesting};
use crate::refs::Refs;
use crate::repository::{Discovery, Repository};
use crate::tree::{self, Mode};
use crate::{Error, Result};

/// Options of `git diff-index` beyond the common diff options.
#[derive(Clone, Debug, Default)]
pub struct DiffIndexOptions {
    pub cached: bool,
    pub match_missing: bool,
    pub ita_invisible_in_index: bool,
    pub combine_merges: bool,
}

/// Options of `git diff-files` beyond the common diff options.
#[derive(Clone, Debug)]
pub struct DiffFilesOptions {
    /// The stage compared with the worktree after an unmerged path, `rev.max_count` defaulting to 2.
    pub unmerged_stage: i64,
    pub ita_invisible_in_index: bool,
    pub combine_merges: bool,
    pub dense_combined: bool,
    pub combined_all_paths: bool,
}

#[derive(Clone, Debug)]
struct TreeLeaf {
    path: Vec<u8>,
    mode: Mode,
    oid: Oid,
}


fn entry_selected(
    options: &DiffOptions,
    path: &[u8],
    attrs: Option<AttrLookup<'_>>,
) -> Result<bool> {
    Ok(prefix_matches(options, path)
        && options
            .pathspec
            .match_pathspec_with_attrs(path, 0, None, false, attrs)?
            .is_matched())
}

fn collect_at(
    odb: &Odb,
    oid: &Oid,
    data: &[u8],
    base: &mut Vec<u8>,
    depth: i64,
    options: &DiffOptions,
    max_depth: i64,
    attrs: Option<AttrLookup<'_>>,
    cache_tree: Option<&CacheTree>,
    entries: &[Entry],
    diff_index_cached: bool,
    out: &mut Vec<TreeLeaf>,
) -> Result<()> {
    if depth > max_depth {
        return Err(Error::fatal("exceeded maximum allowed tree depth"));
    }
    let mut state = Interesting::EntryNotInteresting;
    for entry in tree::entries(data, oid.kind()) {
        let entry = entry?;
        if state != Interesting::AllEntriesInteresting {
            state = options
                .pathspec
                .tree_entry_interesting_with_attrs(entry.name, entry.mode, base, attrs)?;
            if state == Interesting::AllEntriesNotInteresting {
                break;
            }
            if state == Interesting::EntryNotInteresting {
                continue;
            }
        }
        let base_len = base.len();
        base.extend_from_slice(entry.name);
        if entry.mode == Mode::DIRECTORY {
            if let Some(cache) = cache_tree
                && let Some((pos, count)) = cache.matched_entries(base, &entry.oid, entries)
            {
                if !diff_index_cached && pos.saturating_add(count) > entries.len() {
                    odb.notices().error("corrupted cache-tree has entries not present in index");
                    return Err(Error::Status(128));
                }
                let end = pos.saturating_add(count).min(entries.len());
                for ce in &entries[pos..end] {
                    if entry_selected(options, &ce.path, attrs)? {
                        out.push(TreeLeaf {
                            path: ce.path.clone(),
                            mode: ce.mode,
                            oid: ce.oid,
                        });
                    }
                }
                base.truncate(base_len);
                continue;
            }
            base.push(b'/');
            let Some((child_oid, child)) = odb.read_peeled(&entry.oid, ObjectKind::Tree)? else {
                return Err(Error::fatal(format!("unable to read tree ({})", entry.oid)));
            };
            collect_at(
                odb,
                &child_oid,
                &child.data,
                base,
                depth + 1,
                options,
                max_depth,
                attrs,
                cache_tree,
                entries,
                diff_index_cached,
                out,
            )?;
            base.truncate(base_len);
        } else {
            out.push(TreeLeaf {
                path: base.clone(),
                mode: entry.mode,
                oid: entry.oid,
            });
            base.truncate(base_len);
        }
    }
    Ok(())
}

struct Queue<'a> {
    options: &'a mut DiffOptions,
    hash: HashKind,
    pairs: Vec<FilePair>,
    repository: &'a Repository,
    submodules: Submodules,
}

impl<'a> Queue<'a> {
    fn new(
        options: &'a mut DiffOptions,
        hash: HashKind,
        repository: &'a Repository,
        index: &Index,
    ) -> Self {
        Self {
            options,
            hash,
            pairs: Vec::new(),
            repository,
            submodules: Submodules::load(repository, index),
        }
    }

    fn prefix_ok(&self, path: &[u8]) -> bool {
        match &self.options.prefix {
            Some(prefix) if self.options.prefix_length > 0 => {
                path.len() >= self.options.prefix_length
                    && path[..self.options.prefix_length] == prefix[..self.options.prefix_length]
            }
            _ => true,
        }
    }

    fn submodule_ignored(&self, path: &[u8], mode: Mode) -> Result<bool> {
        if mode != Mode::GITLINK {
            return Ok(false);
        }
        self.submodules.ignore_all(self.options, self.repository, path)
    }

    fn spec(&self, path: &[u8], mode: Mode, oid: Oid, valid: bool) -> FileSpec {
        if mode.bits() == 0 {
            return FileSpec::absent(path.to_vec(), self.hash);
        }
        FileSpec {
            path: path.to_vec(),
            mode: mode.bits(),
            oid,
            oid_valid: valid,
            rename_used: Default::default(),
        }
    }

    fn push(&mut self, mut pair: FilePair) {
        if self.options.reverse {
            std::mem::swap(&mut pair.one, &mut pair.two);
            std::mem::swap(&mut pair.one_dirty_submodule, &mut pair.two_dirty_submodule);
        }
        self.pairs.push(pair);
    }

    fn addremove(
        &mut self,
        sign: u8,
        path: &[u8],
        mode: Mode,
        oid: Oid,
        oid_valid: bool,
        dirty_submodule: u8,
    ) -> Result<()> {
        if self.submodule_ignored(path, mode)? || !self.prefix_ok(path) {
            return Ok(());
        }
        let absent = FileSpec::absent(path.to_vec(), self.hash);
        let present = self.spec(path, mode, oid, oid_valid);
        let mut pair = if sign == b'+' {
            FilePair::new(absent, present)
        } else {
            FilePair::new(present, absent)
        };
        let dirty = if sign == b'+' { &mut pair.two_dirty_submodule } else { &mut pair.one_dirty_submodule };
        *dirty = dirty_submodule;
        self.push(pair);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn change(
        &mut self,
        old_mode: Mode,
        new_mode: Mode,
        old_oid: Oid,
        new_oid: Oid,
        old_valid: bool,
        new_valid: bool,
        old_dirty_submodule: u8,
        new_dirty_submodule: u8,
        path: &[u8],
    ) -> Result<()> {
        if old_mode == Mode::GITLINK
            && new_mode == Mode::GITLINK
            && self.submodule_ignored(path, old_mode)?
        {
            return Ok(());
        }
        if !self.prefix_ok(path) {
            return Ok(());
        }
        let one = self.spec(path, old_mode, old_oid, old_valid);
        let two = self.spec(path, new_mode, new_oid, new_valid);
        let mut pair = FilePair::new(one, two);
        pair.one_dirty_submodule = old_dirty_submodule;
        pair.two_dirty_submodule = new_dirty_submodule;
        self.push(pair);
        Ok(())
    }

    fn same(&mut self, path: &[u8], mode: Mode, oid: Oid) -> Result<()> {
        if self.submodule_ignored(path, mode)? || !self.prefix_ok(path) {
            return Ok(());
        }
        let one = self.spec(path, mode, oid, true);
        let two = one.clone();
        let pair = FilePair::new(one, two);
        self.push(pair);
        Ok(())
    }

    fn unmerged(&mut self, path: &[u8], tree: Option<&TreeLeaf>) {
        if !self.prefix_ok(path) {
            return;
        }
        let two = FileSpec::absent(path.to_vec(), self.hash);
        let one = match tree {
            Some(tree) => self.spec(path, tree.mode, tree.oid, true),
            None => FileSpec::absent(path.to_vec(), self.hash),
        };
        let mut pair = FilePair::new(one, two);
        pair.is_unmerged = true;
        self.pairs.push(pair);
    }

    fn conflict(&mut self, path: &[u8], wt_mode: u16) {
        let one = FileSpec::absent(path.to_vec(), self.hash);
        let mut two = FileSpec::absent(path.to_vec(), self.hash);
        two.mode = wt_mode;
        let mut pair = FilePair::new(one, two);
        pair.is_unmerged = true;
        self.pairs.push(pair);
    }
}

struct StatData {
    oid: Oid,
    mode: Mode,
    dirty_submodule: u8,
}

enum Removed {
    Present(std::fs::Metadata),
    Gone,
    Failed,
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

/// The `.gitmodules` settings that decide a submodule's ignore rules. Upstream
/// `set_diffopt_flags_from_submodule_config`.
struct Submodules {
    entries: Vec<TextEntry>,
    unmerged: bool,
}

impl Submodules {
    fn load(repository: &Repository, index: &Index) -> Self {
        let entries = repository
            .work_tree
            .as_deref()
            .and_then(|root| std::fs::read(root.join(".gitmodules")).ok())
            .map(|text| crate::config::parse_text(&text).0)
            .unwrap_or_default();
        let unmerged = index
            .entries()
            .iter()
            .any(|entry| entry.path == b".gitmodules" && entry.stage != Stage::Merged);
        Self { entries, unmerged }
    }

    fn name_for_path(&self, path: &[u8]) -> Option<&[u8]> {
        for entry in &self.entries {
            let Some(key) = entry.key.strip_prefix(b"submodule.") else { continue };
            let Some(dot) = key.iter().rposition(|&byte| byte == b'.') else { continue };
            if &key[dot + 1..] == b"path" && entry.value.as_deref() == Some(path) {
                return Some(&key[..dot]);
            }
        }
        None
    }

    /// The `submodule.<name>.ignore` value: the repository config wins over `.gitmodules`.
    fn ignore_for_name(&self, repository: &Repository, name: &[u8]) -> Result<Option<Vec<u8>>> {
        let key = [b"submodule.".as_slice(), name, b".ignore".as_slice()].concat();
        if let Some(entry) = repository.config.entries().iter().rev().find(|entry| entry.key == key)
        {
            return Ok(Some(entry.string()?.to_vec()));
        }
        let entry = self.entries.iter().rev().find(|entry| entry.key == key);
        Ok(entry.map(|entry| entry.value.clone().unwrap_or_default()))
    }

    /// Upstream `set_diffopt_flags_from_submodule_config`.
    fn apply_config(
        &self,
        options: &mut DiffOptions,
        repository: &Repository,
        path: &[u8],
    ) -> Result<()> {
        let Some(name) = self.name_for_path(path) else { return Ok(()) };
        if let Some(ignore) = self.ignore_for_name(repository, name)? {
            handle_ignore_submodules_arg(options, &ignore)?;
        } else if self.unmerged {
            options.ignore_submodules = true;
        }
        Ok(())
    }

    /// Upstream `is_submodule_ignored`.
    fn ignore_all(&self, options: &DiffOptions, repository: &Repository, path: &[u8]) -> Result<bool> {
        if options.override_submodule_config {
            return Ok(options.ignore_submodules);
        }
        if options.ignore_submodules {
            return Ok(true);
        }
        let Some(name) = self.name_for_path(path) else { return Ok(false) };
        Ok(match self.ignore_for_name(repository, name)?.as_deref() {
            Some(b"all") => true,
            None => self.unmerged,
            _ => false,
        })
    }
}

/// Upstream `prepare_submodule_repo_env`: the environment for running commands in a submodule.
fn submodule_env(environment: &Environment) -> Environment {
    let mut env = environment.clone();
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        env.remove(name);
    }
    env
}

/// Upstream `is_submodule_modified`: how the submodule at `path` differs from its index, as the
/// `DIRTY_SUBMODULE_*` bits.
fn submodule_is_modified(
    repository: &Repository,
    environment: &Environment,
    path: &[u8],
    ignore_untracked: bool,
) -> Result<u8> {
    let env = submodule_env(environment);
    let Some(root) = repository.work_tree.as_deref() else { return Ok(0) };
    let directory = root.join(std::ffi::OsStr::from_bytes(path));
    let dot_git = directory.join(".git");
    if std::fs::symlink_metadata(&dot_git).is_err() {
        return Ok(0);
    }
    let submodule = match Repository::discover(&env, &directory)? {
        Discovery::Found(submodule) => submodule,
        Discovery::NotFound(error) => {
            if dot_git.is_dir() {
                return Err(Error::Fatal(crate::error::message([
                    &"'" as _,
                    &dot_git.as_os_str().as_bytes() as _,
                    &"' not recognized as a git repository" as _,
                ])));
            }
            let _ = error;
            return Ok(0);
        }
    };
    if submodule.work_tree.is_none() {
        return Ok(0);
    }
    let refs = Refs::open(&submodule)?;
    let odb = Odb::open(&submodule, &env, &directory, &refs)?;
    let index_path = Index::path(&submodule, &env, &directory);
    let index = Index::read_with_sparsity(
        &submodule,
        &env,
        &odb,
        &index_path,
        crate::index::FullIndex::NotRequired,
    )?;
    let worktree = Worktree::open(&submodule, &env, &odb)?;
    let mut child = crate::wt_status::Status::new(&submodule, &env, &odb, &refs, b"")?;
    child.show_untracked_files = if ignore_untracked {
        crate::wt_status::ShowUntracked::No
    } else {
        crate::wt_status::ShowUntracked::Normal
    };
    child.status_format = crate::wt_status::Format::PorcelainV2;
    child.relative_paths = false;
    child.hints = false;
    child.collect(&index, &worktree)?;
    let mut dirty = 0u8;
    if !child.untracked.is_empty() {
        dirty |= crate::wt_status::DIRTY_SUBMODULE_UNTRACKED;
    }
    for data in child.change.values() {
        if data.stagemask != 0 {
            dirty |= crate::wt_status::DIRTY_SUBMODULE_MODIFIED;
            continue;
        }
        if data.index_status == 0 && data.worktree_status == 0 {
            continue;
        }
        let gitlink = [data.mode_head, data.mode_index, data.mode_worktree]
            .iter()
            .any(|&mode| Mode::from_bits(mode) == Mode::GITLINK && mode != 0);
        let token_untracked_only = gitlink
            && !data.new_submodule_commits
            && data.dirty_submodule == crate::wt_status::DIRTY_SUBMODULE_UNTRACKED;
        if token_untracked_only {
            dirty |= crate::wt_status::DIRTY_SUBMODULE_UNTRACKED;
        } else {
            dirty |= crate::wt_status::DIRTY_SUBMODULE_MODIFIED;
        }
    }
    Ok(dirty)
}

fn match_stat_with_submodule(
    repository: &Repository,
    environment: &Environment,
    worktree: &Worktree<'_>,
    index: &Index,
    entry: &Entry,
    meta: &std::fs::Metadata,
    submodules: &Submodules,
    options: &mut DiffOptions,
) -> Result<(bool, u8)> {
    let mut changed = !worktree.matches(index, entry, meta, Trust::Marks)?;
    let mut dirty_submodule = 0u8;
    if entry.mode == Mode::GITLINK {
        let saved = (
            options.ignore_submodule_set,
            options.ignore_submodules,
            options.ignore_untracked_in_submodules,
            options.ignore_dirty_submodules,
        );
        if !options.override_submodule_config {
            submodules.apply_config(options, repository, &entry.path)?;
        }
        if options.ignore_submodules {
            changed = false;
        } else if !options.ignore_dirty_submodules && (!changed || options.dirty_submodules) {
            dirty_submodule = submodule_is_modified(
                repository,
                environment,
                &entry.path,
                options.ignore_untracked_in_submodules,
            )?;
        }
        options.ignore_submodule_set = saved.0;
        options.ignore_submodules = saved.1;
        options.ignore_untracked_in_submodules = saved.2;
        options.ignore_dirty_submodules = saved.3;
    }
    Ok((changed, dirty_submodule))
}

fn get_stat_data(
    repository: &Repository,
    environment: &Environment,
    worktree: Option<&Worktree<'_>>,
    index: &Index,
    entry: &Entry,
    cached: bool,
    match_missing: bool,
    submodules: &Submodules,
    options: &mut DiffOptions,
) -> Result<Option<StatData>> {
    let mut oid = entry.oid;
    let mut mode = entry.mode;
    let mut dirty_submodule = 0u8;
    if !cached && !entry.uptodate && !entry.fsmonitor_valid {
        let Some(worktree) = worktree else { return Ok(None) };
        let meta = match check_removed(worktree, entry)? {
            Removed::Present(meta) => meta,
            Removed::Gone => {
                if match_missing {
                    return Ok(Some(StatData { oid, mode, dirty_submodule }));
                }
                return Ok(None);
            }
            Removed::Failed => return Ok(None),
        };
        let (changed, dirty) = match_stat_with_submodule(
            repository,
            environment,
            worktree,
            index,
            entry,
            &meta,
            submodules,
            options,
        )?;
        dirty_submodule = dirty;
        if changed {
            mode = worktree.mode(Some(entry), &meta);
            oid = Oid::null(oid.kind());
        }
    }
    Ok(Some(StatData { oid, mode, dirty_submodule }))
}

fn prefix_matches(options: &DiffOptions, path: &[u8]) -> bool {
    match &options.prefix {
        Some(prefix) if options.prefix_length > 0 => {
            path.len() >= options.prefix_length
                && path[..options.prefix_length] == prefix[..options.prefix_length]
        }
        _ => true,
    }
}

fn strip_prefix(path: &[u8], prefix: &[u8]) -> Vec<u8> {
    if path.starts_with(prefix) {
        let mut start = prefix.len();
        if path.get(start) == Some(&b'/') {
            start += 1;
        }
        return path[start..].to_vec();
    }
    path.to_vec()
}

fn strip_output_prefix(options: &DiffOptions, pairs: &mut [FilePair]) {
    if !options.relative_name || options.prefix_length == 0 {
        return;
    }
    let Some(prefix) = options.prefix.as_deref() else { return };
    for pair in pairs {
        pair.one.path = strip_prefix(&pair.one.path, prefix);
        pair.two.path = strip_prefix(&pair.two.path, prefix);
    }
}

fn do_oneway_diff(
    queue: &mut Queue<'_>,
    repository: &Repository,
    environment: &Environment,
    index: &Index,
    worktree: Option<&Worktree<'_>>,
    idx: Option<&Entry>,
    tree: Option<&TreeLeaf>,
    flags: &DiffIndexOptions,
) -> Result<()> {
    let mut idx = idx;
    if flags.cached && flags.ita_invisible_in_index && idx.is_some_and(|entry| entry.intent_to_add)
    {
        idx = None;
        if tree.is_none() {
            return Ok(());
        }
    }
    let cached = flags.cached
        || idx.is_some_and(|entry| entry.assume_valid || entry.skip_worktree);
    let match_missing = flags.match_missing;
    if cached && let Some(entry) = idx && entry.stage != Stage::Merged {
        queue.unmerged(&entry.path, tree);
        return Ok(());
    }
    let Some(tree) = tree else {
        let Some(entry) = idx else { return Ok(()) };
        let Some(data) = get_stat_data(
            repository,
            environment,
            worktree,
            index,
            entry,
            cached,
            match_missing,
            &queue.submodules,
            queue.options,
        )? else {
            return Ok(());
        };
        let valid = !data.oid.is_null();
        let path = entry.path.clone();
        queue.addremove(b'+', &path, data.mode, data.oid, valid, data.dirty_submodule)?;
        return Ok(());
    };
    let Some(entry) = idx else {
        queue.addremove(b'-', &tree.path, tree.mode, tree.oid, true, 0)?;
        return Ok(());
    };
    let Some(data) = get_stat_data(
        repository,
        environment,
        worktree,
        index,
        entry,
        cached,
        match_missing,
        &queue.submodules,
        queue.options,
    )? else {
        queue.addremove(b'-', &tree.path, tree.mode, tree.oid, true, 0)?;
        return Ok(());
    };
    if data.mode != tree.mode || data.oid != tree.oid || data.dirty_submodule != 0 {
        queue.change(
            tree.mode,
            data.mode,
            tree.oid,
            data.oid,
            true,
            !data.oid.is_null(),
            0,
            data.dirty_submodule,
            &tree.path,
        )?;
    } else if queue.options.find_copies_harder {
        let path = tree.path.clone();
        queue.same(&path, data.mode, data.oid)?;
    }
    Ok(())
}

/// Upstream `run_diff_index`: compare `tree_oid` with the index, or with the worktree when not
/// cached, then run diffcore and write the diff in the configured formats.
pub fn run_diff_index(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    tree_oid: &Oid,
    tree_label: &[u8],
    flags: &DiffIndexOptions,
    options: &mut DiffOptions,
    diff_env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
) -> Result<()> {
    if flags.combine_merges {
        return Err(Error::unsupported("combined diff for diff-index"));
    }
    if options.max_depth_valid {
        return Err(Error::fatal("max-depth is not supported for index diffs"));
    }
    options.set_runtime(environment, repository, odb.notices())?;
    let Some((root_oid, root_object)) = odb.read_peeled(tree_oid, ObjectKind::Tree)? else {
        let mut message = b"bad tree object ".to_vec();
        message.extend_from_slice(tree_label);
        return Err(Error::Failed { message, status: 128 });
    };
    options.pathspec.recursive = true;
    let max_depth = repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH);
    let attrs = diff_env.attributes.map(|attributes| AttrLookup {
        attributes,
        sources: diff_env.sources,
    });
    let expanded = expand_index(odb, index)?;
    let entries = expanded.as_slice();
    // Sparse cache trees count a sparse directory as one entry while the diff walks expanded
    // entries, so only an expanded index uses the cache-tree fast path.
    let cache_tree = match index.extension(cache_tree::EXTENSION).filter(|_| !index.is_sparse()) {
        Some(data) => CacheTree::read(data, odb.hash())?,
        None => None,
    };
    let diff_index_cached = flags.cached && !options.find_copies_harder;
    let mut leaves = Vec::new();
    let mut base = Vec::new();
    collect_at(
        odb,
        &root_oid,
        &root_object.data,
        &mut base,
        0,
        options,
        max_depth,
        attrs,
        cache_tree.as_ref(),
        entries,
        diff_index_cached,
        &mut leaves,
    )?;
    leaves.retain(|leaf| prefix_matches(options, &leaf.path));

    let worktree = if flags.cached {
        None
    } else {
        Some(Worktree::open(repository, environment, odb)?)
    };
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut at = 0usize;
    while at < entries.len() {
        let path = &entries[at].path;
        let mut end = at + 1;
        while end < entries.len() && entries[end].path == *path {
            end += 1;
        }
        let selected = prefix_matches(options, path)
            && options
                .pathspec
                .match_pathspec_with_attrs(path, 0, None, false, attrs)?
                .is_matched();
        if selected {
            if entries[at..end].iter().any(|entry| entry.stage != Stage::Merged) {
                groups.push((at, end));
            } else {
                for index in at..end {
                    groups.push((index, index + 1));
                }
            }
        }
        at = end;
    }
    let mut queue = Queue::new(options, odb.hash(), repository, index);
    let mut ti = 0usize;
    let mut ii = 0usize;
    loop {
        match (leaves.get(ti), groups.get(ii)) {
            (None, None) => break,
            (Some(leaf), None) => {
                do_oneway_diff(&mut queue, repository, environment, index, worktree.as_ref(), None, Some(leaf), flags)?;
                ti += 1;
            }
            (None, Some(&(start, _))) => {
                let entry = &entries[start];
                do_oneway_diff(
                    &mut queue,
                    repository,
                    environment,
                    index,
                    worktree.as_ref(),
                    Some(entry),
                    None,
                    flags,
                )?;
                ii += 1;
            }
            (Some(leaf), Some(&(start, _))) => {
                let entry = &entries[start];
                match leaf.path.cmp(&entry.path) {
                    std::cmp::Ordering::Less => {
                        do_oneway_diff(
                            &mut queue,
                            repository,
                            environment,
                            index,
                            worktree.as_ref(),
                            None,
                            Some(leaf),
                            flags,
                        )?;
                        ti += 1;
                    }
                    std::cmp::Ordering::Greater => {
                        do_oneway_diff(
                            &mut queue,
                            repository,
                            environment,
                            index,
                            worktree.as_ref(),
                            Some(entry),
                            None,
                            flags,
                        )?;
                        ii += 1;
                    }
                    std::cmp::Ordering::Equal => {
                        do_oneway_diff(
                            &mut queue,
                            repository,
                            environment,
                            index,
                            worktree.as_ref(),
                            Some(entry),
                            Some(leaf),
                            flags,
                        )?;
                        ti += 1;
                        ii += 1;
                    }
                }
            }
        }
    }
    let mut pairs = queue.pairs;
    pairs.sort_by(|a, b| a.one.path.cmp(&b.one.path));
    let mut materializer = worktree.as_ref().map(|worktree| Materializer {
        worktree,
        index,
        started: false,
    });
    if options.detect_rename != 0 {
        let has_source = options.detect_rename == 2
            || options.find_copies_harder
            || pairs.iter().any(|pair| pair.one.is_valid() && !pair.two.is_valid());
        if has_source
            && let Some(materializer) = &mut materializer
        {
            for pair in &mut pairs {
                if !pair.one.is_valid() && pair.two.is_valid() && !pair.two.oid_valid {
                    materializer.materialize(&mut pair.two)?;
                }
            }
        }
    }
    crate::diffcore::standard(options, &mut pairs, odb)?;
    let content_needed = output_needs_content(options);
    let mut content_pairs = None;
    if content_needed
        && pairs
            .iter()
            .any(|pair| has_materializable(&pair.one) || has_materializable(&pair.two))
        && let Some(materializer) = &mut materializer
    {
        let mut cloned = pairs.clone();
        for pair in &mut cloned {
            materializer.materialize(&mut pair.one)?;
            materializer.materialize(&mut pair.two)?;
        }
        content_pairs = Some(cloned);
    }
    strip_output_prefix(options, &mut pairs);
    if let Some(content) = &mut content_pairs {
        strip_output_prefix(options, content);
    }
    let result = match content_pairs {
        Some(content) => flush_layered(options, &pairs, &content, diff_env, out),
        None => {
            let has_unmerged_patch = options.output_format & diff::DIFF_FORMAT_PATCH != 0
                && pairs.iter().any(|pair| pair.is_unmerged);
            if has_unmerged_patch {
                flush_layered(options, &pairs, &pairs, diff_env, out)
            } else {
                diff::flush(options, &pairs, diff_env, out)
            }
        }
    };
    drop(materializer);
    result
}

/// Upstream `run_diff_files`: compare every index entry with its worktree file, compare an
/// unmerged path's stages, run diffcore and write the diff in the configured formats.
pub fn run_diff_files(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    flags: &DiffFilesOptions,
    options: &mut DiffOptions,
    diff_env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
) -> Result<()> {
    if options.max_depth_valid {
        return Err(Error::fatal("max-depth is not supported for worktree diffs"));
    }
    options.set_runtime(environment, repository, odb.notices())?;
    let worktree = Worktree::open(repository, environment, odb)?;
    let mut materializer = Materializer { worktree: &worktree, index, started: false };
    let hash = odb.hash();
    let entries = index.entries();
    let mut queue = Queue::new(options, hash, repository, index);
    let attrs = diff_env.attributes.map(|attributes| AttrLookup {
        attributes,
        sources: diff_env.sources,
    });
    let mut i = 0usize;
    while i < entries.len() {
        let first = &entries[i];
        let selected = prefix_matches(queue.options, &first.path)
            && queue
                .options
                .pathspec
                .match_pathspec_with_attrs(&first.path, 0, None, false, attrs)?
                .is_matched();
        if !selected {
            i += 1;
            continue;
        }
        let mut chosen = first;
        if first.stage != Stage::Merged {
            let mut wt_mode = 0u16;
            match check_removed(&worktree, first)? {
                Removed::Present(meta) => wt_mode = worktree.mode(Some(first), &meta).bits(),
                Removed::Gone => {}
                Removed::Failed => {
                    i += 1;
                    continue;
                }
            }
            let null = Oid::null(hash);
            let mut dpath = CombinedPath {
                path: first.path.clone(),
                mode: wt_mode,
                oid: null,
                parent: vec![
                    CombinedParent { oid: null, mode: 0, status: 0, path: None },
                    CombinedParent { oid: null, mode: 0, status: 0, path: None },
                ],
            };
            let mut num_compare_stages = 0usize;
            let mut j = i;
            while j < entries.len() && entries[j].path == first.path {
                let nce = &entries[j];
                let stage = nce.stage as i64;
                if stage >= 2 {
                    num_compare_stages += 1;
                    let slot = (stage - 2) as usize;
                    dpath.parent[slot].oid = nce.oid;
                    dpath.parent[slot].mode = nce.mode.bits();
                    dpath.parent[slot].status = diff::STATUS_MODIFIED;
                }
                if stage == flags.unmerged_stage {
                    chosen = nce;
                }
                j += 1;
            }
            i = j;
            if flags.combine_merges && num_compare_stages == 2 {
                show_combined_difference(
                    &dpath,
                    queue.options,
                    diff_env,
                    flags,
                    &mut materializer,
                    out,
                )?;
                continue;
            }
            queue.conflict(&first.path, wt_mode);
            if chosen.stage as i64 != flags.unmerged_stage {
                continue;
            }
        } else {
            i += 1;
        }
        let entry = chosen;
        if entry.uptodate || entry.skip_worktree {
            if queue.options.find_copies_harder {
                let path = entry.path.clone();
                queue.same(&path, entry.mode, entry.oid)?;
            }
            continue;
        }
        let (changed, newmode, dirty_submodule) = if entry.assume_valid || entry.fsmonitor_valid {
            (false, entry.mode, 0u8)
        } else {
            match check_removed(&worktree, entry)? {
                Removed::Gone => {
                    let path = entry.path.clone();
                    queue.addremove(
                        b'-',
                        &path,
                        entry.mode,
                        entry.oid,
                        !entry.oid.is_null(),
                        0,
                    )?;
                    continue;
                }
                Removed::Failed => continue,
                Removed::Present(meta) => {
                    if flags.ita_invisible_in_index && entry.intent_to_add {
                        let newmode = worktree.mode(Some(entry), &meta);
                        let path = entry.path.clone();
                        queue.addremove(b'+', &path, newmode, Oid::null(hash), false, 0)?;
                        continue;
                    }
                    let (changed, dirty) = match_stat_with_submodule(
                        repository,
                        environment,
                        &worktree,
                        index,
                        entry,
                        &meta,
                        &queue.submodules,
                        queue.options,
                    )?;
                    let newmode = worktree.mode(Some(entry), &meta);
                    (changed, newmode, dirty)
                }
            }
        };
        if !changed && dirty_submodule == 0 {
            if queue.options.find_copies_harder {
                let path = entry.path.clone();
                queue.same(&path, newmode, entry.oid)?;
            }
            continue;
        }
        let path = entry.path.clone();
        let old_oid = entry.oid;
        let new_oid = if changed { Oid::null(hash) } else { old_oid };
        queue.change(
            entry.mode,
            newmode,
            old_oid,
            new_oid,
            !old_oid.is_null(),
            !new_oid.is_null(),
            0,
            dirty_submodule,
            &path,
        )?;
    }
    let mut pairs = queue.pairs;
    let core_content = options.break_opt != -1
        || options.detect_rename != 0
        || options.pickaxe.is_some()
        || options.find_object.is_some();
    if core_content {
        for pair in &mut pairs {
            materializer.materialize(&mut pair.one)?;
            materializer.materialize(&mut pair.two)?;
        }
    }
    crate::diffcore::standard(options, &mut pairs, odb)?;
    if core_content {
        let null = Oid::null(hash);
        for pair in &mut pairs {
            if !pair.one.oid_valid && pair.one.mode != 0 {
                pair.one.oid = null;
            }
            if !pair.two.oid_valid && pair.two.mode != 0 {
                pair.two.oid = null;
            }
        }
    }
    let content_needed = output_needs_content(options);
    let mut content_pairs = None;
    if content_needed
        && pairs
            .iter()
            .any(|pair| has_materializable(&pair.one) || has_materializable(&pair.two))
    {
        let mut cloned = pairs.clone();
        for pair in &mut cloned {
            materializer.materialize(&mut pair.one)?;
            materializer.materialize(&mut pair.two)?;
        }
        content_pairs = Some(cloned);
    }
    strip_output_prefix(options, &mut pairs);
    if let Some(content) = &mut content_pairs {
        strip_output_prefix(options, content);
    }
    let result = match content_pairs {
        Some(content) => flush_layered(options, &pairs, &content, diff_env, out),
        None => {
            let has_unmerged_patch = options.output_format & diff::DIFF_FORMAT_PATCH != 0
                && pairs.iter().any(|pair| pair.is_unmerged);
            if has_unmerged_patch {
                flush_layered(options, &pairs, &pairs, diff_env, out)
            } else {
                diff::flush(options, &pairs, diff_env, out)
            }
        }
    };
    drop(materializer);
    result
}

fn show_combined_difference(
    dpath: &CombinedPath,
    options: &DiffOptions,
    diff_env: &DiffEnv<'_>,
    flags: &DiffFilesOptions,
    materializer: &mut Materializer<'_, '_>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let fmt = options.output_format;
    if fmt & (diff::DIFF_FORMAT_RAW | diff::DIFF_FORMAT_NAME | diff::DIFF_FORMAT_NAME_STATUS)
        != 0
    {
        return combine::show_raw(
            std::slice::from_ref(dpath),
            options,
            diff_env,
            flags.combined_all_paths,
            out,
        );
    }
    if fmt & diff::DIFF_FORMAT_PATCH == 0 {
        return Ok(());
    }
    let mut shown = dpath.clone();
    let mut deleted = false;
    match materializer.worktree.lstat(&shown.path) {
        Ok(meta) if meta.is_dir() => {
            if let Some(oid) = materializer.worktree.checked_out_commit(&shown.path)? {
                shown.oid = oid;
            }
        }
        Ok(meta) => {
            shown.mode = Mode::from_bits(meta.permissions().mode() as u16).bits();
            match materializer.hash_path(&shown.path, &meta) {
                Ok(oid) => shown.oid = oid,
                Err(_) => {
                    shown.mode = 0;
                    deleted = true;
                }
            }
        }
        Err(_) => {
            shown.mode = 0;
            deleted = true;
        }
    }
    let mut rendered = Vec::new();
    combine::show_patch(
        std::slice::from_ref(&shown),
        options,
        diff_env,
        flags.dense_combined,
        flags.combined_all_paths,
        &mut rendered,
    )?;
    if shown.oid != dpath.oid {
        let zeros = if options.full_index {
            shown.oid.kind().hex_len()
        } else {
            diff::DEFAULT_ABBREV
        };
        let mut at = 0usize;
        while at < rendered.len() {
            let end = rendered[at..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(rendered.len(), |offset| at + offset);
            if let Some(name) = rendered[at..end].windows(6).position(|w| w == b"index ") {
                let line = &rendered[at..end];
                if let Some(dots) = line[name..].windows(2).position(|w| w == b"..") {
                    let oid_start = at + name + dots + 2;
                    rendered.splice(oid_start..end, std::iter::repeat_n(b'0', zeros));
                    break;
                }
            }
            at = end + 1;
        }
    }
    if deleted {
        let prefix = options.line_prefix.as_slice();
        let mut at = 0usize;
        while at < rendered.len() {
            let end = rendered[at..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(rendered.len(), |offset| at + offset);
            let line = &rendered[at..end];
            let body = line.strip_prefix(prefix).unwrap_or(line);
            if body.starts_with(b"@@@ ") {
                rendered.truncate(at);
                break;
            }
            at = end + 1;
        }
    }
    if rendered.is_empty() {
        render_combined_header(&shown, options, diff_env, flags, &mut rendered)?;
    }
    out.extend_from_slice(&rendered);
    Ok(())
}

fn render_combined_header(
    shown: &CombinedPath,
    options: &DiffOptions,
    diff_env: &DiffEnv<'_>,
    flags: &DiffFilesOptions,
    out: &mut Vec<u8>,
) -> Result<()> {
    let prefix = options.line_prefix.as_slice();
    let path_quoted = diff::patch::quote_two(b"", &shown.path, diff_env.quote_path);
    out.extend_from_slice(prefix);
    out.extend_from_slice(if flags.dense_combined {
        &b"diff --cc "[..]
    } else {
        &b"diff --combined "[..]
    });
    out.extend_from_slice(&path_quoted);
    out.push(b'\n');
    let hex_len = shown.oid.kind().hex_len();
    let abbrev = if options.full_index { hex_len } else { diff::DEFAULT_ABBREV };
    let formatting = diff::Formatting::new(options, diff_env.odb, diff_env.quote_path, false);
    out.extend_from_slice(prefix);
    out.extend_from_slice(b"index ");
    for (index, parent) in shown.parent.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&formatting.abbrev_oid(&parent.oid, abbrev)?);
    }
    out.extend_from_slice(b"..");
    out.extend(std::iter::repeat_n(b'0', abbrev));
    out.push(b'\n');
    let mut path_lines = |head: &[u8], path_prefix: &[u8], path: &[u8]| {
        out.extend_from_slice(prefix);
        out.extend_from_slice(head);
        out.extend_from_slice(&diff::patch::quote_two(path_prefix, path, diff_env.quote_path));
        out.push(b'\n');
    };
    if flags.combined_all_paths {
        for parent in &shown.parent {
            let path = parent.path.as_deref().unwrap_or(&shown.path);
            path_lines(b"--- ", &options.src_prefix, path);
        }
    } else {
        path_lines(b"--- ", &options.src_prefix, &shown.path);
    }
    path_lines(b"+++ ", &options.dst_prefix, &shown.path);
    Ok(())
}

struct Materializer<'w, 'repo> {
    worktree: &'w Worktree<'repo>,
    index: &'w Index,
    started: bool,
}

impl Drop for Materializer<'_, '_> {
    fn drop(&mut self) {
        if self.started {
            self.worktree.abort_transaction();
        }
    }
}

impl Materializer<'_, '_> {
    fn start(&mut self) -> Result<()> {
        if !self.started {
            self.worktree.begin_transaction()?;
            self.started = true;
        }
        Ok(())
    }

    fn hash_path(&mut self, path: &[u8], meta: &Metadata) -> Result<Oid> {
        self.start()?;
        self.worktree.hash_file(self.index, path, meta, Storage::Temporary)
    }

    fn materialize(&mut self, spec: &mut FileSpec) -> Result<()> {
        if spec.mode == 0 || spec.oid_valid || !spec.oid.is_null() {
            return Ok(());
        }
        let path = Path::new(OsStr::from_bytes(&spec.path));
        let meta = self
            .worktree
            .lstat(&spec.path)
            .map_err(|error| Error::io("stat", path, &error))?;
        let oid = self.hash_path(&spec.path, &meta)?;
        spec.oid = oid;
        Ok(())
    }
}

fn has_materializable(spec: &FileSpec) -> bool {
    spec.mode != 0 && !spec.oid_valid && spec.oid.is_null()
}

fn output_needs_content(options: &DiffOptions) -> bool {
    let fmt = options.output_format;
    fmt & (diff::DIFF_FORMAT_PATCH
        | diff::DIFF_FORMAT_DIFFSTAT
        | diff::DIFF_FORMAT_NUMSTAT
        | diff::DIFF_FORMAT_SHORTSTAT
        | diff::DIFF_FORMAT_DIRSTAT
        | diff::DIFF_FORMAT_CHECKDIFF)
        != 0
        || (fmt & diff::DIFF_FORMAT_NO_OUTPUT != 0
            && options.exit_with_status
            && options.diff_from_contents)
        || (options.diff_from_contents
            && fmt
                & (diff::DIFF_FORMAT_RAW
                    | diff::DIFF_FORMAT_NAME
                    | diff::DIFF_FORMAT_NAME_STATUS)
                != 0)
}

fn content_differs(
    options: &DiffOptions,
    pair: &FilePair,
    env: &DiffEnv<'_>,
) -> Result<bool> {
    if pair.is_unmerged {
        return Ok(true);
    }
    let mut probe = options.clone();
    probe.output_format = diff::DIFF_FORMAT_PATCH;
    probe.diff_from_contents = false;
    let mut sink = Vec::new();
    crate::diff::patch::process_pair(&mut probe, pair, env, &mut sink)
}

fn flush_patch_with_unmerged(
    options: &DiffOptions,
    pairs: &[FilePair],
    env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
) -> Result<bool> {
    let mut found = false;
    let mut start = 0usize;
    for (at, pair) in pairs.iter().enumerate() {
        if !pair.is_unmerged {
            continue;
        }
        if start < at {
            let mut sub = options.clone();
            sub.output_format = diff::DIFF_FORMAT_PATCH;
            sub.diff_from_contents = false;
            sub.found_changes = false;
            diff::flush(&mut sub, &pairs[start..at], env, out)?;
        }
        out.extend_from_slice(&options.line_prefix);
        out.extend_from_slice(b"* Unmerged path ");
        out.extend_from_slice(&pair.one.path);
        out.push(b'\n');
        found = true;
        start = at + 1;
    }
    if start < pairs.len() {
        let mut sub = options.clone();
        sub.output_format = diff::DIFF_FORMAT_PATCH;
        sub.diff_from_contents = false;
        sub.found_changes = false;
        diff::flush(&mut sub, &pairs[start..], env, out)?;
        found |= sub.found_changes;
    }
    Ok(found)
}

fn flush_layered(
    options: &mut DiffOptions,
    meta: &[FilePair],
    content: &[FilePair],
    env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
) -> Result<()> {
    let fmt = options.output_format;
    let raw_bits = fmt & (diff::DIFF_FORMAT_RAW | diff::DIFF_FORMAT_NAME | diff::DIFF_FORMAT_NAME_STATUS);
    let check_bits = fmt & diff::DIFF_FORMAT_CHECKDIFF;
    let stat_bits = fmt
        & (diff::DIFF_FORMAT_DIFFSTAT
            | diff::DIFF_FORMAT_NUMSTAT
            | diff::DIFF_FORMAT_SHORTSTAT)
        | match fmt & diff::DIFF_FORMAT_DIRSTAT {
            bits if bits != 0 && options.dirstat_by_line => bits,
            _ => 0,
        };
    let sum_bits = fmt & diff::DIFF_FORMAT_SUMMARY;
    let patch_bits = fmt & diff::DIFF_FORMAT_PATCH;
    let no_output = fmt & diff::DIFF_FORMAT_NO_OUTPUT;
    let diff_from_contents = options.diff_from_contents;
    let original_found = options.found_changes;
    let original_check_failed = options.check_failed;
    let mut found = original_found;
    let mut check_failed = original_check_failed;
    let mut separator = false;
    if raw_bits != 0 {
        let selected: Vec<FilePair> = if diff_from_contents {
            let mut filtered = Vec::new();
            for (m, c) in meta.iter().zip(content.iter()) {
                if content_differs(options, c, env)? {
                    filtered.push(m.clone());
                }
            }
            filtered
        } else {
            meta.to_vec()
        };
        let mut sub = options.clone();
        sub.output_format = raw_bits;
        sub.diff_from_contents = false;
        diff::flush(&mut sub, &selected, env, out)?;
        found |= sub.found_changes;
        separator = !meta.is_empty();
    }
    if check_bits != 0 {
        let selected: Vec<FilePair> = if diff_from_contents {
            let mut filtered = Vec::new();
            for c in content {
                if content_differs(options, c, env)? {
                    filtered.push(c.clone());
                }
            }
            filtered
        } else {
            content.to_vec()
        };
        let mut sub = options.clone();
        sub.output_format = check_bits;
        sub.diff_from_contents = false;
        sub.found_changes = false;
        diff::flush(&mut sub, &selected, env, out)?;
        found |= sub.found_changes;
        check_failed |= sub.check_failed;
        separator = !meta.is_empty() || !content.is_empty();
    }
    if stat_bits != 0 {
        let mut sub = options.clone();
        sub.output_format = stat_bits;
        sub.diff_from_contents = false;
        sub.found_changes = false;
        diff::flush(&mut sub, content, env, out)?;
        found |= sub.found_changes;
        separator = !content.is_empty();
    }
    if sum_bits != 0 {
        let before = out.len();
        let mut sub = options.clone();
        sub.output_format = sum_bits;
        sub.diff_from_contents = false;
        sub.found_changes = false;
        diff::flush(&mut sub, meta, env, out)?;
        if out.len() != before {
            separator = true;
        }
    }
    if fmt & diff::DIFF_FORMAT_DIRSTAT != 0 && !options.dirstat_by_line {
        let mut sub = options.clone();
        sub.output_format = diff::DIFF_FORMAT_DIRSTAT;
        sub.diff_from_contents = false;
        sub.found_changes = false;
        let before = out.len();
        diff::flush(&mut sub, content, env, out)?;
        if out.len() != before {
            separator = true;
        }
    }
    if patch_bits != 0 {
        if separator {
            out.extend_from_slice(&options.line_prefix);
            out.push(options.line_termination);
        }
        if flush_patch_with_unmerged(options, content, env, out)? {
            found = true;
        }
    }
    if no_output != 0 && options.exit_with_status && diff_from_contents {
        for pair in content {
            if content_differs(options, pair, env)? {
                found = true;
                break;
            }
        }
    }
    options.found_changes = found;
    options.check_failed = check_failed;
    if diff_from_contents {
        options.has_changes = found;
    }
    Ok(())
}

fn expand_index(odb: &Odb, index: &Index) -> Result<Vec<Entry>> {
    let entries = index.entries();
    if !entries.iter().any(|entry| entry.mode.is_directory()) {
        return Ok(entries.to_vec());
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
        let Some((root, object)) = odb.read_peeled(&entry.oid, ObjectKind::Tree)? else {
            return Err(Error::fatal(format!("unable to read tree ({})", entry.oid)));
        };
        expand_sparse_tree(
            odb,
            &root,
            &object.data,
            &mut base,
            entry,
            &mut out,
        )?;
    }
    out.sort_by(|a, b| (a.path.as_slice(), a.stage).cmp(&(b.path.as_slice(), b.stage)));
    Ok(out)
}

fn expand_sparse_tree(
    odb: &Odb,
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
            let Some((child_oid, object)) = odb.read_peeled(&child.oid, ObjectKind::Tree)? else {
                return Err(Error::fatal(format!("unable to read tree ({})", child.oid)));
            };
            expand_sparse_tree(odb, &child_oid, &object.data, base, sparse, out)?;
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

fn tree_blob_map(odb: &Odb, tree_oid: &Oid) -> Result<BTreeMap<Vec<u8>, (Mode, Oid)>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(Vec::new(), *tree_oid)];
    while let Some((prefix, oid)) = stack.pop() {
        let Some((root, object)) = odb.read_peeled(&oid, ObjectKind::Tree)? else {
            return Err(Error::fatal(format!("unable to read tree ({oid})")));
        };
        let mut children = Vec::new();
        for entry in tree::entries(&object.data, root.kind()) {
            let entry = entry?;
            let mut path = prefix.clone();
            path.extend_from_slice(entry.name);
            if entry.mode == Mode::DIRECTORY {
                path.push(b'/');
                children.push((path, entry.oid));
            } else {
                out.insert(path, (entry.mode, entry.oid));
            }
        }
        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }
    Ok(out)
}

/// Upstream `repo_index_has_changes`: the paths on which the index differs from the tree.
/// Sparse directory entries are compared by their contents, and unmerged paths are listed.
///
/// # Errors
///
/// Fails when the tree or an expanded sparse directory tree cannot be read.
pub fn index_changes_from_tree(
    odb: &Odb,
    index: &Index,
    tree_oid: &Oid,
    ignore_intent_to_add: bool,
) -> Result<Vec<Vec<u8>>> {
    let tree = tree_blob_map(odb, tree_oid)?;
    let expanded = expand_index(odb, index)?;
    let mut index_entries: BTreeMap<Vec<u8>, (Mode, Oid)> = BTreeMap::new();
    let mut changed: BTreeSet<Vec<u8>> = BTreeSet::new();
    for entry in expanded {
        if entry.stage != Stage::Merged {
            changed.insert(entry.path.clone());
            index_entries.remove(&entry.path);
            continue;
        }
        if ignore_intent_to_add && entry.intent_to_add {
            continue;
        }
        index_entries.insert(entry.path, (entry.mode, entry.oid));
    }
    for path in tree.keys().chain(index_entries.keys()) {
        if tree.get(path) != index_entries.get(path) {
            changed.insert(path.clone());
        }
    }
    Ok(changed.into_iter().collect())
}
