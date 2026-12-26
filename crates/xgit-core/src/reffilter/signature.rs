//! Commit signature checks for `%(signature)` atoms.
//!
//! Verification goes through the shared gpg module, as upstream `commit.c` does.

use crate::gpg;
use crate::odb::Notices;
use crate::Result;

use super::Workspace;

pub use crate::gpg::{SignatureCheck, TrustLevel};

/// Checks the signature header of a commit object. Upstream `verify_commit_buffer`.
pub fn check_commit_signature(workspace: &Workspace, content: &[u8]) -> Result<SignatureCheck> {
    let notices = Notices::default();
    let check = gpg::check_commit_signature(
        content,
        workspace.hash(),
        &workspace.repository.config,
        workspace.environment,
        &notices,
    )?;
    let mut rendered = Vec::new();
    let _ = notices.write_to(&mut rendered);
    for line in rendered.split(|&byte| byte == b'\n') {
        if !line.is_empty() {
            workspace.diagnostic(line.to_vec());
        }
    }
    Ok(check)
}
