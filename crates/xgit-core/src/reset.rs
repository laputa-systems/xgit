//! `git reset`: reset modes and the state transitions they change.
//!
//! Ported from upstream Git `reset.c` and `builtin/reset.c`.

mod paths;
mod refs;
mod state;
mod worktree;

pub use paths::update_index_from_tree;
pub use refs::reset_refs;
pub use worktree::{WorkingTreeFlags, WorkingTreeOptions, reset_working_tree, update_refs};
pub use state::{BranchStateOptions, is_merge, refuse_pending_autostash, remove_branch_state};

use std::time::Instant;

use crate::advice::{Advice, Topic};
use crate::convert::CheckoutMetadata;
use crate::environment::Environment;
use crate::error::message;
use crate::index::{Index, RefreshOptions, Settings, Worktree};
use crate::odb::{Notices, Odb};
use crate::oid::Oid;
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::unpack_trees::{Merge, Reset, UnpackOptions, unpack_trees_with_metadata};
use crate::{Error, Result};

/// The kind of reset selected on the command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Mixed,
    Soft,
    Hard,
    Merge,
    Keep,
}

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Mixed => "mixed",
            Self::Soft => "soft",
            Self::Hard => "hard",
            Self::Merge => "merge",
            Self::Keep => "keep",
        }
    }
}

/// Reads the tree at `oid`, following tags and a commit to its root tree.
pub fn tree_of(odb: &Odb, oid: &Oid) -> Result<Option<Oid>> {
    Ok(odb.read_peeled(oid, crate::object::ObjectKind::Tree)?.map(|(tree, _)| tree))
}

#[allow(clippy::too_many_arguments)]
/// Upstream `reset_index`: replaces the index with `tree`, and the work tree for the modes
/// that update it. Errors recorded in `odb.notices()` explain a failure and are silent here.
pub fn reset_index(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    index: &mut Index,
    reference: Option<&[u8]>,
    oid: &Oid,
    reset_type: Mode,
    quiet: bool,
    recurse_submodules: bool,
) -> Result<()> {
    let (update, reset, two_way) = match reset_type {
        Mode::Keep | Mode::Merge => (true, Reset::None, reset_type == Mode::Keep),
        Mode::Hard => (true, Reset::OverwriteUntracked, false),
        Mode::Mixed => (false, Reset::ProtectUntracked, false),
        Mode::Soft => return Err(Error::fatal("BUG: invalid reset_type passed to reset_index")),
    };
    let mut trees = Vec::with_capacity(2);
    if reset_type == Mode::Keep {
        let head = match refs.resolve(b"HEAD")? {
            Resolution::Found { oid, .. } => oid,
            _ => {
                odb.notices().error("You do not have a valid HEAD.");
                return Err(Error::Status(128));
            }
        };
        let Some(tree) = tree_of(odb, &head)? else {
            odb.notices().error("Failed to find tree of HEAD.");
            return Err(Error::Status(128));
        };
        trees.push(tree);
    }
    let Some(target_tree) = tree_of(odb, oid)? else {
        odb.notices().error(format!("Failed to find tree of {}.", oid));
        return Err(Error::Status(128));
    };
    trees.push(target_tree);
    let recurse = recurse_submodules && update;
    let work_tree = repository.work_tree.as_deref();
    let old_entries = index.entries().to_vec();
    if recurse && let Some(work_tree) = work_tree {
        let gitmodules = crate::submodule::Gitmodules::load(repository, odb, refs, index)?;
        let ctx = crate::submodule::worktree::Ctx {
            repository,
            environment,
            refs,
            odb,
            work_tree,
        };
        crate::submodule::worktree::remove_before_switch(&ctx, &gitmodules, &old_entries, target_tree)?;
    }
    let settings = Settings::from_config(&repository.config)?;
    let options = UnpackOptions {
        merge: true,
        update,
        preserve_ignored: false,
        clone: false,
        index_only: false,
        trivial_merges_only: false,
        verbose_update: !quiet,
        aggressive: false,
        skip_unmerged: false,
        initial_checkout: false,
        diff_index_cached: false,
        skip_sparse_checkout: false,
        quiet: false,
        exiting_early: false,
        dry_run: false,
        skip_cache_tree_update: matches!(reset_type, Mode::Hard | Mode::Mixed),
        reset,
        prefix: None,
        head_idx: 1,
        kind: if two_way { Merge::TwoWay } else { Merge::OneWay },
        super_prefix: None,
        recurse_submodules: false,
        worktree_cow_commit: None,
    };
    let metadata = CheckoutMetadata {
        ref_name: reference.map(<[u8]>::to_vec),
        treeish: Some(*oid),
        blob: None,
    };
    let directory = work_tree.unwrap_or(&repository.git_dir);
    let shadow = crate::submodule::worktree::without_submodule_recurse(repository, environment, directory)?;
    let unpack_repository = shadow.as_ref().unwrap_or(repository);
    unpack_trees_with_metadata(unpack_repository, environment, odb, index, &trees, &options, &settings, metadata)?;
    if matches!(reset_type, Mode::Hard | Mode::Mixed) {
        crate::cache_tree::prime_cache_tree(index, odb, &target_tree)?;
    }
    if recurse && let Some(work_tree) = work_tree {
        let gitmodules = crate::submodule::Gitmodules::load(repository, odb, refs, index)?;
        let ctx = crate::submodule::worktree::Ctx {
            repository,
            environment,
            refs,
            odb,
            work_tree,
        };
        crate::submodule::worktree::update_after_switch(
            &ctx,
            &gitmodules,
            &old_entries,
            index.entries(),
            reset_type == Mode::Hard,
        )?;
    }
    Ok(())
}

