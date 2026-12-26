//! Worktrees as `branch` sees them: which branches are checked out, being rebased or being
//! bisected, and moving another worktree's `HEAD` when a branch is renamed.
//!
//! Ported from upstream `worktree.c`, `wt-status.c` and the worktree part of `branch.c`.

use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::oid::{HashKind, Oid};
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, SymbolicPolicy, Target, UpdateContext};
use crate::repository::Repository;
use crate::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckoutKind {
    Checkout,
    Rebase,
    Bisect,
    UpdateRef,
}

#[derive(Clone, Debug)]
pub(crate) struct CheckedOut {
    pub refname: Vec<u8>,
    pub path: Vec<u8>,
    pub kind: CheckoutKind,
}

#[derive(Clone, Debug)]
pub(crate) struct Worktree {
    pub path: Vec<u8>,
    pub git_dir: PathBuf,
    pub is_bare: bool,
    pub head_ref: Option<Vec<u8>>,
    pub head_oid: Oid,
    pub detached: bool,
}

fn strip_newline(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &bytes[..end]
}

fn head_info(repository: &Repository, dir: &Path, hash: HashKind) -> (Option<Vec<u8>>, Oid, bool) {
    let refs = match crate::worktree::worktree_refs(repository, dir) {
        Ok(refs) => refs,
        Err(_) => return (None, Oid::null(hash), false),
    };
    let mut name = b"HEAD".to_vec();
    let mut is_symref = false;
    for _ in 0..5 {
        match refs.read(&name) {
            Ok(Some(Target::Symbolic(next))) => {
                if !crate::refname::check_refname_format(
                    &next,
                    crate::refname::RefNameOptions { allow_onelevel: true, refspec_pattern: false },
                ) {
                    return (None, Oid::null(hash), false);
                }
                is_symref = true;
                name = next;
            }
            Ok(Some(Target::Oid(oid))) => {
                return if is_symref { (Some(name), oid, false) } else { (None, oid, true) };
            }
            Ok(Some(Target::Broken)) => return (None, Oid::null(hash), false),
            Ok(None) => {
                if is_symref {
                    return (Some(name), Oid::null(hash), false);
                }
                let detached = name == b"HEAD";
                return (None, Oid::null(hash), detached);
            }
            Err(_) => return (None, Oid::null(hash), false),
        }
    }
    (None, Oid::null(hash), false)
}

fn worktree_config_bare(worktree_config: &Path) -> bool {
    let mut bare = false;
    if let Ok(text) = fs::read(worktree_config) {
        let (entries, _) = crate::config::parse_text(&text);
        for entry in entries.into_iter().rev() {
            if entry.key == b"core.bare" {
                if let Some(value) = entry.value
                    && let Some(flag) = crate::config::parse_bool(&value)
                {
                    bare = flag;
                }
                break;
            }
        }
    }
    bare
}

