//! Checking that a merge is safe and putting the chosen entries into the result.
//!
//! Ported from upstream `unpack-trees.c`: `threeway_merge`, `twoway_merge`, `bind_merge`,
//! `oneway_merge`, `merged_entry`, `deleted_entry`, `keep_entry`, the uptodate and absent
//! checks, and the worktree checks they use.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use super::{Absent, Arg, Pending, Reject, StageArg, Unpacker, reject_text};
use crate::error::errno_text;
use crate::index::{Stage, is_missing};
use crate::tree::Mode;
use crate::{Error, Result};

fn same_entry(a: &Arg, b: &Arg) -> bool {
    if a.conflicted || b.conflicted {
        return false;
    }
    a.entry.mode == b.entry.mode && a.entry.oid == b.entry.oid
}

fn sparse_stages(stages: &[StageArg]) -> Vec<StageArg> {
    stages
        .iter()
        .map(|stage| match stage {
            StageArg::Conflict => StageArg::Missing,
            other => other.clone(),
        })
        .collect()
}

fn same_arg(a: Option<&Arg>, b: Option<&Arg>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => same_entry(a, b),
        _ => false,
    }
}

fn same_ancestor(stage: &StageArg, other: Option<&Arg>) -> bool {
    match stage {
        StageArg::Missing => other.is_none(),
        StageArg::Conflict => false,
        StageArg::Entry(arg) => other.is_some_and(|other| same_entry(arg, other)),
    }
}

