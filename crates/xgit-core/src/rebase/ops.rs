//! Higher-level interactive rebase steps: labels, resets, merges, update-refs and the
//! instruction loop with its finish and resume paths.
//!
//! Ported from upstream `sequencer.c` (`do_label`, `lookup_label`, `do_reset`, `do_merge`,
//! `do_update_ref`, `do_update_refs`, `pick_commits`, `continue_single_pick`,
//! `sequencer_continue`, `sequencer_skip`).

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;

use crate::advice::Topic;
use crate::commit::{self, CleanupMode};
use crate::commit_object::Commit;
use crate::environment::Environment;
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::index::{FullIndex, Index};
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, SymbolicPolicy};
use crate::repository::Repository;
use crate::revwalk::Walk;

use crate::sequencer::commit::{self as replay_commit, ALLOW_EMPTY, AMEND_MSG, EDIT_MSG, VERIFY_MSG};
use crate::sequencer::merge;
use crate::sequencer::message;
use crate::sequencer::state;
use crate::sequencer::{Failure, SResult, Session};
use crate::Error;

use super::pick::{
    self, PickOutcome, ReplayCtx, reflog_message, reflog_base, write_author_script,
};
use super::state as rebase_state;
use super::todo::{
    self, EDIT_MERGE_MSG, TodoCommand, TodoItem, TodoList,
};

fn head_oid(session: &mut Session<'_, '_>) -> SResult<Option<Oid>> {
    state::resolve_head(session).map_err(Failure::Fatal)
}

/// Upstream `do_label`.
pub fn do_label(session: &mut Session<'_, '_>, name: &[u8]) -> SResult<i32> {
    if name == b"#" {
        session.error_line(b"illegal label name: '#'")?;
        return Ok(-1);
    }
    let Some(head) = head_oid(session)? else {
        session.error_line(b"could not read HEAD")?;
        return Ok(-1);
    };
    let mut ref_name = b"refs/rewritten/".to_vec();
    ref_name.extend_from_slice(name);
    let mut msg = b"rebase (label) '".to_vec();
    msg.extend_from_slice(name);
    msg.push(b'\'');
    let update = RefUpdate {
        name: ref_name.clone(),
        new: Some(NewValue::Oid(head)),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Configured,
        message: msg,
    };
    let context = crate::refs::UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    if let Err(error) = session.refs.update(vec![update], &context) {
        let text = match error {
            crate::Error::Fatal(text) | crate::Error::Failed { message: text, .. } => text,
            other => format!("{other:?}").into_bytes(),
        };
        session.error_line(&text)?;
        return Ok(-1);
    }
    let path = rebase_state::state_path(session.repository, "refs-to-delete");
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(&ref_name);
        let _ = file.write_all(b"\n");
    }
    Ok(0)
}

fn lookup_label(session: &mut Session<'_, '_>, label: &[u8]) -> SResult<Option<Oid>> {
    let mut ref_name = b"refs/rewritten/".to_vec();
    ref_name.extend_from_slice(label);
    if let Ok(crate::refs::Resolution::Found { oid, .. }) = session.refs.resolve(&ref_name) {
        return Ok(Some(oid));
    }
    let name = label.to_vec();
    match session.names.resolve(
        &name,
        &crate::object_name::Options {
            hint: crate::object_name::Hint::Any,
            ..crate::object_name::Options::default()
        },
    ) {
        Ok(crate::object_name::Answer::Found(named)) => {
            Ok(session.odb.read_peeled(&named.oid, ObjectKind::Commit).ok().flatten().map(|(oid, _)| oid))
        }
        _ => Ok(None),
    }
}

