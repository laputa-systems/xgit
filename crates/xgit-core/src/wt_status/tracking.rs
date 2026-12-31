//! Branch, upstream tracking and ahead/behind information, ported from `remote.c`.

use crate::config::Config;
use crate::error::message;
use crate::object::ObjectKind;
use crate::object_name::ObjectNames;
use crate::odb::Notice;
use crate::oid::Oid;
use crate::refs::{Refs, Resolution};
use crate::refspec::Refspec;
use crate::remote::State;
use crate::revwalk::{Revision, SYMMETRIC_LEFT};
use crate::Result;

use super::{AheadBehind, Status};

/// The repository pieces tracking comparison needs, shared by `status` and `checkout`.
#[derive(Debug)]
pub(crate) struct TrackingContext<'a> {
    pub repository: &'a crate::repository::Repository,
    pub environment: &'a crate::environment::Environment,
    pub refs: &'a Refs,
    pub odb: &'a crate::odb::Odb,
    pub hints: bool,
}

impl<'a> TrackingContext<'a> {
    pub fn from_status(status: &'a Status<'_>) -> Self {
        Self {
            repository: status.repository,
            environment: status.environment,
            refs: status.refs,
            odb: status.odb,
            hints: status.hints,
        }
    }
}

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

enum BranchPair {
    Gone,
    Same,
    Different { ours: i32, theirs: i32 },
}

