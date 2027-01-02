//! Unpacking trees into the index and merging trees into the current index.
//!
//! Ported from upstream Git `unpack-trees.c` and `unpack-trees.h`.

mod merge;
mod sparse;
mod traverse;

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use crate::attributes::Direction as AttributeDirection;
use crate::cache_tree::{self, WriteFlags};
use crate::convert::CheckoutMetadata;
use crate::entry::Checkout;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::ignore::IgnoreMatcher;
use crate::sparse::PatternList;
use crate::index::{AddOptions, Entry, Index, Settings, Stage, Trust, Worktree, is_missing, verify_index_path};
use crate::loose;
use crate::odb::{Notice, Notices, Odb};
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::submodule::{Gitmodules, worktree};
use crate::tree::Mode;
use crate::{Error, Result};

/// Upstream `MAX_UNPACK_TREES`.
pub const MAX_UNPACK_TREES: usize = 8;

/// Upstream `enum unpack_trees_reset_type`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reset {
    #[default]
    None,
    ProtectUntracked,
    OverwriteUntracked,
}

impl Reset {
    fn enabled(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// How one and two tree merges are chosen. Upstream `opts.fn`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Merge {
    #[default]
    None,
    OneWay,
    Bind,
    TwoWay,
    ThreeWay,
}

/// Upstream `struct unpack_trees_options`, with the fields the read-tree and porcelain
/// callers set.
#[derive(Clone, Debug)]
pub struct UnpackOptions {
    pub merge: bool,
    pub update: bool,
    pub preserve_ignored: bool,
    pub clone: bool,
    pub index_only: bool,
    pub trivial_merges_only: bool,
    pub verbose_update: bool,
    pub aggressive: bool,
    pub skip_unmerged: bool,
    pub initial_checkout: bool,
    pub diff_index_cached: bool,
    pub skip_sparse_checkout: bool,
    pub quiet: bool,
    pub exiting_early: bool,
    pub dry_run: bool,
    pub skip_cache_tree_update: bool,
    pub reset: Reset,
    pub prefix: Option<Vec<u8>>,
    pub head_idx: i32,
    pub kind: Merge,
    pub super_prefix: Option<Vec<u8>>,
    pub recurse_submodules: bool,
    /// Upstream `worktree_cow_commit`: a fresh checkout of this commit may clone from another
    /// worktree with copy-on-write.
    pub worktree_cow_commit: Option<Oid>,
}

impl Default for UnpackOptions {
    fn default() -> Self {
        Self {
            merge: false,
            update: false,
            preserve_ignored: false,
            clone: false,
            index_only: false,
            trivial_merges_only: false,
            verbose_update: false,
            aggressive: false,
            skip_unmerged: false,
            initial_checkout: false,
            diff_index_cached: false,
            skip_sparse_checkout: false,
            quiet: false,
            exiting_early: false,
            dry_run: false,
            skip_cache_tree_update: false,
            reset: Reset::None,
            prefix: None,
            head_idx: -1,
            kind: Merge::None,
            super_prefix: None,
            recurse_submodules: false,
            worktree_cow_commit: None,
        }
    }
}

/// The error messages of upstream `enum unpack_trees_error_types` and the warnings after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reject {
    WouldOverwrite,
    NotUptodateFile,
    NotUptodateDir,
    CwdInTheWay,
    WouldLoseUntrackedOverwritten,
    WouldLoseUntrackedRemoved,
    BindOverlap,
    SparseNotUptodateFile,
    SparseOrphanedNotOverwritten,
}

/// What upstream `verify_absent` calls `enum absent_checking_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Absent {
    Completely,
    AnyDirectory,
}

struct Source {
    entry: Entry,
    conflicted: bool,
    used: bool,
    new_skip_worktree: bool,
}

#[derive(Clone, Debug)]
struct Pending {
    entry: Entry,
    update: bool,
    remove: bool,
    wt_remove: bool,
    added: bool,
    new_skip_worktree: bool,
}

