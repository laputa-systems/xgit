//! `git mv`: move or rename files, directories and submodules in the index and worktree.
//!
//! Ported from upstream Git `builtin/mv.c`.

mod check;
mod plan;
mod submodule;

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::advice::Advice;
use crate::entry::Checkout;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::index::{AddOptions, Entry, Flag, Index, Stage, Stat, Trust, Worktree};
use crate::loose;
use crate::odb::Odb;
use crate::repository::Repository;
use crate::{Error, Result};

use plan::{
    Mode, MoveItem, SparsePaths, SubmoduleGitfile, add_slash, empty_dir_has_sparse_contents,
    lstat_path, needs_worktree_rename, write_parts,
};

/// The settings of one `git mv` invocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub verbose: bool,
    pub show_only: bool,
    pub force: bool,
    pub ignore_errors: bool,
    pub ignore_sparse: bool,
}

struct State<'r, 'w, 'o> {
    repository: &'r Repository,
    environment: &'r Environment,
    odb: &'r Odb,
    worktree: &'w Worktree<'r>,
    index: &'r mut Index,
    root: &'r Path,
    options: Options,
    ignore_case: bool,
    sparse: SparsePaths,
    out: &'o mut dyn io::Write,
    items: Vec<MoveItem>,
    dst_mode: Mode,
    src_dir: Vec<Vec<u8>>,
    moved_dirs: Vec<Vec<u8>>,
    src_for_dst: Vec<Vec<u8>>,
    only_match_skip_worktree: Vec<Vec<u8>>,
    dirty_paths: Vec<Vec<u8>>,
    gitmodules_modified: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn run<'r, 'w, 'o>(
    repository: &'r Repository,
    environment: &'r Environment,
    odb: &'r Odb,
    index: &'r mut Index,
    worktree: &'w Worktree<'r>,
    prefix: &[u8],
    arguments: &[OsString],
    options: &Options,
    out: &'o mut dyn io::Write,
) -> Result<u8> {
    let root = check::root_of(repository)?;
    if arguments.len() < 2 {
        return Err(Error::fatal("BUG: git mv expects a source and a destination"));
    }
    let source_count = arguments.len() - 1;
    let raw_sources: Vec<&[u8]> = arguments[..source_count].iter().map(|word| word.as_bytes()).collect();
    let raw_dest = arguments[source_count].as_bytes();
    let is_directory_arg = |arg: &[u8]| -> bool {
        if arg.is_empty() {
            return false;
        }
        let path = plan::join(root, arg);
        fs::metadata(path).is_ok_and(|meta| meta.is_dir())
    };
    let keep_trailing_slash =
        !(source_count == 1 && is_directory_arg(raw_sources[0]) && !is_directory_arg(raw_dest));
    let sources = plan::internal_prefix_pathspec(repository, prefix, &raw_sources, false, false)?;
    let dest_paths =
        plan::internal_prefix_pathspec(repository, prefix, &[raw_dest], false, keep_trailing_slash)?;
    let dest = dest_paths[0].clone();
    let dst_w_slash = add_slash(&dest);
    let sparse = SparsePaths::load(repository, environment, odb.notices())?;
    let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
    let mut dst_mode = Mode::default();
    let destinations: Vec<Vec<u8>>;
    if dest.is_empty() {
        destinations = plan::internal_prefix_pathspec(repository, b"", &raw_sources, true, false)?;
    } else if lstat_path(root, &dest).is_ok_and(|meta| meta.is_dir()) {
        destinations = plan::internal_prefix_pathspec(repository, &dst_w_slash, &raw_sources, true, false)?;
    } else if !sparse.in_sparse(&dst_w_slash)
        && empty_dir_has_sparse_contents(index, &dst_w_slash)?
    {
        destinations = plan::internal_prefix_pathspec(repository, &dst_w_slash, &raw_sources, true, false)?;
        dst_mode.insert(Mode::SKIP_WORKTREE_DIR);
    } else if source_count != 1 {
        return Err(Error::fatal(message([
            &"destination '" as _,
            &dest as _,
            &"' is not a directory" as _,
        ])));
    } else {
        destinations = vec![dest.clone()];
        if !sparse.in_cone_mode_sparse(&dest) {
            dst_mode.insert(Mode::SPARSE);
        }
    }
    let items = sources
        .into_iter()
        .zip(destinations)
        .map(|(src, dst)| MoveItem { src, dst, mode: Mode::default(), submodule_gitfile: None })
        .collect();
    let mut state = State {
        repository,
        environment,
        odb,
        worktree,
        index,
        root,
        options: *options,
        ignore_case,
        sparse,
        out,
        items,
        dst_mode,
        src_dir: Vec::new(),
        moved_dirs: Vec::new(),
        src_for_dst: Vec::new(),
        only_match_skip_worktree: Vec::new(),
        dirty_paths: Vec::new(),
        gitmodules_modified: false,
    };
    state.check_all()?;
    state.check_overlaps()?;
    if state.sparse_refusal()? {
        return Ok(1);
    }
    state.rename_all()?;
    state.finish()?;
    Ok(0)
}