/// Creates the empty root commit `--root` rebases onto, without needing a session.
pub fn create_fake_root_pub(
    repository: &Repository,
    environment: &Environment,
    odb: &crate::odb::Odb,
    _refs: &Refs,
    _directory: &std::path::Path,
) -> crate::Result<Oid> {
    let hash = repository.format.hash;
    let empty = crate::object::hash_object(hash, ObjectKind::Tree, b"")?;
    let writer = crate::loose::Writer::open(odb, &repository.config, environment)?;
    if odb.read(&empty).map_err(crate::Error::from)?.is_none() {
        writer.write(ObjectKind::Tree, b"", || crate::Error::failed("failed to write empty tree"))?;
    }
    let settings = IdentSettings::from_config(&repository.config)?;
    let author = ident::author_info(environment, &settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;
    let committer = ident::committer_info(environment, &settings, IdentFlags::STRICT)
        .map_err(ident::report_failure)?;
    let commit = Commit {
        tree: empty,
        parents: Vec::new(),
        author,
        committer,
        encoding: None,
        extra_headers: Vec::new(),
        message: Vec::new(),
    };
    let data = commit.to_bytes();
    writer.write(ObjectKind::Commit, &data, || crate::Error::failed("failed to write commit object"))
}

fn create_fake_root(session: &mut Session<'_, '_>) -> SResult<Oid> {
    let empty = crate::object::hash_object(session.hash, ObjectKind::Tree, b"")
        .map_err(Failure::Fatal)?;
    if session.odb.read(&empty).map_err(Error::from).map_err(Failure::Fatal)?.is_none() {
        session
            .writer
            .write(ObjectKind::Tree, b"", || crate::Error::failed("failed to write empty tree"))
            .map_err(Failure::Fatal)?;
    }
    let author = ident::author_info(
        session.environment,
        &session.ident_settings,
        IdentFlags::STRICT,
    )
    .map_err(|failure| Failure::Fatal(ident::report_failure(failure)))?;
    let committer = ident::committer_info(
        session.environment,
        &session.ident_settings,
        IdentFlags::STRICT,
    )
    .map_err(|failure| Failure::Fatal(ident::report_failure(failure)))?;
    let commit = Commit {
        tree: empty,
        parents: Vec::new(),
        author,
        committer,
        encoding: None,
        extra_headers: Vec::new(),
        message: Vec::new(),
    };
    let data = commit.to_bytes();
    session
        .writer
        .write(ObjectKind::Commit, &data, || crate::Error::failed("failed to write commit object"))
        .map_err(Failure::Fatal)
}

/// Upstream `do_reset`.
pub fn do_reset(session: &mut Session<'_, '_>, name: &[u8]) -> SResult<i32> {
    let oid;
    if name == b"[new root]" {
        let existing = match session.options.squash_onto {
            Some(existing) => existing,
            None => {
                let created = create_fake_root(session)?;
                session.options.squash_onto = Some(created);
                let data = format!("{created}\n");
                rebase_state::write_state(session.repository, "squash-onto", data.as_bytes())
                    .map_err(Failure::Fatal)?;
                created
            }
        };
        oid = existing;
    } else {
        let length = name
            .iter()
            .position(|&byte| byte == b' ' || byte == b'\t')
            .unwrap_or(name.len());
        let label = &name[..length];
        let Some(commit) = lookup_label(session, label)? else {
            let mut text = b"could not resolve '".to_vec();
            text.extend_from_slice(&crate::ctype::trim(name));
            text.push(b'\'');
            session.error_line(&text)?;
            return Ok(-1);
        };
        oid = commit;
    }
    let unmerged = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )
    .map_err(Failure::Fatal)?
    .entries()
    .iter()
    .any(|entry| entry.stage != crate::index::Stage::Merged);
    if unmerged {
        session.error_line(b"you need to resolve your current index first")?;
        return Ok(-1);
    }
    let mut msg = reflog_message(session, Some(b"reset"), None);
    msg.extend_from_slice(b": '");
    msg.extend_from_slice(&crate::ctype::trim(name));
    msg.push(b'\'');
    let options = crate::reset::WorkingTreeOptions {
        oid: Some(&oid),
        head_msg: Some(&msg),
        flags: crate::reset::WorkingTreeFlags {
            hard: true,
            update_head: true,
            ..Default::default()
        },
        ..Default::default()
    };
    if let Err(error) = crate::reset::reset_working_tree(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        session.directory,
        &options,
    ) {
        let text = match error {
            crate::Error::Fatal(text) | crate::Error::Failed { message: text, .. } => text,
            other => format!("{other:?}").into_bytes(),
        };
        session.error_line(&text)?;
        return Ok(-1);
    }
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
    Ok(0)
}

struct UpdateRefRecord {
    before: Option<Oid>,
    after: Option<Oid>,
}

fn update_refs_path(session: &Session<'_, '_>) -> std::path::PathBuf {
    // Upstream stores update-refs per worktree; the main worktree uses the common git dir.
    let git_dir = if session.repository.git_dir.ends_with("worktrees")
        || session.repository.common_dir != session.repository.git_dir
    {
        session
            .repository
            .git_dir
            .parent()
            .filter(|_| session.repository.git_dir.join("gitdir").exists())
            .map(|_| session.repository.git_dir.clone())
            .unwrap_or_else(|| session.repository.common_dir.clone())
    } else {
        session.repository.common_dir.clone()
    };
    git_dir.join("rebase-merge").join("update-refs")
}

fn read_update_refs(session: &mut Session<'_, '_>) -> BTreeMap<Vec<u8>, UpdateRefRecord> {
    let mut map = BTreeMap::new();
    let path = update_refs_path(session);
    let Ok(data) = fs::read(&path) else { return map };
    let lines: Vec<&[u8]> = data.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()).collect();
    let mut index = 0usize;
    while index + 2 < lines.len() {
        let name = lines[index].to_vec();
        let before = Oid::from_hex(session.hash, lines[index + 1]);
        let after = Oid::from_hex(session.hash, lines[index + 2]);
        if before.is_none() || after.is_none() {
            let mut text = b"warning: update-refs file at '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.extend_from_slice(b"' is invalid\n");
            let _ = session.err.write_all(&text);
            break;
        }
        map.insert(
            name,
            UpdateRefRecord { before, after },
        );
        index += 3;
    }
    map
}

fn write_update_refs(session: &Session<'_, '_>, map: &BTreeMap<Vec<u8>, UpdateRefRecord>) -> SResult<()> {
    let path = update_refs_path(session);
    if map.is_empty() {
        let _ = fs::remove_file(&path);
        return Ok(());
    }
    let mut data = Vec::new();
    for (name, record) in map {
        data.extend_from_slice(name);
        data.push(b'\n');
        let before = record.before.unwrap_or_else(|| Oid::null(session.hash));
        let after = record.after.unwrap_or_else(|| Oid::null(session.hash));
        data.extend_from_slice(before.to_string().as_bytes());
        data.push(b'\n');
        data.extend_from_slice(after.to_string().as_bytes());
        data.push(b'\n');
    }
    rebase_state::write_file(&path, &data).map_err(Failure::Fatal)
}

pub fn do_update_ref(session: &mut Session<'_, '_>, refname: &[u8]) -> SResult<i32> {
    let mut map = read_update_refs(session);
    if let Some(record) = map.get_mut(refname) {
        let head = head_oid(session)?;
        record.after = head;
    }
    write_update_refs(session, &map)?;
    Ok(0)
}