fn canonical_or(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn read_worktrees(repository: &Repository, _refs: &Refs) -> Result<Vec<Worktree>> {
    let hash = repository.format.hash;
    let common = &repository.common_dir;
    let current_git_dir = canonical_or(&repository.git_dir);
    let mut entries = Vec::new();

    let mut main_path = common.as_os_str().as_bytes().to_vec();
    if main_path.ends_with(b"/.git") {
        main_path.truncate(main_path.len() - b"/.git".len());
    }
    let main_git_dir = common.clone();
    let is_current = canonical_or(&main_git_dir) == current_git_dir;
    let worktree_config = common.join("config.worktree");
    let main_bare = repository.is_bare()
        || repository.config.flag("core.bare")? == Some(true)
        || (!is_current && worktree_config_bare(&worktree_config));
    let (head_ref, head_oid, main_detached) = head_info(repository, common, hash);
    entries.push(Worktree {
        path: main_path,
        git_dir: main_git_dir,
        is_bare: main_bare,
        head_ref,
        head_oid,
        detached: main_detached,
    });

    let linked = common.join("worktrees");
    if let Ok(read) = fs::read_dir(&linked) {
        for entry in read.flatten() {
            let id = entry.file_name().as_os_str().as_bytes().to_vec();
            let dir = entry.path();
            let Ok(gitdir_text) = fs::read(dir.join("gitdir")) else { continue };
            let raw = strip_newline(&gitdir_text);
            if raw.is_empty() {
                continue;
            }
            let mut path = PathBuf::from(std::ffi::OsStr::from_bytes(raw));
            if !path.is_absolute() {
                path = linked.join(std::ffi::OsStr::from_bytes(&id)).join(path);
            }
            if path
                .file_name()
                .is_some_and(|name| name.as_bytes() == b".git")
            {
                path = path.parent().map(Path::to_path_buf).unwrap_or(path);
            }
            let (head_ref, head_oid, detached) = head_info(repository, &dir, hash);
            entries.push(Worktree {
                path: path.as_os_str().as_bytes().to_vec(),
                git_dir: dir,
                is_bare: false,
                head_ref,
                head_oid,
                detached,
            });
        }
    }
    Ok(entries)
}

/// Upstream `get_branch`: the branch name a state file names, or `None`.
fn state_branch(git_dir: &Path, relative: &str) -> Option<Vec<u8>> {
    let text = fs::read(git_dir.join(relative)).ok()?;
    let mut value = strip_newline(&text);
    while value.ends_with(b"\n") {
        value = &value[..value.len() - 1];
    }
    if value.is_empty() {
        return None;
    }
    if let Some(branch) = value.strip_prefix(b"refs/heads/") {
        return Some(branch.to_vec());
    }
    if value.starts_with(b"refs/") {
        return Some(value.to_vec());
    }
    if value == b"detached HEAD" {
        return None;
    }
    Some(value.to_vec())
}

fn rebase_branch(wt: &Worktree) -> Option<Vec<u8>> {
    if wt.git_dir.join("rebase-apply").exists() {
        if wt.git_dir.join("rebase-apply/applying").exists() {
            return None;
        }
        return state_branch(&wt.git_dir, "rebase-apply/head-name");
    }
    if wt.git_dir.join("rebase-merge").exists() {
        return state_branch(&wt.git_dir, "rebase-merge/head-name");
    }
    None
}

fn bisect_branch(wt: &Worktree) -> Option<Vec<u8>> {
    if !wt.git_dir.join("BISECT_LOG").exists() {
        return None;
    }
    state_branch(&wt.git_dir, "BISECT_START")
}

fn update_refs(git_dir: &Path) -> Vec<Vec<u8>> {
    let Ok(text) = fs::read(git_dir.join("rebase-merge/update-refs")) else { return Vec::new() };
    let mut lines = text.split(|&byte| byte == b'\n');
    let mut found = Vec::new();
    while let Some(name) = lines.next() {
        let Some(_before) = lines.next() else { break };
        let Some(_after) = lines.next() else { break };
        if !name.is_empty() {
            found.push(name.to_vec());
        }
    }
    found
}

pub(crate) fn checked_out(worktrees: &[Worktree]) -> Vec<CheckedOut> {
    let mut entries = Vec::new();
    for wt in worktrees.iter().filter(|wt| !wt.is_bare) {
        if let Some(head_ref) = &wt.head_ref {
            entries.push(CheckedOut {
                refname: head_ref.clone(),
                path: wt.path.clone(),
                kind: CheckoutKind::Checkout,
            });
        }
        if let Some(branch) = rebase_branch(wt) {
            entries.push(CheckedOut {
                refname: [b"refs/heads/".as_slice(), &branch].concat(),
                path: wt.path.clone(),
                kind: CheckoutKind::Rebase,
            });
        }
        if let Some(branch) = bisect_branch(wt) {
            entries.push(CheckedOut {
                refname: [b"refs/heads/".as_slice(), &branch].concat(),
                path: wt.path.clone(),
                kind: CheckoutKind::Bisect,
            });
        }
        for name in update_refs(&wt.git_dir) {
            entries.push(CheckedOut {
                refname: name,
                path: wt.path.clone(),
                kind: CheckoutKind::UpdateRef,
            });
        }
    }
    entries
}

pub(crate) fn find_checked_out<'a>(entries: &'a [CheckedOut], refname: &[u8]) -> Option<&'a CheckedOut> {
    entries.iter().rev().find(|entry| entry.refname == refname)
}

