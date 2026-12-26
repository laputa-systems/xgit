//! Commit signature checks for `%(signature)` atoms.
//!
//! Verification goes through the shared gpg module, as upstream `commit.c` does.

use crate::gpg::{self, PayloadType};
use crate::odb::Notices;
use crate::Result;

use super::Workspace;

pub use crate::gpg::{SignatureCheck, TrustLevel};

fn parse_signed_by_header(buffer: &[u8], sha256: bool) -> Option<(Vec<u8>, Vec<u8>)> {
    let header: &[u8] = if sha256 { b"gpgsig-sha256" } else { b"gpgsig" };
    let mut payload = Vec::new();
    let mut signature = Vec::new();
    let mut in_signature = false;
    let mut other_signature = false;
    let mut saw_signature = false;
    let mut line_start = 0usize;
    while line_start < buffer.len() {
        let line_end = buffer[line_start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(buffer.len(), |offset| line_start + offset + 1);
        let line = &buffer[line_start..line_end];
        let mut sig: Option<usize> = None;
        if in_signature && line.first() == Some(&b' ') {
            sig = Some(1);
        } else if let Some(rest) = line.strip_prefix(header)
            && rest.first() == Some(&b' ')
        {
            sig = Some(header.len() + 1);
            other_signature = false;
        } else if line.starts_with(b"gpgsig") {
            other_signature = true;
        } else if other_signature && line.first() != Some(&b' ') {
            other_signature = false;
        }
        if let Some(start) = sig {
            signature.extend_from_slice(&line[start..]);
            saw_signature = true;
            in_signature = true;
        } else {
            if line.first() == Some(&b'\n') {
                payload.extend_from_slice(&buffer[line_start..]);
                line_start = buffer.len();
                in_signature = false;
                continue;
            }
            if !other_signature {
                payload.extend_from_slice(line);
            }
            in_signature = false;
        }
        line_start = line_end;
    }
    saw_signature.then_some((payload, signature))
}

/// Checks the signature header of a commit object. Upstream `verify_commit_buffer`.
pub fn check_commit_signature(workspace: &Workspace, content: &[u8]) -> Result<SignatureCheck> {
    let mut sigc = SignatureCheck { result: b'N', ..SignatureCheck::default() };
    let sha256 = workspace.hash() == crate::oid::HashKind::Sha256;
    let Some((payload, signature)) = parse_signed_by_header(content, sha256) else {
        return Ok(sigc);
    };
    let settings = gpg::Settings::from_config(&workspace.repository.config, workspace.environment)?;
    sigc.payload = Some(payload);
    sigc.payload_type = PayloadType::Commit;
    let notices = Notices::default();
    let _ = gpg::check_signature(&mut sigc, &signature, &settings, workspace.environment, &notices)?;
    let mut rendered = Vec::new();
    let _ = notices.write_to(&mut rendered);
    for line in rendered.split(|&byte| byte == b'\n') {
        if !line.is_empty() {
            workspace.diagnostic(line.to_vec());
        }
    }
    Ok(sigc)
}