pub fn do_update_refs(session: &mut Session<'_, '_>, quiet: bool) -> SResult<i32> {
    let map = read_update_refs(session);
    let mut result = 0;
    let mut updated = Vec::new();
    let mut failed = Vec::new();
    let context = crate::refs::UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    for (name, record) in &map {
        let Some(after) = record.after else { continue };
        let update = RefUpdate {
            name: name.clone(),
            new: Some(NewValue::Oid(after)),
            old: record.before.map(OldValue::Oid),
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: b"rewritten during rebase".to_vec(),
        };
        match session.refs.update(vec![update], &context) {
            Ok(()) => updated.push(name.clone()),
            Err(_) => {
                result = 1;
                failed.push(name.clone());
            }
        }
    }
    if !quiet && (!updated.is_empty() || !failed.is_empty()) {
        if !updated.is_empty() {
            let mut text = b"Updated the following refs with --update-refs:\n".to_vec();
            for name in &updated {
                text.push(b'\t');
                text.extend_from_slice(name);
                text.push(b'\n');
            }
            session.write_err(&text)?;
        }
        if !failed.is_empty() {
            let mut text = b"Failed to update the following refs with --update-refs:\n".to_vec();
            for name in &failed {
                text.push(b'\t');
                text.extend_from_slice(name);
                text.push(b'\n');
            }
            session.write_err(&text)?;
        }
    }
    let path = update_refs_path(session);
    let _ = fs::remove_file(path);
    Ok(result)
}

fn editor_launch(session: &mut Session<'_, '_>, path: &std::path::Path) -> SResult<()> {
    match crate::editor::launch(session.environment, &session.repository.config, path, &[]) {
        Ok(()) => Ok(()),
        Err(crate::Error::Status(_)) => Err(Failure::Printed),
        Err(other) => Err(Failure::Fatal(other)),
    }
}

fn commit_merge_commit(
    session: &mut Session<'_, '_>,
    parents: Vec<Oid>,
    author: Option<Vec<u8>>,
    reflog_action: &[u8],
    edit_message: bool,
) -> SResult<i32> {
    let tree = match crate::cache_tree::write_tree(
        &mut session.index,
        session.odb,
        &session.writer,
        crate::cache_tree::WriteFlags::default(),
        None,
    ) {
        Ok(crate::cache_tree::Answer::Tree(oid)) => oid,
        _ => {
            session.error_line(b"git write-tree failed to write a tree")?;
            return Ok(1);
        }
    };
    let options = session.options.clone();
    let author = match author {
        Some(author) => author,
        None => ident::author_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
            .map_err(|failure| Failure::Fatal(ident::report_failure(failure)))?,
    };
    let committer = if options.committer_date_is_author_date {
        replay_commit::committer_with_author_date(
            session.environment,
            &session.ident_settings,
            Some(&author),
            options.ignore_date,
        )?
    } else {
        ident::committer_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
            .map_err(|failure| Failure::Fatal(ident::report_failure(failure)))?
    };
    let configured_encoding = session
        .repository
        .config
        .string("i18n.commitencoding")
        .map_err(Failure::Fatal)?
        .map(<[u8]>::to_vec);
    let encoding = if crate::commit_object::is_utf8_encoding(configured_encoding.as_deref()) {
        None
    } else {
        configured_encoding
    };
    let commit = Commit {
        tree,
        parents: parents.clone(),
        author,
        committer,
        encoding,
        extra_headers: Vec::new(),
        message: session.message.clone(),
    };
    let data = commit.to_bytes();
    let oid = session
        .writer
        .write(ObjectKind::Commit, &data, || crate::Error::failed("failed to write commit object"))
        .map_err(Failure::Fatal)?;
    let old = state::resolve_head(session).map_err(Failure::Fatal)?;
    let mut log = reflog_action.to_vec();
    log.extend_from_slice(b": ");
    let subject_end = session
        .message
        .iter()
        .position(|&byte| byte == b'\n')
        .unwrap_or(session.message.len());
    log.extend_from_slice(&session.message[..subject_end]);
    let update = RefUpdate {
        name: b"HEAD".to_vec(),
        new: Some(NewValue::Oid(oid)),
        old: old.map(OldValue::Oid),
        symbolic: SymbolicPolicy::Follow,
        log: LogPolicy::Configured,
        message: log,
    };
    let context = crate::refs::UpdateContext {
        repository: session.repository,
        environment: session.environment,
        odb: session.odb,
    };
    if let Err(error) = session.refs.update(vec![update], &context) {
        let text = match error {
            crate::Error::Fatal(text) | crate::Error::Failed { message: text, .. } => text,
            other => format!("{other:?}").into_bytes(),
        };
        session.error_line(&text)?;
        return Ok(1);
    }
    if edit_message {
        let edit_path = session.repository.git_dir.join("COMMIT_EDITMSG");
        let message = session.message.clone();
        rebase_state::write_file(&edit_path, &message).map_err(Failure::Fatal)?;
        editor_launch(session, &edit_path)?;
        if let Ok(edited) = fs::read(&edit_path) {
            let mut cleaned = edited;
            crate::commit::cleanup_message(
                &mut cleaned,
                CleanupMode::All,
                0,
                &session.comment_line,
            );
            session.message = cleaned;
        }
        let status = replay_commit::do_commit(
            session,
            None,
            None,
            reflog_action,
            AMEND_MSG | EDIT_MSG | VERIFY_MSG | ALLOW_EMPTY,
            None,
        )?;
        return Ok(if status == 0 { 0 } else { 1 });
    }
    Ok(0)
}

pub fn parse_merge_arg(arg: &[u8]) -> (Vec<&[u8]>, Option<&[u8]>) {
    let mut labels = Vec::new();
    let mut at = 0usize;
    let mut oneline = None;
    while at < arg.len() {
        while at < arg.len() && matches!(arg[at], b' ' | b'\t' | b'\n') {
            at += 1;
        }
        if at >= arg.len() {
            break;
        }
        if arg[at] == b'#' && (at + 1 >= arg.len() || matches!(arg[at + 1], b' ' | b'\t' | b'\n')) {
            let mut text = at + 1;
            while text < arg.len() && matches!(arg[text], b' ' | b'\t' | b'\n') {
                text += 1;
            }
            oneline = Some(&arg[text..]);
            break;
        }
        let start = at;
        while at < arg.len() && !matches!(arg[at], b' ' | b'\t' | b'\n') {
            at += 1;
        }
        if at > start {
            labels.push(&arg[start..at]);
        }
    }
    (labels, oneline)
}