impl Pending {
    fn plain(entry: Entry) -> Self {
        Self {
            entry,
            update: false,
            remove: false,
            wt_remove: false,
            added: false,
            new_skip_worktree: false,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct Arg {
    entry: Entry,
    conflicted: bool,
    new_skip_worktree: bool,
}

impl Arg {
    fn from_source(source: &Source) -> Self {
        Self {
            entry: source.entry.clone(),
            conflicted: source.conflicted,
            new_skip_worktree: source.new_skip_worktree,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum StageArg {
    Missing,
    Conflict,
    Entry(Arg),
}

impl StageArg {
    pub(super) fn arg(&self) -> Option<&Arg> {
        match self {
            Self::Entry(arg) => Some(arg),
            Self::Missing | Self::Conflict => None,
        }
    }

    pub(super) fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict)
    }
}

pub(super) struct Unpacker<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    odb: &'a Odb,
    settings: &'a Settings,
    options: &'a UnpackOptions,
    worktree: Worktree<'a>,
    ignore: Option<IgnoreMatcher<'a>>,
    /// The index as it was read, for stat comparison and attribute lookup.
    src_index: Index,
    src: Vec<Source>,
    result: Vec<Pending>,
    nontrivial_merge: bool,
    skip_sparse_checkout: bool,
    patterns: Option<PatternList>,
    merge_size: usize,
    porcelain: Option<Vec<u8>>,
    rejects: Vec<(Reject, Vec<u8>)>,
    advice: Option<crate::advice::Advice>,
    original_cwd: Option<Vec<u8>>,
    /// What process filters are told about the tree being checked out.
    metadata: CheckoutMetadata,
}

/// Upstream `unpack_trees`. The index is replaced by the result of unpacking `trees`.
pub fn unpack_trees(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    trees: &[Oid],
    options: &UnpackOptions,
    settings: &Settings,
) -> Result<()> {
    unpack_trees_impl(
        repository,
        environment,
        odb,
        index,
        trees,
        options,
        settings,
        None,
        CheckoutMetadata::default(),
    )
}

/// [`unpack_trees`] whose checkout reports `metadata` to process filters.
pub(crate) fn unpack_trees_with_metadata(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    trees: &[Oid],
    options: &UnpackOptions,
    settings: &Settings,
    metadata: CheckoutMetadata,
) -> Result<()> {
    unpack_trees_impl(repository, environment, odb, index, trees, options, settings, None, metadata)
}

/// Upstream `unpack_trees` after `setup_unpack_trees_porcelain` with `command`.
pub fn unpack_trees_porcelain(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    trees: &[Oid],
    options: &UnpackOptions,
    settings: &Settings,
    command: &[u8],
) -> Result<()> {
    unpack_trees_impl(
        repository,
        environment,
        odb,
        index,
        trees,
        options,
        settings,
        Some(command),
        CheckoutMetadata::default(),
    )
}

/// [`unpack_trees_porcelain`] whose checkout reports `metadata` to process filters.
pub(crate) fn unpack_trees_porcelain_with_metadata(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    trees: &[Oid],
    options: &UnpackOptions,
    settings: &Settings,
    command: &[u8],
    metadata: CheckoutMetadata,
) -> Result<()> {
    unpack_trees_impl(repository, environment, odb, index, trees, options, settings, Some(command), metadata)
}

#[allow(clippy::too_many_arguments)]
fn unpack_trees_impl(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    trees: &[Oid],
    options: &UnpackOptions,
    settings: &Settings,
    command: Option<&[u8]>,
    metadata: CheckoutMetadata,
) -> Result<()> {
    if trees.len() > MAX_UNPACK_TREES {
        return Err(Error::fatal(format!("unpack_trees takes at most {MAX_UNPACK_TREES} trees")));
    }
    let original = repository;
    let directory = original.work_tree.as_deref().unwrap_or(&original.git_dir);
    let shadow = if options.recurse_submodules {
        worktree::without_submodule_recurse(original, environment, directory)?
    } else {
        None
    };
    let repository = shadow.as_ref().unwrap_or(original);
    let recurse = options.recurse_submodules && options.update && !options.dry_run;
    let old_entries = if recurse { index.entries().to_vec() } else { Vec::new() };
    let refs = if recurse && original.work_tree.is_some() { Some(Refs::open(original)?) } else { None };
    if recurse {
        remove_submodules_before_switch(
            original,
            environment,
            odb,
            index,
            refs.as_ref(),
            &old_entries,
            trees.last().copied(),
        )?;
    }
    let original_cwd = original.original_cwd(environment);
    let mut unpacker = prepare_unpacker(
        repository,
        environment,
        odb,
        index,
        options,
        settings,
        trees.len(),
        original_cwd,
        command,
        metadata,
    )?;
    let outcome = unpacker.run(index, trees);
    if let Err(error) = outcome {
        unpacker.display_rejects();
        return Err(error);
    }
    if recurse {
        update_submodules_after_switch(
            original,
            environment,
            odb,
            index,
            refs.as_ref(),
            &old_entries,
            options.reset != Reset::None,
        )?;
    }
    Ok(())
}

fn remove_submodules_before_switch(
    original: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    refs: Option<&Refs>,
    old_entries: &[Entry],
    target_tree: Option<Oid>,
) -> Result<()> {
    let (Some(refs), Some(work_tree), Some(target_tree)) =
        (refs, original.work_tree.as_deref(), target_tree)
    else {
        return Ok(());
    };
    let gitmodules = Gitmodules::load(original, odb, refs, index)?;
    let ctx = worktree::Ctx { repository: original, environment, refs, odb, work_tree };
    worktree::remove_before_switch(&ctx, &gitmodules, old_entries, target_tree)?;
    Ok(())
}

fn prepare_unpacker<'a>(
    repository: &'a Repository,
    environment: &'a Environment,
    odb: &'a Odb,
    index: &mut Index,
    options: &'a UnpackOptions,
    settings: &'a Settings,
    merge_size: usize,
    original_cwd: Option<Vec<u8>>,
    command: Option<&[u8]>,
    metadata: CheckoutMetadata,
) -> Result<Box<Unpacker<'a>>> {
    let worktree = Worktree::open(repository, environment, odb)?;
    let ignore = if options.preserve_ignored || repository.work_tree.is_none() {
        None
    } else {
        Some(IgnoreMatcher::new(environment, repository, None, Some(odb), odb.notices())?)
    };
    ensure_prefix_in_sparse_index(repository, environment, odb, index, options)?;
    let src_index = index.clone();
    let src = build_sources(&src_index, options, odb.hash());
    let patterns = sparse_patterns(repository, options, odb)?;
    let skip_sparse_checkout = patterns.is_none();
    let porcelain = command.map(<[u8]>::to_vec);
    let advice = if porcelain.is_some() {
        Some(crate::advice::Advice::load(environment, &repository.config)?)
    } else {
        None
    };
    Ok(Box::new(Unpacker {
        repository,
        environment,
        odb,
        settings,
        options,
        worktree,
        ignore,
        src_index,
        src,
        result: Vec::new(),
        nontrivial_merge: false,
        skip_sparse_checkout,
        patterns,
        merge_size,
        porcelain,
        rejects: Vec::new(),
        advice,
        original_cwd,
        metadata,
    }))
}

fn ensure_prefix_in_sparse_index(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    options: &UnpackOptions,
) -> Result<()> {
    if index.sparsity() != crate::index::sparse::Sparsity::Expanded
        && let Some(prefix) = &options.prefix
        && !prefix.is_empty()
    {
        let cone = repository.config.flag("core.sparsecheckoutcone")?.unwrap_or(false);
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        let prefix_patterns =
            PatternList::from_repository(&repository.git_dir, cone, ignore_case, odb.notices())?;
        let mut ce_prefix = prefix.clone();
        while ce_prefix.last() == Some(&b'/') {
            ce_prefix.pop();
        }
        ce_prefix.push(b'/');
        let in_cone = match &prefix_patterns {
            Some(patterns) => patterns.path_in_cone_mode_sparse_checkout(&ce_prefix),
            None => true,
        };
        let inside_sparse = index
            .entries()
            .iter()
            .any(|entry| entry.mode.is_directory() && ce_prefix.starts_with(&entry.path));
        if !in_cone && inside_sparse {
            crate::index::ensure_full_index(index, repository, environment, odb)?;
        }
    }
    Ok(())
}

fn sparse_patterns(
    repository: &Repository,
    options: &UnpackOptions,
    odb: &Odb,
) -> Result<Option<PatternList>> {
    let apply_sparse = options.update && repository.config.flag("core.sparsecheckout")?.unwrap_or(false);
    if apply_sparse && !options.skip_sparse_checkout {
        let cone = repository.config.flag("core.sparsecheckoutcone")?.unwrap_or(false);
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        PatternList::from_repository(&repository.git_dir, cone, ignore_case, odb.notices())
    } else {
        Ok(None)
    }
}

fn update_submodules_after_switch(
    original: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    refs: Option<&Refs>,
    old_entries: &[Entry],
    reset: bool,
) -> Result<()> {
    let (Some(refs), Some(work_tree)) = (refs, original.work_tree.as_deref()) else {
        return Ok(());
    };
    let gitmodules = Gitmodules::load(original, odb, refs, index)?;
    let ctx = worktree::Ctx { repository: original, environment, refs, odb, work_tree };
    worktree::update_after_switch(&ctx, &gitmodules, old_entries, index.entries(), reset)?;
    Ok(())
}

fn build_sources(index: &Index, options: &UnpackOptions, hash: crate::oid::HashKind) -> Vec<Source> {
    let entries = index.entries();
    let mut out = Vec::with_capacity(entries.len());
    let mut at = 0;
    while at < entries.len() {
        let path = &entries[at].path;
        let mut end = at + 1;
        while end < entries.len() && entries[end].path == *path {
            end += 1;
        }
        let group = &entries[at..end];
        let unmerged = group.iter().any(|entry| entry.stage != Stage::Merged);
        if options.merge && unmerged {
            let last = &group[group.len() - 1];
            let entry = Entry::new(
                path.clone(),
                Stage::Merged,
                last.mode,
                Oid::null(hash),
            );
            out.push(Source { entry, conflicted: true, used: false, new_skip_worktree: false });
        } else {
            for entry in group {
                out.push(Source {
                    entry: entry.clone(),
                    conflicted: false,
                    used: false,
                    new_skip_worktree: false,
                });
            }
        }
        at = end;
    }
    out
}

/// Upstream `fill_tree_descriptor` dies as `unable to read tree (<oid>)` when a directory
/// tree cannot be read; `TreeCursor::open` reports the same failure as a plain read error.
fn unreadable_tree(hash: crate::oid::HashKind, error: Error) -> Error {
    let Error::Failed { message, status: 1 } = &error else { return error };
    let oid = message
        .strip_prefix(b"Could not read ")
        .or_else(|| {
            message
                .strip_prefix(b"Object ")
                .and_then(|rest| rest.strip_suffix(b" not a tree"))
        })
        .and_then(|oid| Oid::from_hex(hash, oid));
    let Some(oid) = oid else { return error };
    Error::fatal(format!("unable to read tree ({oid})"))
}

struct UpdateState<'a> {
    checkout: Box<Checkout<'a>>,
    parallel: Option<Box<crate::parallel_checkout::ParallelCheckout<'a>>>,
    parallel_configs: crate::parallel_checkout::Configs,
    clones: Option<Box<crate::cow::Prepared>>,
    destination: Option<&'a std::path::Path>,
    failed: bool,
    verified: usize,
    clone_rejected: usize,
    verification_rejected: usize,
    filter_fallback: usize,
}

