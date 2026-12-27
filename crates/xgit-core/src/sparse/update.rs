//! Applying sparse-checkout patterns to the index and the worktree.
//!
//! Ported from upstream Git `unpack-trees.c` (`update_sparsity`, `apply_sparse_checkout`,
//! `verify_uptodate_sparse`, `verify_absent_sparse`, `check_updates`) and
//! `builtin/sparse-checkout.c` (`update_working_directory`,
//! `clean_tracked_sparse_directories`).

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::dir::Dir;
use crate::entry::Checkout;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::ignore::IgnoreMatcher;
use crate::index::{Entry, Index, Stage, Worktree, WritePolicy, is_missing};
use crate::odb::{Notice, Notices, Odb};
use crate::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use crate::repository::Repository;
use crate::tree::Mode;
use crate::{Error, Result};

use super::pattern::PatternList;

/// The sparse-checkout settings as this invocation sees them.
#[derive(Clone, Copy, Debug, Default)]
pub struct SparseSettings {
    /// `core.sparseCheckout`.
    pub apply_sparse_checkout: bool,
    /// `core.sparseCheckoutCone`.
    pub core_sparse_checkout_cone: bool,
    /// `index.sparse`, or `GIT_TEST_SPARSE_INDEX` when set.
    pub sparse_index: bool,
}

impl SparseSettings {
    /// Reads the sparse-checkout settings from configuration and the environment.
    ///
    /// # Errors
    ///
    /// Fails on an invalid boolean value in configuration or `GIT_TEST_SPARSE_INDEX`.
    pub fn from_config(repository: &Repository, environment: &Environment) -> Result<Self> {
        let apply_sparse_checkout = repository.config.flag("core.sparsecheckout")?.unwrap_or(false);
        let core_sparse_checkout_cone = repository.config.flag("core.sparsecheckoutcone")?.unwrap_or(false);
        let sparse_index = match environment.get("GIT_TEST_SPARSE_INDEX") {
            Some(value) => crate::config::parse_bool(value.as_bytes()).ok_or_else(|| {
                let mut text = b"bad boolean environment value '".to_vec();
                text.extend_from_slice(value.as_bytes());
                text.extend_from_slice(b"' for 'GIT_TEST_SPARSE_INDEX'");
                Error::Fatal(text)
            })?,
            None => repository.config.flag("index.sparse")?.unwrap_or(false),
        };
        Ok(Self { apply_sparse_checkout, core_sparse_checkout_cone, sparse_index })
    }

}

pub(crate) fn ignore_case(repository: &Repository) -> Result<bool> {
    Ok(repository.config.flag("core.ignorecase")?.unwrap_or(false))
}

/// The patterns recorded in `info/sparse-checkout`, or `None` when the file cannot be read.
pub(crate) fn patterns_from_repository(
    repository: &Repository,
    settings: &SparseSettings,
    notices: &Notices,
) -> Result<Option<PatternList>> {
    PatternList::from_repository(
        &repository.git_dir,
        settings.core_sparse_checkout_cone,
        ignore_case(repository)?,
        notices,
    )
}

#[derive(Default)]
struct Warnings {
    not_uptodate: Vec<Vec<u8>>,
    unmerged: Vec<Vec<u8>>,
    orphaned: Vec<Vec<u8>>,
}

impl Warnings {
    fn is_empty(&self) -> bool {
        self.not_uptodate.is_empty() && self.unmerged.is_empty() && self.orphaned.is_empty()
    }

