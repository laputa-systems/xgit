//! `git rm`: removing paths from the index and the worktree.
//!
//! Ported from upstream `builtin/rm.c`, with path removal from `dir.c` and submodule handling
//! in [`submodule`].

mod submodule;
#[cfg(test)]
mod tests;

use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::add::write_out;
use crate::advice::{Advice, Topic};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::index::{
    FullIndex, Index, RefreshOptions, Stage, Worktree, WritePolicy, ensure_full_index, is_missing,
};
use crate::lockfile::Lock;
use crate::loose;
use crate::odb::{Notice, Notices, Odb};
use crate::oid::Oid;
use crate::pathspec::{Match, Pathspec};
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::sparse::{PatternList, SparseSettings};
use crate::tree::Mode;
use crate::{Error, Result};

/// What the command line asks `git rm` to do.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub force: bool,
    pub dry_run: bool,
    pub recursive: bool,
    pub cached: bool,
    pub ignore_unmatch: bool,
    pub quiet: bool,
    pub sparse: bool,
}

pub(crate) struct Listed {
    pub name: Vec<u8>,
    pub is_submodule: bool,
}

struct SparsePaths {
    patterns: Option<PatternList>,
}

impl SparsePaths {
    fn load(repository: &Repository, environment: &Environment, notices: &Notices) -> Result<Self> {
        let settings = SparseSettings::from_config(repository, environment)?;
        if !settings.apply_sparse_checkout {
            return Ok(Self { patterns: None });
        }
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        let path = repository.git_dir.join("info/sparse-checkout");
        let patterns =
            PatternList::from_file(&path, settings.core_sparse_checkout_cone, ignore_case, notices)?;
        Ok(Self { patterns })
    }

    fn contains(&self, path: &[u8]) -> bool {
        match &self.patterns {
            None => true,
            Some(patterns) => patterns.path_in_sparse_checkout(path),
        }
    }
}

fn is_dir_mode(mode: Mode) -> bool {
    mode == Mode::DIRECTORY || mode == Mode::GITLINK
}

fn sparse_advice(advice: &Advice, notices: &Notices, paths: &[Vec<u8>]) {
    if paths.is_empty() {
        return;
    }
    notices.push(Notice::Plain(
        b"The following paths and/or pathspecs matched paths that exist\n\
          outside of your sparse-checkout definition, so will not be\n\
          updated in the index:"
            .to_vec(),
    ));
    for path in paths {
        notices.push(Notice::Plain(path.clone()));
    }
    advice.give(
        Topic::UpdateSparsePath,
        b"If you intend to update such entries, try one of the following:\n\
          * Use the --sparse option.\n\
          * Disable or modify the sparsity rules.",
        notices,
    );
}

fn matches_skip_worktree(
    pathspec: &Pathspec,
    item: usize,
    seen: &mut Option<Vec<Match>>,
    index: &Index,
    sparse: &SparsePaths,
) -> bool {
    let seen = seen.get_or_insert_with(|| {
        let mut seen = vec![Match::NONE; pathspec.items.len()];
        for entry in index.entries() {
            if entry.skip_worktree || !sparse.contains(&entry.path) {
                pathspec.match_pathspec(&entry.path, 0, Some(&mut seen), is_dir_mode(entry.mode));
            }
        }
        seen
    });
    seen.get(item).is_some_and(|matched| matched.is_matched())
}

fn create_ce_mode(mode: Mode) -> Mode {
    match mode {
        Mode::DIRECTORY => Mode::GITLINK,
        other => other,
    }
}

fn head_tree_entry(odb: &Odb, head: &Oid, path: &[u8]) -> Result<Option<(Mode, Oid)>> {
    let Some(tree) = crate::reset::tree_of(odb, head)? else { return Ok(None) };
    match crate::tree::find(odb, &tree, path)? {
        Some(located) => Ok(Some((located.mode.unwrap_or(Mode::DIRECTORY), located.oid))),
        None => Ok(None),
    }
}

fn print_error_files(
    notices: &Notices,
    advice: &Advice,
    files: &[Vec<u8>],
    singular: &str,
    plural: &str,
    hint: &str,
) -> bool {
    if files.is_empty() {
        return false;
    }
    let mut text = if files.len() == 1 { singular.as_bytes().to_vec() } else { plural.as_bytes().to_vec() };
    for path in files {
        text.extend_from_slice(b"\n    ");
        text.extend_from_slice(path);
    }
    if advice.is_enabled(Topic::RmHints) {
        text.extend_from_slice(hint.as_bytes());
    }
    notices.error(text);
    true
}

