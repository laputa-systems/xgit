//! Copy-on-write checkout for linked worktrees: a verified clone of the source worktree's
//! bytes and metadata that shares extents and falls back to an ordinary checkout when the
//! filesystem cannot clone.
//!
//! Ported from no donor: the xgit native CoW boundary described in `docs/surface.md` S10.

use std::path::Path;

use crate::{Error, Result};

/// Clones `source` to `destination`, verifying bytes and metadata before returning.
///
/// # Errors
///
/// [`Error::Unsupported`] until the native APFS and XFS clone boundary exists.
pub fn clone_worktree(source: &Path, destination: &Path) -> Result<()> {
    let _ = (source, destination);
    Err(Error::unsupported("copy-on-write worktree checkout"))
}
