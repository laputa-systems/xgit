//! Committing, finishing and reporting a merge.

use std::ffi::{OsStr, OsString};
use std::num::NonZeroU32;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use crate::attributes::Sources;
use crate::commit::{self, CleanupMode};
use crate::commit_object::{self, Commit};
use crate::date;
use crate::diff::{self, Options as DiffOptions};
use crate::diffcore;
use crate::editor;
use crate::hooks::{self, Hooks, Place, RunOptions};
use crate::ident::{self, IdentFlags};
use crate::object::ObjectKind;
use crate::odb::Notices;
use crate::oid::Oid;
use crate::pretty::{self, CommitFormat, PrettyCommit, PrettyContext};
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, SymbolicPolicy, UpdateContext};
use crate::revwalk::{Revision, UNINTERESTING};
use crate::stripspace;
use crate::trailer;
use crate::{Error, Result};

use super::message::Remote;
use super::state;
use super::{FastForward, Session};

const MERGE_EDITOR_COMMENT: &[u8] = b"Please enter a commit message to explain why this merge is necessary,\n\
especially if it merges an updated upstream into a topic branch.\n\n";
const SCISSORS_EDITOR_COMMENT: &[u8] = b"An empty message aborts the commit.\n";
const NO_SCISSORS_EDITOR_COMMENT: &[u8] = b"Lines starting with '%s' will be ignored, and an empty message aborts\n\
the commit.\n";

const UTF8_COMMIT_WARNING: &[u8] = b"Warning: commit message did not conform to UTF-8.\n\
You may want to amend it after fixing the message, or set the config\n\
variable i18n.commitEncoding to the encoding your project uses.\n";

pub(crate) fn run_hook(
    session: &mut Session<'_, '_>,
    editor_used: bool,
    event: &str,
    arguments: &[OsString],
    jobs: Option<NonZeroU32>,
) -> Result<i32> {
    let mut hook_env = session.child_environment.clone();
    hook_env.set("GIT_INDEX_FILE", session.index_path.as_os_str().to_owned());
    if !editor_used {
        hook_env.set("GIT_EDITOR", ":");
    }
    if event == "post-merge" {
        hook_env.remove("GIT_INDEX_FILE");
    }
    let notices = Notices::default();
    let root = session
        .repository
        .work_tree
        .clone()
        .unwrap_or_else(|| session.repository.git_dir.clone());
    let place = Place { repository: Some(session.repository), directory: &root, prefix: OsString::new() };
    let advises = hooks::advises(&session.repository.config)?;
    let status = {
        let loaded = Hooks::load(place, &session.repository.config, &hook_env, advises, &notices)?;
        let options = RunOptions { arguments, jobs, ..RunOptions::default() };
        loaded.run(OsStr::new(event), &options)?
    };
    let mut buffer = Vec::new();
    let _ = notices.write_to(&mut buffer);
    if !buffer.is_empty() {
        session.write_err(&buffer)?;
    }
    Ok(status)
}

fn refresh_and_write_index(session: &mut Session<'_, '_>) -> Result<()> {
    let mut index = crate::index::Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        crate::index::FullIndex::NotRequired,
    )?;
    let worktree = crate::index::Worktree::open(session.repository, session.environment, session.odb)?;
    let _ = index.refresh(&worktree, crate::index::RefreshOptions { ignore_missing: true, ..crate::index::RefreshOptions::default() })?;
    Ok(())
}

fn write_tree_of_index(session: &mut Session<'_, '_>) -> Result<Oid> {
    let mut index = crate::index::Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        crate::index::FullIndex::NotRequired,
    )?;
    let worktree = crate::index::Worktree::open(session.repository, session.environment, session.odb)?;
    let _ = index.refresh(&worktree, crate::index::RefreshOptions { ignore_missing: true, ..crate::index::RefreshOptions::default() })?;
    match crate::cache_tree::write_tree(&mut index, session.odb, &session.writer, crate::cache_tree::WriteFlags::default(), None)? {
        crate::cache_tree::Answer::Tree(oid) => Ok(oid),
        _ => Err(Error::fatal("git write-tree failed to write a tree")),
    }
}

