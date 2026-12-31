//! Worktree paths, `HEAD` resolution and detached-HEAD descriptions.

use std::fs;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::refs::{Target};

use super::Workspace;

/// The full ref name that `HEAD` currently resolves to, or `None` when it is unborn or broken.
pub fn resolve_head(workspace: &Workspace) -> Option<Vec<u8>> {
    let refs = workspace.refs();
    let mut current = b"HEAD".to_vec();
    for _ in 0..5 {
        let target = refs.read(&current).ok()??;
        match target {
            Target::Oid(oid) => {
                if oid.is_null() {
                    return None;
                }
                return Some(current);
            }
            Target::Symbolic(next) => current = next,
            Target::Broken => return None,
        }
    }
    None
}

fn worktree_head_ref(refs: &crate::refs::Refs, name: &[u8]) -> Option<Vec<u8>> {
    match refs.read(name).ok()?? {
        Target::Symbolic(target) => Some(target),
        _ => None,
    }
}

/// Upstream `get_linked_worktree`: the worktree path from its `gitdir` file, relative to
/// the `worktrees/<id>` directory when not absolute.
fn linked_worktree_path(gitdir_file: &Path) -> Option<PathBuf> {
    let text = fs::read(gitdir_file).ok()?;
    let line = text.split(|&byte| byte == b'\n').next()?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let path = line.strip_suffix(b"/.git").unwrap_or(line);
    let raw = PathBuf::from(std::ffi::OsStr::from_bytes(path));
    if raw.is_absolute() {
        return Some(raw);
    }
    let joined = gitdir_file.parent()?.join(raw);
    Some(fs::canonicalize(&joined).unwrap_or(joined))
}

pub(super) fn read_worktrees(workspace: &Workspace) -> Vec<(Vec<u8>, PathBuf)> {
    let repository = workspace.repository;
    let refs = workspace.refs();
    let mut entries = Vec::new();
    let common = &repository.common_dir;
    if let Some(main_root) = main_worktree_path(repository, common)
        && let Some(head) = worktree_head_ref(refs, b"main-worktree/HEAD")
    {
        entries.push((head, main_root));
    }
    let linked = common.join("worktrees");
    if let Ok(read) = fs::read_dir(&linked) {
        for entry in read.flatten() {
            let id = entry.file_name().into_vec();
            let mut name = b"worktrees/".to_vec();
            name.extend_from_slice(&id);
            name.extend_from_slice(b"/HEAD");
            let Some(head) = worktree_head_ref(refs, &name) else { continue };
            let dir = entry.path();
            if let Some(path) = linked_worktree_path(&dir.join("gitdir")) {
                entries.push((head, path));
            }
        }
    }
    entries
}

fn main_worktree_path(repository: &crate::repository::Repository, common: &Path) -> Option<PathBuf> {
    if repository.git_dir == repository.common_dir {
        return repository.work_tree.clone();
    }
    if common.file_name().is_some_and(|name| name.as_bytes() == b".git") {
        return common.parent().map(Path::to_path_buf);
    }
    None
}

pub fn worktree_path(workspace: &Workspace, refname: &[u8], kind: u32) -> Vec<u8> {
    if kind & super::FILTER_REFS_BRANCHES == 0 {
        return Vec::new();
    }
    for (head, path) in workspace.worktree_entries() {
        if head == refname {
            return path.as_os_str().as_bytes().to_vec();
        }
    }
    Vec::new()
}

/// Upstream `get_head_description`.
pub fn head_description(workspace: &Workspace) -> Vec<u8> {
    let repository = workspace.repository;
    let git_dir = &repository.git_dir;
    if git_dir.join("rebase-merge").is_dir() || git_dir.join("rebase-apply").is_dir() {
        let branch = fs::read(git_dir.join("rebase-merge/head-name"))
            .or_else(|_| fs::read(git_dir.join("rebase-apply/head-name")))
            .ok()
            .and_then(|text| {
                let line = text.split(|&byte| byte == b'\n').next().unwrap_or_default().to_vec();
                line.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec)
            });
        return match branch {
            Some(branch) => [b"(no branch, rebasing ".as_slice(), &branch, b")"].concat(),
            None => b"(no branch, rebasing detached HEAD)".to_vec(),
        };
    }
    if git_dir.join("BISECT_LOG").exists() {
        return b"(no branch, bisect started on HEAD)".to_vec();
    }
    if let Some(detached) = detached_from(workspace) {
        let at = detached_at(workspace);
        let prefix: &[u8] = if at { b"(HEAD detached at " } else { b"(HEAD detached from " };
        return [prefix, &detached, b")"].concat();
    }
    b"(no branch)".to_vec()
}

fn detached_from(workspace: &Workspace) -> Option<Vec<u8>> {
    use crate::refs::Resolution;
    match workspace.refs().resolve(b"HEAD").ok()? {
        Resolution::Found { name, .. } if name == b"HEAD" => {}
        _ => return None,
    }
    let log = workspace.refs().reflog(b"HEAD").ok()??;
    let last = log.entries.last()?;
    let message = last.message.as_slice();
    let rest = message.strip_prefix(b"checkout: moving from ")?;
    let end = rest.windows(4).position(|window| window == b" to ")?;
    Some(rest[..end].to_vec())
}

fn detached_at(workspace: &Workspace) -> bool {
    let Ok(Some(log)) = workspace.refs().reflog(b"HEAD") else { return false };
    log.entries
        .last()
        .is_some_and(|entry| entry.message.starts_with(b"checkout: moving from "))
}