    fn display(&self, notices: &Notices) {
        if self.is_empty() {
            return;
        }
        let mut shown = false;
        let groups: [(&[u8], &Vec<Vec<u8>>); 3] = [
            (
                b"The following paths are not up to date and were left despite sparse patterns:",
                &self.not_uptodate,
            ),
            (
                b"The following paths are unmerged and were left despite sparse patterns:",
                &self.unmerged,
            ),
            (
                b"The following paths were already present and thus not updated despite sparse patterns:",
                &self.orphaned,
            ),
        ];
        for (title, paths) in groups {
            if paths.is_empty() {
                continue;
            }
            shown = true;
            let mut text = title.to_vec();
            text.push(b'\n');
            for path in paths {
                text.push(b'\t');
                text.extend_from_slice(path);
                text.push(b'\n');
            }
            notices.warning(text);
        }
        if shown {
            notices.push(Notice::Plain(
                b"After fixing the above paths, you may want to run `git sparse-checkout reapply`."
                    .to_vec(),
            ));
        }
    }
}

struct WorktreeOps<'a> {
    repository: &'a Repository,
    odb: &'a Odb,
    worktree: Worktree<'a>,
    ignore: Option<IgnoreMatcher<'a>>,
    ignore_case: bool,
}

impl<'a> WorktreeOps<'a> {
    fn check_leading_path(&self, name: &[u8]) -> i64 {
        let mut at = 0usize;
        while let Some(slash) = name[at..].iter().position(|&byte| byte == b'/') {
            let end = at + slash;
            if end == 0 {
                at = 1;
                continue;
            }
            match self.worktree.lstat(&name[..end]) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return end as i64,
                Err(error) if is_missing(&error) => return 0,
                Err(_) => return end as i64,
            }
            at = end + 1;
        }
        -1
    }

    fn matches_ignoring_marks(&self, index: &Index, entry: &Entry, meta: &fs::Metadata) -> Result<bool> {
        let mut probe = entry.clone();
        probe.skip_worktree = false;
        probe.assume_valid = false;
        self.worktree.matches(index, &probe, meta, crate::index::Trust::Files)
    }

    fn verify_uptodate_sparse(&mut self, index: &Index, entry: &Entry, warnings: &mut Warnings) -> bool {
        if entry.assume_valid || entry.skip_worktree {
            return true;
        }
        match self.worktree.lstat(&entry.path) {
            Ok(meta) => match self.matches_ignoring_marks(index, entry, &meta) {
                Ok(true) => true,
                Ok(false) if entry.mode == Mode::GITLINK => true,
                _ => {
                    warnings.not_uptodate.push(entry.path.clone());
                    false
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(_) => {
                warnings.not_uptodate.push(entry.path.clone());
                false
            }
        }
    }

    fn is_ignored(&mut self, path: &[u8]) -> Result<bool> {
        match &mut self.ignore {
            Some(ignore) => ignore.is_excluded(path),
            None => Ok(false),
        }
    }

    fn verify_absent_sparse(&mut self, index: &Index, entry: &Entry, warnings: &mut Warnings) -> Result<bool> {
        let leading = self.check_leading_path(&entry.path);
        if leading == 0 {
            return Ok(false);
        }
        let path = if leading > 0 { entry.path[..leading as usize].to_vec() } else { entry.path.clone() };
        match self.worktree.lstat(&path) {
            Ok(meta) => {
                if meta.is_dir() {
                    return Ok(false);
                }
                if self.ignore_case {
                    let mut icase = false;
                    for source in index.entries() {
                        if source.path.eq_ignore_ascii_case(&path)
                            && self.matches_ignoring_marks(index, source, &meta)?
                        {
                            icase = true;
                            break;
                        }
                    }
                    if icase {
                        return Ok(false);
                    }
                }
                if self.is_ignored(&path)? {
                    return Ok(false);
                }
                warnings.orphaned.push(path);
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => {
                let reason = errno_text(&error);
                let mut text = b"cannot stat '".to_vec();
                text.extend_from_slice(&path);
                text.extend_from_slice(b"': ");
                text.extend_from_slice(reason.as_bytes());
                self.odb.notices().error(text);
                Ok(true)
            }
        }
    }

    fn unlink_entry(&self, path: &[u8], mode: Mode) {
        if self.check_leading_path(path) >= 0 {
            return;
        }
        let Some(root) = self.repository.work_tree.as_deref() else { return };
        let full = root.join(OsStr::from_bytes(path));
        let result = if mode == Mode::GITLINK { fs::remove_dir(&full) } else { fs::remove_file(&full) };
        if let Err(error) = result
            && error.kind() != io::ErrorKind::NotFound
        {
            let reason = errno_text(&error);
            let mut text = b"unable to unlink '".to_vec();
            text.extend_from_slice(path);
            text.extend_from_slice(b"': ");
            text.extend_from_slice(reason.as_bytes());
            self.odb.notices().warning(text);
        }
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
        for dir in dirs {
            let full = root.join(OsStr::from_bytes(&dir));
            let _ = fs::remove_dir(full);
        }
    }
}

/// What one worktree update asks for.
#[derive(Clone, Copy)]
pub struct UpdateOptions<'a> {
    pub settings: SparseSettings,
    /// The patterns to apply; `None` loads them from `info/sparse-checkout`.
    pub patterns: Option<&'a PatternList>,
    /// Whether the index may be written as a sparse index.
    pub allow_sparse_index: bool,
}

impl std::fmt::Debug for UpdateOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateOptions")
            .field("settings", &self.settings)
            .field("patterns", &self.patterns.map(PatternList::use_cone_patterns))
            .field("allow_sparse_index", &self.allow_sparse_index)
            .finish()
    }
}

