//! Setting up tracking configuration for a branch. Ported from upstream `branch.c`.

use crate::advice::{Advice, Topic};
use crate::reffilter::Workspace;
use crate::refspec::RefspecItem;
use crate::{Error, Result};

use super::config_write::ConfigFile;
use super::diag::{advise_if_enabled, advise_plain, error_line, warning_line, write_out};
use super::tracking::{AutoRebase, Model, Track};

struct Tracking {
    remote: Option<Vec<u8>>,
    srcs: Vec<Vec<u8>>,
    matches: usize,
}

/// Upstream `setup_tracking`. Returns `Err(Error::Status(1))` when tracking config could
/// not be written, after printing what upstream prints.
#[allow(clippy::too_many_arguments)]
pub(crate) fn setup_tracking(
    workspace: &Workspace<'_>,
    model: &Model,
    new_ref: &[u8],
    orig_ref: &[u8],
    track: Track,
    quiet: bool,
    auto_rebase: AutoRebase,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    if track == Track::Never {
        return Ok(());
    }
    let mut tracking = Tracking { remote: None, srcs: Vec::new(), matches: 0 };
    let mut ambiguous = Vec::new();
    if track != Track::Inherit {
        for remote in &model.remotes {
            let mut query = RefspecItem::query(None, Some(orig_ref.to_vec()));
            if !remote.fetch.find_match(&mut query)? {
                continue;
            }
            tracking.matches += 1;
            match tracking.matches {
                1 => {
                    tracking.srcs.push(query.src.unwrap_or_default());
                    tracking.remote = Some(remote.name.clone());
                }
                2 => {
                    if let Some(first) = tracking.remote.take() {
                        ambiguous.push(first);
                    }
                    ambiguous.push(remote.name.clone());
                    tracking.srcs.clear();
                }
                _ => {
                    ambiguous.push(remote.name.clone());
                    tracking.srcs.clear();
                }
            }
        }
    } else {
        let bare = orig_ref.strip_prefix(b"refs/heads/").unwrap_or(orig_ref);
        let branch = model.branch_or_new(bare);
        let Some(remote_name) = branch.remote.clone() else {
            warning_line(
                err,
                &super::cat!([&"asked to inherit tracking from '", bare, &"', but no remote is set"]),
            );
            return Ok(());
        };
        if branch.merge.is_empty() {
            warning_line(
                err,
                &super::cat!([
                    &"asked to inherit tracking from '",
                    bare,
                    &"', but no merge configuration is set",
                ]),
            );
            return Ok(());
        }
        tracking.remote = Some(remote_name);
        tracking.srcs = branch.merge.clone();
    }

    if tracking.matches == 0 {
        match track {
            Track::Always | Track::Explicit | Track::Override | Track::Inherit => {}
            _ => return Ok(()),
        }
    }

    if tracking.matches > 1 {
        let text = super::cat!([
            &"not tracking: ambiguous information for ref '",
            orig_ref,
            &"'",
        ]);
        crate::branch::diag::fatal_line(err, &text);
        let advice = Advice::load(workspace.environment, &workspace.repository.config)?;
        if advice.is_enabled(Topic::AmbiguousFetchRefspec) {
            let mut text = super::cat!([
                &"There are multiple remotes whose fetch refspecs map to the remote\n\
                  tracking ref '",
                orig_ref,
                &"':\n",
            ]);
            for name in &ambiguous {
                text.extend_from_slice(b"  ");
                text.extend_from_slice(name);
                text.push(b'\n');
            }
            text.extend_from_slice(
                b"\nThis is typically a configuration error.\n\nTo support setting up tracking branches, ensure that\n\
                  different remotes' fetch refspecs map into different\ntracking namespaces.",
            );
            advise_plain(err, &text);
        }
        return Err(Error::Status(128));
    }

    if track == Track::Simple {
        let tracked = tracking.srcs.first().and_then(|src| src.strip_prefix(b"refs/heads/"));
        if tracked != Some(new_ref) {
            return Ok(());
        }
    }

    if tracking.srcs.is_empty() {
        tracking.srcs.push(orig_ref.to_vec());
    }
    let installed = install_branch_config(
        workspace,
        new_ref,
        tracking.remote.as_deref(),
        &tracking.srcs,
        auto_rebase,
        quiet,
        out,
        err,
    )?;
    if !installed {
        return Err(Error::Status(1));
    }
    Ok(())
}

