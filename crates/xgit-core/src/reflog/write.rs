//! Appending one reflog entry. Upstream leaves this to the ref backend, which writes a
//! reflog-only update in its own format.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use crate::oid::Oid;
use crate::refs::{Refs, UpdateContext};
use crate::repository::Repository;
use crate::Result;

/// Upstream `is_root_ref_syntax`.
fn is_root_syntax(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().all(|&byte| byte.is_ascii_uppercase() || byte == b'-' || byte == b'_')
}

/// Upstream `is_pseudo_ref`.
pub fn is_pseudo(name: &[u8]) -> bool {
    matches!(name, b"FETCH_HEAD" | b"MERGE_HEAD")
}

/// Upstream `is_root_ref`.
pub fn is_root_ref(name: &[u8]) -> bool {
    const IRREGULAR: [&[u8]; 6] =
        [b"HEAD", b"AUTO_MERGE", b"BISECT_EXPECTED_REV", b"NOTES_MERGE_PARTIAL", b"NOTES_MERGE_REF", b"MERGE_AUTOSTASH"];
    is_root_syntax(name)
        && !is_pseudo(name)
        && (name.ends_with(b"_HEAD") || IRREGULAR.contains(&name))
}

/// Upstream `is_per_worktree_ref`.
fn is_per_worktree(name: &[u8]) -> bool {
    [&b"refs/worktree/"[..], b"refs/bisect/", b"refs/rewritten/"].iter().any(|prefix| name.starts_with(prefix))
}

/// The files backend path of `name`'s log, and the name below `logs/`.
fn files_log_path(repository: &Repository, name: &[u8]) -> Result<PathBuf> {
    let (own, shared) = repository.ref_directories()?;
    let (root, bare) = if let Some(rest) = name.strip_prefix(b"worktrees/") {
        if let Some(slash) = rest.iter().position(|&byte| byte == b'/') {
            let bare = &rest[slash + 1..];
            if is_root_syntax(bare) || is_per_worktree(bare) {
                (shared.join("worktrees").join(OsStr::from_bytes(&rest[..slash])), bare)
            } else {
                (shared.clone(), name)
            }
        } else {
            (shared.clone(), name)
        }
    } else if let Some(bare) = name.strip_prefix(b"main-worktree/") {
        if is_root_syntax(bare) || is_per_worktree(bare) {
            (shared.clone(), bare)
        } else {
            (shared.clone(), name)
        }
    } else if is_root_syntax(name) || is_per_worktree(name) {
        (own, name)
    } else {
        (shared, name)
    };
    Ok(root.join("logs").join(OsStr::from_bytes(bare)))
}

/// Appends one entry to `name`'s reflog, as `git reflog write` does.
pub fn append(
    refs: &Refs,
    context: &UpdateContext<'_>,
    name: &[u8],
    old: Oid,
    new: Oid,
    message: &[u8],
) -> Result<()> {
    refs.append_reflog(name, old, new, message, context)
}

/// The log path without opening a [`Refs`], for callers that already hold the repository.
pub fn files_path(repository: &Repository, name: &[u8]) -> Result<PathBuf> {
    files_log_path(repository, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_refs_follow_upstream() {
        for good in [&b"HEAD"[..], b"ROOT_REF_HEAD", b"ORIG_HEAD", b"AUTO_MERGE"] {
            assert!(is_root_ref(good), "{}", good.escape_ascii());
        }
        assert!(!is_root_ref(b"FETCH_HEAD"));
        assert!(!is_root_ref(b"FOO"));
    }
}