impl<'a> Unpacker<'a> {
    fn run(&mut self, index: &mut Index, trees: &[Oid]) -> Result<()> {
        if !self.skip_sparse_checkout {
            sparse::mark_source(&mut self.src);
            if let Some(patterns) = self.patterns.as_ref() {
                sparse::mark_source_clear(&mut self.src, patterns);
            }
        }
        if !trees.is_empty() {
            let prefix = self.options.prefix.clone().unwrap_or_default();
            let mut info = traverse::TraverseInfo::root(prefix.clone());
            if !prefix.is_empty() {
                while let Some(idx) = self.next_cache_entry() {
                    if traverse::ce_in_traverse_path(&self.src[idx].entry.path, &info) {
                        break;
                    }
                    self.unpack_index_entry(idx)?;
                }
            }
            let hash = self.odb.hash();
            let mut cursors = trees
                .iter()
                .map(|&oid| traverse::TreeCursor::open(self.odb, oid))
                .collect::<Result<Vec<_>>>()
                .map_err(|error| unreadable_tree(hash, error))?;
            self.traverse_trees(&mut cursors, &mut info)
                .map_err(|error| unreadable_tree(hash, error))?;
        }
        if self.options.merge {
            while let Some(idx) = self.next_cache_entry() {
                self.unpack_index_entry(idx)?;
            }
        }
        if self.options.trivial_merges_only && self.nontrivial_merge {
            self.notices().error("Merge requires file-level merging");
            return Err(Error::Status(128));
        }
        if !self.skip_sparse_checkout {
            self.sparse_loop2()?;
        }
        self.transfer(index)?;
        self.check_updates(index)?;
        if self.environment.flag("GIT_TEST_CHECK_CACHE_TREE", false)?
            && !crate::cache_tree::verify(index, self.repository, self.environment, self.odb)?
        {
            return Err(Error::Status(128));
        }
        if !self.options.skip_cache_tree_update {
            let writer = loose::Writer::open(self.odb, &self.repository.config, self.environment)?;
            let flags = WriteFlags { silent: true, repair: true, ..WriteFlags::default() };
            let _ = cache_tree::write_tree(index, self.odb, &writer, flags, None)?;
        }
        Ok(())
    }

    fn notices(&self) -> &Notices {
        self.odb.notices()
    }

    fn sparse_msg(&mut self, kind: Reject, path: &[u8]) {
        if self.options.quiet {
            return;
        }
        let shown = self.display_path(path);
        if self.porcelain.is_some() {
            self.rejects.push((kind, shown));
        } else {
            self.notices().error(reject_text(kind, &shown, &[]));
        }
    }

    fn display_warnings(&mut self) {
        let groups: [(Reject, &str); 2] = [
            (
                Reject::SparseNotUptodateFile,
                "The following paths are not up to date and were left despite sparse patterns:",
            ),
            (
                Reject::SparseOrphanedNotOverwritten,
                "The following paths were already present and thus not updated despite sparse patterns:",
            ),
        ];
        let mut shown = false;
        for (kind, title) in groups {
            let mut text = Vec::new();
            let mut any = false;
            for (rejected, path) in &self.rejects {
                if *rejected != kind {
                    continue;
                }
                if !any {
                    text.extend_from_slice(title.as_bytes());
                    text.push(b'\n');
                    any = true;
                }
                text.push(b'\t');
                text.extend_from_slice(path);
                text.push(b'\n');
            }
            if any {
                shown = true;
                self.notices().warning(text);
            }
        }
        self.rejects.retain(|(kind, _)| {
            !matches!(kind, Reject::SparseNotUptodateFile | Reject::SparseOrphanedNotOverwritten)
        });
        if shown {
            self.notices().push(Notice::Plain(
                b"After fixing the above paths, you may want to run `git sparse-checkout reapply`."
                    .to_vec(),
            ));
        }
    }

