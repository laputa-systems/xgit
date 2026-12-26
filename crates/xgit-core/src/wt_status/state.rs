//! Repository state during merges, rebases, am, cherry-pick, revert and bisect.

use std::fs;
use std::path::Path;

use crate::index::Index;
use crate::object::ObjectKind;
use crate::object_name::ObjectNames;
use crate::oid::Oid;
use crate::refs::Resolution;
use crate::Result;

use super::Status;

pub const SPARSE_CHECKOUT_DISABLED: i32 = -1;
pub const SPARSE_CHECKOUT_SPARSE_INDEX: i32 = -2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Whence {
    #[default]
    Commit,
    Merge,
    CherryPickSingle,
    CherryPickMulti,
    RebasePick,
}

impl Whence {
    pub fn is_cherry_pick(self) -> bool {
        matches!(self, Self::CherryPickSingle | Self::CherryPickMulti)
    }

    pub fn is_rebase(self) -> bool {
        matches!(self, Self::RebasePick)
    }
}

#[derive(Clone, Debug)]
pub struct State {
    pub merge_in_progress: bool,
    pub am_in_progress: bool,
    pub am_empty_patch: bool,
    pub rebase_in_progress: bool,
    pub rebase_interactive_in_progress: bool,
    pub cherry_pick_in_progress: bool,
    pub bisect_in_progress: bool,
    pub revert_in_progress: bool,
    pub detached_at: bool,
    pub sparse_checkout_percentage: i32,
    pub branch: Option<Vec<u8>>,
    pub onto: Option<Vec<u8>>,
    pub detached_from: Option<Vec<u8>>,
    pub bisecting_from: Option<Vec<u8>>,
    pub detached_oid: Option<Oid>,
    pub revert_head_oid: Option<Oid>,
    pub cherry_pick_head_oid: Option<Oid>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            merge_in_progress: false,
            am_in_progress: false,
            am_empty_patch: false,
            rebase_in_progress: false,
            rebase_interactive_in_progress: false,
            cherry_pick_in_progress: false,
            bisect_in_progress: false,
            revert_in_progress: false,
            detached_at: false,
            sparse_checkout_percentage: SPARSE_CHECKOUT_DISABLED,
            branch: None,
            onto: None,
            detached_from: None,
            bisecting_from: None,
            detached_oid: None,
            revert_head_oid: None,
            cherry_pick_head_oid: None,
        }
    }
}

