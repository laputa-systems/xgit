//! One cherry-pick or revert step: choose the parent, merge, record a commit or conflicts.

use std::io::IsTerminal as _;
use std::os::unix::ffi::OsStrExt as _;

use crate::advice::Topic;
use crate::index::{FullIndex, Index};
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, SymbolicPolicy};
use crate::Error;

use super::commit::{self as replay_commit, ALLOW_EMPTY, EDIT_MSG};
use super::merge;
use super::message::{self, ReplayCommit};
use super::options::Action;
use super::state::{self, delete_ref};
use super::{Failure, SResult, Session};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PickResult {
    Error,
    Ok,
    Conflicts,
    Dropped,
}

fn should_edit(session: &Session<'_, '_>) -> bool {
    if session.options.edit < 0 {
        session.options.action == Action::Revert && std::io::stdin().is_terminal()
    } else {
        session.options.edit > 0
    }
}

pub(crate) fn print_advice(session: &mut Session<'_, '_>, show_hint: bool) -> SResult<()> {
    if let Some(msg) = session.environment.get("GIT_CHERRY_PICK_HELP") {
        let bytes = msg.as_bytes().to_vec();
        session.advise(Topic::MergeConflict, &bytes)?;
        let _ = delete_ref(
            session.repository,
            session.environment,
            session.odb,
            session.refs,
            b"CHERRY_PICK_HEAD",
        );
        return Ok(());
    }
    if show_hint {
        if session.options.no_commit {
            session.advise(
                Topic::MergeConflict,
                b"after resolving the conflicts, mark the corrected paths\nwith 'git add <paths>' or 'git rm <paths>'",
            )?;
        } else if session.options.action == Action::Pick {
            session.advise(
                Topic::MergeConflict,
                b"After resolving the conflicts, mark them with\n\"git add/rm <pathspec>\", then run\n\"git cherry-pick --continue\".\nYou can instead skip this commit with \"git cherry-pick --skip\".\nTo abort and get back to the state before \"git cherry-pick\",\nrun \"git cherry-pick --abort\".",
            )?;
        } else {
            session.advise(
                Topic::MergeConflict,
                b"After resolving the conflicts, mark them with\n\"git add/rm <pathspec>\", then run\n\"git revert --continue\".\nYou can instead skip this commit with \"git revert --skip\".\nTo abort and get back to the state before \"git revert\",\nrun \"git revert --abort\".",
            )?;
        }
    }
    Ok(())
}

pub(crate) fn error_dirty_index(session: &mut Session<'_, '_>) -> SResult<()> {
    let unmerged = session.index.entries().iter().any(|entry| entry.stage != crate::index::Stage::Merged);
    if unmerged {
        let text: &[u8] = match session.options.action {
            Action::Pick => b"Cherry-picking is not possible because you have unmerged files.",
            Action::Revert => b"Reverting is not possible because you have unmerged files.",
            Action::Rebase => b"Rebasing is not possible because you have unmerged files.",
        };
        session.error_line(text)?;
        if session.advice.is_enabled(Topic::ResolveConflict) {
            session.advise_plain(
                Topic::ResolveConflict,
                b"Fix them up in the work tree, and then use 'git add/rm <file>'\nas appropriate to mark resolution and make a commit.",
            )?;
        }
    } else {
        let mut text = b"your local changes would be overwritten by ".to_vec();
        text.extend_from_slice(session.action_name());
        text.push(b'.');
        session.error_line(&text)?;
        if session.advice.is_enabled(Topic::CommitBeforeMerge) {
            session.advise_plain(Topic::CommitBeforeMerge, b"commit your changes or stash them to proceed.")?;
        }
    }
    Err(Failure::Printed)
}

pub(crate) fn is_original_commit_empty(session: &mut Session<'_, '_>, commit: &ReplayCommit) -> SResult<bool> {
    let parent_tree = match commit.commit.parents.first() {
        Some(parent) => {
            let parent_commit = replay_commit::read_commit(session, parent)?;
            parent_commit.tree
        }
        None => merge::empty_tree_oid(session.hash).map_err(Failure::Fatal)?,
    };
    Ok(parent_tree == commit.commit.tree)
}