/// Whether the index and worktree followed the patterns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateOutcome {
    Updated,
    WorktreeFailed,
}

/// Upstream `update_sparsity` plus the write of `update_working_directory`.
///
/// # Errors
///
/// Fails on an unreadable sparse-checkout file, an invalid index, or an object or
/// configuration error while rewriting the index.
pub fn update_working_directory(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    index_path: &Path,
    prefix: &OsStr,
    options: &UpdateOptions<'_>,
) -> Result<UpdateOutcome> {
    let UpdateOptions { settings, patterns: explicit, allow_sparse_index } = *options;
    if index.version() == 0 && index.entries().is_empty() {
        return Ok(UpdateOutcome::Updated);
    }
    let notices = odb.notices();
    let loaded;
    let patterns: &PatternList = match explicit {
        Some(patterns) => patterns,
        None => {
            let cone = settings.core_sparse_checkout_cone;
            loaded = patterns_from_repository(repository, &settings, notices)?
                .unwrap_or_else(|| PatternList::new(cone));
            &loaded
        }
    };
    crate::index::expand_index(index, repository, environment, odb, Some(patterns))?;

    let entries = index.entries().to_vec();
    let worktree_state = Worktree::open(repository, environment, odb)?;
    let ignore = if repository.work_tree.is_some() {
        Some(IgnoreMatcher::new(environment, repository, None, Some(odb), notices)?)
    } else {
        None
    };
    let mut ops = WorktreeOps {
        repository,
        odb,
        worktree: worktree_state,
        ignore,
        ignore_case: ignore_case(repository)?,
    };
    let mut warnings = Warnings::default();
    let mut removals: Vec<(Vec<u8>, Mode)> = Vec::new();
    let mut updates: Vec<Vec<u8>> = Vec::new();
    let mut changes: Vec<(Vec<u8>, bool)> = Vec::new();
    let mut previous_unmerged: Option<Vec<u8>> = None;
    let mut any_flag_changed = false;
    for entry in &entries {
        if entry.stage != Stage::Merged {
            if previous_unmerged.as_deref() != Some(entry.path.as_slice()) {
                warnings.unmerged.push(entry.path.clone());
                previous_unmerged = Some(entry.path.clone());
            }
            continue;
        }
        previous_unmerged = None;
        let matched = patterns.path_in_sparse_checkout(&entry.path);
        let new_skip = !matched;
        let was = entry.skip_worktree;
        if was == new_skip {
            continue;
        }
        if !was && new_skip {
            if !ops.verify_uptodate_sparse(index, entry, &mut warnings) {
                continue;
            }
            changes.push((entry.path.clone(), true));
            removals.push((entry.path.clone(), entry.mode));
            any_flag_changed = true;
        } else {
            let orphaned = ops.verify_absent_sparse(index, entry, &mut warnings)?;
            changes.push((entry.path.clone(), false));
            any_flag_changed = true;
            if !orphaned {
                updates.push(entry.path.clone());
            }
        }
    }
    for (path, value) in &changes {
        if index.set_flag(path, crate::index::Flag::SkipWorktree, *value) {
            any_flag_changed = true;
        }
    }
    for (path, mode) in &removals {
        ops.unlink_entry(path, *mode);
    }
    let removed_paths: Vec<Vec<u8>> = removals.iter().map(|(path, _)| path.clone()).collect();
    ops.remove_scheduled_dirs(&removed_paths);
    let mut checkout_failed = false;
    let mut checkout = Checkout::new(repository, environment, odb)?;
    checkout.force = true;
    checkout.quiet = true;
    checkout.refresh_cache = true;
    for path in &updates {
        let Some(entry) = index.find(path, Stage::Merged)?.cloned() else { continue };
        if !checkout.checkout_entry(index, &entry, None)? {
            checkout_failed = true;
        }
    }
    warnings.display(notices);
    if checkout_failed {
        return Ok(UpdateOutcome::WorktreeFailed);
    }
    let sparse = allow_sparse_index
        && settings.apply_sparse_checkout
        && settings.core_sparse_checkout_cone
        && settings.sparse_index
        && patterns.use_cone_patterns()
        && !environment.flag("GIT_TEST_SPLIT_INDEX", false)?;
    let sparse_patterns = if sparse { Some(patterns) } else { None };
    write_index(
        index,
        repository,
        environment,
        odb,
        index_path,
        prefix,
        sparse_patterns,
        any_flag_changed,
        notices,
    )?;
    if allow_sparse_index {
        clean_tracked_sparse_directories(repository, environment, odb, index, settings, patterns)?;
    }
    Ok(UpdateOutcome::Updated)
}