impl Status<'_> {
    pub fn get_state(&mut self, get_detached_from: bool, index: &Index) -> Result<()> {
        self.state = State::default();
        let merge_head = self.repository.git_dir.join("MERGE_HEAD");
        if exists(&merge_head) {
            self.check_rebase()?;
            self.state.merge_in_progress = true;
        } else if self.check_rebase()? {
        } else if let Resolution::Found { oid, .. } = self.refs.resolve(b"CHERRY_PICK_HEAD")? {
            self.state.cherry_pick_in_progress = true;
            self.state.cherry_pick_head_oid = Some(oid);
        }
        self.check_bisect()?;
        if let Resolution::Found { oid, .. } = self.refs.resolve(b"REVERT_HEAD")? {
            self.state.revert_in_progress = true;
            self.state.revert_head_oid = Some(oid);
        }
        match self.last_replay_command()? {
            Some(ReplayAction::Pick) if !self.state.cherry_pick_in_progress => {
                self.state.cherry_pick_in_progress = true;
                self.state.cherry_pick_head_oid = None;
            }
            Some(ReplayAction::Revert) if !self.state.revert_in_progress => {
                self.state.revert_in_progress = true;
                self.state.revert_head_oid = None;
            }
            _ => {}
        }
        if get_detached_from {
            self.get_detached_from()?;
        }
        self.check_sparse_checkout(index);
        Ok(())
    }

    fn check_rebase(&mut self) -> Result<bool> {
        let git_dir = &self.repository.git_dir;
        let apply = git_dir.join("rebase-apply");
        if exists(&apply) {
            if exists(&apply.join("applying")) {
                self.state.am_in_progress = true;
                if let Ok(meta) = fs::metadata(apply.join("patch"))
                    && meta.len() == 0
                {
                    self.state.am_empty_patch = true;
                }
            } else {
                self.state.rebase_in_progress = true;
                self.state.branch = self.get_branch("rebase-apply/head-name")?;
                self.state.onto = self.get_branch("rebase-apply/onto")?;
            }
            return Ok(true);
        }
        let merge = git_dir.join("rebase-merge");
        if exists(&merge) {
            if exists(&merge.join("interactive")) {
                self.state.rebase_interactive_in_progress = true;
            } else {
                self.state.rebase_in_progress = true;
            }
            self.state.branch = self.get_branch("rebase-merge/head-name")?;
            self.state.onto = self.get_branch("rebase-merge/onto")?;
            return Ok(true);
        }
        Ok(false)
    }

    fn check_bisect(&mut self) -> Result<()> {
        if exists(&self.repository.git_dir.join("BISECT_LOG")) {
            self.state.bisect_in_progress = true;
            self.state.bisecting_from = self.get_branch("BISECT_START")?;
        }
        Ok(())
    }

    fn get_branch(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let Ok(text) = fs::read(self.repository.git_dir.join(path)) else { return Ok(None) };
        let mut end = text.len();
        while end > 0 && text[end - 1] == b'\n' {
            end -= 1;
        }
        let text = &text[..end];
        if text.is_empty() {
            return Ok(None);
        }
        if let Some(rest) = text.strip_prefix(b"refs/heads/") {
            return Ok(Some(rest.to_vec()));
        }
        if text.starts_with(b"refs/") {
            return Ok(Some(text.to_vec()));
        }
        if let Some(oid) = Oid::from_hex(self.hash(), text) {
            return Ok(Some(self.abbreviate(&oid, 7)?));
        }
        if text == b"detached HEAD" {
            return Ok(None);
        }
        Ok(Some(text.to_vec()))
    }

    pub fn abbreviate(&self, oid: &Oid, min: usize) -> Result<Vec<u8>> {
        let directory = self.repository.git_dir.as_path();
        let names = ObjectNames::new(
            self.repository,
            self.environment,
            directory,
            self.refs,
            self.odb,
        );
        names.abbreviate(oid, Some(min))
    }

    fn last_replay_command(&self) -> Result<Option<ReplayAction>> {
        let path = self.repository.git_dir.join("sequencer/todo");
        let Ok(text) = fs::read(path) else { return Ok(None) };
        let mut start = 0usize;
        while start < text.len() && matches!(text[start], b' ' | b'\t' | b'\r' | b'\n') {
            start += 1;
        }
        let rest = &text[start..];
        let is_command = |word: &[u8]| {
            rest.starts_with(word) && rest.get(word.len()).is_some_and(|&b| b == b' ' || b == b'\t')
        };
        if is_command(b"pick") {
            Ok(Some(ReplayAction::Pick))
        } else if is_command(b"revert") {
            Ok(Some(ReplayAction::Revert))
        } else {
            Ok(None)
        }
    }

    fn get_detached_from(&mut self) -> Result<()> {
        let Some(log) = self.refs.reflog(b"HEAD")? else { return Ok(()) };
        let mut found: Option<(Vec<u8>, Oid)> = None;
        for entry in log.entries.iter().rev() {
            let Some(rest) = entry.message.strip_prefix(b"checkout: moving from ") else { continue };
            let Some(at) = rest.windows(4).position(|window| window == b" to ") else { continue };
            let mut target = rest[at + 4..].to_vec();
            if let Some(nl) = target.iter().position(|&b| b == b'\n') {
                target.truncate(nl);
            }
            if target == b"HEAD" {
                target = self.abbreviate(&entry.new, 7)?;
            }
            found = Some((target, entry.new));
            break;
        }
        let Some((target, noid)) = found else { return Ok(()) };
        let directory = self.repository.git_dir.as_path();
        let names = ObjectNames::new(
            self.repository,
            self.environment,
            directory,
            self.refs,
            self.odb,
        )
        .without_id_warnings();
        let candidates = if target.contains(&b'{') {
            Vec::new()
        } else {
            names.dwim_ref(&target)?
        };
        let mut resolved: Option<Vec<u8>> = None;
        if candidates.len() == 1 {
            let (refname, oid) = &candidates[0];
            let matches = *oid == noid || {
                match self.odb.read_peeled(oid, ObjectKind::Commit) {
                    Ok(Some((commit, _))) => commit == noid,
                    _ => false,
                }
            };
            if matches {
                let mut from = refname.as_slice();
                if let Some(rest) = from.strip_prefix(b"refs/tags/") {
                    from = rest;
                } else if let Some(rest) = from.strip_prefix(b"refs/remotes/") {
                    from = rest;
                }
                resolved = Some(from.to_vec());
            }
        }
        self.state.detached_from =
            Some(resolved.unwrap_or(self.abbreviate(&noid, 7)?));
        self.state.detached_oid = Some(noid);
        self.state.detached_at = matches!(self.refs.resolve(b"HEAD")?, Resolution::Found { oid, .. } if oid == noid);
        Ok(())
    }

    fn check_sparse_checkout(&mut self, index: &Index) {
        let apply = self
            .repository
            .config
            .flag("core.sparsecheckout")
            .ok()
            .flatten()
            .unwrap_or(false)
            || crate::sparse::sparse_checkout_file(self.repository).exists();
        if !apply || index.entries().is_empty() {
            self.state.sparse_checkout_percentage = SPARSE_CHECKOUT_DISABLED;
            return;
        }
        if index.is_sparse() {
            self.state.sparse_checkout_percentage = SPARSE_CHECKOUT_SPARSE_INDEX;
            return;
        }
        let skip = index.entries().iter().filter(|entry| entry.skip_worktree).count();
        let total = index.entries().len();
        self.state.sparse_checkout_percentage = 100 - (100 * skip as i32) / total as i32;
    }

    pub fn split_commit_in_progress(&self, workdir_dirty: bool) -> bool {
        if (self.amend || self.nowarn || !workdir_dirty)
            || self.branch.as_deref() != Some(b"HEAD")
        {
            return false;
        }
        let head = match self.refs.read(b"HEAD") {
            Ok(Some(crate::refs::Target::Oid(oid))) => oid,
            _ => return false,
        };
        let orig_head = match self.refs.read(b"ORIG_HEAD") {
            Ok(Some(crate::refs::Target::Oid(oid))) => oid,
            _ => return false,
        };
        let read_line = |name: &str| -> Option<Vec<u8>> {
            let text = fs::read(self.repository.git_dir.join("rebase-merge").join(name)).ok()?;
            let end = text.iter().position(|&b| b == b'\n').unwrap_or(text.len());
            Some(text[..end].to_vec())
        };
        let amend = read_line("amend");
        let orig = read_line("orig-head");
        match (amend, orig) {
            (Some(amend), Some(orig)) => {
                let amend_hex = amend;
                let orig_hex = orig;
                let head_hex = head.to_string().into_bytes();
                let orig_head_hex = orig_head.to_string().into_bytes();
                if amend_hex == orig_hex {
                    head_hex != amend_hex
                } else {
                    orig_head_hex != orig_hex
                }
            }
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplayAction {
    Pick,
    Revert,
}

fn exists(path: &Path) -> bool {
    fs::metadata(path).is_ok()
}