/// Upstream `do_merge` for a single merge head. Octopus merges refuse honestly.
pub fn do_merge(
    session: &mut Session<'_, '_>,
    ctx: &mut ReplayCtx,
    item: &TodoItem,
    arg: &[u8],
    flags: u32,
    check_todo: &mut bool,
) -> SResult<i32> {
    let (labels, oneline) = parse_merge_arg(arg);
    let mut heads = Vec::new();
    for label in &labels {
        let Some(oid) = lookup_label(session, label)? else {
            let mut text = b"unable to parse '".to_vec();
            text.extend_from_slice(label);
            text.push(b'\'');
            session.error_line(&text)?;
            return Ok(-1);
        };
        heads.push((oid, label.to_vec()));
    }
    if heads.is_empty() {
        let mut text = b"nothing to merge: '".to_vec();
        text.extend_from_slice(arg);
        text.push(b'\'');
        session.error_line(&text)?;
        return Ok(-1);
    }
    if heads.len() > 1 {
        return Err(Failure::Fatal(crate::Error::unsupported(
            "octopus merge in a rebase todo list",
        )));
    }
    let (merge_oid, merge_label) = heads[0].clone();
    let Some(head_commit) = head_oid(session)? else {
        session.error_line(b"cannot merge without a current revision")?;
        return Ok(-1);
    };
    if session.options.squash_onto == Some(head_commit) {
        let managed_flags = AMEND_MSG;
        let _ = managed_flags;
        let status = merge_fast_forward(session, merge_oid, head_commit)?;
        if status != 0 {
            return Ok(status);
        }
        if flags & EDIT_MERGE_MSG != 0 {
            *check_todo = true;
            let reflog = reflog_message(session, Some(b"merge"), None);
            let status = replay_commit::do_commit(
                session,
                None,
                None,
                &reflog,
                AMEND_MSG | EDIT_MSG | VERIFY_MSG | ALLOW_EMPTY,
                item.commit,
            )?;
            return Ok(if status == 0 { 0 } else { 1 });
        }
        return Ok(0);
    }
    let reflog_action = reflog_message(session, Some(b"merge"), None);
    if session.options.allow_ff
        && let Some(commit_oid) = item.commit
        && let Ok(Some(original)) = session.odb.commit(&commit_oid)
        && original.parents.len() == 2
        && original.parents[0] == head_commit
        && original.parents[1] == merge_oid
    {
        let status = merge_fast_forward(session, commit_oid, head_commit)?;
        if status != 0 {
            return Ok(status);
        }
        if flags & EDIT_MERGE_MSG != 0 {
            *check_todo = true;
            let status = replay_commit::do_commit(
                session,
                None,
                None,
                &reflog_action,
                AMEND_MSG | EDIT_MSG | VERIFY_MSG | ALLOW_EMPTY,
                Some(commit_oid),
            )?;
            return Ok(if status == 0 { 0 } else { 1 });
        }
        return Ok(0);
    }

    let author: Option<Vec<u8>>;
    if let Some(commit_oid) = item.commit {
        let info = message::load_commit(session, &commit_oid)?;
        write_author_script(session, &info.commit.author)?;
        session.message = info.message_from_subject.clone();
        author = Some(info.author.clone());
    } else {
        let info = ident::author_info(
            session.environment,
            &session.ident_settings,
            IdentFlags::STRICT,
        )
        .map_err(|failure| Failure::Fatal(ident::report_failure(failure)))?;
        let mut script = b"author ".to_vec();
        script.extend_from_slice(&info);
        write_author_script(session, &script)?;
        session.message = if let Some(oneline) = oneline {
            oneline.to_vec()
        } else {
            let mut text = b"Merge branch '".to_vec();
            text.extend_from_slice(&merge_label);
            text.push(b'\'');
            text
        };
        author = Some(info);
    }
    ctx.have_message = true;
    let merge_msg = session.message.clone();
    rebase_state::write_file(&session.repository.git_dir.join("MERGE_MSG"), &merge_msg)
        .map_err(Failure::Fatal)?;

    let mut walk = Walk::new(
        session.odb,
        session.repository,
        session.environment,
        session.directory,
    );
    let bases = walk.merge_bases(head_commit, merge_oid).map_err(Failure::Fatal)?;
    if bases.len() == 1 && bases[0] == merge_oid {
        return Ok(0);
    }
    let base = bases.first().copied();
    let base_label = merge_label.clone();
    let branch2 = merge_label.clone();
    let res = match merge::do_recursive_merge(
        session,
        base.as_ref(),
        Some(&merge_oid),
        &head_commit,
        Some(&base_label),
        Some(&branch2),
    ) {
        Ok(code) => code,
        Err(failure) => return Err(failure),
    };
    let message = session.message.clone();
    rebase_state::write_file(&session.repository.git_dir.join("MERGE_MSG"), &message)
        .map_err(Failure::Fatal)?;
    if res != 0 {
        pick::print_advice(session)?;
        return Ok(1);
    }
    let status = commit_merge_commit(
        session,
        vec![head_commit, merge_oid],
        author,
        &reflog_action,
        flags & EDIT_MERGE_MSG != 0,
    )?;
    if status == 0 && flags & EDIT_MERGE_MSG != 0 {
        *check_todo = true;
    }
    Ok(status)
}

