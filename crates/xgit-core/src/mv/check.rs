//! The checking pass of `git mv`: validates every source and expands moved directories before
//! anything is renamed. Ported from upstream Git `builtin/mv.c`.

use std::path::Path;

use crate::advice::Advice;
use crate::error::message;
use crate::index::Stage;
use crate::path;
use crate::{Error, Result};

use super::plan::{
    Mode, add_slash, destination_is_distinct, directory_move_entries, empty_dir_has_sparse_contents,
    lstat_path, needs_worktree_rename, sparse_advice, write_parts,
};
use super::{State, SubmoduleGitfile, submodule};

fn paths_equal(left: &[u8], right: &[u8], ignore_case: bool) -> bool {
    if ignore_case { left.eq_ignore_ascii_case(right) } else { left == right }
}

impl State<'_, '_, '_> {
    pub(super) fn check_all(&mut self) -> Result<()> {
        let mut i = 0;
        while i < self.items.len() {
            self.check_item(&mut i)?;
        }
        Ok(())
    }

    /// Upstream `act_on_entry` and `remove_entry`.
    fn act_on_entry(&mut self, i: &mut usize, bad: Option<Vec<u8>>) -> Result<()> {
        let Some(bad) = bad else {
            *i += 1;
            return Ok(());
        };
        if !self.options.ignore_errors {
            let (src, dst) = (self.items[*i].src.clone(), self.items[*i].dst.clone());
            return Err(Error::fatal(message([
                &bad as _,
                &", source=" as _,
                &src as _,
                &", destination=" as _,
                &dst as _,
            ])));
        }
        self.remove_entry(i);
        Ok(())
    }

    fn remove_entry(&mut self, i: &mut usize) {
        self.items.remove(*i);
    }

    fn check_item(&mut self, i: &mut usize) -> Result<()> {
        let src = self.items[*i].src.clone();
        let dst = self.items[*i].dst.clone();
        let length = src.len();
        if self.options.show_only {
            write_parts(&mut *self.out, &[b"Checking rename of '", &src, b"' to '", &dst, b"'\n"])?;
        }
        let is_dir = match lstat_path(self.root, &src) {
            Err(_) => {
                let pos = self.index.find(&src, Stage::Merged)?.cloned();
                let Some(ce) = pos else {
                    let src_w_slash = add_slash(&src);
                    if !self.sparse.in_sparse(&src_w_slash)
                        && empty_dir_has_sparse_contents(self.index, &src)?
                    {
                        self.items[*i].mode.insert(Mode::SKIP_WORKTREE_DIR);
                        return self.dir_check(i, &src, &dst);
                    }
                    if !self.items[*i].mode.intersects(Mode::SPARSE) {
                        return self.act_on_entry(i, Some(b"bad source".to_vec()));
                    }
                    return self.act_on_entry(i, None);
                };
                if !ce.skip_worktree {
                    return self.act_on_entry(i, Some(b"bad source".to_vec()));
                }
                if !self.options.ignore_sparse {
                    self.only_match_skip_worktree.push(src.clone());
                    return self.act_on_entry(i, None);
                }
                if self.index.find(&dst, Stage::Merged)?.is_none() {
                    self.items[*i].mode.insert(Mode::SPARSE);
                    return self.act_on_entry(i, None);
                }
                if !self.options.force {
                    return self.act_on_entry(i, Some(b"destination exists".to_vec()));
                }
                self.items[*i].mode.insert(Mode::SPARSE);
                return self.act_on_entry(i, None);
            }
            Ok(meta) => meta.is_dir(),
        };
        if dst.starts_with(&src) && (dst.len() == length || dst.get(length) == Some(&b'/')) {
            return self.act_on_entry(i, Some(b"can not move directory into itself".to_vec()));
        }
        if is_dir && lstat_path(self.root, &dst).is_ok() {
            return self.act_on_entry(i, Some(b"destination already exists".to_vec()));
        }
        if is_dir {
            return self.dir_check(i, &src, &dst);
        }
        let Some(ce) = self.index.stages(&src)?.first().cloned() else {
            return self.act_on_entry(i, Some(b"not under version control".to_vec()));
        };
        if ce.stage != Stage::Merged {
            return self.act_on_entry(i, Some(b"conflicted".to_vec()));
        }
        if let Ok(dest_meta) = lstat_path(self.root, &dst)
            && destination_is_distinct(&src, &dst, self.ignore_case)
        {
            let mut bad = Some(b"destination exists".to_vec());
            if self.options.force {
                if dest_meta.is_file() || dest_meta.is_symlink() {
                    if self.options.verbose {
                        self.odb.notices().warning(message([&"overwriting '" as _, &dst as _, &"'" as _]));
                    }
                    bad = None;
                } else {
                    bad = Some(b"Cannot overwrite".to_vec());
                }
            }
            return self.act_on_entry(i, bad);
        }
        if self.src_for_dst.iter().any(|other| other == &dst) {
            return self.act_on_entry(i, Some(b"multiple sources for the same target".to_vec()));
        }
        if dst.last() == Some(&b'/') {
            return self.act_on_entry(i, Some(b"destination directory does not exist".to_vec()));
        }
        if self.worktree.is_beyond_symlink(&dst) {
            return self.act_on_entry(i, Some(b"destination is beyond a symbolic link".to_vec()));
        }
        if needs_worktree_rename(self.items[*i].mode, self.dst_mode)
            && let Some(slash) = dst.iter().rposition(|&byte| byte == b'/')
        {
            let dst_dir = &dst[..slash];
            match lstat_path(self.root, dst_dir) {
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    return self.act_on_entry(i, Some(b"destination directory does not exist".to_vec()));
                }
                Ok(meta) if !meta.is_dir() => {
                    return self.act_on_entry(i, Some(b"destination is not a directory".to_vec()));
                }
                _ => {}
            }
        }
        if self.options.ignore_sparse
            && self.dst_mode.intersects(Mode::SKIP_WORKTREE_DIR | Mode::SPARSE)
            && self.index.find(&dst, Stage::Merged)?.is_some()
        {
            if !self.options.force {
                return self.act_on_entry(i, Some(b"destination exists in the index".to_vec()));
            }
            if self.options.verbose {
                self.odb.notices().warning(message([&"overwriting '" as _, &dst as _, &"'" as _]));
            }
        }
        let mut skip_sparse = false;
        if !self.options.ignore_sparse {
            if !self.sparse.in_sparse(&src) {
                self.only_match_skip_worktree.push(src.clone());
                skip_sparse = true;
            }
            if !self.sparse.in_sparse(&dst) {
                self.only_match_skip_worktree.push(dst.clone());
                skip_sparse = true;
            }
        }
        if skip_sparse {
            self.remove_entry(i);
            return Ok(());
        }
        self.src_for_dst.push(dst);
        self.act_on_entry(i, None)
    }

    fn dir_check(&mut self, i: &mut usize, src: &[u8], dst: &[u8]) -> Result<()> {
        if let Some(ce) = self.index.find(src, Stage::Merged)?.cloned() {
            if ce.mode != crate::tree::Mode::GITLINK {
                return Err(Error::fatal(message([
                    &"Directory " as _,
                    &src as _,
                    &" is in index and no submodule?" as _,
                ])));
            }
            if !submodule::is_staging_gitmodules_ok(self.index, self.worktree)? {
                return Err(Error::fatal(
                    "Please stage your changes to .gitmodules or stash them to proceed",
                ));
            }
            let dotgit = [src, b"/.git"].concat();
            let gitfile = submodule::read_gitfile(self.root, &dotgit)?;
            self.items[*i].submodule_gitfile = Some(match gitfile {
                Some(path) => SubmoduleGitfile::Path(path),
                None => SubmoduleGitfile::WithGitdir,
            });
            return self.act_on_entry(i, None);
        }
        let dst_with_slash = add_slash(dst);
        let repository = self.repository;
        let children: Vec<super::MoveItem> = {
            let index: &crate::index::Index = &*self.index;
            directory_move_entries(index, src, |relative| {
                path::prefix_path(repository, &dst_with_slash, relative)
            })?
        };
        if children.is_empty() {
            return self.act_on_entry(i, Some(b"source directory is empty".to_vec()));
        }
        self.moved_dirs.push(src.to_vec());
        self.items[*i].mode.insert(Mode::WORKING_DIRECTORY);
        self.src_dir.push(src.to_vec());
        self.items.extend(children);
        self.act_on_entry(i, None)
    }

    /// Upstream check for moving both a path and one of its parent directories.
    pub(super) fn check_overlaps(&self) -> Result<()> {
        for item in &self.items {
            if item.mode.intersects(Mode::MOVE_VIA_PARENT_DIR) {
                continue;
            }
            let src = &item.src;
            let mut end = src.len();
            while let Some(slash) = src[..end].iter().rposition(|&byte| byte == b'/') {
                if slash == 0 {
                    break;
                }
                let parent = &src[..slash];
                if self.moved_dirs.iter().any(|dir| paths_equal(dir, parent, self.ignore_case)) {
                    return Err(Error::fatal(message([
                        &"cannot move both '" as _,
                        src as _,
                        &"' and its parent directory '" as _,
                        &parent as _,
                        &"'" as _,
                    ])));
                }
                end = slash;
            }
        }
        Ok(())
    }

    /// Upstream `only_match_skip_worktree` handling. True when the command must stop with 1.
    pub(super) fn sparse_refusal(&self) -> Result<bool> {
        if self.only_match_skip_worktree.is_empty() {
            return Ok(false);
        }
        let advice = Advice::load(self.environment, &self.repository.config)?;
        sparse_advice(&advice, self.odb.notices(), &self.only_match_skip_worktree);
        Ok(!self.options.ignore_errors)
    }
}

pub(super) fn root_of(repository: &crate::repository::Repository) -> Result<&Path> {
    repository
        .work_tree
        .as_deref()
        .ok_or_else(|| Error::fatal("this operation must be run in a work tree"))
}