/// Writes `patterns` to the sparse-checkout file while applying them to the index and worktree.
/// Upstream `write_patterns_and_update`.
pub fn write_patterns_and_update(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index_path: &Path,
    prefix: &OsStr,
    patterns: &PatternList,
    settings: SparseSettings,
) -> Result<u8> {
    let sparse_file = super::sparse_checkout_file(repository);
    if let Some(parent) = sparse_file.parent() {
        fs::create_dir_all(parent)
            .map_err(|_| Error::fatal("failed to create directory for sparse-checkout file"))?;
    }
    let mut lock = crate::lockfile::Lock::acquire(&sparse_file, crate::lockfile::LockOptions::default())?;
    let mut index = Index::read_with_sparsity(
        repository,
        environment,
        odb,
        index_path,
        crate::index::FullIndex::NotRequired,
    )?;
    let outcome = update_working_directory(
        repository,
        environment,
        odb,
        &mut index,
        index_path,
        prefix,
        &UpdateOptions { settings, patterns: Some(patterns), allow_sparse_index: true },
    )?;
    if outcome == UpdateOutcome::WorktreeFailed {
        drop(lock);
        let mut old = Index::read_with_sparsity(
            repository,
            environment,
            odb,
            index_path,
            crate::index::FullIndex::NotRequired,
        )?;
        update_working_directory(
            repository,
            environment,
            odb,
            &mut old,
            index_path,
            prefix,
            &UpdateOptions { settings, patterns: None, allow_sparse_index: true },
        )?;
        return Ok(1);
    }
    let mut text = Vec::new();
    if settings.core_sparse_checkout_cone {
        patterns.write_cone(&mut text);
    } else {
        patterns.write_plain(&mut text);
    }
    lock.write_all(&text)
        .map_err(|error| Error::fatal(format!("unable to write {}: {error}", sparse_file.display())))?;
    lock.commit()
        .map_err(|error| Error::fatal(format!("unable to write {}: {error}", sparse_file.display())))?;
    Ok(0)
}