fn merge_fast_forward(
    session: &mut Session<'_, '_>,
    to: Oid,
    from: Oid,
) -> SResult<i32> {
    if let Err(failure) = merge::checkout_fast_forward(session, &from, &to) {
        return match failure {
            Failure::Fatal(error) => Err(Failure::Fatal(error)),
            Failure::Printed => Ok(-1),
        };
    }
    let mut message = reflog_base(session);
    message.extend_from_slice(b": fast-forward");
    let update = RefUpdate {
        name: b"HEAD".to_vec(),
        new: Some(NewValue::Oid(to)),
        old: Some(OldValue::Oid(from)),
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
        Ok(()) => Ok(0),
        Err(error @ crate::Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(error) => {
            let text = match error {
                crate::Error::Fatal(text) | crate::Error::Failed { message: text, .. } => text,
                other => format!("{other:?}").into_bytes(),
            };
            session.error_line(&text)?;
            Ok(1)
        }
    }
}

fn save_todo_rebase(
    session: &mut Session<'_, '_>,
    list: &TodoList,
    reschedule: bool,
) -> SResult<()> {
    let todo_path = rebase_state::state_path(session.repository, "git-rebase-todo");
    let next = if reschedule { list.current } else { list.current + 1 };
    let offset = list.line_offset(next);
    crate::sequencer::write_atomic(&todo_path, &list.buf[offset..])?;
    if !reschedule && next > 0 {
        let done = rebase_state::state_path(session.repository, "done");
        let line = list.line(list.current);
        if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&done) {
            let _ = file.write_all(line);
        }
    }
    Ok(())
}

