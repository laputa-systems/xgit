//! `HEAD` descriptions for a detached head. Ported from `get_head_description`,
//! `wt_status_get_state` and `wt_status_get_detached_from`.

use std::fs;
use std::path::Path;

use crate::oid::Oid;
use crate::reflog::Reflog;
use crate::refs::Resolution;
use crate::reffilter::Workspace;
use crate::Result;

fn trimmed(text: &[u8]) -> &[u8] {
    let mut end = text.len();
    while end > 0 && text[end - 1] == b'\n' {
        end -= 1;
    }
    &text[..end]
}

fn abbreviate(workspace: &Workspace<'_>, oid: &Oid) -> Vec<u8> {
    let hex = format!("{oid}");
    let least = 7;
    if least >= hex.len() {
        return hex.into_bytes();
    }
    let digits = workspace
        .odb()
        .unique_digits(oid, least)
        .unwrap_or(least)
        .clamp(least, hex.len());
    hex.as_bytes()[..digits].to_vec()
}

/// Upstream `get_branch`: the branch a state file names, resolving full refs and ids the
/// way the description uses them.
fn get_branch(workspace: &Workspace<'_>, git_dir: &Path, relative: &str) -> Option<Vec<u8>> {
    let text = fs::read(git_dir.join(relative)).ok()?;
    let value = trimmed(&text);
    if value.is_empty() {
        return None;
    }
    if let Some(branch) = value.strip_prefix(b"refs/heads/") {
        return Some(branch.to_vec());
    }
    if value.starts_with(b"refs/") {
        return Some(value.to_vec());
    }
    let hash = workspace.hash();
    if value.len() == hash.hex_len()
        && let Some(oid) = Oid::from_hex(hash, value)
    {
        return Some(abbreviate(workspace, &oid));
    }
    if value == b"detached HEAD" {
        return None;
    }
    Some(value.to_vec())
}

struct Grabbed {
    target: Vec<u8>,
    oid: Oid,
}

fn grab_1st_switch(workspace: &Workspace<'_>, log: &Reflog) -> Option<Grabbed> {
    for entry in log.entries.iter().rev() {
        let Some(rest) = entry.message.strip_prefix(b"checkout: moving from ") else { continue };
        let Some(at) = rest.windows(4).position(|window| window == b" to ") else { continue };
        let raw = &rest[at + 4..];
        let end = raw.iter().position(|&byte| byte == b'\n').unwrap_or(raw.len());
        let mut target = raw[..end].to_vec();
        if target == b"HEAD" {
            target = abbreviate(workspace, &entry.new);
        }
        return Some(Grabbed { target, oid: entry.new });
    }
    None
}

struct Detached {
    from: Option<Vec<u8>>,
    at: bool,
}

fn detached_from(workspace: &Workspace<'_>) -> Result<Detached> {
    let Some(log) = workspace.refs().reflog(b"HEAD")? else {
        return Ok(Detached { from: None, at: false });
    };
    let Some(grabbed) = grab_1st_switch(workspace, &log) else {
        return Ok(Detached { from: None, at: false });
    };
    let mut from = None;
    let names = workspace.names();
    let found = names.dwim_ref(&grabbed.target)?;
    if found.len() == 1 {
        let (refname, oid) = &found[0];
        let peeled = workspace.peel_to_commit(*oid, true)?;
        if *oid == grabbed.oid || peeled == Some(grabbed.oid) {
            let mut name: &[u8] = refname;
            if let Some(stripped) = name.strip_prefix(b"refs/tags/") {
                name = stripped;
            } else if let Some(stripped) = name.strip_prefix(b"refs/remotes/") {
                name = stripped;
            }
            from = Some(name.to_vec());
        }
    }
    let from = from.unwrap_or_else(|| abbreviate(workspace, &grabbed.oid));
    let at = matches!(
        workspace.refs().resolve(b"HEAD")?,
        Resolution::Found { oid, .. } if oid == grabbed.oid
    );
    Ok(Detached { from: Some(from), at })
}

/// Upstream `get_head_description`.
pub(crate) fn description(workspace: &Workspace<'_>) -> Result<Vec<u8>> {
    let git_dir = &workspace.repository.git_dir;
    let detached = detached_from(workspace)?;

    let rebase_apply = git_dir.join("rebase-apply");
    let rebase_merge = git_dir.join("rebase-merge");
    let mut rebasing: Option<Option<Vec<u8>>> = None;
    if rebase_apply.exists() {
        if !rebase_apply.join("applying").exists() {
            rebasing = Some(get_branch(workspace, git_dir, "rebase-apply/head-name"));
        }
    } else if rebase_merge.exists() {
        rebasing = Some(get_branch(workspace, git_dir, "rebase-merge/head-name"));
    }

    let mut out = Vec::new();
    if let Some(branch) = rebasing {
        out.extend_from_slice(b"(no branch, rebasing ");
        match branch {
            Some(name) => out.extend_from_slice(&name),
            None => {
                out.extend_from_slice(b"detached HEAD ");
                match &detached.from {
                    Some(from) => out.extend_from_slice(from),
                    None => out.extend_from_slice(b"(null)"),
                }
            }
        }
        out.push(b')');
        return Ok(out);
    }
    if git_dir.join("BISECT_LOG").is_file() {
        out.extend_from_slice(b"(no branch, bisect started on ");
        match get_branch(workspace, git_dir, "BISECT_START") {
            Some(start) => out.extend_from_slice(&start),
            None => out.extend_from_slice(b"(null)"),
        }
        out.push(b')');
        return Ok(out);
    }
    if let Some(from) = &detached.from {
        if detached.at {
            out.extend_from_slice(b"(HEAD detached at ");
        } else {
            out.extend_from_slice(b"(HEAD detached from ");
        }
        out.extend_from_slice(from);
        out.push(b')');
        return Ok(out);
    }
    out.extend_from_slice(b"(no branch)");
    Ok(out)
}