fn write_index(
    index: &mut Index,
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index_path: &Path,
    prefix: &OsStr,
    sparse_patterns: Option<&PatternList>,
    worktree_updated: bool,
    notices: &Notices,
) -> Result<()> {
    let mut policy = WritePolicy::load(repository, environment, prefix, notices)?;
    policy.forbid_sparse_write();
    let lock = crate::lockfile::Lock::acquire(index_path, policy.lock_options())?;
    let worktree = Worktree::open(repository, environment, odb)?;
    if let Some(patterns) = sparse_patterns {
        crate::index::sparse::collapse_with_patterns(index, patterns, repository, environment, odb)?;
    }
    if worktree_updated {
        index.mark_skip_worktree_updated();
    }
    index.write(lock, &policy, &worktree, notices, || Error::Status(1))
}

/// Upstream `clean_tracked_sparse_directories`.
pub(crate) fn clean_tracked_sparse_directories(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    settings: SparseSettings,
    patterns: &PatternList,
) -> Result<()> {
    if repository.work_tree.is_none() {
        return Ok(());
    }
    if !settings.apply_sparse_checkout || !settings.core_sparse_checkout_cone {
        return Ok(());
    }
    if !patterns.use_cone_patterns() {
        return Ok(());
    }
    let notices = odb.notices();
    let candidates = sparse_directories(index, patterns);
    if candidates.is_empty() {
        return Ok(());
    }
    let Some(root) = repository.work_tree.as_deref() else { return Ok(()) };
    let mut existing = Vec::new();
    for dir in candidates {
        let full = root.join(OsStr::from_bytes(dir.strip_suffix(b"/").unwrap_or(&dir)));
        if fs::symlink_metadata(&full).is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink()) {
            existing.push(dir);
        }
    }
    for dir in existing {
        let trimmed = dir.strip_suffix(b"/").unwrap_or(&dir);
        let mut scan = Dir::new(environment, repository, index, Some(odb), notices)?;
        scan.setup_standard_excludes()?;
        let global = Global::from_environment(environment)?;
        let options = ParseOptions {
            flags: ParseFlags::default(),
            globals: global,
            prefix: None,
            work_tree: repository.work_tree.as_deref(),
            git_dir: Some(repository.git_dir.as_path()),
        };
        let pathspec = Pathspec::parse(&options, Magic::NONE, &[trimmed])?;
        scan.fill_directory(&pathspec)?;
        if !scan.entries().is_empty() {
            let mut text = b"directory '".to_vec();
            text.extend_from_slice(&dir);
            text.extend_from_slice(b"' contains untracked files, but is not in the sparse-checkout cone");
            notices.warning(text);
            continue;
        }
        let full = root.join(OsStr::from_bytes(trimmed));
        if remove_dir_recursively(&full).is_err() {
            let mut text = b"failed to remove directory '".to_vec();
            text.extend_from_slice(&dir);
            text.push(b'\'');
            notices.warning(text);
        }
    }
    Ok(())
}

fn remove_dir_recursively(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return fs::remove_file(path);
    }
    for child in fs::read_dir(path)? {
        let child = child?;
        let child_path = child.path();
        let meta = fs::symlink_metadata(&child_path)?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            remove_dir_recursively(&child_path)?;
        } else {
            fs::remove_file(&child_path)?;
        }
    }
    fs::remove_dir(path)
}

/// The topmost directories that the current index turns into sparse directory entries.
pub(crate) fn sparse_directories(index: &Index, patterns: &PatternList) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if !patterns.use_cone_patterns() {
        return out;
    }
    let entries = index.entries();
    collect_sparse_dirs(entries, 0, entries.len(), b"", patterns, &mut out);
    out
}