impl Unpacker<'_> {
    pub(super) fn reject_merge(&mut self, ce: &Arg) -> Result<()> {
        self.reject(Reject::WouldOverwrite, &ce.entry.path)
    }

    pub(super) fn merge_oneway(&mut self, stages: &[StageArg]) -> Result<()> {
        if self.merge_size != 1 {
            self.notices().error(format!("Cannot do a oneway merge of {} trees", self.merge_size));
            return Err(Error::Status(128));
        }
        let missing = StageArg::Missing;
        let old = stages.first().and_then(StageArg::arg);
        let a = stages.get(1).unwrap_or(&missing).arg();
        let Some(a_arg) = a else {
            return self.deleted_entry(old, old);
        };
        if let Some(old_arg) = old
            && same_entry(old_arg, a_arg)
        {
            let mut update = false;
            if self.options.reset.enabled()
                && self.options.update
                && !old_arg.entry.uptodate
                && !old_arg.entry.skip_worktree
            {
                update = match self.worktree.lstat(&old_arg.entry.path) {
                    Ok(meta) => !self.matches_ignoring_marks(&old_arg.entry, &meta)?,
                    Err(_) => true,
                };
            }
            let mut pending = Pending::plain(old_arg.entry.clone());
            pending.new_skip_worktree = old_arg.new_skip_worktree;
            pending.update = update;
            pending.entry.stage = Stage::Merged;
            return self.result_add(pending);
        }
        self.merged_entry(a_arg, old)
    }

    pub(super) fn merge_bind(&mut self, stages: &[StageArg]) -> Result<()> {
        if self.merge_size != 1 {
            self.notices().error(format!("Cannot do a bind merge of {} trees", self.merge_size));
            return Err(Error::Status(128));
        }
        let old = stages.first().and_then(StageArg::arg);
        let a = stages.get(1).and_then(StageArg::arg);
        if let (Some(a_arg), Some(old_arg)) = (a, old) {
            if self.options.quiet {
                return Err(Error::Status(128));
            }
            let a_name = self.display_path(&a_arg.entry.path);
            let old_name = self.display_path(&old_arg.entry.path);
            let text = reject_text(Reject::BindOverlap, &a_name, &old_name);
            self.notices().error(text);
            return Err(Error::Status(128));
        }
        if let Some(old_arg) = old {
            return self.keep_entry(old_arg);
        }
        if let Some(a_arg) = a {
            return self.merged_entry(a_arg, None);
        }
        Ok(())
    }

    pub(super) fn merge_twoway(&mut self, stages: &[StageArg]) -> Result<()> {
        if self.merge_size != 2 {
            self.notices().error(format!("Cannot do a twoway merge of {} trees", self.merge_size));
            return Err(Error::Status(128));
        }
        let missing = StageArg::Missing;
        let current = stages.first().and_then(StageArg::arg);
        let oldtree = stages.get(1).unwrap_or(&missing).arg();
        let newtree = stages.get(2).unwrap_or(&missing).arg();
        let Some(current_arg) = current else {
            if let Some(new_arg) = newtree {
                if let Some(old_arg) = oldtree
                    && !self.options.initial_checkout
                {
                    if same_arg(Some(old_arg), Some(new_arg)) {
                        return Ok(());
                    }
                    return self.reject_merge(old_arg);
                }
                return self.merged_entry(new_arg, None);
            }
            return self.deleted_entry(oldtree, None);
        };
        if current_arg.conflicted {
            if same_arg(oldtree, newtree) || self.options.reset.enabled() {
                if let Some(new_arg) = newtree {
                    return self.merged_entry(new_arg, Some(current_arg));
                }
                return self.deleted_entry(Some(current_arg), Some(current_arg));
            }
            return self.reject_merge(current_arg);
        }
        if (oldtree.is_none() && newtree.is_none())
            || (oldtree.is_none() && newtree.is_some() && same_arg(Some(current_arg), newtree))
            || (oldtree.is_some() && newtree.is_some() && same_arg(oldtree, newtree))
            || (oldtree.is_some()
                && newtree.is_some()
                && !same_arg(oldtree, newtree)
                && same_arg(Some(current_arg), newtree))
        {
            return self.keep_entry(current_arg);
        }
        if let Some(old_arg) = oldtree
            && newtree.is_none()
            && same_arg(Some(current_arg), Some(old_arg))
        {
            return self.deleted_entry(Some(old_arg), Some(current_arg));
        }
        if let (Some(old_arg), Some(new_arg)) = (oldtree, newtree)
            && same_arg(Some(current_arg), Some(old_arg))
            && !same_arg(Some(current_arg), Some(new_arg))
        {
            return self.merged_entry(new_arg, Some(current_arg));
        }
        if let Some(new_arg) = newtree
            && oldtree.is_none()
            && current_arg.entry.mode.is_directory() != new_arg.entry.mode.is_directory()
            && current_arg.entry.stage == Stage::Merged
        {
            return self.merged_entry(new_arg, Some(current_arg));
        }
        if current_arg.entry.mode.is_directory() {
            return self.merged_sparse_dir(&sparse_stages(stages));
        }
        self.reject_merge(current_arg)
    }

    pub(super) fn merge_threeway(&mut self, stages: &[StageArg]) -> Result<()> {
        let head_idx = self.options.head_idx.max(1) as usize;
        let missing = StageArg::Missing;
        let slot = |i: usize| stages.get(i).unwrap_or(&missing);
        let mut any_anc_missing = false;
        let mut no_anc_exists = true;
        for i in 1..head_idx {
            if slot(i).arg().is_none() {
                any_anc_missing = true;
            } else {
                no_anc_exists = false;
            }
        }
        let index = slot(0).arg();
        let head_slot = slot(head_idx);
        let df_conflict_head = head_slot.is_conflict();
        let head = head_slot.arg();
        let remote_slot = slot(head_idx + 1);
        let df_conflict_remote = remote_slot.is_conflict();
        let remote = remote_slot.arg();
        let mut head_match: Option<usize> = None;
        let mut remote_match: Option<usize> = None;
        if !same_arg(remote, head) {
            for i in 1..head_idx {
                if same_ancestor(slot(i), head) {
                    head_match = Some(i);
                }
                if same_ancestor(slot(i), remote) {
                    remote_match = Some(i);
                }
            }
        }
        if let Some(remote_arg) = remote
            && !df_conflict_head
            && head_match.is_some()
            && remote_match.is_none()
        {
            if let Some(index_arg) = index
                && !same_entry(index_arg, remote_arg)
                && !same_arg(Some(index_arg), head)
            {
                if index_arg.entry.mode.is_directory() {
                    return self.merged_sparse_dir(&sparse_stages(stages));
                }
                return self.reject_merge(index_arg);
            }
            return self.merged_entry(remote_arg, index);
        }
        if let Some(index_arg) = index
            && !same_arg(Some(index_arg), head)
        {
            if index_arg.entry.mode.is_directory() {
                return self.merged_sparse_dir(&sparse_stages(stages));
            }
            return self.reject_merge(index_arg);
        }
        if let Some(head_arg) = head {
            if same_arg(Some(head_arg), remote) {
                return self.merged_entry(head_arg, index);
            }
            if !df_conflict_remote && remote_match.is_some() && head_match.is_none() {
                return self.merged_entry(head_arg, index);
            }
        }
        if head.is_none() && remote.is_none() && any_anc_missing {
            return Ok(());
        }
        if self.options.aggressive {
            let head_deleted = head.is_none();
            let remote_deleted = remote.is_none();
            let mut ce: Option<&Arg> = index.or(head).or(remote);
            if ce.is_none() {
                for i in 1..head_idx {
                    if let Some(arg) = slot(i).arg() {
                        ce = Some(arg);
                        break;
                    }
                }
            }
            if (head_deleted && remote_deleted)
                || (head_deleted && remote.is_some() && remote_match.is_some())
                || (remote_deleted && head.is_some() && head_match.is_some())
            {
                if let Some(index_arg) = index {
                    return self.deleted_entry(Some(index_arg), Some(index_arg));
                }
                if let Some(ce_arg) = ce
                    && !head_deleted
                {
                    self.verify_absent(ce_arg, Reject::WouldLoseUntrackedRemoved)?;
                }
                return Ok(());
            }
            if no_anc_exists
                && let (Some(head_arg), Some(remote_arg)) = (head, remote)
                && same_arg(Some(head_arg), Some(remote_arg))
            {
                return self.merged_entry(head_arg, index);
            }
        }
        if let Some(index_arg) = index {
            if index_arg.entry.mode.is_directory() {
                return self.merged_sparse_dir(&sparse_stages(stages));
            }
            self.verify_uptodate(index_arg, Reject::NotUptodateFile)?;
        }
        self.nontrivial_merge = true;
        if head_match.is_none() || remote_match.is_none() {
            for i in 1..head_idx {
                if let Some(arg) = slot(i).arg() {
                    self.keep_entry(arg)?;
                    break;
                }
            }
        }
        if let Some(head_arg) = head {
            self.keep_entry(head_arg)?;
        }
        if let Some(remote_arg) = remote {
            self.keep_entry(remote_arg)?;
        }
        Ok(())
    }

    pub(super) fn merged_entry(&mut self, ce: &Arg, old: Option<&Arg>) -> Result<()> {
        let mut update = true;
        let mut merge = Pending::plain(ce.entry.clone());
        if old.is_none() {
            merge.added = true;
            merge.new_skip_worktree = true;
            let probe = Arg {
                entry: merge.entry.clone(),
                conflicted: false,
                new_skip_worktree: true,
            };
            self.verify_absent(&probe, Reject::WouldLoseUntrackedOverwritten)?;
            self.invalidate_ce_path(&merge.entry);
        } else if let Some(old_arg) = old.filter(|old| !old.conflicted) {
            if same_entry(old_arg, ce) {
                merge = Pending::plain(old_arg.entry.clone());
                merge.new_skip_worktree = old_arg.new_skip_worktree;
                update = false;
            } else {
                self.verify_uptodate(old_arg, Reject::NotUptodateFile)?;
                merge.entry.skip_worktree = old_arg.entry.skip_worktree;
                merge.new_skip_worktree = old_arg.new_skip_worktree;
                self.invalidate_ce_path(&old_arg.entry);
            }
        } else if let Some(old_arg) = old {
            let probe = Arg {
                entry: merge.entry.clone(),
                conflicted: false,
                new_skip_worktree: false,
            };
            self.verify_absent_if_directory(&probe, Reject::WouldLoseUntrackedOverwritten)?;
            self.invalidate_ce_path(&old_arg.entry);
        }
        merge.update = update;
        merge.entry.stage = Stage::Merged;
        self.result_add(merge)
    }

    pub(super) fn deleted_entry(&mut self, ce: Option<&Arg>, old: Option<&Arg>) -> Result<()> {
        let Some(old_arg) = old else {
            if let Some(ce_arg) = ce {
                self.verify_absent(ce_arg, Reject::WouldLoseUntrackedRemoved)?;
            }
            return Ok(());
        };
        if let Some(ce_arg) = ce {
            self.verify_absent_if_directory(ce_arg, Reject::WouldLoseUntrackedRemoved)?;
        }
        if !old_arg.conflicted {
            self.verify_uptodate(old_arg, Reject::NotUptodateFile)?;
        }
        let ce_arg = ce.unwrap_or(old_arg);
        let mut pending = Pending::plain(ce_arg.entry.clone());
        pending.remove = true;
        pending.wt_remove = true;
        pending.new_skip_worktree = ce_arg.new_skip_worktree;
        self.result_add(pending)?;
        self.invalidate_ce_path(&ce_arg.entry);
        Ok(())
    }

    pub(super) fn keep_entry(&mut self, ce: &Arg) -> Result<()> {
        let pending_new_skip = ce.new_skip_worktree;
        let mut pending = Pending::plain(ce.entry.clone());
        pending.new_skip_worktree = pending_new_skip;
        self.result_add(pending)?;
        if ce.entry.stage != Stage::Merged {
            self.invalidate_ce_path(&ce.entry);
        }
        Ok(())
    }

    pub(super) fn verify_uptodate(&mut self, ce: &Arg, kind: Reject) -> Result<()> {
        self.verify_uptodate_1(ce, kind)
    }

    fn verify_uptodate_1(&mut self, ce: &Arg, kind: Reject) -> Result<()> {
        if self.options.index_only || ce.entry.mode.is_directory() {
            return Ok(());
        }
        let marked = ce.entry.assume_valid || ce.entry.skip_worktree;
        if !marked && (self.options.reset.enabled() || ce.entry.uptodate) {
            return Ok(());
        }
        match self.worktree.lstat(&ce.entry.path) {
            Ok(meta) => {
                let changed = !self.matches_ignoring_marks(&ce.entry, &meta)?;
                if !changed {
                    return Ok(());
                }
                if ce.entry.mode == Mode::GITLINK {
                    return Ok(());
                }
                self.reject(kind, &ce.entry.path)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => self.reject(kind, &ce.entry.path),
        }
    }

    pub(super) fn verify_absent(&mut self, ce: &Arg, kind: Reject) -> Result<()> {
        if !self.skip_sparse_checkout && ce.new_skip_worktree {
            return Ok(());
        }
        self.verify_absent_1(ce, kind, Absent::Completely)
    }

    pub(super) fn verify_absent_if_directory(&mut self, ce: &Arg, kind: Reject) -> Result<()> {
        if !self.skip_sparse_checkout && ce.new_skip_worktree {
            return Ok(());
        }
        self.verify_absent_1(ce, kind, Absent::AnyDirectory)
    }

    fn verify_absent_1(&mut self, ce: &Arg, kind: Reject, absent: Absent) -> Result<()> {
        if self.options.index_only || !self.options.update {
            return Ok(());
        }
        if self.options.reset == super::Reset::OverwriteUntracked {
            if self.original_cwd.as_deref() == Some(ce.entry.path.as_slice()) {
                return self.reject(Reject::CwdInTheWay, &ce.entry.path);
            }
            return Ok(());
        }
        let leading = self.check_leading_path(&ce.entry.path);
        if leading == 0 {
            return Ok(());
        }
        if leading > 0 {
            let path = ce.entry.path[..leading as usize].to_vec();
            return match self.worktree.lstat(&path) {
                Ok(meta) => self.check_ok_to_remove(&path, None, &meta, kind, absent),
                Err(error) => {
                    let reason = errno_text(&error);
                    let mut text = b"cannot stat '".to_vec();
                    text.extend_from_slice(&path);
                    text.extend_from_slice(b"': ");
                    text.extend_from_slice(reason.as_bytes());
                    self.notices().error(text);
                    Err(Error::Status(128))
                }
            };
        }
        match self.worktree.lstat(&ce.entry.path) {
            Ok(meta) => self.check_ok_to_remove(&ce.entry.path, Some(ce), &meta, kind, absent),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                let reason = errno_text(&error);
                let mut text = b"cannot stat '".to_vec();
                text.extend_from_slice(&ce.entry.path);
                text.extend_from_slice(b"': ");
                text.extend_from_slice(reason.as_bytes());
                self.notices().error(text);
                Err(Error::Status(128))
            }
        }
    }

    fn check_ok_to_remove(
        &mut self,
        name: &[u8],
        ce: Option<&Arg>,
        meta: &fs::Metadata,
        kind: Reject,
        absent: Absent,
    ) -> Result<()> {
        if self.repository.config.flag("core.ignorecase")?.unwrap_or(false)
            && self.icase_exists(name, meta)?
        {
            return Ok(());
        }
        if self.is_ignored(name)? {
            return Ok(());
        }
        if meta.is_dir() {
            if let Some(ce) = ce {
                self.verify_clean_subdirectory(ce)?;
            }
            return Ok(());
        }
        if absent == Absent::AnyDirectory {
            return Ok(());
        }
        if self.result.iter().any(|pending| pending.remove && pending.entry.path == name) {
            return Ok(());
        }
        self.reject(kind, name)
    }

    fn icase_exists(&self, name: &[u8], meta: &fs::Metadata) -> Result<bool> {
        for source in &self.src {
            if source.entry.path.eq_ignore_ascii_case(name)
                && self.matches_ignoring_marks(&source.entry, meta)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn verify_clean_subdirectory(&mut self, ce: &Arg) -> Result<()> {
        if ce.entry.mode == Mode::GITLINK {
            return Ok(());
        }
        let name = ce.entry.path.clone();
        let start = self.src.partition_point(|source| source.entry.path.as_slice() < name.as_slice());
        let mut idx = start;
        while idx < self.src.len() {
            let other = self.src[idx].entry.clone();
            if other.path.len() < name.len()
                || other.path[..name.len()] != name[..]
                || other.path.get(name.len()) != Some(&b'/')
            {
                break;
            }
            if other.stage == Stage::Merged {
                let arg = Arg::from_source(&self.src[idx]);
                self.verify_uptodate(&arg, Reject::NotUptodateFile)?;
                let mut pending = Pending::plain(other);
                pending.new_skip_worktree = self.src[idx].new_skip_worktree;
                pending.remove = true;
                pending.wt_remove = true;
                self.result_add(pending)?;
                self.mark_ce_used(idx);
            }
            idx += 1;
        }
        self.invalidate_ce_path(&ce.entry);
        if self.has_untracked_in(&name)? {
            return self.reject(Reject::NotUptodateDir, &name);
        }
        if self.original_cwd.as_deref() == Some(name.as_slice()) {
            return self.reject(Reject::CwdInTheWay, &name);
        }
        Ok(())
    }

    fn has_untracked_in(&mut self, directory: &[u8]) -> Result<bool> {
        let Some(root) = self.repository.work_tree.clone() else { return Ok(false) };
        let start = root.join(OsStr::from_bytes(directory));
        let mut stack: Vec<(Vec<u8>, std::path::PathBuf)> = vec![(directory.to_vec(), start)];
        while let Some((relative, path)) = stack.pop() {
            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(error) if is_missing(&error) => continue,
                Err(error) => return Err(Error::io("cannot opendir", &path, &error)),
            };
            for entry in entries {
                let entry = entry.map_err(|error| Error::io("cannot read directory", &path, &error))?;
                let file_name = entry.file_name();
                let name = file_name.as_bytes();
                let mut child = relative.clone();
                child.push(b'/');
                child.extend_from_slice(name);
                let child_path = entry.path();
                let meta = match fs::symlink_metadata(&child_path) {
                    Ok(meta) => meta,
                    Err(error) if is_missing(&error) => continue,
                    Err(error) => return Err(Error::io("cannot lstat", &child_path, &error)),
                };
                if meta.is_dir() {
                    if self.is_ignored(&child)? {
                        continue;
                    }
                    stack.push((child, child_path));
                } else {
                    if self.is_tracked(&child)? {
                        continue;
                    }
                    if self.is_ignored(&child)? {
                        continue;
                    }
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn is_tracked(&self, path: &[u8]) -> Result<bool> {
        let ignore_case = self.repository.config.flag("core.ignorecase")?.unwrap_or(false);
        Ok(self.src.iter().any(|source| {
            if ignore_case {
                source.entry.path.eq_ignore_ascii_case(path)
            } else {
                source.entry.path == path
            }
        }))
    }

    fn is_ignored(&mut self, path: &[u8]) -> Result<bool> {
        match &mut self.ignore {
            Some(ignore) => ignore.is_excluded(path),
            None => Ok(false),
        }
    }
}