/// Refreshes the index after a mixed reset and writes what upstream's porcelain refresh
/// reports to `out`. Returns whether the refresh found paths that need attention.
pub fn refresh_after_mixed(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    quiet: bool,
    out: &mut Vec<u8>,
    started: Option<Instant>,
) -> Result<()> {
    let worktree = Worktree::open(repository, environment, odb)?;
    let stale = index.refresh(&worktree, RefreshOptions::default())?;
    if !quiet && started.is_some_and(|start| start.elapsed() > std::time::Duration::from_secs(2)) {
        let elapsed = started.map_or(0.0, |start| start.elapsed().as_secs_f64());
        let advice = Advice::load(environment, &repository.config)?;
        advice.give(
            Topic::ResetNoRefresh,
            format!(
                "It took {:.2} seconds to refresh the index after reset.  You can use\n'--no-refresh' to avoid this.",
                elapsed
            )
            .as_bytes(),
            odb.notices(),
        );
    }
    if stale.is_empty() {
        return Ok(());
    }
    if quiet {
        for item in &stale {
            if item.reason == crate::index::Reason::Unmerged {
                out.extend_from_slice(&item.path);
                out.extend_from_slice(b": needs merge\n");
            }
        }
        return Ok(());
    }
    out.extend_from_slice(b"Unstaged changes after reset:\n");
    for item in &stale {
        let letter: &[u8] = match item.reason {
            crate::index::Reason::Unmerged => b"U\t",
            crate::index::Reason::Deleted => b"D\t",
            crate::index::Reason::Added => b"A\t",
            crate::index::Reason::TypeChanged => b"T\t",
            crate::index::Reason::Modified => b"M\t",
        };
        out.extend_from_slice(letter);
        out.extend_from_slice(&item.path);
        out.push(b'\n');
    }
    Ok(())
}

/// The status to return when a reset index write fails, with upstream's message.
pub fn index_write_failed() -> Error {
    Error::fatal("Could not write new index file.")
}

/// Upstream `set_reflog_message`.
pub fn reflog_message(environment: &Environment, what: &str, rev: Option<&[u8]>) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    if let Some(override_action) = environment.get("GIT_REFLOG_ACTION") {
        let mut out = override_action.as_bytes().to_vec();
        out.extend_from_slice(b": ");
        out.extend_from_slice(what.as_bytes());
        out
    } else if let Some(rev) = rev {
        let mut out = b"reset: moving to ".to_vec();
        out.extend_from_slice(rev);
        out
    } else {
        let mut out = b"reset: ".to_vec();
        out.extend_from_slice(what.as_bytes());
        out
    }
}

/// Prints the line a hard reset leaves on standard output, upstream `print_new_head_line`.
pub fn print_new_head_line(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    oid: &Oid,
    out: &mut Vec<u8>,
) -> Result<()> {
    let names = crate::object_name::ObjectNames::new(
        repository,
        environment,
        repository.work_tree.as_deref().unwrap_or(&repository.git_dir),
        refs,
        odb,
    );
    let short = names.abbreviate(oid, None)?;
    out.extend_from_slice(b"HEAD is now at ");
    out.extend_from_slice(&short);
    let Some((_, object)) = odb.read_peeled(oid, crate::object::ObjectKind::Commit)? else {
        out.push(b'\n');
        return Ok(());
    };
    let commit = crate::commit_object::Commit::parse(&object.data, odb.hash())?;
    let message = reencode_message(repository, &commit)?;
    let subject = oneline_subject(&message);
    if !subject.is_empty() {
        out.push(b' ');
        out.extend_from_slice(&subject);
    }
    out.push(b'\n');
    Ok(())
}