pub(crate) fn find_bisecting<'a>(entries: &'a [CheckedOut], refname: &[u8]) -> Option<&'a CheckedOut> {
    entries
        .iter()
        .rev()
        .find(|entry| entry.refname == refname && entry.kind == CheckoutKind::Bisect)
}

fn being_rebased(wt: &Worktree, target_full: &[u8]) -> bool {
    if !wt.detached {
        return false;
    }
    let Some(short) = target_full.strip_prefix(b"refs/heads/") else { return false };
    if wt.git_dir.join("rebase-apply/applying").exists() {
        return false;
    }
    if !wt.git_dir.join("rebase-apply").exists() && !wt.git_dir.join("rebase-merge").exists() {
        return false;
    }
    rebase_branch(wt).is_some_and(|branch| branch == short)
}

fn being_bisected(wt: &Worktree, target_full: &[u8]) -> bool {
    if !wt.detached {
        return false;
    }
    let Some(short) = target_full.strip_prefix(b"refs/heads/") else { return false };
    bisect_branch(wt).is_some_and(|branch| branch == short)
}

/// Upstream `reject_rebase_or_bisect_branch`: `Err` carries the fatal message.
pub(crate) fn reject_rebased_or_bisected(worktrees: &[Worktree], target_full: &[u8]) -> Result<()> {
    for wt in worktrees {
        if !wt.detached {
            continue;
        }
        if being_rebased(wt, target_full) {
            return Err(crate::Error::fatal([
                b"branch ".as_slice(),
                target_full,
                b" is being rebased at ",
                &wt.path,
            ]
            .concat()));
        }
        if being_bisected(wt, target_full) {
            return Err(crate::Error::fatal([
                b"branch ".as_slice(),
                target_full,
                b" is being bisected at ",
                &wt.path,
            ]
            .concat()));
        }
    }
    Ok(())
}

/// Moves every worktree's `HEAD` that points at `oldref` to `newref`. Returns false after
/// reporting each failure, as `replace_each_worktree_head_symref` returns non-zero.
fn worktree_repository(repository: &Repository, wt: &Worktree) -> Repository {
    let work_tree = if wt.is_bare {
        None
    } else {
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(&wt.path)))
    };
    Repository {
        git_dir: wt.git_dir.clone(),
        common_dir: repository.common_dir.clone(),
        work_tree,
        worktree_config_is_bogus: repository.worktree_config_is_bogus,
        format: repository.format.clone(),
        config: repository.config.clone(),
        setup: repository.setup.clone(),
    }
}

pub(crate) fn replace_worktree_heads(
    context: &UpdateContext<'_>,
    worktrees: &[Worktree],
    oldref: &[u8],
    newref: &[u8],
    logmsg: &[u8],
    err: &mut dyn std::io::Write,
) -> Result<bool> {
    let mut ok = true;
    for wt in worktrees {
        if wt.detached {
            continue;
        }
        let Some(head_ref) = &wt.head_ref else { continue };
        if head_ref.as_slice() != oldref {
            continue;
        }
        let repository = worktree_repository(context.repository, wt);
        let refs = Refs::open(&repository)?;
        let update = RefUpdate {
            name: b"HEAD".to_vec(),
            new: Some(NewValue::Symbolic(newref.to_vec())),
            old: Some(OldValue::Symbolic(oldref.to_vec())),
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: logmsg.to_vec(),
        };
        if refs.update(vec![update], context).is_err() {
            ok = false;
            let mut text = b"error: HEAD of working tree ".to_vec();
            text.extend_from_slice(&wt.path);
            text.extend_from_slice(b" is not updated\n");
            let _ = err.write_all(&text);
        }
    }
    Ok(ok)
}