#[allow(clippy::too_many_arguments)]
fn check_local_mod(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    worktree: &Worktree<'_>,
    list: &[Listed],
    head: Option<&Oid>,
    index_only: bool,
    advice: &Advice,
    notices: &Notices,
) -> Result<bool> {
    let mut files_staged = Vec::new();
    let mut files_cached = Vec::new();
    let mut files_local = Vec::new();
    let no_head = head.is_none();
    for item in list {
        let entry = match index.find(&item.name, Stage::Merged)? {
            Some(entry) => entry,
            None => {
                let Some(ours) = index.find(&item.name, Stage::Ours)? else { continue };
                if ours.mode != Mode::GITLINK {
                    continue;
                }
                let Some(root) = repository.work_tree.as_deref() else { continue };
                if submodule::is_empty_dir(&root.join(Path::new(OsStr::from_bytes(&item.name)))) {
                    continue;
                }
                ours
            }
        };
        let meta = match worktree.lstat(&entry.path) {
            Ok(meta) => meta,
            Err(error) if is_missing(&error) => continue,
            Err(error) => {
                notices.warning(message([
                    &"failed to stat '" as _,
                    &entry.path.as_slice() as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ]));
                continue;
            }
        };
        if meta.is_dir() && entry.mode != Mode::GITLINK {
            continue;
        }
        let local_changes = worktree.ie_modified(index, entry, &meta)?
            || (entry.mode == Mode::GITLINK && {
                let Some(root) = repository.work_tree.as_deref() else { continue };
                submodule::bad_to_remove_submodule(environment, root, &entry.path)?
            });
        let staged_changes = match head {
            None => no_head,
            Some(head) => match head_tree_entry(odb, head, &entry.path)? {
                None => true,
                Some((mode, oid)) => entry.mode != create_ce_mode(mode) || entry.oid != oid,
            },
        };
        if local_changes && staged_changes {
            if !index_only || !entry.intent_to_add {
                files_staged.push(item.name.clone());
            }
        } else if !index_only {
            if staged_changes {
                files_cached.push(item.name.clone());
            }
            if local_changes {
                files_local.push(item.name.clone());
            }
        }
    }
    let mut errs = false;
    errs |= print_error_files(
        notices,
        advice,
        &files_staged,
        "the following file has staged content different from both the\nfile and the HEAD:",
        "the following files have staged content different from both the\nfile and the HEAD:",
        "\n(use -f to force removal)",
    );
    errs |= print_error_files(
        notices,
        advice,
        &files_cached,
        "the following file has changes staged in the index:",
        "the following files have changes staged in the index:",
        "\n(use --cached to keep the file, or -f to force removal)",
    );
    errs |= print_error_files(
        notices,
        advice,
        &files_local,
        "the following file has local modifications:",
        "the following files have local modifications:",
        "\n(use --cached to keep the file, or -f to force removal)",
    );
    Ok(errs)
}

fn remove_path(root: &Path, path: &[u8], original_cwd: Option<&[u8]>) -> std::io::Result<()> {
    let full = root.join(OsStr::from_bytes(path));
    match fs::remove_file(&full) {
        Ok(()) => {}
        Err(error) if is_missing(&error) => {}
        Err(error) => return Err(error),
    }
    if let Some(mut slash) = path.iter().rposition(|&byte| byte == b'/') {
        loop {
            if original_cwd == Some(&path[..slash]) {
                break;
            }
            let directory = root.join(OsStr::from_bytes(&path[..slash]));
            if fs::remove_dir(&directory).is_err() {
                break;
            }
            match path[..slash].iter().rposition(|&byte| byte == b'/') {
                Some(next) => slash = next,
                None => break,
            }
        }
    }
    Ok(())
}

fn cwd_kept_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::DirectoryNotEmpty,
        "refusing to remove the current working directory",
    )
}