    fn sparse_loop2(&mut self) -> Result<()> {
        let Some(patterns) = self.patterns.clone() else { return Ok(()) };
        sparse::mark_result(&mut self.result, &patterns);
        let count = self.result.len();
        let mut warned = false;
        for idx in 0..count {
            // Upstream `verify_absent` skips entries marked CE_NEW_SKIP_WORKTREE.
            if self.result[idx].added && !self.result[idx].new_skip_worktree {
                let arg = Arg {
                    entry: self.result[idx].entry.clone(),
                    conflicted: false,
                    new_skip_worktree: self.result[idx].new_skip_worktree,
                };
                if self.verify_absent_sparse_check(&arg, Reject::SparseOrphanedNotOverwritten)? {
                    warned = true;
                }
            }
            let was = self.result[idx].entry.skip_worktree;
            let new_skip = self.result[idx].new_skip_worktree;
            self.result[idx].entry.skip_worktree = new_skip;
            if was != new_skip {
                if !was && new_skip {
                    let arg = Arg {
                        entry: self.result[idx].entry.clone(),
                        conflicted: false,
                        new_skip_worktree: new_skip,
                    };
                    let update = self.result[idx].update;
                    if !update && !self.verify_uptodate_sparse(&arg) {
                        self.result[idx].entry.skip_worktree = false;
                        warned = true;
                        continue;
                    }
                    self.result[idx].wt_remove = true;
                    self.result[idx].update = false;
                } else {
                    let arg = Arg {
                        entry: self.result[idx].entry.clone(),
                        conflicted: false,
                        new_skip_worktree: new_skip,
                    };
                    let warned_absent =
                        self.verify_absent_sparse_check(&arg, Reject::SparseOrphanedNotOverwritten)?;
                    if warned_absent {
                        warned = true;
                    }
                    self.result[idx].update = !warned_absent;
                }
            }
            if was && new_skip {
                self.result[idx].update = false;
                if self.result[idx].remove {
                    self.result[idx].wt_remove = false;
                }
            }
        }
        if warned && self.porcelain.is_some() {
            self.display_warnings();
        }
        Ok(())
    }