pub(crate) fn commit_tree(
    session: &mut Session<'_, '_>,
    tree: Oid,
    parents: &[Oid],
    message: &[u8],
) -> Result<Oid> {
    let author = ident::author_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;
    let committer = ident::committer_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;
    let configured_encoding = session.repository.config.string("i18n.commitencoding")?.map(<[u8]>::to_vec);
    let encoding_is_utf8 = commit_object::is_utf8_encoding(configured_encoding.as_deref());
    let encoding = if encoding_is_utf8 { None } else { configured_encoding };
    commit_object::check_message(message).map_err(|_| {
        let mut text = Vec::new();
        let _ = std::io::Write::write_all(&mut text, b"error: NUL in commit message\n");
        Error::fatal("failed to write commit object")
    })?;
    let commit = Commit {
        tree,
        parents: parents.to_vec(),
        author,
        committer,
        encoding,
        extra_headers: Vec::new(),
        message: message.to_vec(),
    };
    let mut data = commit.to_bytes();
    if encoding_is_utf8 && !commit_object::ensure_utf8(&mut data) {
        session.write_err(UTF8_COMMIT_WARNING)?;
    }
    if let Some(key) = session.options.sign_commit.clone() {
        let notices = Notices::default();
        let signed = commit::sign_commit(
            &mut data,
            &key,
            session.repository,
            session.odb,
            session.environment,
            &notices,
        );
        let mut buffer = Vec::new();
        let _ = notices.write_to(&mut buffer);
        if !buffer.is_empty() {
            session.write_err(&buffer)?;
        }
        if !signed? {
            return Err(Error::fatal("failed to write commit object"));
        }
    }
    match session.writer.write(ObjectKind::Commit, &data, || Error::failed("failed to write commit object")) {
        Ok(oid) => Ok(oid),
        Err(error @ Error::Unsupported(_)) => Err(error),
        Err(_) => Err(Error::fatal("failed to write commit object")),
    }
}

/// Upstream `finish`.
pub(crate) fn finish(
    session: &mut Session<'_, '_>,
    head: Oid,
    remotes: &[Remote],
    new_head: Option<Oid>,
    msg: Option<&[u8]>,
) -> Result<()> {
    let action = session
        .child_environment
        .get("GIT_REFLOG_ACTION")
        .map(|value| value.as_bytes().to_vec())
        .unwrap_or_else(|| b"merge".to_vec());
    let reflog_message = match msg {
        None => action.clone(),
        Some(msg) => {
            if session.options.verbosity >= 0 {
                let mut line = msg.to_vec();
                line.push(b'\n');
                session.write_out(&line)?;
            }
            let mut text = action.clone();
            text.extend_from_slice(b": ");
            text.extend_from_slice(msg);
            text
        }
    };
    if session.options.squash {
        squash_message(session, head, remotes)?;
    } else {
        if session.options.verbosity >= 0 && session.merge_msg.is_empty() {
            session.write_out(b"No merge message -- not updating HEAD\n")?;
        } else if let Some(new_head) = new_head {
            let update = RefUpdate {
                name: b"HEAD".to_vec(),
                new: Some(NewValue::Oid(new_head)),
                old: Some(OldValue::Oid(head)),
                symbolic: SymbolicPolicy::Follow,
                log: LogPolicy::Configured,
                message: reflog_message,
            };
            let context = UpdateContext {
                repository: session.repository,
                environment: session.environment,
                odb: session.odb,
            };
            session.refs.update(vec![update], &context)?;
        }
    }
    if let (Some(new_head), true) = (new_head, session.options.show_diffstat != 0) {
        let head_tree = session.tree_of_commit(&head)?;
        let new_tree = session.tree_of_commit(&new_head)?;
        print_diffstat(session, head_tree, new_tree)?;
    }
    let hook_arg = if session.options.squash {
        OsString::from("1")
    } else {
        OsString::from("0")
    };
    // Upstream's post-merge hook status is not part of the merge result.
    let _ = run_hook(session, false, "post-merge", std::slice::from_ref(&hook_arg), None);
    if new_head.is_some() {
        state::apply_autostash_ref(session)?;
    }
    Ok(())
}

fn diffstat_output_format(session: &Session<'_, '_>) -> u32 {
    match session.options.show_diffstat {
        1 => diff::DIFF_FORMAT_SUMMARY | diff::DIFF_FORMAT_DIFFSTAT,
        2 => diff::DIFF_FORMAT_DIFFSTAT,
        _ => 0,
    }
}

