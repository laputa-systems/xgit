//! Appending one reflog entry. Upstream keeps this in the ref backend, which does not offer a
//! reflog-only update here, so the files layout is written directly.

use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use crate::environment::Environment;
use crate::error::message as error_message;
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::lockfile::{Lock, LockOptions};
use crate::oid::Oid;
use crate::permissions::Sharing;
use crate::repo::create_parents;
use crate::repository::{RefFormat, Repository};
use crate::{Error, Result};

use super::walk::normalize_message;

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

/// Appends one entry to `name`'s reflog, as `git reflog write` does. The files format is the
/// one this writes; the reftable backend has no reflog-only update in [`Refs`].
pub fn append(
    repository: &Repository,
    environment: &Environment,
    name: &[u8],
    old: Oid,
    new: Oid,
    message: &[u8],
) -> Result<()> {
    if repository.format.refs != RefFormat::Files {
        return Err(Error::unsupported("appending a reflog entry with reftable refs"));
    }
    let settings = IdentSettings::from_config(&repository.config)?;
    let committer = ident::committer_info(environment, &settings, IdentFlags::NONE)
        .map_err(ident::report_failure)?;
    let normalized = normalize_message(message);
    let mut line = Vec::new();
    line.extend_from_slice(format!("{old} {new} ").as_bytes());
    line.extend_from_slice(&committer);
    if !normalized.is_empty() {
        line.push(b'\t');
        line.extend_from_slice(&normalized);
    }
    line.push(b'\n');
    let path = files_log_path(repository, name)?;
    let sharing = Sharing::from_config(&repository.config)?;
    create_parents(&path, sharing).map_err(|error| Error::io("unable to create directory for", &path, &error))?;
    let existing = match fs::read(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) if error.kind() == ErrorKind::IsADirectory => {
            let text = "there are still logs under '";
            return Err(Error::fatal(error_message([&text as _, &path.as_path() as _, &"'" as _])));
        }
        Err(error) => return Err(Error::io("unable to append to", &path, &error)),
    };
    let mut lock = Lock::acquire(&path, LockOptions { sharing, ..LockOptions::default() })?;
    lock.write_all(&existing).map_err(|error| Error::io("unable to append to", &path, &error))?;
    lock.write_all(&line).map_err(|error| Error::io("unable to append to", &path, &error))?;
    lock.commit().map_err(|error| Error::io("unable to write reflog", &path, &error))?;
    Ok(())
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