    fn verify_uptodate_sparse(&mut self, ce: &Arg) -> bool {
        if self.options.index_only {
            return true;
        }
        let marked = ce.entry.assume_valid || ce.entry.skip_worktree;
        if !marked && (self.options.reset.enabled() || ce.entry.uptodate) {
            return true;
        }
        match self.worktree.lstat(&ce.entry.path) {
            Ok(meta) => match self.matches_ignoring_marks(&ce.entry, &meta) {
                Ok(true) => true,
                Ok(false) if ce.entry.mode == Mode::GITLINK => true,
                Ok(false) => {
                    self.sparse_msg(Reject::SparseNotUptodateFile, &ce.entry.path);
                    false
                }
                Err(_) => {
                    self.sparse_msg(Reject::SparseNotUptodateFile, &ce.entry.path);
                    false
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => {
                self.sparse_msg(Reject::SparseNotUptodateFile, &ce.entry.path);
                false
            }
        }
    }

    fn verify_absent_sparse_check(&mut self, ce: &Arg, kind: Reject) -> Result<bool> {
        if self.options.index_only || !self.options.update {
            return Ok(false);
        }
        if self.options.reset == Reset::OverwriteUntracked {
            return Ok(false);
        }
        let leading = self.check_leading_path(&ce.entry.path);
        if leading == 0 {
            return Ok(false);
        }
        let path = if leading > 0 {
            ce.entry.path[..leading as usize].to_vec()
        } else {
            ce.entry.path.clone()
        };
        match self.worktree.lstat(&path) {
            Ok(meta) => {
                if meta.is_dir() {
                    return Ok(false);
                }
                if self.repository.config.flag("core.ignorecase")?.unwrap_or(false) {
                    let mut icase = false;
                    for source in &self.src {
                        if source.entry.path.eq_ignore_ascii_case(&path)
                            && self.matches_ignoring_marks(&source.entry, &meta)?
                        {
                            icase = true;
                            break;
                        }
                    }
                    if icase {
                        return Ok(false);
                    }
                }
                if self.is_ignored_path(&path)? {
                    return Ok(false);
                }
                self.sparse_msg(kind, &path);
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => {
                let reason = errno_text(&error);
                let mut text = b"cannot stat '".to_vec();
                text.extend_from_slice(&path);
                text.extend_from_slice(b"': ");
                text.extend_from_slice(reason.as_bytes());
                self.notices().error(text);
                Ok(true)
            }
        }
    }

    fn is_ignored_path(&mut self, path: &[u8]) -> Result<bool> {
        match &mut self.ignore {
            Some(ignore) => ignore.is_excluded(path),
            None => Ok(false),
        }
    }

    fn next_cache_entry(&self) -> Option<usize> {
        self.src.iter().position(|source| !source.used)
    }

    fn mark_ce_used(&mut self, idx: usize) {
        self.src[idx].used = true;
    }

    fn mark_ce_used_same_name(&mut self, idx: usize) {
        let path = self.src[idx].entry.path.clone();
        for source in &mut self.src {
            if source.entry.path == path {
                source.used = true;
            }
        }
    }

    fn unpack_index_entry(&mut self, idx: usize) -> Result<()> {
        let arg = Arg::from_source(&self.src[idx]);
        self.mark_ce_used(idx);
        if arg.entry.stage != Stage::Merged && self.options.skip_unmerged {
            self.result_add(Pending::plain(arg.entry.clone()))?;
            return Ok(());
        }
        let mut stages = Vec::with_capacity(self.options.head_idx as usize + 2);
        stages.push(StageArg::Entry(arg));
        let length = self.options.head_idx.max(1) as usize + 2;
        stages.resize_with(length.max(3), || StageArg::Missing);
        self.call_merge(&stages)?;
        if self.src[idx].entry.stage != Stage::Merged {
            self.mark_ce_used_same_name(idx);
        }
        Ok(())
    }

    fn entry_is_new_sparse_dir(&self, info: &traverse::TraverseInfo, p: &traverse::DirEntry) -> bool {
        if !p.mode.is_directory() {
            return false;
        }
        let mut dirpath = info.path.clone();
        dirpath.extend_from_slice(&p.name);
        dirpath.push(b'/');
        let in_cone = match &self.patterns {
            Some(patterns) => patterns.path_in_cone_mode_sparse_checkout(&dirpath),
            None => true,
        };
        if in_cone {
            return false;
        }
        if self.src.iter().any(|source| source.entry.path == dirpath) {
            return false;
        }
        !self.src.iter().any(|source| source.entry.path.starts_with(&dirpath))
    }

    fn unpack_single_entry(
        &mut self,
        n: usize,
        mask: u64,
        dirmask: u64,
        src: &mut [StageArg],
        names: &[Option<traverse::DirEntry>],
        info: &traverse::TraverseInfo,
    ) -> Result<bool> {
        let mut conflicts = info.df_conflicts | dirmask;
        let mut is_new_sparse_dir = false;
        if mask == dirmask && !matches!(src[0], StageArg::Entry(_)) {
            if !self.src_index.is_sparse() {
                return Ok(false);
            }
            let Some(p) = names.iter().find_map(Option::as_ref) else { return Ok(false) };
            is_new_sparse_dir = self.entry_is_new_sparse_dir(info, p);
            if !is_new_sparse_dir {
                return Ok(false);
            }
        }
        let src0_sparse_dir = matches!(
            &src[0],
            StageArg::Entry(arg) if arg.entry.mode.is_directory()
        );
        if mask == dirmask && (is_new_sparse_dir || src0_sparse_dir) {
            conflicts = 0;
        }
        let merge = self.options.merge;
        for i in 0..n {
            let bit = 1_u64 << i;
            if conflicts & bit != 0 {
                src[i + usize::from(merge)] = StageArg::Conflict;
                continue;
            }
            if mask & bit == 0 {
                continue;
            }
            let stage = if !merge {
                Stage::Merged
            } else if i + 1 < self.options.head_idx as usize {
                Stage::Base
            } else if i + 1 > self.options.head_idx as usize {
                Stage::Theirs
            } else {
                Stage::Ours
            };
            let Some(name) = names.get(i).and_then(Option::as_ref) else { continue };
            let mut path = info.path.clone();
            path.extend_from_slice(&name.name);
            let is_directory = bit & dirmask != 0;
            if is_directory {
                path.push(b'/');
            }
            let mut entry = Entry::new(path, stage, name.mode, name.oid);
            if is_directory {
                entry.skip_worktree = true;
            }
            src[i + usize::from(merge)] = StageArg::Entry(Arg {
                entry,
                conflicted: false,
                new_skip_worktree: false,
            });
        }
        if merge {
            let call: Vec<StageArg> = src.to_vec();
            self.call_merge(&call)?;
            return Ok(is_new_sparse_dir);
        }
        for slot in src.iter() {
            if let StageArg::Entry(arg) = slot {
                self.result_add(Pending::plain(arg.entry.clone()))?;
            }
        }
        Ok(is_new_sparse_dir)
    }

    /// Upstream `merged_sparse_dir`: merge the contents of a sparse directory across the
    /// stages, using the old sparse directory's tree as the index side.
    pub(super) fn merged_sparse_dir(&mut self, stages: &[StageArg]) -> Result<()> {
        let Some(StageArg::Entry(index_entry)) = stages.first() else {
            return Ok(());
        };
        let dir_path = index_entry.entry.path.clone();
        let mut cursors = Vec::with_capacity(stages.len());
        for stage in stages {
            let oid = match stage {
                StageArg::Entry(arg) if !arg.entry.oid.is_null() => Some(arg.entry.oid),
                _ => None,
            };
            match oid {
                Some(oid) => cursors.push(traverse::TreeCursor::open(self.odb, oid)?),
                None => cursors.push(traverse::TreeCursor::empty()),
            }
        }
        let mut info = traverse::TraverseInfo::root(dir_path);
        self.traverse_trees_with(&mut cursors, &mut info, true)
    }

    fn call_merge(&mut self, stages: &[StageArg]) -> Result<()> {
        match self.options.kind {
            Merge::OneWay => self.merge_oneway(stages),
            Merge::Bind => self.merge_bind(stages),
            Merge::TwoWay => self.merge_twoway(stages),
            Merge::ThreeWay => self.merge_threeway(stages),
            Merge::None => Ok(()),
        }
    }

    /// Upstream `do_add_entry` and `add_index_entry` into the result index.
    fn result_add(&mut self, mut pending: Pending) -> Result<()> {
        if !verify_index_path(&pending.entry.path, pending.entry.mode.bits().into(), self.settings) {
            let mut text = b"invalid path '".to_vec();
            text.extend_from_slice(&pending.entry.path);
            text.push(b'\'');
            self.notices().error(text);
            return Err(Error::Status(128));
        }
        if pending.remove {
            pending.wt_remove = true;
        }
        let stage = pending.entry.stage;
        let path = pending.entry.path.clone();
        let position = |result: &[Pending], path: &[u8], stage: Stage| {
            result.binary_search_by(|other| (other.entry.path.as_slice(), other.entry.stage).cmp(&(path, stage)))
        };
        if let Ok(at) = position(&self.result, &path, stage) {
            self.result[at] = pending;
            return Ok(());
        }
        if stage == Stage::Merged {
            self.result.retain(|other| other.entry.path != path);
        }
        if !pending.remove {
            self.remove_conflicting(&path, stage);
        }
        let at = position(&self.result, &path, stage).err().unwrap_or(self.result.len());
        self.result.insert(at, pending);
        Ok(())
    }

    /// Upstream `check_file_directory_conflict` with `ADD_CACHE_OK_TO_REPLACE`.
    fn remove_conflicting(&mut self, path: &[u8], stage: Stage) {
        let is_child = |other: &Pending| {
            other.entry.stage == stage
                && !other.remove
                && other.entry.path.len() > path.len()
                && other.entry.path.starts_with(path)
                && other.entry.path[path.len()] == b'/'
        };
        self.result.retain(|other| !is_child(other));
        for (at, _) in path.iter().enumerate().filter(|&(at, &byte)| at > 0 && byte == b'/') {
            let parent = &path[..at];
            let found = self.result.iter().position(|other| {
                other.entry.stage == stage && !other.remove && other.entry.path == parent
            });
            if let Some(idx) = found {
                self.result.remove(idx);
                continue;
            }
            let has_below = self.result.iter().any(|other| {
                other.entry.stage == stage
                    && !other.remove
                    && other.entry.path.starts_with(parent)
                    && other.entry.path.get(at) == Some(&b'/')
            });
            if has_below {
                break;
            }
        }
    }

    fn invalidate_ce_path(&self, _entry: &Entry) {}

    fn add_entry(&mut self, arg: &Arg, set: PendingFlags, clear_stage: bool) -> Result<()> {
        let mut pending = Pending::plain(arg.entry.clone());
        pending.new_skip_worktree = arg.new_skip_worktree;
        pending.update = set.update;
        pending.remove = set.remove;
        pending.wt_remove = set.remove;
        pending.added = set.added;
        if clear_stage {
            pending.entry.stage = Stage::Merged;
        }
        self.result_add(pending)
    }

    fn transfer(&mut self, index: &mut Index) -> Result<()> {
        index.set_sparsity(crate::index::sparse::Sparsity::Expanded);
        let mut paths: Vec<Vec<u8>> = Vec::new();
        for entry in index.entries() {
            if paths.last().map(Vec::as_slice) != Some(entry.path.as_slice()) {
                paths.push(entry.path.clone());
            }
        }
        for path in paths {
            index.remove(&path)?;
        }
        for pending in &self.result {
            if pending.remove {
                continue;
            }
            index.add(pending.entry.clone(), AddOptions { add: true, replace: true }, self.settings)?;
        }
        index.clear_resolve_undo();
        if index.entries().iter().any(|entry| entry.mode.is_directory()) {
            index.set_sparsity(crate::index::sparse::Sparsity::Collapsed);
        }
        Ok(())
    }

    fn check_updates(&mut self, index: &mut Index) -> Result<()> {
        if !self.options.update || self.options.dry_run {
            self.result.retain(|pending| !pending.remove);
            return Ok(());
        }
        let updates = self.prepare_updates()?;
        let state = self.prepare_update_state(&updates)?;
        self.write_updates(state, index, &updates)?;
        Ok(())
    }

    fn prepare_updates(&mut self) -> Result<Vec<Entry>> {
        let removed: Vec<Vec<u8>> = self
            .result
            .iter()
            .filter(|pending| pending.wt_remove)
            .map(|pending| pending.entry.path.clone())
            .collect();
        for path in &removed {
            let mode = self
                .result
                .iter()
                .find(|p| p.wt_remove && &p.entry.path == path)
                .map(|p| p.entry.mode)
                .unwrap_or(Mode::FILE);
            self.unlink_entry(path, mode)?;
        }
        self.remove_scheduled_dirs(&removed);
        self.result.retain(|pending| !pending.remove);
        let updates: Vec<Entry> =
            self.result.iter().filter(|pending| pending.update).map(|pending| pending.entry.clone()).collect();
        if self.odb.has_promisor_remote() {
            let mut to_fetch: Vec<Oid> = Vec::new();
            for entry in &updates {
                if entry.mode == Mode::GITLINK {
                    continue;
                }
                if !self.odb.exists(&entry.oid).map_err(Error::from)? {
                    to_fetch.push(entry.oid);
                }
            }
            if !to_fetch.is_empty() {
                self.odb.fetch_promised(&to_fetch)?;
            }
        }
        Ok(updates)
    }

    fn prepare_update_state(&self, updates: &[Entry]) -> Result<Box<UpdateState<'a>>> {
        let destination = self.repository.work_tree.as_deref();
        let clones = match (self.options.worktree_cow_commit, destination) {
            (Some(commit), Some(root)) => crate::cow::prepare(
                self.repository,
                self.environment,
                self.odb,
                updates,
                root,
                commit,
            )?
            .map(Box::new),
            (Some(_), None) => return Err(Error::fatal("this operation must be run in a work tree")),
            (None, _) => None,
        };
        let repository = self.repository;
        let environment = self.environment;
        let odb = self.odb;
        let mut checkout = Box::new(Checkout::new(repository, environment, odb)?);
        checkout.set_attribute_direction(AttributeDirection::Checkout);
        checkout.force = true;
        checkout.quiet = true;
        checkout.refresh_cache = true;
        checkout.clone = self.options.clone;
        checkout.metadata = self.metadata.clone();
        checkout.enable_delayed_checkout();
        let parallel_configs = crate::parallel_checkout::configs(environment, &repository.config)?;
        let parallel = if parallel_configs.workers > 1 {
            Some(Box::new(crate::parallel_checkout::ParallelCheckout::new(
                repository, environment, odb,
            )?))
        } else {
            None
        };
        Ok(Box::new(UpdateState {
            checkout,
            parallel,
            parallel_configs,
            clones,
            destination,
            failed: false,
            verified: 0,
            clone_rejected: 0,
            verification_rejected: 0,
            filter_fallback: 0,
        }))
    }

    fn write_updates(
        &mut self,
        mut state: Box<UpdateState<'a>>,
        index: &mut Index,
        updates: &[Entry],
    ) -> Result<()> {
        for (pos, entry) in updates.iter().enumerate() {
            if state.clones.is_none() && state.parallel.is_none() {
                if !state.checkout.checkout_entry(index, entry, None)? {
                    state.failed = true;
                }
            } else {
                self.write_update_rare(&mut state, pos, entry, index)?;
            }
        }
        self.finish_updates(state, index)
    }

    fn write_update_rare(
        &mut self,
        state: &mut UpdateState<'a>,
        pos: usize,
        entry: &Entry,
        index: &mut Index,
    ) -> Result<()> {
        let UpdateState { checkout, parallel, clones, destination, .. } = state;
        let outcome = match (clones.as_deref(), *destination) {
            (Some(prepared), Some(root)) => crate::cow::accept(
                prepared,
                pos,
                entry,
                self.repository,
                self.odb,
                index,
                self.settings,
                root,
            )?,
            _ => crate::cow::Outcome::NotCandidate,
        };
        match outcome {
            crate::cow::Outcome::Verified => state.verified += 1,
            crate::cow::Outcome::CloneRejected => state.clone_rejected += 1,
            crate::cow::Outcome::VerificationRejected => state.verification_rejected += 1,
            crate::cow::Outcome::FilterFallback => state.filter_fallback += 1,
            crate::cow::Outcome::NotCandidate => {}
        }
        if outcome != crate::cow::Outcome::Verified {
            let wrote = match parallel.as_mut() {
                Some(parallel) => match parallel.checkout_entry(&mut **checkout, index, entry)? {
                    crate::parallel_checkout::Outcome::Sequential(wrote) => wrote,
                    crate::parallel_checkout::Outcome::Enqueued => true,
                },
                None => checkout.checkout_entry(index, entry, None)?,
            };
            if !wrote {
                state.failed = true;
            }
        }
        Ok(())
    }

    fn finish_updates(
        &mut self,
        state: Box<UpdateState<'a>>,
        index: &mut Index,
    ) -> Result<()> {
        let UpdateState {
            mut checkout,
            parallel,
            parallel_configs,
            clones,
            destination: _,
            mut failed,
            verified,
            clone_rejected,
            verification_rejected,
            filter_fallback,
        } = *state;
        if let Some(parallel) = parallel {
            let run = (*parallel).run(&mut *checkout, index, &parallel_configs)?;
            if run.failed {
                failed = true;
            }
        }
        if clones.is_some() {
            if verified > 0 && index.version() == 0 {
                let explicit = self.environment.get("GIT_INDEX_VERSION").is_some()
                    || matches!(self.repository.config.integer("index.version")?, Some(version) if version >= 0);
                if !explicit {
                    index.set_version(4);
                }
            }
            if crate::trace2::enabled() {
                let id = crate::trace2::RepositoryId::of(self.repository);
                let count = |value: usize| i64::try_from(value).unwrap_or(i64::MAX);
                crate::trace2::data_integer("worktree-cow", Some(id), "verified", count(verified));
                crate::trace2::data_integer("worktree-cow", Some(id), "clone_rejected", count(clone_rejected));
                crate::trace2::data_integer(
                    "worktree-cow",
                    Some(id),
                    "verification_rejected",
                    count(verification_rejected),
                );
                crate::trace2::data_integer("worktree-cow", Some(id), "filter_fallback", count(filter_fallback));
            }
        }
        let finished = checkout.finish_delayed_checkout(index, self.options.verbose_update)?;
        if finished.errs {
            failed = true;
        }
        if self.options.clone {
            checkout.report_collided_checkout();
        }
        if failed {
            return Err(Error::Status(128));
        }
        Ok(())
    }

    fn unlink_entry(&mut self, path: &[u8], mode: Mode) -> Result<()> {
        if self.check_leading_path(path) >= 0 {
            return Ok(());
        }
        let Some(root) = self.repository.work_tree.as_deref() else { return Ok(()) };
        let full = root.join(OsStr::from_bytes(path));
        let result = if mode == Mode::GITLINK {
            fs::remove_dir(&full)
        } else {
            fs::remove_file(&full)
        };
        if let Err(error) = result {
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(());
            }
            let reason = errno_text(&error);
            let mut text = if mode == Mode::GITLINK {
                b"unable to rmdir '".to_vec()
            } else {
                b"unable to unlink '".to_vec()
            };
            text.extend_from_slice(path);
            text.extend_from_slice(b"': ");
            text.extend_from_slice(reason.as_bytes());
            self.notices().warning(text);
        }
        Ok(())
    }

    fn remove_scheduled_dirs(&self, removed: &[Vec<u8>]) {
        let Some(root) = self.repository.work_tree.as_deref() else { return };
        let mut dirs: Vec<Vec<u8>> = Vec::new();
        for path in removed {
            let mut at = path.len();
            while let Some(slash) = path[..at].iter().rposition(|&byte| byte == b'/') {
                if slash == 0 {
                    break;
                }
                let dir = path[..slash].to_vec();
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
                at = slash;
            }
        }
        dirs.sort_by_key(|dir| std::cmp::Reverse(dir.len()));
        let cwd = self.original_cwd.as_deref();
        for dir in dirs {
            let at_or_above_cwd = cwd.is_some_and(|cwd| {
                cwd == dir.as_slice()
                    || (cwd.len() > dir.len()
                        && cwd.starts_with(&dir)
                        && cwd[dir.len()] == b'/')
            });
            if at_or_above_cwd {
                continue;
            }
            let full = root.join(OsStr::from_bytes(&dir));
            let _ = fs::remove_dir(full);
        }
    }

    fn check_leading_path(&self, name: &[u8]) -> i64 {
        let mut at = 0;
        while let Some(slash) = name[at..].iter().position(|&byte| byte == b'/') {
            let end = at + slash;
            if end == 0 {
                at = 1;
                continue;
            }
            let component = &name[..end];
            match self.worktree.lstat(component) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return end as i64,
                Err(error) if is_missing(&error) => return 0,
                Err(_) => return end as i64,
            }
            at = end + 1;
        }
        -1
    }