fn print_diffstat(session: &mut Session<'_, '_>, old_tree: Oid, new_tree: Oid) -> Result<()> {
    let mut options = DiffOptions::new();
    options.read_basic_config(&session.repository.config)?;
    options.init_stat_widths(&session.repository.config, session.environment)?;
    options.output_format = diffstat_output_format(session);
    options.compact_summary = session.options.show_diffstat == 2;
    options.detect_rename = 1;
    if options.rename_limit < 0 {
        options.rename_limit = session.repository.config.integer("diff.renamelimit")?.unwrap_or(1000);
    }
    options.finalize(session.hash, &session.repository.config)?;
    let max_depth = session
        .repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH);
    let mut pairs = Vec::new();
    diff::diff_trees(session.odb, &mut pairs, Some(old_tree), Some(new_tree), b"", &mut options, max_depth)?;
    diffcore::standard(&mut options, &mut pairs, session.odb)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let attributes = crate::attributes::Attributes::load(
        session.environment,
        &session.repository.config,
        session.repository.work_tree.as_deref(),
        Some(session.repository.common_dir.as_path()),
    )?;
    let quote_path = session.repository.config.flag("core.quotepath")?.unwrap_or(true);
    let diff_env = diff::DiffEnv {
        odb: session.odb,
        config: &session.repository.config,
        attributes: Some(&attributes),
        sources: Sources {
            repository: Some(session.repository),
            odb: Some(session.odb),
            index: None,
        },
        quote_path,
        ellipsis: false,
    };
    let mut out = Vec::new();
    diff::flush(&mut options, &pairs, &diff_env, &mut out)?;
    session.write_out(&out)
}

fn squash_message(session: &mut Session<'_, '_>, head: Oid, remotes: &[Remote]) -> Result<()> {
    session.write_out(b"Squash commit -- not updating HEAD\n")?;
    let mut out = b"Squashed commit of the following:\n".to_vec();
    let mut revision = Revision::new(
        session.odb,
        session.repository,
        session.environment,
        session.directory,
        session.refs,
        &session.repository.config,
    );
    for remote in remotes {
        let hex = remote.commit.to_string();
        let _ = revision.add_revision_arg(hex.as_bytes(), 0)?;
    }
    let head_hex = head.to_string();
    let _ = revision.add_revision_arg(head_hex.as_bytes(), UNINTERESTING)?;
    revision.prepare()?;
    let output_encoding = pretty::output_encoding(&session.repository.config, None)?;
    let now = date::now(session.environment);
    let mailmap = crate::mailmap::Mailmap::load(
        session.repository,
        session.environment,
        session.directory,
        session.odb,
        &session.names,
    )
    .ok();
    while let Some(commit) = revision.next_commit()? {
        out.push(b'\n');
        out.extend_from_slice(b"commit ");
        out.extend_from_slice(commit.oid.to_string().as_bytes());
        out.push(b'\n');
        let pretty_commit = PrettyCommit::load(session.odb, commit.oid, commit.flags)?;
        let context = PrettyContext {
            format: CommitFormat::Medium,
            user_format: b"",
            date_mode: date::DateMode::default(),
            date_mode_explicit: false,
            abbrev: -1,
            use_color: false,
            expand_tabs_in_log: 0,
            output_encoding: output_encoding.clone(),
            graph_width: 0,
            mailmap: mailmap.as_ref(),
            decorations: None,
            decoration_full: false,
            sources: None,
            grep: None,
            config: &session.repository.config,
            repository: session.repository,
            environment: session.environment,
            directory: session.directory,
            odb: session.odb,
            refs: session.refs,
            names: &session.names,
            now,
            rev_nr: None,
            subject_prefix: Vec::new(),
        };
        pretty::pretty_print_commit(&context, &pretty_commit, &mut out)?;
    }
    state::write_file(&session.repository.git_dir.join("SQUASH_MSG"), &out)
}

/// Upstream `abort_commit`.
fn abort_commit(session: &mut Session<'_, '_>, remotes: &[Remote], err_msg: Option<&[u8]>) -> Result<()> {
    if let Some(err_msg) = err_msg {
        let mut line = b"error: ".to_vec();
        line.extend_from_slice(err_msg);
        line.push(b'\n');
        session.write_err(&line)?;
    }
    session.write_err(b"Not committing merge; use 'git commit' to complete the merge.\n")?;
    state::write_merge_state(session, remotes)?;
    Err(Error::Status(1))
}

fn commented_append(out: &mut Vec<u8>, comment_line: &[u8], text: &[u8]) {
    let commented = stripspace::comment(text, comment_line);
    out.extend_from_slice(&commented);
    if !commented.is_empty() && !commented.ends_with(b"\n") {
        out.push(b'\n');
    }
}

pub(crate) fn cleanup_mode(session: &Session<'_, '_>) -> Result<CleanupMode> {
    commit::cleanup_mode(session.options.cleanup_arg.as_deref(), session.options.option_edit > 0)
}