/// Re-encodes a commit message into the log output encoding, as upstream `logmsg_reencode`.
fn reencode_message(
    repository: &Repository,
    commit: &crate::commit_object::Commit,
) -> Result<Vec<u8>> {
    let output: Vec<u8> = match repository.config.string("i18n.logoutputencoding")? {
        Some(value) if !value.is_empty() => value.to_vec(),
        _ => match repository.config.string("i18n.commitencoding")? {
            Some(value) if !value.is_empty() => value.to_vec(),
            _ => b"UTF-8".to_vec(),
        },
    };
    let source = commit.encoding.as_deref().unwrap_or(b"UTF-8");
    if crate::commit_object::is_utf8_encoding(Some(source))
        && crate::commit_object::is_utf8_encoding(Some(&output))
    {
        return Ok(commit.message.clone());
    }
    if source.eq_ignore_ascii_case(output.as_slice()) {
        return Ok(commit.message.clone());
    }
    let Some(mut iconv) = crate::system::Iconv::open(source, &output) else {
        return Ok(commit.message.clone());
    };
    Ok(iconv.convert(&commit.message).unwrap_or_else(|| commit.message.clone()))
}

/// The first paragraph of a message with each line trimmed and joined by spaces, as
/// upstream's `CMIT_FMT_ONELINE`.
pub fn oneline_subject(message: &[u8]) -> Vec<u8> {
    let mut lines = message.split(|&byte| byte == b'\n').map(crate::ctype::trim_end);
    let mut lines = lines.by_ref().skip_while(|line| line.is_empty());
    let mut out = Vec::new();
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
        if !out.is_empty() {
            out.push(b' ');
        }
        out.extend_from_slice(line);
    }
    out
}

/// Upstream's error for a failed `refs_update_ref`, carrying its status.
pub fn reflog_error(refname: &[u8], error: &Error) -> Error {
    let details: &[u8] = match error {
        Error::Fatal(text) | Error::Failed { message: text, .. } => text,
        Error::Unsupported(what) => what,
        Error::Usage { text, .. } => text,
        Error::Status(_) => b"",
        Error::ClosedOutput => b"closed output",
    };
    Error::Failed {
        message: message([
            &"update_ref failed for ref '" as _,
            &refname as _,
            &"': " as _,
            &details as _,
        ]),
        status: 1,
    }
}

/// The notices of a failed update, for a ref whose failure does not end the command.
pub fn report_update_failure(notices: &Notices, refname: &[u8], error: &Error) {
    let line = reflog_error(refname, error);
    if let Error::Failed { message: text, .. } = line {
        notices.error(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oneline_subject_takes_the_first_paragraph() {
        assert_eq!(oneline_subject(b"subject\n\nbody\n"), b"subject");
        assert_eq!(oneline_subject(b"\n\nfirst line\nsecond line  \r\n\nbody"), b"first line second line");
        assert_eq!(oneline_subject(b"one\n  \ntwo"), b"one");
        assert_eq!(oneline_subject(b""), b"");
    }

    #[test]
    fn reset_modes_have_upstream_names() {
        assert_eq!(Mode::Mixed.name(), "mixed");
        assert_eq!(Mode::Soft.name(), "soft");
        assert_eq!(Mode::Hard.name(), "hard");
        assert_eq!(Mode::Merge.name(), "merge");
        assert_eq!(Mode::Keep.name(), "keep");
    }

    #[test]
    fn reflog_messages_follow_the_action_and_revision() {
        let mut environment = Environment::default();
        assert_eq!(reflog_message(&environment, "updating HEAD", Some(b"HEAD^")), b"reset: moving to HEAD^");
        assert_eq!(reflog_message(&environment, "updating HEAD", None), b"reset: updating HEAD");
        environment.set("GIT_REFLOG_ACTION", "rebase");
        assert_eq!(reflog_message(&environment, "updating HEAD", Some(b"HEAD^")), b"rebase: updating HEAD");
    }

    #[test]
    fn failed_ref_updates_carry_their_status() {
        let error = reflog_error(b"HEAD", &Error::fatal("lock held"));
        assert_eq!(
            error,
            Error::Failed {
                message: b"update_ref failed for ref 'HEAD': lock held".to_vec(),
                status: 1
            }
        );
    }
}