fn collect_sparse_dirs(
    entries: &[Entry],
    start: usize,
    end: usize,
    prefix: &[u8],
    patterns: &PatternList,
    out: &mut Vec<Vec<u8>>,
) {
    if start >= end {
        return;
    }
    if !prefix.is_empty() && !patterns.path_in_sparse_checkout(prefix) {
        let all = entries[start..end].iter().all(|entry| {
            entry.stage == Stage::Merged && entry.mode != Mode::GITLINK && entry.skip_worktree
        });
        if all {
            out.push(prefix.to_vec());
            return;
        }
    }
    let mut at = start;
    while at < end {
        let entry = &entries[at];
        if !entry.path.starts_with(prefix) {
            break;
        }
        let rest = &entry.path[prefix.len()..];
        let Some(slash) = rest.iter().position(|&byte| byte == b'/') else {
            at += 1;
            continue;
        };
        let mut dir = prefix.to_vec();
        dir.extend_from_slice(&rest[..slash + 1]);
        let mut group_end = at + 1;
        while group_end < end && entries[group_end].path.starts_with(&dir) {
            group_end += 1;
        }
        collect_sparse_dirs(entries, at, group_end, &dir, patterns, out);
        at = group_end;
    }
}

/// How the clean subcommand reports and removes directories.
#[derive(Clone, Copy, Debug, Default)]
pub struct CleanOptions {
    pub dry_run: bool,
    pub verbose: bool,
}

/// The directory names in `info/sparse-checkout` that the clean subcommand removes,
/// rendering what was or would be removed. `None` when the index cannot become sparse.
///
/// # Errors
///
/// Fails when the worktree cannot be walked or a directory cannot be listed.
pub fn clean_directories(
    repository: &Repository,
    odb: &Odb,
    index: &mut Index,
    settings: SparseSettings,
    options: CleanOptions,
) -> Result<Option<Vec<u8>>> {
    let notices = odb.notices();
    let Some(patterns) = patterns_from_repository(repository, &settings, notices)? else {
        return Ok(None);
    };
    if !patterns.use_cone_patterns() {
        return Ok(None);
    }
    if index.entries().iter().any(|entry| entry.stage != Stage::Merged) {
        return Ok(None);
    }
    let candidates = sparse_directories(index, &patterns);
    let Some(root) = repository.work_tree.as_deref() else { return Ok(None) };
    let action = if options.dry_run { "Would remove " } else { "Removing " };
    let mut out = Vec::new();
    for dir in candidates {
        let trimmed = dir.strip_suffix(b"/").unwrap_or(&dir);
        let full = root.join(OsStr::from_bytes(trimmed));
        let Ok(meta) = fs::symlink_metadata(&full) else { continue };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        if options.verbose {
            let mut files = Vec::new();
            list_every_file(&full, trimmed, &mut files)
                .map_err(|error| Error::io("cannot read directory", &full, &error))?;
            files.sort();
            for file in files {
                out.extend_from_slice(action.as_bytes());
                out.extend_from_slice(&file);
                out.push(b'\n');
            }
        } else {
            out.extend_from_slice(action.as_bytes());
            out.extend_from_slice(&dir);
            out.push(b'\n');
        }
        if !options.dry_run
            && let Err(error) = remove_dir_recursively(&full)
        {
            let reason = errno_text(&error);
            let mut text = b"failed to remove '".to_vec();
            text.extend_from_slice(&dir);
            text.extend_from_slice(b"': ");
            text.extend_from_slice(reason.as_bytes());
            notices.warning(text);
        }
    }
    Ok(Some(out))
}

fn list_every_file(directory: &Path, prefix: &[u8], out: &mut Vec<Vec<u8>>) -> io::Result<()> {
    for child in fs::read_dir(directory)? {
        let child = child?;
        let name = child.file_name();
        let mut path = prefix.to_vec();
        if !path.is_empty() && !path.ends_with(b"/") {
            path.push(b'/');
        }
        path.extend_from_slice(name.as_bytes());
        let meta = fs::symlink_metadata(child.path())?;
        if meta.is_dir() && !meta.file_type().is_symlink() {
            list_every_file(&child.path(), &path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}