/// Upstream `prepare_to_commit`.
pub(crate) fn prepare_to_commit(session: &mut Session<'_, '_>, remotes: &[Remote]) -> Result<()> {
    let cleanup = cleanup_mode(session)?;
    if !session.options.no_verify {
        let status = run_hook(
            session,
            session.options.option_edit > 0,
            "pre-merge-commit",
            &[],
            hooks::FORCE_SERIAL,
        )?;
        if status != 0 {
            return abort_commit(session, remotes, None);
        }
    }
    let mut msg = session.merge_msg.clone();
    if session.options.squash {
        return Err(Error::fatal("BUG: prepare_to_commit under --squash"));
    }
    if session.options.option_edit > 0 {
        msg.push(b'\n');
        if cleanup == CleanupMode::Scissors {
            commit::append_cut_line(&mut msg, &session.comment_line);
            msg.extend_from_slice(&stripspace::comment(b"\n", &session.comment_line));
        }
        commented_append(&mut msg, &session.comment_line, MERGE_EDITOR_COMMENT);
        if cleanup == CleanupMode::Scissors {
            commented_append(&mut msg, &session.comment_line, SCISSORS_EDITOR_COMMENT);
        } else {
            let mut text = NO_SCISSORS_EDITOR_COMMENT.to_vec();
            let marker = session.comment_line.clone();
            if let Some(at) = text.windows(2).position(|w| w == b"%s") {
                text.splice(at..at + 2, marker.iter().copied());
            }
            commented_append(&mut msg, &session.comment_line, &text);
        }
    }
    if session.options.signoff {
        let ignore = commit::ignored_log_message_bytes(&msg, &session.comment_line);
        let committer = commit::committer_name(session.environment, &session.ident_settings)?;
        trailer::append_signoff(
            &mut msg,
            ignore,
            false,
            &session.repository.config,
            session.environment,
            &session.comment_line,
            &committer,
        )?;
    }
    state::write_merge_heads(session, remotes)?;
    let merge_msg_path = session.repository.git_dir.join("MERGE_MSG");
    state::write_file(&merge_msg_path, &msg)?;
    let hook_args = vec![OsString::from_vec(merge_msg_path.as_os_str().as_bytes().to_vec()), OsString::from("merge")];
    if run_hook(
        session,
        session.options.option_edit > 0,
        "prepare-commit-msg",
        &hook_args,
        hooks::FORCE_SERIAL,
    )? != 0
    {
        return abort_commit(session, remotes, None);
    }
    if session.options.option_edit > 0 {
        match editor::launch(&session.child_environment, &session.repository.config, &merge_msg_path, &[]) {
            Ok(()) => {}
            Err(Error::Unsupported(what)) => return Err(Error::Unsupported(what)),
            Err(_) => return abort_commit(session, remotes, None),
        }
    }
    if !session.options.no_verify {
        let args = vec![OsString::from_vec(merge_msg_path.as_os_str().as_bytes().to_vec())];
        if run_hook(
            session,
            session.options.option_edit > 0,
            "commit-msg",
            &args,
            hooks::FORCE_SERIAL,
        )? != 0
        {
            return abort_commit(session, remotes, None);
        }
    }
    let mut msg = state::read_merge_msg(session)?;
    commit::cleanup_message(&mut msg, cleanup, 0, &session.comment_line);
    if msg.is_empty() {
        return abort_commit(session, remotes, Some(b"Empty commit message."));
    }
    session.merge_msg = msg;
    Ok(())
}

/// Upstream `finish_automerge`.
pub(crate) fn finish_automerge(
    session: &mut Session<'_, '_>,
    head: Oid,
    head_subsumed: bool,
    remotes: &[Remote],
    wt_strategy: &[u8],
) -> Result<u8> {
    let result_tree = write_tree_of_index(session)?;
    let mut parents: Vec<Oid> = Vec::new();
    if !head_subsumed || session.options.fast_forward == FastForward::No {
        parents.push(head);
    }
    for remote in remotes {
        parents.push(remote.commit);
    }
    prepare_to_commit(session, remotes)?;
    let message = session.merge_msg.clone();
    let result_commit = commit_tree(session, result_tree, &parents, &message)?;
    let mut msg = b"Merge made by the '".to_vec();
    msg.extend_from_slice(wt_strategy);
    msg.extend_from_slice(b"' strategy.");
    finish(session, head, remotes, Some(result_commit), Some(&msg))?;
    state::remove_merge_branch_state(session, true)?;
    Ok(0)
}

/// Upstream `merge_trivial`: an in-index merge from the current index.
pub(crate) fn merge_trivial(
    session: &mut Session<'_, '_>,
    head: Oid,
    remotes: &[Remote],
) -> Result<u8> {
    refresh_and_write_index(session)?;
    let result_tree = write_tree_of_index(session)?;
    session.write_out(b"Wonderful.\n")?;
    let parents = vec![head, remotes[0].commit];
    prepare_to_commit(session, remotes)?;
    let message = session.merge_msg.clone();
    let result_commit = commit_tree(session, result_tree, &parents, &message)?;
    finish(session, head, remotes, Some(result_commit), Some(b"In-index merge"))?;
    state::remove_merge_branch_state(session, true)?;
    Ok(0)
}