/// Upstream `stat_branch_pair`: compare the branch with `base` and count the commits on each
/// side.
fn stat_branch_pair(
    context: &TrackingContext<'_>,
    branch: &[u8],
    base: &[u8],
    abf: AheadBehind,
) -> Result<BranchPair> {
    let theirs = match context.refs.resolve(base)? {
        Resolution::Found { oid, .. } => oid,
        _ => return Ok(BranchPair::Gone),
    };
    let Some(theirs) = commit_id(context, &theirs)? else {
        return Ok(BranchPair::Gone);
    };
    let full_branch = [b"refs/heads/".as_slice(), branch].concat();
    let ours_oid = match context.refs.resolve(&full_branch)? {
        Resolution::Found { oid, .. } => oid,
        _ => return Ok(BranchPair::Gone),
    };
    let Some(ours) = commit_id(context, &ours_oid)? else {
        return Ok(BranchPair::Gone);
    };
    if ours == theirs {
        return Ok(BranchPair::Same);
    }
    if abf == AheadBehind::Quick {
        return Ok(BranchPair::Different { ours: 0, theirs: 0 });
    }
    let mut ahead = 0i32;
    let mut behind = 0i32;
    let directory = context.repository.git_dir.as_path();
    let mut revision = Revision::new(
        context.odb,
        context.repository,
        context.environment,
        directory,
        context.refs,
        &context.repository.config,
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
    Ok(BranchPair::Different { ours: ahead, theirs: behind })
}

pub fn stat_tracking_info(
    status: &Status<'_>,
    branch: &[u8],
    abf: AheadBehind,
) -> Result<TrackingInfo> {
    let context = TrackingContext::from_status(status);
    let base = branch_upstream(
        context.repository,
        context.environment,
        context.refs,
        context.odb,
        branch,
    )?;
    let Some(base_ref) = base.clone() else {
        return Ok(TrackingInfo { base: None, status: -1, ahead: 0, behind: 0 });
    };
    match stat_branch_pair(&context, branch, &base_ref, abf)? {
        BranchPair::Gone => Ok(TrackingInfo { base, status: -1, ahead: 0, behind: 0 }),
        BranchPair::Same => Ok(TrackingInfo { base, status: 0, ahead: 0, behind: 0 }),
        BranchPair::Different { ours, theirs } => {
            Ok(TrackingInfo { base, status: 1, ahead: ours, behind: theirs })
        }
    }
}

fn commit_id(context: &TrackingContext<'_>, oid: &Oid) -> Result<Option<Oid>> {
    let result = context.odb.read_peeled(oid, ObjectKind::Commit)?;
    Ok(result.map(|(oid, _)| oid))
}

pub fn format_tracking_info(
    status: &Status<'_>,
    branch: &[u8],
    abf: AheadBehind,
    show_divergence_advice: bool,
) -> Result<Option<Vec<u8>>> {
    format_tracking_info_with(&TrackingContext::from_status(status), branch, abf, show_divergence_advice)
}

pub(crate) fn format_tracking_info_with(
    context: &TrackingContext<'_>,
    branch: &[u8],
    abf: AheadBehind,
    show_divergence_advice: bool,
) -> Result<Option<Vec<u8>>> {
    let mut state_messages = Vec::new();
    let mut state = State::load(context.environment, context.repository, &mut state_messages)?;
    let directory = context.repository.git_dir.as_path();
    let hash = context.repository.format.hash;
    let branch_info = state.branch_get(
        Some(branch),
        context.environment,
        context.repository,
        context.refs,
        context.odb,
        directory,
        hash,
        &mut state_messages,
    )?;
    let upstream_ref = branch_info
        .as_ref()
        .and_then(|info| info.merge.first())
        .and_then(|item| item.dst.clone());
    let push_ref = match &branch_info {
        Some(info) => {
            state.branch_get_push(info, context.environment, context.repository, &mut state_messages)?
        }
        None => None,
    };
    for line in state_messages.split(|&byte| byte == b'\n') {
        if !line.is_empty() {
            context.odb.notices().push(Notice::Plain(line.to_vec()));
        }
    }
    let requested: Vec<Vec<u8>> = match context.repository.config.string("status.comparebranches")? {
        Some(text) => text
            .split(|&byte| byte == b' ')
            .filter(|word| !word.is_empty())
            .map(<[u8]>::to_vec)
            .collect(),
        None => vec![b"@{upstream}".to_vec()],
    };
    let mut emitted: Vec<Vec<u8>> = Vec::new();
    let mut out = Vec::new();
    let mut reported = false;
    for name in &requested {
        let full_ref = if name.eq_ignore_ascii_case(b"@{upstream}") {
            upstream_ref.clone()
        } else if name.eq_ignore_ascii_case(b"@{push}") {
            push_ref.clone()
        } else {
            context.odb.notices().warning(message([
                &"ignoring value '" as _,
                name as _,
                &"' for status.compareBranches, only @{upstream} and @{push} are supported" as _,
            ]));
            None
        };
        let Some(full_ref) = full_ref else { continue };
        if emitted.contains(&full_ref) {
            continue;
        }
        emitted.push(full_ref.clone());
        let short = context.refs.shorten(&full_ref, false)?;
        let is_upstream = upstream_ref.as_deref() == Some(full_ref.as_slice());
        let mut is_push = push_ref.as_deref() == Some(full_ref.as_slice());
        if is_upstream && (push_ref.is_none() || push_ref.as_deref() == upstream_ref.as_deref()) {
            is_push = true;
        }
        let (up_to_date, ours, theirs) = match stat_branch_pair(context, branch, &full_ref, abf)? {
            BranchPair::Gone => {
                if is_upstream {
                    out.extend_from_slice(b"Your branch is based on '");
                    out.extend_from_slice(&short);
                    out.extend_from_slice(b"', but the upstream is gone.\n");
                    if context.hints {
                        out.extend_from_slice(b"  (use \"git branch --unset-upstream\" to fixup)\n");
                    }
                    reported = true;
                }
                continue;
            }
            BranchPair::Same => (true, 0, 0),
            BranchPair::Different { ours, theirs } => (false, ours, theirs),
        };
        if reported {
            out.push(b'\n');
        }
        let mut enable_pull = is_upstream;
        let enable_divergence = show_divergence_advice && is_upstream;
        let mut enable_push = false;
        let mut pull_remote: Option<Vec<u8>> = None;
        let mut pull_branch: Option<Vec<u8>> = None;
        if is_push {
            enable_push = true;
            if upstream_ref.as_deref() == Some(full_ref.as_slice()) {
                enable_pull = true;
            } else {
                let remote = state.pushremote_for_branch_name(Some(branch));
                if let Some(rest) = full_ref.strip_prefix(b"refs/remotes/")
                    && let Some(tail) = rest.strip_prefix(remote.as_slice())
                    && tail.first() == Some(&b'/')
                {
                    pull_remote = Some(remote);
                    pull_branch = Some(tail[1..].to_vec());
                    enable_pull = true;
                }
            }
        }
        if up_to_date {
            out.extend_from_slice(b"Your branch is up to date with '");
            out.extend_from_slice(&short);
            out.extend_from_slice(b"'.\n");
        } else if abf == AheadBehind::Quick {
            out.extend_from_slice(b"Your branch and '");
            out.extend_from_slice(&short);
            out.extend_from_slice(b"' refer to different commits.\n");
            if enable_push && context.hints {
                out.extend_from_slice(b"  (use \"git status --ahead-behind\" for details)\n");
            }
        } else if theirs == 0 {
            let noun: &[u8] = if ours == 1 { b"commit" } else { b"commits" };
            out.extend_from_slice(b"Your branch is ahead of '");
            out.extend_from_slice(&short);
            out.extend_from_slice(b"' by ");
            out.extend_from_slice(ours.to_string().as_bytes());
            out.push(b' ');
            out.extend_from_slice(noun);
            out.extend_from_slice(b".\n");
            if enable_push && context.hints {
                out.extend_from_slice(b"  (use \"git push\" to publish your local commits)\n");
            }
        } else if ours == 0 {
            let noun: &[u8] = if theirs == 1 { b"commit" } else { b"commits" };
            out.extend_from_slice(b"Your branch is behind '");
            out.extend_from_slice(&short);
            out.extend_from_slice(b"' by ");
            out.extend_from_slice(theirs.to_string().as_bytes());
            out.push(b' ');
            out.extend_from_slice(noun);
            out.extend_from_slice(b", and can be fast-forwarded.\n");
            if enable_pull && context.hints {
                match (&pull_remote, &pull_branch) {
                    (Some(remote), Some(pull_branch)) => {
                        out.extend_from_slice(b"  (use \"git pull ");
                        out.extend_from_slice(remote);
                        out.push(b' ');
                        out.extend_from_slice(pull_branch);
                        out.extend_from_slice(b"\" to update your local branch)\n");
                    }
                    _ => out.extend_from_slice(
                        b"  (use \"git pull\" to update your local branch)\n",
                    ),
                }
            }
        } else {
            let noun: &[u8] = if ours + theirs == 1 { b"commit" } else { b"commits" };
            out.extend_from_slice(b"Your branch and '");
            out.extend_from_slice(&short);
            out.extend_from_slice(b"' have diverged,\nand have ");
            out.extend_from_slice(ours.to_string().as_bytes());
            out.extend_from_slice(b" and ");
            out.extend_from_slice(theirs.to_string().as_bytes());
            out.extend_from_slice(b" different ");
            out.extend_from_slice(noun);
            out.extend_from_slice(b" each, respectively.\n");
            if enable_divergence && context.hints {
                match (&pull_remote, &pull_branch) {
                    (Some(remote), Some(pull_branch)) => {
                        out.extend_from_slice(b"  (use \"git pull ");
                        out.extend_from_slice(remote);
                        out.push(b' ');
                        out.extend_from_slice(pull_branch);
                        out.extend_from_slice(
                            b"\" if you want to integrate the remote branch with yours)\n",
                        );
                    }
                    _ => out.extend_from_slice(
                        b"  (use \"git pull\" if you want to integrate the remote branch with yours)\n",
                    ),
                }
            }
        }
        reported = true;
    }
    Ok(if reported { Some(out) } else { None })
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