/// Upstream `install_branch_config`. Returns false when writing failed and the errors and
/// advice have been printed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn install_branch_config(
    workspace: &Workspace<'_>,
    local: &[u8],
    origin: Option<&[u8]>,
    remotes: &[Vec<u8>],
    auto_rebase: AutoRebase,
    quiet: bool,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<bool> {
    let rebasing = auto_rebase.rebases(origin);
    if rebasing && remotes.len() > 1 {
        return Err(Error::fatal(
            "cannot inherit upstream tracking configuration of multiple refs when rebasing is requested",
        ));
    }
    if origin.is_none() {
        for remote in remotes {
            if let Some(short) = remote.strip_prefix(b"refs/heads/")
                && short == local
            {
                warning_line(
                    err,
                    &super::cat!([
                        &"not setting branch '",
                        local,
                        &"' as its own upstream",
                    ]),
                );
                return Ok(true);
            }
        }
    }
    let config = ConfigFile::new(
        workspace.repository,
        workspace.environment,
        workspace.directory,
        workspace.refs().notices(),
    )?;
    let report = |err: &mut dyn std::io::Write, problem: Error| match problem {
        Error::Failed { message: text, .. } | Error::Fatal(text) | Error::Unsupported(text) => {
            error_line(err, &text)
        }
        _ => {}
    };
    let mut key = b"branch.".to_vec();
    key.extend_from_slice(local);
    let remote_key = [&key[..], b".remote"].concat();
    let merge_key = [&key[..], b".merge"].concat();
    let rebase_key = [&key[..], b".rebase"].concat();
    if let Err(problem) = config.set(&remote_key, Some(origin.unwrap_or(b"."))) {
        report(err, problem);
        return install_failure(err, local, origin, remotes, false);
    }
    if let Err(problem) = config.set(&merge_key, None) {
        report(err, problem);
        return install_failure(err, local, origin, remotes, false);
    }
    for remote in remotes {
        if let Err(problem) = config.append(&merge_key, remote) {
            report(err, problem);
            return install_failure(err, local, origin, remotes, false);
        }
    }
    if rebasing
        && let Err(problem) = config.set(&rebase_key, Some(b"true"))
    {
        report(err, problem);
        return install_failure(err, local, origin, remotes, true);
    }
    if !quiet {
        if remotes.len() == 1 {
            let short = remotes[0].strip_prefix(b"refs/heads/").unwrap_or(&remotes[0]);
            let mut friendly = Vec::new();
            if let Some(origin) = origin {
                friendly.extend_from_slice(origin);
                friendly.push(b'/');
            }
            friendly.extend_from_slice(short);
            let text = if rebasing {
                super::cat!([
                    &"branch '",
                    local,
                    &"' set up to track '",
                    &friendly,
                    &"' by rebasing.\n",
                ])
            } else {
                super::cat!([
                    &"branch '",
                    local,
                    &"' set up to track '",
                    &friendly,
                    &"'.\n",
                ])
            };
            write_out(out, &text)?;
        } else {
            let head = super::cat!([&"branch '", local, &"' set up to track:\n"]);
            write_out(out, &head)?;
            for remote in remotes {
                let short = remote.strip_prefix(b"refs/heads/").unwrap_or(remote);
                let mut line = b"  ".to_vec();
                if let Some(origin) = origin {
                    line.extend_from_slice(origin);
                    line.push(b'/');
                }
                line.extend_from_slice(short);
                line.push(b'\n');
                write_out(out, &line)?;
            }
        }
    }
    Ok(true)
}

fn install_failure(
    err: &mut dyn std::io::Write,
    local: &[u8],
    origin: Option<&[u8]>,
    remotes: &[Vec<u8>],
    _rebasing: bool,
) -> Result<bool> {
    error_line(err, b"unable to write upstream branch configuration");
    advise_plain(
        err,
        b"\nAfter fixing the error cause you may try to fix up\n\
          the remote tracking information by invoking:",
    );
    if remotes.len() == 1 {
        let short = remotes[0].strip_prefix(b"refs/heads/").unwrap_or(&remotes[0]);
        let mut line = b"  git branch --set-upstream-to=".to_vec();
        if let Some(origin) = origin {
            line.extend_from_slice(origin);
            line.push(b'/');
        }
        line.extend_from_slice(short);
        advise_plain(err, &line);
    } else {
        let mut line = b"  git config --add branch.\"".to_vec();
        line.extend_from_slice(local);
        line.extend_from_slice(b"\".remote ");
        line.extend_from_slice(origin.unwrap_or(b"."));
        advise_plain(err, &line);
        for remote in remotes {
            let mut line = b"  git config --add branch.\"".to_vec();
            line.extend_from_slice(local);
            line.extend_from_slice(b"\".merge ");
            line.extend_from_slice(remote);
            advise_plain(err, &line);
        }
    }
    Ok(false)
}

/// `die_if_upstream_looks_like_remote`, called when the destination branch does not exist.
/// Returns `Ok(())` when no suggestion applies.
pub(crate) fn die_if_upstream_looks_like_remote(
    workspace: &Workspace<'_>,
    model: &Model,
    new_upstream: &[u8],
    branch_name: &[u8],
    err: &mut dyn std::io::Write,
) -> Result<Option<Error>> {
    if new_upstream.contains(&b'/') || !model.remote_configured(new_upstream) {
        return Ok(None);
    }
    let mut remote_ref = b"refs/remotes/".to_vec();
    remote_ref.extend_from_slice(new_upstream);
    remote_ref.push(b'/');
    remote_ref.extend_from_slice(branch_name);
    let exists = matches!(
        workspace.refs().resolve(&remote_ref)?,
        crate::refs::Resolution::Found { .. }
    );
    if !exists {
        return Ok(None);
    }
    super::diag::fatal_line(err, b"--set-upstream-to takes a single <remote>/<branch> argument");
    let text = super::cat!([
        &"Did you mean to use: git branch --set-upstream-to=",
        new_upstream,
        &"/",
        branch_name,
        &"?",
    ]);
    let _ = advise_if_enabled(
        err,
        workspace.environment,
        &workspace.repository.config,
        Topic::SetUpstreamFailure,
        &text,
    );
    Ok(Some(Error::Status(128)))
}
