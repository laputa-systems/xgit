//! Branch, upstream tracking and ahead/behind information, ported from `remote.c`.

use crate::config::Config;
use crate::object::ObjectKind;
use crate::object_name::ObjectNames;
use crate::oid::Oid;
use crate::refs::{Refs, Resolution};
use crate::refspec::Refspec;
use crate::revwalk::{Revision, SYMMETRIC_LEFT};
use crate::Result;

use super::{AheadBehind, Status};

#[derive(Clone, Debug)]
pub struct TrackingInfo {
    /// The full upstream ref name, when configured and mapped.
    pub base: Option<Vec<u8>>,
    /// -1 gone, 0 same, 1 different.
    pub status: i32,
    pub ahead: i32,
    pub behind: i32,
}

fn branch_entry<'a>(config: &'a Config, branch: &[u8], variable: &[u8]) -> Option<&'a crate::config::Entry> {
    let prefix = [b"branch.".as_slice(), branch, b".".as_slice()].concat();
    let key = [prefix.as_slice(), variable].concat();
    config.entries().iter().rev().find(|entry| entry.key == key)
}

fn branch_entries<'a>(config: &'a Config, branch: &[u8], variable: &[u8]) -> Vec<&'a crate::config::Entry> {
    let prefix = [b"branch.".as_slice(), branch, b".".as_slice()].concat();
    let key = [prefix.as_slice(), variable].concat();
    config.entries().iter().filter(|entry| entry.key == key).collect()
}

fn remote_entries<'a>(config: &'a Config, remote: &[u8]) -> Vec<&'a crate::config::Entry> {
    config
        .entries()
        .iter()
        .filter(|entry| {
            entry.key.starts_with(b"remote.")
                && entry.key.ends_with(b".fetch")
                && entry.key.get(7..7 + remote.len()) == Some(remote)
                && entry.key.get(7 + remote.len()) == Some(&b'.')
                && entry.key.len() == 7 + remote.len() + 1 + b"fetch".len()
        })
        .collect()
}

/// Upstream `branch_get_upstream`: the full remote-tracking ref for `branch`, if any.
pub fn branch_upstream(
    repository: &crate::repository::Repository,
    environment: &crate::environment::Environment,
    refs: &Refs,
    odb: &crate::odb::Odb,
    branch: &[u8],
) -> Result<Option<Vec<u8>>> {
    let config = &repository.config;
    let Some(remote_entry) = branch_entry(config, branch, b"remote") else { return Ok(None) };
    let remote = remote_entry.string()?.to_vec();
    let merges = branch_entries(config, branch, b"merge");
    let Some(first) = merges.first() else { return Ok(None) };
    let src = first.string()?.to_vec();
    if remote == b"." {
        let directory = repository.git_dir.as_path();
        let names = ObjectNames::new(repository, environment, directory, refs, odb).without_id_warnings();
        let found = names.dwim_ref(&src)?;
        if found.len() == 1 {
            return Ok(Some(found[0].0.clone()));
        }
        return Ok(Some(src));
    }
    let mut spec = Refspec::new_fetch(odb.hash());
    for entry in remote_entries(config, &remote) {
        spec.append(entry.string()?)?;
    }
    let mut query = crate::refspec::RefspecItem::query(Some(src), None);
    if spec.find_match(&mut query)? {
        Ok(query.dst)
    } else {
        Ok(None)
    }
}

pub fn stat_tracking_info(
    status: &Status<'_>,
    branch: &[u8],
    abf: AheadBehind,
) -> Result<TrackingInfo> {
    let base = branch_upstream(
        status.repository,
        status.environment,
        status.refs,
        status.odb,
        branch,
    )?;
    let Some(base_ref) = base.clone() else {
        return Ok(TrackingInfo { base: None, status: -1, ahead: 0, behind: 0 });
    };
    let theirs = match status.refs.resolve(&base_ref)? {
        Resolution::Found { oid, .. } => oid,
        _ => return Ok(TrackingInfo { base, status: -1, ahead: 0, behind: 0 }),
    };
    let Some(theirs) = commit_id(status, &theirs)? else {
        return Ok(TrackingInfo { base, status: -1, ahead: 0, behind: 0 });
    };
    let full_branch = [b"refs/heads/".as_slice(), branch].concat();
    let ours_oid = match status.refs.resolve(&full_branch)? {
        Resolution::Found { oid, .. } => oid,
        _ => return Ok(TrackingInfo { base, status: -1, ahead: 0, behind: 0 }),
    };
    let Some(ours) = commit_id(status, &ours_oid)? else {
        return Ok(TrackingInfo { base, status: -1, ahead: 0, behind: 0 });
    };
    if ours == theirs {
        return Ok(TrackingInfo { base, status: 0, ahead: 0, behind: 0 });
    }
    if abf == AheadBehind::Quick {
        return Ok(TrackingInfo { base, status: 1, ahead: 0, behind: 0 });
    }
    let mut ahead = 0i32;
    let mut behind = 0i32;
    let directory = status.repository.git_dir.as_path();
    let mut revision = Revision::new(
        status.odb,
        status.repository,
        status.environment,
        directory,
        status.refs,
        &status.repository.config,
    );
    revision.options_mut().left_right = true;
    let range = format!("{ours}...{theirs}");
    if revision.add_revision_arg(range.as_bytes(), 0)? {
        revision.prepare()?;
        while let Some(commit) = revision.next_commit()? {
            if commit.flags & SYMMETRIC_LEFT != 0 {
                ahead += 1;
            } else {
                behind += 1;
            }
        }
    }
    Ok(TrackingInfo { base, status: 1, ahead, behind })
}