fn set_pick_head(session: &mut Session<'_, '_>, name: &[u8], oid: &Oid) -> SResult<bool> {
    match state::set_ref(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        name,
        Some(oid),
    ) {
        Ok(()) => Ok(true),
        Err(error @ Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(error) => {
            session.flush_notices()?;
            Err(Failure::Fatal(error))
        }
    }
}

fn fast_forward_to(session: &mut Session<'_, '_>, to: &Oid, from: &Oid, unborn: bool) -> SResult<bool> {
    if let Err(failure) = merge::checkout_fast_forward(session, from, to) {
        let _ = state::update_abort_safety_file(session);
        return Err(failure);
    }
    let message = {
        let mut text = session.action_name().to_vec();
        text.extend_from_slice(b": fast-forward");
        text
    };
    let update = RefUpdate {
        name: b"HEAD".to_vec(),
        new: Some(NewValue::Oid(*to)),
        old: Some(if unborn { OldValue::Missing } else { OldValue::Oid(*from) }),
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message,
    };
    let context = crate::refs::UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    match session.refs.update(vec![update], &context) {
        Ok(()) => {}
        Err(error @ Error::Unsupported(_)) => return Err(Failure::Fatal(error)),
        Err(error) => {
            session.flush_notices()?;
            let text = match &error {
                Error::Fatal(text) | Error::Failed { message: text, .. } => text.clone(),
                other => format!("{other:?}").into_bytes(),
            };
            session.error_line(&text)?;
            let _ = state::update_abort_safety_file(session);
            return Ok(false);
        }
    }
    state::update_abort_safety_file(session)?;
    Ok(true)
}

fn run_rerere(session: &mut Session<'_, '_>) -> SResult<()> {
    let mut buffer = Vec::new();
    let result = crate::rerere::repo_rerere(
        session.repository,
        session.environment,
        session.odb,
        &mut session.index,
        session.directory,
        crate::rerere::Flags {
            autoupdate: session.options.allow_rerere_auto,
            readonly: false,
            nowait: false,
        },
        &mut buffer,
    );
    if !buffer.is_empty() {
        session.write_err(&buffer)?;
    }
    match result {
        Ok(()) => Ok(()),
        Err(error @ Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(_) => Ok(()),
    }
}

fn run_strategy(session: &mut Session<'_, '_>, strategy: &[u8], arguments: &[Vec<u8>]) -> SResult<i32> {
    let status = {
        let Session { strategies, out, err, .. } = session;
        strategies.run(strategy, arguments, &mut **out, &mut **err)
    };
    match status {
        Ok(status) => Ok(i32::from(status)),
        Err(error @ Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(error) => Err(Failure::Fatal(error)),
    }
}

fn external_strategy_arguments(
    session: &Session<'_, '_>,
    base: Option<&Oid>,
    head: &Oid,
    next: Option<&Oid>,
) -> SResult<Vec<Vec<u8>>> {
    let empty = merge::ensure_empty_tree(session)?;
    let mut args = Vec::new();
    for xopt in &session.options.xopts {
        let mut word = b"--".to_vec();
        word.extend_from_slice(xopt);
        args.push(word);
    }
    // Upstream passes commits where they exist and the empty tree hash for absent sides.
    args.push(match base {
        Some(oid) => oid.to_string().into_bytes(),
        None => empty.to_string().into_bytes(),
    });
    args.push(b"--".to_vec());
    args.push(head.to_string().into_bytes());
    args.push(match next {
        Some(oid) => oid.to_string().into_bytes(),
        None => empty.to_string().into_bytes(),
    });
    Ok(args)
}

pub(crate) fn do_pick_commit(
    session: &mut Session<'_, '_>,
    commit_oid: &Oid,
    command: Action,
) -> SResult<PickResult> {
    let info = message::load_commit(session, commit_oid)?;
    let editing = should_edit(session);
    let flags = if editing { EDIT_MSG } else { 0 };
    let msg_file = if editing { None } else { Some(session.repository.git_dir.join("MERGE_MSG")) };
    let reflog_action = replay_commit::default_reflog_action(session);
    session.message.clear();

    let mut unborn = false;
    let head: Oid;
    if session.options.no_commit {
        match crate::cache_tree::write_tree(
            &mut session.index,
            session.odb,
            &session.writer,
            crate::cache_tree::WriteFlags::default(),
            None,
        ) {
            Ok(crate::cache_tree::Answer::Tree(oid)) => head = oid,
            Ok(_) | Err(_) => {
                session.error_line(b"your index file is unmerged.")?;
                return Err(Failure::Printed);
            }
        }
    } else {
        match state::resolve_head(session).map_err(Failure::Fatal)? {
            Some(oid) => head = oid,
            None => {
                unborn = true;
                head = merge::empty_tree_oid(session.hash).map_err(Failure::Fatal)?;
            }
        }
        let head_tree = if unborn {
            merge::ensure_empty_tree(session)?
        } else {
            let commit = replay_commit::read_commit(session, &head)?;
            if commit.tree == merge::empty_tree_oid(session.hash).map_err(Failure::Fatal)? {
                merge::ensure_empty_tree(session)?
            } else {
                commit.tree
            }
        };
        match replay_commit::index_unchanged_against(session, &head_tree)? {
            true => {}
            false => {
                error_dirty_index(session)?;
                return Err(Failure::Printed);
            }
        }
    }

    let parents = &info.commit.parents;
    let parent: Option<Oid> = if parents.is_empty() {
        None
    } else if parents.len() > 1 {
        if session.options.mainline == 0 {
            let mut text = b"commit ".to_vec();
            text.extend_from_slice(commit_oid.to_string().as_bytes());
            text.extend_from_slice(b" is a merge but no -m option was given.");
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
        let index = session.options.mainline - 1;
        let Some(parent) = parents.get(index as usize) else {
            let mut text = b"commit ".to_vec();
            text.extend_from_slice(commit_oid.to_string().as_bytes());
            text.extend_from_slice(format!(" does not have parent {}", session.options.mainline).as_bytes());
            session.error_line(&text)?;
            return Err(Failure::Printed);
        };
        Some(*parent)
    } else {
        if session.options.mainline > 1 {
            let mut text = b"commit ".to_vec();
            text.extend_from_slice(commit_oid.to_string().as_bytes());
            text.extend_from_slice(format!(" does not have parent {}", session.options.mainline).as_bytes());
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
        Some(parents[0])
    };

    if session.options.allow_ff
        && (parent.is_some_and(|parent| parent == head) || (parent.is_none() && unborn))
    {
        let to = *commit_oid;
        match fast_forward_to(session, &to, &head, unborn) {
            Ok(true) => return Ok(PickResult::Ok),
            Ok(false) => return Ok(PickResult::Error),
            Err(failure) => return Err(failure),
        }
    }

    let parent_info = match parent {
        Some(parent) => Some(message::load_commit(session, &parent)?),
        None => None,
    };
    let mut author: Option<Vec<u8>> = None;
    let (base, next, base_label, next_label) = match command {
        Action::Rebase => return Err(Failure::Printed),
        Action::Pick => {
            session.message = info.message_from_subject.clone();
            author = Some(info.author.clone());
            if session.options.record_origin {
                message::append_origin(session, commit_oid)?;
            }
            (
                parent,
                Some(*commit_oid),
                Some(info.parent_label.clone()),
                Some(info.label.clone()),
            )
        }
        Action::Revert => {
            message::format_revert_message(
                session,
                &info,
                parent_info.as_ref(),
                session.options.commit_use_reference,
            )?;
            (
                Some(*commit_oid),
                parent,
                Some(info.label.clone()),
                Some(info.parent_label.clone()),
            )
        }
    };
    if session.options.signoff {
        message::append_signoff(session)?;
    }

    let strategy = session.options.effective_strategy().map(<[u8]>::to_vec);
    let use_recursive = match strategy.as_deref() {
        None => true,
        Some(b"recursive") | Some(b"ort") => true,
        _ => command == Action::Revert,
    };
    let res: i32;
    if use_recursive {
        match merge::do_recursive_merge(
            session,
            base.as_ref(),
            next.as_ref(),
            &head,
            base_label.as_deref(),
            next_label.as_deref(),
        ) {
            Ok(code) => res = code,
            Err(failure) => {
                let _ = state::update_abort_safety_file(session);
                return Err(failure);
            }
        }
        if res >= 0 {
            message::write_merge_msg(session)?;
        }
    } else {
        let strategy_name = strategy.unwrap_or_default();
        message::write_merge_msg(session)?;
        let args = external_strategy_arguments(session, base.as_ref(), &head, next.as_ref())?;
        let status = run_strategy(session, &strategy_name, &args)?;
        res = if status == 0 || status == 1 { status } else { -1 };
        match Index::read_with_sparsity(
            session.repository,
            session.environment,
            session.odb,
            &session.index_path,
            FullIndex::NotRequired,
        ) {
            Ok(index) => session.index = index,
            Err(error) => return Err(Failure::Fatal(error)),
        }
    }

    let mut res = res;
    if command == Action::Pick
        && !session.options.no_commit
        && (res == 0 || res == 1)
        && !set_pick_head(session, b"CHERRY_PICK_HEAD", commit_oid)?
    {
        res = -1;
    }
    if command == Action::Revert
        && ((session.options.no_commit && res == 0) || res == 1)
        && !set_pick_head(session, b"REVERT_HEAD", commit_oid)?
    {
        res = -1;
    }

    if res != 0 {
        let mut text = match command {
            Action::Pick => b"could not apply ".to_vec(),
            Action::Rebase => b"could not apply ".to_vec(),
            Action::Revert => b"could not revert ".to_vec(),
        };
        text.extend_from_slice(&info.short);
        text.extend_from_slice(b"... ");
        text.extend_from_slice(&info.subject);
        session.error_line(&text)?;
        print_advice(session, res == 1)?;
        run_rerere(session)?;
        state::update_abort_safety_file(session)?;
        return Ok(if res < 0 { PickResult::Error } else { PickResult::Conflicts });
    }

    let unchanged = match replay_commit::index_is_unchanged(session) {
        Ok(value) => value,
        Err(Failure::Printed) => {
            let _ = state::update_abort_safety_file(session);
            return Err(Failure::Printed);
        }
        Err(other) => {
            let _ = state::update_abort_safety_file(session);
            return Err(other);
        }
    };
    let allow: i32 = if !unchanged {
        0
    } else {
        let originally = is_original_commit_empty(session, &info)?;
        if originally {
            if session.options.allow_empty { 1 } else { 0 }
        } else if session.options.keep_redundant_commits {
            1
        } else if session.options.drop_redundant_commits {
            2
        } else {
            0
        }
    };
    let mut allow_flags = flags;
    let mut drop_commit = false;
    if allow < 0 {
        state::update_abort_safety_file(session)?;
        return Ok(PickResult::Error);
    } else if allow == 1 {
        allow_flags |= ALLOW_EMPTY;
    } else if allow == 2 {
        drop_commit = true;
        let _ = delete_ref(
            session.repository,
            session.environment,
            session.odb,
            session.refs,
            b"CHERRY_PICK_HEAD",
        );
        super::unlink(&session.repository.git_dir.join("MERGE_MSG"));
        let _ = delete_ref(
            session.repository,
            session.environment,
            session.odb,
            session.refs,
            b"AUTO_MERGE",
        );
        let mut text = b"dropping ".to_vec();
        text.extend_from_slice(commit_oid.to_string().as_bytes());
        text.push(b' ');
        text.extend_from_slice(&info.subject);
        text.extend_from_slice(b" -- patch contents already upstream\n");
        session.write_err(&text)?;
    }

    if !session.options.no_commit && !drop_commit {
        if author.is_some() || command == Action::Revert {
            let msg_path = msg_file.as_ref().map(|path| path.as_os_str().as_bytes().to_vec());
            let status = replay_commit::do_commit(
                session,
                msg_path.as_deref(),
                author.as_deref(),
                &reflog_action,
                allow_flags,
                Some(*commit_oid),
            )?;
            res = if status == 0 { 0 } else { 1 };
        } else {
            session.error_line(b"unable to parse commit author")?;
            res = 1;
        }
    } else {
        res = 0;
    }

    state::update_abort_safety_file(session)?;
    Ok(if res < 0 {
        PickResult::Error
    } else if res > 0 {
        PickResult::Conflicts
    } else if drop_commit {
        PickResult::Dropped
    } else {
        PickResult::Ok
    })
}

pub(crate) fn single_pick(session: &mut Session<'_, '_>, commit: &Oid) -> SResult<u8> {
    let command = match session.options.action {
        Action::Pick => Action::Pick,
        Action::Revert => Action::Revert,
        Action::Rebase => Action::Pick,
    };
    session.message.clear();
    match do_pick_commit(session, commit, command)? {
        PickResult::Error => Err(Failure::Printed),
        PickResult::Conflicts => Ok(1),
        PickResult::Ok | PickResult::Dropped => Ok(0),
    }
}

pub(crate) fn sequencer_pick_revisions(session: &mut Session<'_, '_>, commits: &[Oid]) -> SResult<u8> {
    state::read_and_refresh_cache(session)?;
    if commits.is_empty() {
        session.error_line(b"empty commit set passed")?;
        return Err(Failure::Printed);
    }
    let buf = super::todo::build_buffer(session, commits)?;
    super::todo::create_seq_dir(session)?;
    let head_oid = match state::resolve_head(session).map_err(Failure::Fatal)? {
        Some(oid) => oid,
        None => {
            if session.options.action == Action::Revert {
                session.error_line(b"can't revert as initial commit")?;
                return Err(Failure::Printed);
            }
            Oid::null(session.hash)
        }
    };
    state::save_head(session, &head_oid)?;
    if let Err(error) = super::options::save(session.repository, session.environment, &session.options) {
        let text = match error {
            Error::Fatal(text) | Error::Failed { message: text, .. } => text,
            other => format!("{other:?}").into_bytes(),
        };
        session.error_line(&text)?;
        return Err(Failure::Printed);
    }
    state::update_abort_safety_file(session)?;
    let mut list = super::todo::parse_insn_buffer(session, &buf)?;
    if list.had_error {
        session.error_line(b"unusable instruction sheet")?;
        return Err(Failure::Printed);
    }
    list.current = 0;
    super::control::pick_commits(session, &mut list)
}