fn refresh_renamed_entry(worktree: &Worktree<'_>, index: &Index, mut entry: Entry) -> Result<Entry> {
    if entry.stage != Stage::Merged
        || entry.skip_worktree
        || entry.assume_valid
        || entry.fsmonitor_valid
    {
        return Ok(entry);
    }
    let path = entry.path.clone();
    if worktree.is_beyond_symlink(&path) {
        return Ok(entry);
    }
    let Ok(meta) = worktree.lstat(&path) else { return Ok(entry) };
    if worktree.matches(index, &entry, &meta, Trust::Marks)? {
        return Ok(entry);
    }
    if worktree.ie_modified(index, &entry, &meta)? {
        return Ok(entry);
    }
    entry.stat = Stat::from_metadata(&meta);
    entry.uptodate = meta.is_file();
    Ok(entry)
}

fn rename_index_path(
    index: &mut Index,
    worktree: &Worktree<'_>,
    old_path: &[u8],
    new_path: &[u8],
) -> Result<()> {
    let entries: Vec<Entry> = index.stages(old_path)?.to_vec();
    if entries.is_empty() {
        return Err(Error::fatal(message([
            &"could not find source in index: '" as _,
            &old_path as _,
            &"'" as _,
        ])));
    }
    index.remove(old_path)?;
    for old in entries {
        let mut entry = plan::renamed_entry(&old, new_path);
        if entry.stage == Stage::Merged {
            entry = refresh_renamed_entry(worktree, index, entry)?;
        }
        index.add(
            entry,
            AddOptions { add: true, replace: true },
            worktree.settings(),
        )?;
    }
    Ok(())
}