    fn reject(&mut self, kind: Reject, path: &[u8]) -> Result<()> {
        if self.options.quiet {
            return Err(Error::Status(128));
        }
        let shown = self.display_path(path);
        if self.porcelain.is_some() {
            self.rejects.push((kind, shown));
            return Err(Error::Status(128));
        }
        let text = reject_text(kind, &shown, &[]);
        self.notices().error(text);
        Err(Error::Status(128))
    }

    fn display_rejects(&self) {
        if self.rejects.is_empty() {
            return;
        }
        let order = [
            Reject::WouldOverwrite,
            Reject::NotUptodateFile,
            Reject::NotUptodateDir,
            Reject::CwdInTheWay,
            Reject::WouldLoseUntrackedOverwritten,
            Reject::WouldLoseUntrackedRemoved,
        ];
        for kind in order {
            let paths: Vec<&[u8]> = self
                .rejects
                .iter()
                .filter(|(rejected, _)| *rejected == kind)
                .map(|(_, path)| path.as_slice())
                .collect();
            if paths.is_empty() {
                continue;
            }
            self.notices().error(self.porcelain_text(kind, &paths));
        }
        self.notices().push(Notice::Plain(b"Aborting".to_vec()));
    }

    fn porcelain_text(&self, kind: Reject, paths: &[&[u8]]) -> Vec<u8> {
        let cmd = self.porcelain.as_deref().unwrap_or(b"merge");
        let checkout = cmd == b"checkout";
        let mut list = Vec::new();
        for path in paths {
            list.push(b'\t');
            list.extend_from_slice(path);
            list.push(b'\n');
        }
        let advice = self
            .advice
            .as_ref()
            .is_some_and(|advice| advice.is_enabled(crate::advice::Topic::CommitBeforeMerge));
        let mut out = Vec::new();
        match kind {
            Reject::WouldOverwrite | Reject::NotUptodateFile => {
                out.extend_from_slice(b"Your local changes to the following files would be overwritten by ");
                out.extend_from_slice(cmd);
                out.extend_from_slice(b":\n");
                out.extend_from_slice(&list);
                if advice {
                    out.extend_from_slice(b"Please commit your changes or stash them before you ");
                    out.extend_from_slice(if checkout { b"switch branches".as_slice() } else { cmd });
                    out.push(b'.');
                }
            }
            Reject::NotUptodateDir => {
                out.extend_from_slice(
                    b"Updating the following directories would lose untracked files in them:\n",
                );
                out.extend_from_slice(&list);
            }
            Reject::CwdInTheWay => {
                out.extend_from_slice(b"Refusing to remove the current working directory:\n");
                out.extend_from_slice(&list);
            }
            Reject::WouldLoseUntrackedOverwritten => {
                out.extend_from_slice(b"The following untracked working tree files would be overwritten by ");
                out.extend_from_slice(cmd);
                out.extend_from_slice(b":\n");
                out.extend_from_slice(&list);
                if advice {
                    out.extend_from_slice(b"Please move or remove them before you ");
                    out.extend_from_slice(if checkout { b"switch branches".as_slice() } else { cmd });
                    out.push(b'.');
                }
            }
            Reject::WouldLoseUntrackedRemoved => {
                out.extend_from_slice(b"The following untracked working tree files would be removed by ");
                out.extend_from_slice(cmd);
                out.extend_from_slice(b":\n");
                out.extend_from_slice(&list);
                if advice {
                    out.extend_from_slice(b"Please move or remove them before you ");
                    out.extend_from_slice(if checkout { b"switch branches".as_slice() } else { cmd });
                    out.push(b'.');
                }
            }
            _ => out.extend_from_slice(&reject_text(kind, paths.first().copied().unwrap_or(b""), &[])),
        }
        out
    }