fn remove_dir_recursively(
    path: &Path,
    relative: &[u8],
    original_cwd: Option<&[u8]>,
    purge_cwd: bool,
) -> std::io::Result<()> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return match fs::remove_dir(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            };
        }
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let entry_path = entry.path();
        let mut child = relative.to_vec();
        child.push(b'/');
        child.extend_from_slice(entry.file_name().as_bytes());
        match fs::symlink_metadata(&entry_path) {
            Ok(meta) if meta.is_dir() => {
                remove_dir_recursively(&entry_path, &child, original_cwd, purge_cwd)?
            }
            Ok(_) => match fs::remove_file(&entry_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if !purge_cwd && original_cwd == Some(relative) {
        return Err(cwd_kept_error());
    }
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Removes the paths the pathspec matches, from the index and unless `--cached` from the
/// worktree. Upstream `cmd_rm`.
#[allow(clippy::too_many_arguments)]
pub fn run(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    index_path: &Path,
    prefix: &OsStr,
    pathspec: &Pathspec,
    options: &Options,
    out: &mut dyn Write,
) -> Result<u8> {
    let notices = odb.notices();
    let advice = Advice::load(environment, &repository.config)?;
    let sparse = SparsePaths::load(repository, environment, notices)?;
    let policy = WritePolicy::load(repository, environment, prefix, notices)?;
    let lock = Lock::acquire(index_path, policy.lock_options())?;
    let mut index = Index::read_with_sparsity(
        repository,
        environment,
        odb,
        index_path,
        FullIndex::NotRequired,
    )?;
    policy.prepare(&mut index)?;
    let worktree = Worktree::open(repository, environment, odb)?;
    index.refresh(
        &worktree,
        RefreshOptions { unmerged: true, ..RefreshOptions::default() },
    )?;
    if pathspec.needs_expanded_index(&index, sparse.patterns.as_ref()) {
        ensure_full_index(&mut index, repository, environment, odb)?;
    }

    let mut seen = vec![Match::NONE; pathspec.items.len()];
    let mut list: Vec<Listed> = Vec::new();
    for entry in index.entries() {
        if !options.sparse && (entry.skip_worktree || !sparse.contains(&entry.path)) {
            continue;
        }
        if !pathspec
            .match_pathspec(&entry.path, 0, Some(&mut seen), is_dir_mode(entry.mode))
            .is_matched()
        {
            continue;
        }
        let is_submodule = entry.mode == Mode::GITLINK;
        if is_submodule && !submodule::is_staging_gitmodules_ok(&index, &worktree)? {
            return Err(Error::fatal(
                "please stage your changes to .gitmodules or stash them to proceed",
            ));
        }
        list.push(Listed { name: entry.path.clone(), is_submodule });
    }

    let mut ret = 0u8;
    let mut seen_any = false;
    let mut only_match_skip_worktree = Vec::new();
    let mut skip_seen: Option<Vec<Match>> = None;
    for (item_index, item) in pathspec.items.iter().enumerate() {
        let original = &item.original;
        if seen[item_index].is_matched() {
            seen_any = true;
        } else if options.ignore_unmatch {
            continue;
        } else if !options.sparse
            && matches_skip_worktree(pathspec, item_index, &mut skip_seen, &index, &sparse)
        {
            only_match_skip_worktree.push(original.clone());
        } else {
            return Err(Error::fatal(message([
                &"pathspec '" as _,
                &original.as_slice() as _,
                &"' did not match any files" as _,
            ])));
        }
        if !options.recursive && seen[item_index] == Match::RECURSIVELY {
            let shown: &[u8] = if original.is_empty() { b"." } else { original.as_slice() };
            return Err(Error::fatal(message([
                &"not removing '" as _,
                &shown as _,
                &"' recursively without -r" as _,
            ])));
        }
    }
    if !only_match_skip_worktree.is_empty() {
        sparse_advice(&advice, notices, &only_match_skip_worktree);
        ret = 1;
    }
    if !seen_any {
        return Ok(ret);
    }

    let original_cwd = repository.original_cwd(environment);
    let root = repository.work_tree.as_deref();
    if !options.cached {
        let Some(root) = root else { return Err(Error::fatal("this operation must be run in a work tree")) };
        submodule::absorb_gitdir_if_needed(repository, environment, root, odb, &index, &list, notices)?;
    }

    if !options.force {
        let head = match refs.resolve(b"HEAD")? {
            Resolution::Found { oid, .. } => Some(oid),
            _ => None,
        };
        if check_local_mod(
            repository,
            environment,
            odb,
            &index,
            &worktree,
            &list,
            head.as_ref(),
            options.cached,
            &advice,
            notices,
        )? {
            return Ok(1);
        }
    }

    for item in &list {
        if !options.quiet {
            write_out(out, b"rm '")?;
            write_out(out, &item.name)?;
            write_out(out, b"'\n")?;
        }
        if let Err(error) = index.remove(&item.name) {
            return match error {
                Error::Unsupported(_) => Err(error),
                _ => Err(Error::fatal(message([
                    &"git rm: unable to remove " as _,
                    &item.name.as_slice() as _,
                ]))),
            };
        }
    }
    if options.dry_run {
        return Ok(0);
    }

    if !options.cached {
        let Some(root) = root else { return Err(Error::fatal("this operation must be run in a work tree")) };
        let mut removed = false;
        let mut gitmodules_modified = false;
        for item in &list {
            if item.is_submodule {
                let full = root.join(OsStr::from_bytes(&item.name));
                remove_dir_recursively(
                    &full,
                    &item.name,
                    original_cwd.as_deref(),
                    options.force,
                )
                .map_err(|_| {
                    Error::fatal(message([
                        &"could not remove '" as _,
                        &item.name.as_slice() as _,
                        &"'" as _,
                    ]))
                })?;
                removed = true;
                if submodule::remove_path_from_gitmodules(
                    repository,
                    environment,
                    odb,
                    root,
                    &index,
                    &item.name,
                    notices,
                )? {
                    gitmodules_modified = true;
                }
                continue;
            }
            match remove_path(root, &item.name, original_cwd.as_deref()) {
                Ok(()) => removed = true,
                Err(error) => {
                    if !removed {
                        return Err(Error::fatal(message([
                            &"git rm: '" as _,
                            &item.name.as_slice() as _,
                            &"': " as _,
                            &errno_text(&error) as _,
                        ])));
                    }
                }
            }
        }
        if gitmodules_modified {
            let writer = loose::Writer::open(odb, &repository.config, environment)?;
            submodule::stage_updated_gitmodules(
                repository,
                environment,
                odb,
                &mut index,
                &worktree,
                &writer,
                notices,
            )?;
        }
    }

    index.write(lock, &policy, &worktree, notices, || {
        Error::fatal("Unable to write new index file")
    })?;
    Ok(ret)
}