impl State<'_, '_, '_> {
    pub(super) fn rename_all(&mut self) -> Result<()> {
        for i in 0..self.items.len() {
            let item = self.items[i].clone();
            if self.options.show_only || self.options.verbose {
                write_parts(
                    &mut *self.out,
                    &[b"Renaming ", &item.src, b" to ", &item.dst, b"\n"],
                )?;
            }
            if self.options.show_only {
                continue;
            }
            if needs_worktree_rename(item.mode, self.dst_mode) {
                let src_path = plan::join(self.root, &item.src);
                let dst_path = plan::join(self.root, &item.dst);
                if let Err(error) = fs::rename(&src_path, &dst_path) {
                    if self.options.ignore_errors {
                        continue;
                    }
                    return Err(Error::fatal(message([
                        &"renaming '" as _,
                        &item.src as _,
                        &"' to '" as _,
                        &item.dst as _,
                        &"' failed: " as _,
                        &errno_text(&error) as _,
                    ])));
                }
            }
            if let Some(gitfile) = &item.submodule_gitfile {
                if submodule::update_path_in_gitmodules(
                    self.repository,
                    self.environment,
                    &*self.index,
                    self.root,
                    self.odb.notices(),
                    &item.src,
                    &item.dst,
                )? {
                    self.gitmodules_modified = true;
                }
                if let SubmoduleGitfile::Path(path) = gitfile {
                    let work_tree_path = plan::join(self.root, &item.dst);
                    submodule::connect_work_tree_and_git_dir(
                        self.repository,
                        self.environment,
                        self.odb.notices(),
                        &work_tree_path,
                        path,
                        true,
                    )?;
                }
            }
            if item.mode.intersects(Mode::WORKING_DIRECTORY | Mode::SKIP_WORKTREE_DIR) {
                continue;
            }
            let Some(source_entry) = self.index.find(&item.src, Stage::Merged)?.cloned() else {
                return Err(Error::fatal(message([
                    &"could not find source in index: '" as _,
                    &item.src as _,
                    &"'" as _,
                ])));
            };
            let apply_sparse = self.options.ignore_sparse
                && self.sparse.settings.apply_sparse_checkout
                && self.sparse.settings.core_sparse_checkout_cone;
            let into_sparse =
                item.mode.intersects(Mode::SPARSE) && self.sparse.in_sparse(&item.dst);
            let out_of_sparse = self.dst_mode.intersects(Mode::SKIP_WORKTREE_DIR | Mode::SPARSE)
                && !item.mode.intersects(Mode::SPARSE)
                && !self.sparse.in_sparse(&item.dst);
            let sparse_and_dirty = if apply_sparse && out_of_sparse {
                match lstat_path(self.root, &item.src) {
                    Ok(meta) => self.worktree.ie_modified(self.index, &source_entry, &meta)?,
                    Err(_) => false,
                }
            } else {
                false
            };
            rename_index_path(&mut *self.index, self.worktree, &item.src, &item.dst)?;
            if !apply_sparse {
                continue;
            }
            if into_sparse {
                self.index.set_flag(&item.dst, Flag::SkipWorktree, false);
                let Some(mut dst_entry) = self.index.find(&item.dst, Stage::Merged)?.cloned() else {
                    continue;
                };
                dst_entry.skip_worktree = false;
                let mut checkout = Checkout::new(self.repository, self.environment, self.odb)?;
                checkout.force = self.options.force;
                if !checkout.checkout_entry(self.index, &dst_entry, None)? {
                    return Err(Error::fatal(message([&"cannot checkout " as _, &item.dst as _])));
                }
            } else if out_of_sparse {
                if !sparse_and_dirty {
                    self.index.set_flag(&item.dst, Flag::SkipWorktree, true);
                    let src_path = plan::join(self.root, &item.src);
                    if let Err(error) = fs::remove_file(&src_path)
                        && error.kind() != io::ErrorKind::NotFound
                    {
                        self.odb.notices().warning(message([
                            &"unable to unlink '" as _,
                            &item.src as _,
                            &"': " as _,
                            &errno_text(&error) as _,
                        ]));
                    }
                } else {
                    self.dirty_paths.push(item.dst.clone());
                    if let Some(slash) = item.dst.iter().rposition(|&byte| byte == b'/') {
                        let parent = plan::join(self.root, &item.dst[..slash]);
                        let _ = fs::create_dir_all(parent);
                    }
                    let src_path = plan::join(self.root, &item.src);
                    let dst_path = plan::join(self.root, &item.dst);
                    let _ = fs::rename(src_path, dst_path);
                }
            }
        }
        Ok(())
    }

    pub(super) fn finish(&mut self) -> Result<()> {
        let src_dirs = self.src_dir.clone();
        for dir in src_dirs {
            let (first, last) = plan::index_range_of_same_dir(self.index, &dir)?;
            if last == first {
                let path = plan::join(self.root, &dir);
                let _ = fs::remove_dir_all(path);
            }
        }
        if !self.dirty_paths.is_empty() {
            let advice = Advice::load(self.environment, &self.repository.config)?;
            plan::dirty_advice(&advice, self.odb.notices(), &self.dirty_paths);
        }
        if self.gitmodules_modified {
            let writer = loose::Writer::open(self.odb, &self.repository.config, self.environment)?;
            let staged = crate::add::stage_file(
                self.repository,
                self.environment,
                self.odb,
                &mut *self.index,
                self.worktree,
                &writer,
                b".gitmodules",
                crate::add::StageFlags::default(),
                &mut *self.out,
                self.odb.notices(),
            )?;
            if !staged {
                return Err(Error::fatal("staging updated .gitmodules failed"));
            }
        }
        Ok(())
    }
}