    fn display_path(&self, path: &[u8]) -> Vec<u8> {
        let mut shown = Vec::new();
        if let Some(prefix) = &self.options.super_prefix {
            shown.extend_from_slice(prefix);
        }
        shown.extend_from_slice(path);
        shown
    }

    fn matches_ignoring_marks(&self, entry: &Entry, meta: &fs::Metadata) -> Result<bool> {
        let mut probe = entry.clone();
        probe.skip_worktree = false;
        probe.assume_valid = false;
        self.worktree.matches(&self.src_index, &probe, meta, Trust::Files)
    }
}

#[derive(Clone, Copy, Default)]
struct PendingFlags {
    update: bool,
    remove: bool,
    added: bool,
}

fn reject_text(kind: Reject, path: &[u8], other: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let quote = |out: &mut Vec<u8>, value: &[u8]| {
        out.push(b'\'');
        out.extend_from_slice(value);
        out.push(b'\'');
    };
    let plain = |out: &mut Vec<u8>, text: &str| out.extend_from_slice(text.as_bytes());
    match kind {
        Reject::WouldOverwrite => {
            plain(&mut out, "Entry ");
            quote(&mut out, path);
            plain(&mut out, " would be overwritten by merge. Cannot merge.");
        }
        Reject::NotUptodateFile => {
            plain(&mut out, "Entry ");
            quote(&mut out, path);
            plain(&mut out, " not uptodate. Cannot merge.");
        }
        Reject::NotUptodateDir => {
            plain(&mut out, "Updating ");
            quote(&mut out, path);
            plain(&mut out, " would lose untracked files in it");
        }
        Reject::CwdInTheWay => {
            plain(&mut out, "Refusing to remove ");
            quote(&mut out, path);
            plain(&mut out, " since it is the current working directory.");
        }
        Reject::WouldLoseUntrackedOverwritten => {
            plain(&mut out, "Untracked working tree file ");
            quote(&mut out, path);
            plain(&mut out, " would be overwritten by merge.");
        }
        Reject::WouldLoseUntrackedRemoved => {
            plain(&mut out, "Untracked working tree file ");
            quote(&mut out, path);
            plain(&mut out, " would be removed by merge.");
        }
        Reject::BindOverlap => {
            plain(&mut out, "Entry ");
            quote(&mut out, path);
            plain(&mut out, " overlaps with ");
            quote(&mut out, other);
            plain(&mut out, ".  Cannot bind.");
        }
        Reject::SparseNotUptodateFile => {
            plain(&mut out, "Path ");
            quote(&mut out, path);
            plain(&mut out, " not uptodate; will not remove from working tree.");
        }
        Reject::SparseOrphanedNotOverwritten => {
            plain(&mut out, "Path ");
            quote(&mut out, path);
            plain(&mut out, " already present; will not overwrite with sparse update.");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_messages_match_upstream() {
        let text = reject_text(Reject::NotUptodateFile, b"a/b", &[]);
        assert_eq!(text, b"Entry 'a/b' not uptodate. Cannot merge.".to_vec());
    }

    #[test]
    fn unreadable_tree_matches_upstream_die_message() {
        let hash = crate::oid::HashKind::Sha1;
        let oid = Oid::null(hash);
        let read = Error::failed(format!("Could not read {oid}"));
        assert_eq!(unreadable_tree(hash, read), Error::fatal(format!("unable to read tree ({oid})")));
        let not_tree = Error::failed(format!("Object {oid} not a tree"));
        assert_eq!(
            unreadable_tree(hash, not_tree),
            Error::fatal(format!("unable to read tree ({oid})"))
        );
        let unrelated = Error::failed("Could not read the index");
        assert_eq!(unreadable_tree(hash, unrelated.clone()), unrelated);
        let other_status = Error::Failed { message: format!("Could not read {oid}").into_bytes(), status: 2 };
        assert_eq!(unreadable_tree(hash, other_status.clone()), other_status);
    }
}