fn read_populate_todo(session: &mut Session<'_, '_>) -> SResult<TodoList> {
    let todo_path = rebase_state::state_path(session.repository, "git-rebase-todo");
    let data = match fs::read(&todo_path) {
        Ok(data) => data,
        Err(error) => {
            let mut text = b"could not open '".to_vec();
            text.extend_from_slice(todo_path.as_os_str().as_bytes());
            text.extend_from_slice(b"': ");
            text.extend_from_slice(crate::error::errno_text(&error).as_bytes());
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
    };
    let done_exists = rebase_state::state_path(session.repository, "done").exists();
    let mut list = todo::parse_insn_buffer(session, &data, true, done_exists)?;
    if list.had_error {
        session.error_line(b"please fix this using 'git rebase --edit-todo'.")?;
        return Err(Failure::Printed);
    }
    if list.items.is_empty() && !done_exists {
        session.error_line(b"no commits parsed.")?;
        return Err(Failure::Printed);
    }
    let done_path = rebase_state::state_path(session.repository, "done");
    if let Ok(done_data) = fs::read(&done_path)
        && !done_data.is_empty()
    {
        let done = todo::parse_insn_buffer(session, &done_data, true, true)?;
        list.done_nr = done.count_commands();
    }
    list.total_nr = list.done_nr + list.count_commands();
    let data = format!("{}\n", list.total_nr);
    rebase_state::write_state(session.repository, "end", data.as_bytes()).map_err(Failure::Fatal)?;
    Ok(list)
}

fn stopped_at_head(session: &mut Session<'_, '_>) -> SResult<()> {
    let mut stopped = None;
    if let Some(oid) = head_oid(session)?
        && let Some(object) = session.odb.read(&oid).map_err(Error::from).map_err(Failure::Fatal)?
        && let Ok(commit) = Commit::parse(&object.data, session.hash)
    {
        let short = session
            .names
            .abbreviate(&oid, Some(crate::diff::DEFAULT_ABBREV))
            .map_err(Failure::Fatal)?;
        let rest = commit::skip_blank_lines(&commit.message);
        let end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
        let mut text = b"Stopped at ".to_vec();
        text.extend_from_slice(&short);
        text.extend_from_slice(b" (");
        text.extend_from_slice(&rest[..end]);
        text.extend_from_slice(b")\n");
        stopped = Some(text);
    }
    match stopped {
        Some(text) => session.write_err(&text)?,
        None => session.write_err(b"Stopped at HEAD\n")?,
    }
    Ok(())
}

fn reread_todo_if_changed(session: &mut Session<'_, '_>, list: &mut TodoList) -> SResult<bool> {
    let todo_path = rebase_state::state_path(session.repository, "git-rebase-todo");
    let data = match fs::read(&todo_path) {
        Ok(data) => data,
        Err(error) => {
            let mut text = b"could not open '".to_vec();
            text.extend_from_slice(todo_path.as_os_str().as_bytes());
            text.extend_from_slice(b"': ");
            text.extend_from_slice(crate::error::errno_text(&error).as_bytes());
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
    };
    let offset = list.line_offset(list.current + 1);
    if data.len() != list.buf.len() - offset || data != list.buf[offset..] {
        let done_exists = rebase_state::state_path(session.repository, "done").exists();
        let mut fresh = todo::parse_insn_buffer(session, &data, true, done_exists)?;
        if fresh.had_error {
            session.error_line(b"please fix this using 'git rebase --edit-todo'.")?;
            return Err(Failure::Printed);
        }
        fresh.done_nr = list.done_nr;
        fresh.total_nr = list.total_nr;
        fresh.current = 0;
        *list = fresh;
        return Ok(true);
    }
    Ok(false)
}

fn pick_one_commit(
    session: &mut Session<'_, '_>,
    ctx: &mut ReplayCtx,
    list: &TodoList,
    final_fixup: bool,
    check_todo: &mut bool,
) -> SResult<i32> {
    let item = list.items[list.current].clone();
    let arg = list.arg(&item).to_vec();
    let outcome = pick::do_rebase_pick(session, ctx, &item, final_fixup, check_todo)?;
    let mut reschedule = false;
    let mut res = match outcome {
        PickOutcome::Error => {
            reschedule = true;
            -1
        }
        PickOutcome::Conflicts => 1,
        PickOutcome::Ok | PickOutcome::Dropped => 0,
    };
    if reschedule {
        let advice = rescheduled_advice(list, &item);
        let topic = Topic::MergeConflict;
        let _ = session.advise_plain(topic, &advice);
        return Ok(-1);
    }
    if item.command == TodoCommand::Edit {
        let conflicts = outcome == PickOutcome::Conflicts;
        let to_amend = outcome != PickOutcome::Conflicts && outcome != PickOutcome::Dropped;
        if matches!(outcome, PickOutcome::Ok | PickOutcome::Dropped) {
            let short = session
                .names
                .abbreviate(
                    item.commit.as_ref().unwrap_or(&Oid::null(session.hash)),
                    Some(crate::diff::DEFAULT_ABBREV),
                )
                .map_err(Failure::Fatal)?;
            let mut text = b"Stopped at ".to_vec();
            text.extend_from_slice(&short);
            text.extend_from_slice(b"...  ");
            text.extend_from_slice(&crate::ctype::trim(&arg));
            text.push(b'\n');
            session.write_err(&text)?;
        }
        return pick::error_with_patch(
            session,
            ctx,
            item.commit.as_ref(),
            &arg,
            i32::from(conflicts),
            to_amend,
        );
    }
    if outcome == PickOutcome::Ok {
        if let Some(oid) = &item.commit {
            pick::record_in_rewritten(session, oid, list.peek_command(1));
        }
        return Ok(0);
    }
    if outcome == PickOutcome::Dropped {
        if final_fixup {
            pick::flush_rewritten_pending(session);
        }
        return Ok(0);
    }
    if outcome == PickOutcome::Conflicts && item.command.is_fixup() {
        return pick::error_failed_squash(
            session,
            ctx,
            item.commit.as_ref().unwrap_or(&Oid::null(session.hash)),
            &arg,
        );
    }
    if outcome == PickOutcome::Conflicts {
        let mut to_amend = false;
        if item.command == TodoCommand::Reword
            && let Some(oid) = &item.commit
            && let Some(head) = head_oid(session)?
            && (*oid == head || session.options.squash_onto == Some(head))
        {
            to_amend = true;
        }
        return pick::error_with_patch(
            session,
            ctx,
            item.commit.as_ref(),
            &arg,
            res,
            to_amend,
        );
    }
    res = 0;
    let _ = res;
    Ok(0)
}

pub fn rescheduled_advice(list: &TodoList, item: &TodoItem) -> Vec<u8> {
    let line = list.line(list.items.iter().position(|candidate| candidate.offset == item.offset).unwrap_or(0));
    let mut out = b"Could not execute the todo command\n\n    ".to_vec();
    out.extend_from_slice(line);
    out.extend_from_slice(
        b"It has been rescheduled; To edit the command before continuing, please\nedit the todo list first:\n\n    git rebase --edit-todo\n    git rebase --continue\n",
    );
    out
}

pub fn pick_commits(
    session: &mut Session<'_, '_>,
    list: &mut TodoList,
    ctx: &mut ReplayCtx,
) -> SResult<u8> {
    state::read_and_refresh_cache(session)?;
    for name in ["message", "stopped-sha", "amend", "patch"] {
        let _ = fs::remove_file(rebase_state::state_path(session.repository, name));
    }
    let _ = fs::remove_file(session.repository.git_dir.join("MERGE_LABELS"));
    let _ = state::delete_ref(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        b"AUTO_MERGE",
    );
    let _ = state::delete_ref(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        b"REBASE_HEAD",
    );
    let mut reschedule = false;
    while list.current < list.items.len() {
        let item = list.items[list.current].clone();
        let arg = list.arg(&item).to_vec();
        let mut check_todo = false;
        state::read_and_refresh_cache(session)?;
        save_todo_rebase(session, list, reschedule)?;
        if item.command != TodoCommand::Comment {
            list.done_nr += 1;
            let msgnum = format!("{}\n", list.done_nr);
            rebase_state::write_state(session.repository, "msgnum", msgnum.as_bytes())
                .map_err(Failure::Fatal)?;
            if !session.options.quiet {
                let mut text = format!("Rebasing ({}/{})", list.done_nr, list.total_nr).into_bytes();
                if session.options.verbose {
                    text.push(b'\n');
                } else {
                    text.push(b'\r');
                }
                session.write_err(&text)?;
            }
        }
        let _ = fs::remove_file(rebase_state::state_path(session.repository, "author-script"));
        let _ = fs::remove_file(session.repository.git_dir.join("MERGE_HEAD"));
        if item.command == TodoCommand::Break {
            stopped_at_head(session)?;
            return Ok(0);
        }
        session.message.clear();
        ctx.have_message = false;
        let mut res: i32 = 0;
        if item.command.is_pick_or_similar() {
            let final_fixup = list.is_final_fixup();
            res = pick_one_commit(session, ctx, list, final_fixup, &mut check_todo)?;
            if res == 0 && item.command == TodoCommand::Edit {
                return Ok(0);
            }
            if res == 0 && item.command == TodoCommand::Reword {
                // reword already amended; nothing else to do
            }
        } else if item.command == TodoCommand::Exec {
            res = pick::do_exec(session, &arg)?;
            if res != 0 && session.options.reschedule_failed_exec {
                reschedule = true;
            }
            check_todo = true;
        } else if item.command == TodoCommand::Label {
            res = do_label(session, &arg)?;
            if res != 0 {
                reschedule = true;
            }
        } else if item.command == TodoCommand::Reset {
            res = do_reset(session, &arg)?;
            if res != 0 {
                reschedule = true;
            }
        } else if item.command == TodoCommand::Merge {
            res = do_merge(session, ctx, &item, &arg, item.flags, &mut check_todo)?;
            if res < 0 {
                reschedule = true;
            } else if let Some(oid) = &item.commit {
                pick::record_in_rewritten(session, oid, list.peek_command(1));
            }
            if res > 0 {
                let code = pick::error_with_patch(
                    session,
                    ctx,
                    item.commit.as_ref(),
                    &arg,
                    res,
                    false,
                )?;
                return Ok(code as u8);
            }
        } else if item.command == TodoCommand::UpdateRef {
            res = do_update_ref(session, &arg)?;
            if res != 0 {
                reschedule = true;
            }
        } else if item.command == TodoCommand::Drop
            || item.command == TodoCommand::Noop
            || item.command == TodoCommand::Comment
        {
        } else {
            session.error_line(b"unknown command")?;
            return Err(Failure::Printed);
        }

        if reschedule {
            let advice = rescheduled_advice(list, &item);
            session.advise_plain(Topic::MergeConflict, &advice)?;
            save_todo_rebase(session, list, true)?;
            if let Some(oid) = &item.commit {
                replay_commit::write_rebase_head(session, oid)?;
            }
            return Ok(1);
        } else if check_todo && res == 0 && reread_todo_if_changed(session, list)? {
            continue;
        }
        if res != 0 {
            return Ok(res as u8);
        }
        list.current += 1;
    }

    let head_name_path = rebase_state::state_path(session.repository, "head-name");
    let head_ref = fs::read(&head_name_path)
        .map(|data| crate::ctype::trim(&data).to_vec())
        .unwrap_or_default();
    if head_ref.starts_with(b"refs/") {
        let Some(head) = head_oid(session)? else {
            session.error_line(b"cannot read HEAD")?;
            return Err(Failure::Printed);
        };
        let orig_path = rebase_state::state_path(session.repository, "orig-head");
        let orig = fs::read(&orig_path)
            .ok()
            .and_then(|data| Oid::from_hex(session.hash, crate::ctype::trim(&data)));
        let Some(orig) = orig else {
            session.error_line(b"could not read orig-head")?;
            return Err(Failure::Printed);
        };
        let onto_path = rebase_state::state_path(session.repository, "onto");
        let onto = fs::read(&onto_path)
            .ok()
            .map(|data| crate::ctype::trim(&data).to_vec())
            .unwrap_or_default();
        let mut onto_text = b"".to_vec();
        onto_text.extend_from_slice(&head_ref);
        onto_text.extend_from_slice(b" onto ");
        onto_text.extend_from_slice(&onto);
        let msg = reflog_message(session, Some(b"finish"), Some(&onto_text));
        let context = crate::refs::UpdateContext {
            repository: session.repository,
            environment: session.environment,
            odb: session.odb,
        };
        let update = RefUpdate {
            name: head_ref.clone(),
            new: Some(NewValue::Oid(head)),
            old: Some(OldValue::Oid(orig)),
            symbolic: SymbolicPolicy::Follow,
            log: LogPolicy::Configured,
            message: msg,
        };
        if let Err(error) = session.refs.update(vec![update], &context) {
            let text = match error {
                crate::Error::Fatal(text) | crate::Error::Failed { message: text, .. } => text,
                other => format!("{other:?}").into_bytes(),
            };
            let mut line = b"could not update ".to_vec();
            line.extend_from_slice(&head_ref);
            let _ = &text;
            session.error_line(&line)?;
            return Err(Failure::Printed);
        }
        let mut return_text = b"returning to ".to_vec();
        return_text.extend_from_slice(&head_ref);
        let msg = reflog_message(session, Some(b"finish"), Some(&return_text));
        let symbolic = RefUpdate {
            name: b"HEAD".to_vec(),
            new: Some(NewValue::Symbolic(head_ref.clone())),
            old: None,
            symbolic: SymbolicPolicy::Replace,
            log: LogPolicy::Configured,
            message: msg,
        };
        if let Err(error) = session.refs.update(vec![symbolic], &context) {
            let text = match error {
                crate::Error::Fatal(text) | crate::Error::Failed { message: text, .. } => text,
                other => format!("{other:?}").into_bytes(),
            };
            let mut line = b"could not update HEAD to ".to_vec();
            line.extend_from_slice(&head_ref);
            let _ = &text;
            session.error_line(&line)?;
            return Err(Failure::Printed);
        }
    }
    pick::flush_rewritten_pending(session);
    pick::sift_rewritten(session);
    let autostash = rebase_state::state_path(session.repository, "autostash");
    if autostash.exists() {
        let _ = rebase_state::apply_autostash(session, &autostash)?;
    }
    if !session.options.quiet {
        let mut text = b"Successfully rebased and updated ".to_vec();
        text.extend_from_slice(&head_ref);
        text.extend_from_slice(b".\n");
        session.write_err(&text)?;
    }
    let quiet = session.options.quiet;
    let update_status = do_update_refs(session, quiet)?;
    rebase_state::remove_merge_state(session)?;
    if update_status != 0 {
        return Ok(1);
    }
    Ok(0)
}

/// Upstream `commit_staged_changes` for resuming at a conflict.
pub fn commit_staged_changes(
    session: &mut Session<'_, '_>,
    ctx: &mut ReplayCtx,
    todo_list: &TodoList,
) -> SResult<i32> {
    let mut flags = ALLOW_EMPTY | EDIT_MSG;
    if rebase_state::has_unstaged_changes(session, true)? {
        session.error_line(b"cannot rebase: You have unstaged changes.")?;
        return Ok(-1);
    }
    let is_clean = !rebase_state::has_uncommitted_changes(session, false)?;
    let message_path = rebase_state::state_path(session.repository, "message");
    if !is_clean && !message_path.exists() {
        session.error_line(
            b"you have staged changes in your working tree",
        )?;
        return Ok(-1);
    }
    let amend_path = rebase_state::state_path(session.repository, "amend");
    let mut final_fixup = false;
    if amend_path.exists() {
        let Some(head) = head_oid(session)? else {
            session.error_line(b"cannot amend non-existing commit")?;
            return Ok(-1);
        };
        let amend_data = fs::read(&amend_path).unwrap_or_default();
        let to_amend = Oid::from_hex(session.hash, crate::ctype::trim(&amend_data));
        let Some(to_amend) = to_amend else {
            session.error_line(b"invalid contents: 'rebase-merge/amend'")?;
            return Ok(-1);
        };
        if !is_clean && head != to_amend {
            session.error_line(
                b"\nYou have uncommitted changes in your working tree. Please, commit them\nfirst and then run 'git rebase --continue' again.",
            )?;
            return Ok(-1);
        }
        if !is_clean || ctx.current_fixup_count == 0 {
        } else if head != to_amend || !rebase_state::state_path(session.repository, "stopped-sha").exists() {
            if todo_list.peek_command(0).is_none_or(|command| !command.is_fixup()) {
                for name in ["message-fixup", "message-squash", "current-fixups"] {
                    let _ = fs::remove_file(rebase_state::state_path(session.repository, name));
                }
                ctx.current_fixups.clear();
                ctx.current_fixup_count = 0;
            }
        } else {
            ctx.current_fixup_count = ctx.current_fixup_count.saturating_sub(1);
            let mut trimmed = ctx.current_fixups.clone();
            while trimmed.last().is_some_and(|&byte| byte != b'\n') {
                trimmed.pop();
            }
            if trimmed.last() == Some(&b'\n') {
                trimmed.pop();
            }
            ctx.current_fixups = trimmed.clone();
            rebase_state::write_state(session.repository, "current-fixups", &trimmed)
                .map_err(Failure::Fatal)?;
            if ctx.current_fixup_count > 0
                && todo_list.peek_command(0).is_none_or(|command| !command.is_fixup())
            {
                final_fixup = true;
                if !ctx.seen_squash() && !ctx.seen_fixup_edit_msg() {
                    flags = (flags & !EDIT_MSG) | crate::sequencer::commit::CLEANUP_MSG;
                }
            } else if todo_list.peek_command(0).is_some_and(|command| command.is_fixup()) {
                let Some(head) = head_oid(session)? else {
                    session.error_line(b"could not parse HEAD")?;
                    return Ok(-1);
                };
                let info = message::load_commit(session, &head)?;
                let message = info.message_from_subject;
                rebase_state::write_state(session.repository, "message-squash", &message)
                    .map_err(Failure::Fatal)?;
            }
        }
        flags |= AMEND_MSG;
    }
    if is_clean {
        if matches!(session.refs.resolve(b"CHERRY_PICK_HEAD"), Ok(crate::refs::Resolution::Found { .. }))
            && state::delete_ref(
                session.repository,
                session.environment,
                session.odb,
                session.refs,
                b"CHERRY_PICK_HEAD",
            )
            .is_err()
        {
            session.error_line(b"could not remove CHERRY_PICK_HEAD")?;
            return Ok(-1);
        }
        let _ = fs::remove_file(session.repository.git_dir.join("MERGE_MSG"));
        if !final_fixup {
            return Ok(0);
        }
    }
    let reflog_action = reflog_message(session, Some(b"continue"), None);
    let msg_path = if final_fixup {
        None
    } else {
        Some(message_path.as_os_str().as_bytes().to_vec())
    };
    let author = pick::read_author_script(session, true)?;
    let status = replay_commit::do_commit(
        session,
        msg_path.as_deref(),
        author.as_deref(),
        &reflog_action,
        flags,
        None,
    )?;
    if status != 0 {
        session.error_line(b"could not commit staged changes.")?;
        return Ok(-1);
    }
    let _ = fs::remove_file(&amend_path);
    let _ = fs::remove_file(session.repository.git_dir.join("MERGE_HEAD"));
    let _ = state::delete_ref(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        b"AUTO_MERGE",
    );
    if final_fixup {
        let _ = fs::remove_file(rebase_state::state_path(session.repository, "message-fixup"));
        let _ = fs::remove_file(rebase_state::state_path(session.repository, "message-squash"));
    }
    if ctx.current_fixup_count > 0 {
        let _ = fs::remove_file(rebase_state::state_path(session.repository, "current-fixups"));
        ctx.current_fixups.clear();
        ctx.current_fixup_count = 0;
    }
    Ok(0)
}

/// Upstream `sequencer_continue` for `git rebase --continue`.
pub fn continue_rebase(
    session: &mut Session<'_, '_>,
    ctx: &mut ReplayCtx,
) -> SResult<u8> {
    state::read_and_refresh_cache(session)?;
    let mut list = read_populate_todo(session)?;
    let dropped = rebase_state::state_path(session.repository, "dropped");
    if dropped.exists() {
        let backup_path = rebase_state::state_path(session.repository, "git-rebase-todo.backup");
        if let Ok(data) = fs::read(&backup_path)
            && !data.is_empty()
        {
            let old = todo::parse_insn_buffer(session, &data, true, true)?;
            if todo::todo_list_check(session, &old, &list)? {
                return Err(Failure::Printed);
            }
        }
        let _ = fs::remove_file(&dropped);
    }
    if commit_staged_changes(session, ctx, &list)? != 0 {
        return Err(Failure::Printed);
    }
    let stopped = rebase_state::state_path(session.repository, "stopped-sha");
    if stopped.exists()
        && let Ok(data) = fs::read(&stopped)
    {
        let trimmed = crate::ctype::trim(&data);
        if let Some(oid) = Oid::from_hex(session.hash, trimmed) {
            pick::record_in_rewritten(session, &oid, list.peek_command(0));
        }
        let _ = fs::remove_file(&stopped);
    }
    match list.current {
        0 => {}
        _ => {}
    }
    pick_commits(session, &mut list, ctx)
}