fn commit_id(status: &Status<'_>, oid: &Oid) -> Result<Option<Oid>> {
    let result = status.odb.read_peeled(oid, ObjectKind::Commit)?;
    Ok(result.map(|(oid, _)| oid))
}

pub fn format_tracking_info(
    status: &Status<'_>,
    branch: &[u8],
    abf: AheadBehind,
    show_divergence_advice: bool,
) -> Result<Option<Vec<u8>>> {
    let info = stat_tracking_info(status, branch, abf)?;
    let Some(base_ref) = info.base.clone() else { return Ok(None) };
    let short = status.refs.shorten(&base_ref, false)?;
    let short_str = String::from_utf8_lossy(&short).into_owned();
    let mut out = Vec::new();
    let hints = status.hints;
    if info.status < 0 {
        out.extend_from_slice(
            format!("Your branch is based on '{short_str}', but the upstream is gone.\n").as_bytes(),
        );
        if hints {
            out.extend_from_slice(b"  (use \"git branch --unset-upstream\" to fixup)\n");
        }
        return Ok(Some(out));
    }
    let up_to_date = info.status == 0;
    if up_to_date {
        out.extend_from_slice(format!("Your branch is up to date with '{short_str}'.\n").as_bytes());
    } else if abf == AheadBehind::Quick {
        out.extend_from_slice(
            format!("Your branch and '{short_str}' refer to different commits.\n").as_bytes(),
        );
        if hints {
            out.extend_from_slice(b"  (use \"git status --ahead-behind\" for details)\n");
        }
    } else if info.behind == 0 {
        let noun = if info.ahead == 1 { "commit" } else { "commits" };
        out.extend_from_slice(
            format!(
                "Your branch is ahead of '{short_str}' by {} {noun}.\n",
                info.ahead
            )
            .as_bytes(),
        );
        if hints {
            out.extend_from_slice(b"  (use \"git push\" to publish your local commits)\n");
        }
    } else if info.ahead == 0 {
        let noun = if info.behind == 1 { "commit" } else { "commits" };
        out.extend_from_slice(
            format!(
                "Your branch is behind '{short_str}' by {} {noun}, and can be fast-forwarded.\n",
                info.behind
            )
            .as_bytes(),
        );
        if hints {
            out.extend_from_slice(b"  (use \"git pull\" to update your local branch)\n");
        }
    } else {
        let noun = if info.ahead + info.behind == 1 { "commit" } else { "commits" };
        out.extend_from_slice(
            format!(
                "Your branch and '{short_str}' have diverged,\nand have {} and {} different {noun} each, respectively.\n",
                info.ahead, info.behind
            )
            .as_bytes(),
        );
        if show_divergence_advice && hints {
            out.extend_from_slice(
                b"  (use \"git pull\" if you want to integrate the remote branch with yours)\n",
            );
        }
    }
    Ok(Some(out))
}

/// Short-format tracking line (`## ...`) without the trailing terminator.
pub fn short_tracking_line(status: &Status<'_>, out: &mut Vec<u8>) -> Result<()> {
    let header = status.color(super::HEADER);
    let local = status.color(super::LOCAL_BRANCH);
    let remote = status.color(super::REMOTE_BRANCH);
    status.color_fprintf(out, &header, b"## ");
    let Some(branch) = status.branch.clone() else { return Ok(()) };
    if status.is_initial {
        status.color_fprintf(out, &header, b"No commits yet on ");
    }
    if branch == b"HEAD" {
        let nobranch = status.color(super::NOBRANCH);
        status.color_fprintf(out, &nobranch, b"HEAD (no branch)");
        return Ok(());
    }
    let short = branch.strip_prefix(b"refs/heads/").unwrap_or(&branch);
    status.color_fprintf(out, &local, short);
    let info = stat_tracking_info(status, short, status.ahead_behind_flags)?;
    let Some(base) = info.base.clone() else { return Ok(()) };
    let remote_short = status.refs.shorten(&base, false)?;
    status.color_fprintf(out, &header, b"...");
    status.color_fprintf(out, &remote, &remote_short);
    if info.status == 0 {
        return Ok(());
    }
    status.color_fprintf(out, &header, b" [");
    if info.status < 0 {
        status.color_fprintf(out, &header, b"gone");
    } else if status.ahead_behind_flags == AheadBehind::Quick {
        status.color_fprintf(out, &header, b"different");
    } else if info.ahead == 0 {
        status.color_fprintf(out, &header, b"behind ");
        status.color_fprintf(out, &remote, info.behind.to_string().as_bytes());
    } else if info.behind == 0 {
        status.color_fprintf(out, &header, b"ahead ");
        status.color_fprintf(out, &local, info.ahead.to_string().as_bytes());
    } else {
        status.color_fprintf(out, &header, b"ahead ");
        status.color_fprintf(out, &local, info.ahead.to_string().as_bytes());
        status.color_fprintf(out, &header, b", behind ");
        status.color_fprintf(out, &remote, info.behind.to_string().as_bytes());
    }
    status.color_fprintf(out, &header, b"]");
    Ok(())
}
