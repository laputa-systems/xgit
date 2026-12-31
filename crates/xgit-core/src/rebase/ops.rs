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
use crate::commit;
use crate::commit_object::Commit;
use crate::environment::Environment;
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::index::{FullIndex, Index};
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, Refs, SymbolicPolicy};
use crate::repository::Repository;
use crate::revwalk::Walk;

use crate::sequencer::commit::{self as replay_commit, ALLOW_EMPTY, AMEND_MSG, CLEANUP_MSG, EDIT_MSG, VERIFY_MSG};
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
            if let Ok(Some((peeled, object))) = session.odb.peel_tags(&named.oid) {
                if object.kind != ObjectKind::Commit {
                    let text = format!(
                        "object {} is a {}, not a commit",
                        named.oid,
                        object.kind.name()
                    );
                    session.error_line(text.as_bytes())?;
                    return Ok(None);
                }
                return Ok(Some(peeled));
            }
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
    rebase_state::state_path(session.repository, "update-refs")
}

fn read_update_refs(session: &mut Session<'_, '_>) -> BTreeMap<Vec<u8>, UpdateRefRecord> {
    let mut map = BTreeMap::new();
    let path = update_refs_path(session);
    let Ok(data) = fs::read(&path) else { return map };
    let lines: Vec<&[u8]> = data.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()).collect();
    let mut index = 0usize;
    while index + 2 < lines.len() {
        let name = lines[index].to_vec();
        let Some(before) = Oid::from_hex(session.hash, lines[index + 1]) else {
            let mut text = b"warning: update-refs file at '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.extend_from_slice(b"' is invalid\n");
            let _ = session.err.write_all(&text);
            break;
        };
        let Some(after) = Oid::from_hex(session.hash, lines[index + 2]) else {
            let mut text = b"warning: update-refs file at '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.extend_from_slice(b"' is invalid\n");
            let _ = session.err.write_all(&text);
            break;
        };
        let record = UpdateRefRecord {
            before: if before.is_null() { None } else { Some(before) },
            after: if after.is_null() { None } else { Some(after) },
        };
        map.insert(name, record);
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

/// Initializes the update-refs state file with every branch the todo list tracks.
pub fn init_update_refs_state(
    session: &Session<'_, '_>,
    entries: &[(Vec<u8>, Oid)],
) -> SResult<()> {
    let mut map = BTreeMap::new();
    for (name, oid) in entries {
        map.insert(
            name.clone(),
            UpdateRefRecord { before: Some(*oid), after: None },
        );
    }
    write_update_refs(session, &map)
}

/// Adds `update-ref` todo lines after each pick whose commit a local branch points at.
pub fn add_update_ref_commands(
    session: &mut Session<'_, '_>,
    list: &mut TodoList,
) -> SResult<()> {
    let current_head = match session.refs.read(b"HEAD").map_err(Failure::Fatal)? {
        Some(crate::refs::Target::Symbolic(name)) => Some(name),
        _ => None,
    };
    let mut branches = Vec::new();
    if let Ok(entries) = session.refs.list_all(b"refs/heads/") {
        for entry in entries {
            if let Ok(reference) = entry {
                branches.push((reference.name, reference.oid));
            }
        }
    }
    branches.reverse();
    let workspace = crate::reffilter::Workspace::open(
        session.repository,
        session.environment,
        session.directory,
    )
    .map_err(Failure::Fatal)?;
    let mut items = Vec::new();
    let mut tracked = Vec::new();
    let mut pending: Vec<(Vec<u8>, Oid)> = Vec::new();
    let flush_pending = |list: &mut TodoList, items: &mut Vec<TodoItem>, pending: &mut Vec<(Vec<u8>, Oid)>, tracked: &mut Vec<(Vec<u8>, Oid)>| {
        for (name, oid) in pending.drain(..) {
            let arg_offset = list.buf.len();
            list.buf.extend_from_slice(&name);
            list.buf.push(b'\n');
            items.push(TodoItem {
                command: TodoCommand::UpdateRef,
                commit: None,
                flags: 0,
                offset: arg_offset,
                arg_offset,
                arg_len: name.len(),
            });
            tracked.push((name, oid));
        }
    };
    for item in list.items.clone() {
        if !item.command.is_fixup() && !pending.is_empty() {
            flush_pending(list, &mut items, &mut pending, &mut tracked);
        }
        items.push(item.clone());
        let Some(commit) = item.commit else { continue };
        if matches!(item.command, TodoCommand::Drop) {
            continue;
        }
        for (name, oid) in &branches {
            if *oid != commit || current_head.as_deref() == Some(name.as_slice()) {
                continue;
            }
            if let Some(path) = crate::branch::checked_out_path_ignoring_current(&workspace, name)
                .map_err(Failure::Fatal)?
            {
                let mut line = session.comment_line.clone();
                line.extend_from_slice(b" Ref ");
                line.extend_from_slice(name);
                line.extend_from_slice(b" checked out at '");
                line.extend_from_slice(&path);
                line.push(b'\'');
                let arg_offset = list.buf.len();
                list.buf.extend_from_slice(&line);
                list.buf.push(b'\n');
                items.push(TodoItem {
                    command: TodoCommand::Comment,
                    commit: None,
                    flags: 0,
                    offset: arg_offset,
                    arg_offset,
                    arg_len: line.len(),
                });
                continue;
            }
            pending.push((name.clone(), *oid));
        }
    }
    flush_pending(list, &mut items, &mut pending, &mut tracked);
    list.items = items;
    init_update_refs_state(session, &tracked)?;
    Ok(())
}

/// Upstream `todo_list_filter_update_refs`.
pub fn todo_list_filter_update_refs(
    session: &mut Session<'_, '_>,
    list: &TodoList,
) -> SResult<()> {
    let mut map = read_update_refs(session);
    let mut updated = false;
    map.retain(|name, record| {
        if record.after.is_some() {
            return true;
        }
        let found = list.items.iter().any(|item| {
            item.command == TodoCommand::UpdateRef && list.arg(item) == name.as_slice()
        });
        if !found {
            updated = true;
        }
        found
    });
    for item in &list.items {
        if item.command != TodoCommand::UpdateRef {
            continue;
        }
        let name = list.arg(item).to_vec();
        if map.contains_key(&name) {
            continue;
        }
        let before = match session.refs.resolve(&name).map_err(Failure::Fatal)? {
            crate::refs::Resolution::Found { oid, .. } => Some(oid),
            _ => None,
        };
        map.insert(name, UpdateRefRecord { before, after: None });
        updated = true;
    }
    if updated {
        write_update_refs(session, &map)?;
    }
    Ok(())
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
            Err(error) => {
                let line = crate::reset::reflog_error(name, &error);
                if let crate::Error::Failed { message, .. } = line {
                    session.error_line(&message)?;
                }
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
    Ok(result)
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
    let mut author = match author {
        Some(author) => author,
        None => ident::author_info(session.environment, &session.ident_settings, IdentFlags::STRICT)
            .map_err(|failure| Failure::Fatal(ident::report_failure(failure)))?,
    };
    if options.ignore_date {
        let date = replay_commit::reset_date();
        author = replay_commit::author_with_date(
            session.environment,
            &session.ident_settings,
            &author,
            &date,
        )?;
    }
    let committer = if options.committer_date_is_author_date {
        replay_commit::committer_with_author_date(
            session.environment,
            &session.ident_settings,
            &author,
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
    let mut data = commit.to_bytes();
    replay_commit::sign_commit_data(session, &mut data)?;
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
    for name in ["MERGE_MSG", "MERGE_LABELS", "MERGE_MODE", "MERGE_HEAD"] {
        let _ = fs::remove_file(session.repository.git_dir.join(name));
    }
    if edit_message {
        let status = replay_commit::do_commit(
            session,
            None,
            None,
            reflog_action,
            AMEND_MSG | EDIT_MSG | VERIFY_MSG,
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
    let (merge_oid, merge_label) = heads[0].clone();
    let Some(head_commit) = head_oid(session)? else {
        session.error_line(b"cannot merge without a current revision")?;
        return Ok(-1);
    };
    if session.options.squash_onto == Some(head_commit) {
        if heads.len() > 1 {
            session.error_line(b"octopus merge cannot be executed on top of a [new root]")?;
            return Ok(-1);
        }
        return merge_fast_forward(session, merge_oid, head_commit);
    }
    let reflog_action = reflog_message(session, Some(b"merge"), None);
    let can_fast_forward = session.options.allow_ff
        && item.commit.is_some_and(|commit_oid| {
            matches!(
                session.odb.commit(&commit_oid),
                Ok(Some(original))
                    if original.parents.first() == Some(&head_commit)
                        && original.parents.len() == heads.len() + 1
                        && original.parents[1..]
                            .iter()
                            .zip(heads.iter())
                            .all(|(parent, (oid, _))| parent == oid)
            )
        });
    if can_fast_forward {
        let commit_oid = item.commit.unwrap_or(merge_oid);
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
                AMEND_MSG | EDIT_MSG | VERIFY_MSG,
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
        write_author_script(session, &info)?;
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
    let strategy = if heads.len() > 1 {
        Some(session.options.strategy.clone().unwrap_or_else(|| b"octopus".to_vec()))
    } else if matches!(session.options.strategy.as_deref(), None | Some(b"recursive") | Some(b"ort")) {
        None
    } else {
        session.options.strategy.clone()
    };
    if let Some(strategy) = strategy {
        let mut arguments = Vec::new();
        for xopt in &session.options.xopts {
            let mut word = b"--".to_vec();
            word.extend_from_slice(xopt);
            arguments.push(word);
        }
        for base in &bases {
            arguments.push(base.to_string().into_bytes());
        }
        arguments.push(b"--".to_vec());
        arguments.push(b"HEAD".to_vec());
        for (oid, _) in &heads {
            arguments.push(oid.to_string().into_bytes());
        }
        let status = {
            let Session { strategies, out, err, .. } = session;
            strategies.run(&strategy, &arguments, &mut **out, &mut **err)
        };
        let status = match status {
            Ok(status) => status,
            Err(error) => return Err(Failure::Fatal(error)),
        };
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
        if status >= 2 {
            return Ok(-1);
        }
        if status > 0 {
            pick::print_advice(session)?;
            return Ok(1);
        }
        let mut parents = vec![head_commit];
        parents.extend(heads.iter().map(|(oid, _)| *oid));
        let status = commit_merge_commit(
            session,
            parents,
            author,
            &reflog_action,
            flags & EDIT_MERGE_MSG != 0,
        )?;
        if status == 0 && flags & EDIT_MERGE_MSG != 0 {
            *check_todo = true;
        }
        return Ok(status);
    }
    if bases.len() == 1 && bases[0] == merge_oid {
        return Ok(0);
    }
    let base = bases.first().copied();
    let base_label = merge_label.clone();
    let branch2 = merge_label.clone();
    let merge_head = format!("{merge_oid}\n").into_bytes();
    rebase_state::write_file(&session.repository.git_dir.join("MERGE_HEAD"), &merge_head)
        .map_err(Failure::Fatal)?;
    rebase_state::write_file(&session.repository.git_dir.join("MERGE_MODE"), b"no-ff")
        .map_err(Failure::Fatal)?;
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
    if res < 0 {
        let _ = fs::remove_file(session.repository.git_dir.join("MERGE_MSG"));
        return Ok(-1);
    }
    if res > 0 {
        pick::print_advice(session)?;
        return Ok(1);
    }
    let mut parents = vec![head_commit];
    parents.extend(heads.iter().map(|(oid, _)| *oid));
    let status = commit_merge_commit(
        session,
        parents,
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
    let total_file = if rebase_state::is_apply_backend(session.repository) { "last" } else { "end" };
    rebase_state::write_state(session.repository, total_file, data.as_bytes())
        .map_err(Failure::Fatal)?;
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
            .abbreviate(&oid, None)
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
    reschedule: &mut bool,
) -> SResult<i32> {
    let item = list.items[list.current].clone();
    let arg = list.arg(&item).to_vec();
    let outcome = pick::do_rebase_pick(session, ctx, &item, final_fixup, check_todo)?;
    let mut res = match outcome {
        PickOutcome::Error => {
            *reschedule = true;
            -1
        }
        PickOutcome::Conflicts => 1,
        PickOutcome::Ok | PickOutcome::Dropped => 0,
    };
    if *reschedule {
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
                    None,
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
    let apply_mode = rebase_state::is_apply_backend(session.repository);
    let mut reschedule = false;
    while list.current < list.items.len() {
        let item = list.items[list.current].clone();
        let arg = list.arg(&item).to_vec();
        let mut check_todo = false;
        save_todo_rebase(session, list, reschedule)?;
        if item.command != TodoCommand::Comment {
            list.done_nr += 1;
            let count = format!("{}\n", list.done_nr);
            let count_file = if apply_mode { "next" } else { "msgnum" };
            rebase_state::write_state(session.repository, count_file, count.as_bytes())
                .map_err(Failure::Fatal)?;
            if !session.options.quiet && !apply_mode {
                let mut text = format!("Rebasing ({}/{})", list.done_nr, list.total_nr).into_bytes();
                if session.options.verbose {
                    text.push(b'\n');
                } else {
                    text.push(b'\r');
                }
                session.write_err(&text)?;
            }
            if apply_mode
                && !session.options.quiet
                && item.command.is_pick_or_similar()
                && let Some(oid) = &item.commit
            {
                let info = message::load_commit(session, oid)?;
                let mut text = b"Applying: ".to_vec();
                text.extend_from_slice(&info.subject);
                text.push(b'\n');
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
            res = pick_one_commit(session, ctx, list, final_fixup, &mut check_todo, &mut reschedule)?;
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
    if session.options.verbose {
        let orig_path = rebase_state::state_path(session.repository, "orig-head");
        if let Ok(data) = fs::read(&orig_path)
            && let Some(orig) = Oid::from_hex(session.hash, crate::ctype::trim(&data))
            && let Some(head) = head_oid(session)?
        {
            let stat = pick::render_diffstat(session, &orig, &head)?;
            if !stat.is_empty() {
                session.write_out(&stat)?;
            }
        }
    }
    pick::flush_rewritten_pending(session);
    pick::sift_rewritten(session);
    let autostash = rebase_state::state_path(session.repository, "autostash");
    if autostash.exists() {
        let _ = rebase_state::apply_autostash(session, &autostash)?;
    }
    if !session.options.quiet && !apply_mode {
        let mut text = b"Successfully rebased and updated ".to_vec();
        text.extend_from_slice(&head_ref);
        text.extend_from_slice(b".\n");
        session.write_err(&text)?;
    }
    let quiet = session.options.quiet;
    if do_update_refs(session, quiet)? != 0 {
        return Ok(1);
    }
    rebase_state::remove_merge_state(session)?;
    let maintenance_quiet = session.options.quiet && !session.options.verbose;
    // Upstream ignores auto maintenance failures; the child's diagnostics reach the user.
    let _ = crate::maintenance::run_auto_maintenance(
        session.repository,
        session.environment,
        session.directory,
        maintenance_quiet,
        false,
    );
    Ok(0)
}

/// Upstream `commit_staged_changes` for resuming at a conflict.
pub fn commit_staged_changes(
    session: &mut Session<'_, '_>,
    ctx: &mut ReplayCtx,
    todo_list: &TodoList,
) -> SResult<i32> {
    let apply_mode = rebase_state::is_apply_backend(session.repository);
    let mut flags = ALLOW_EMPTY | EDIT_MSG;
    if apply_mode {
        // `git am --resolved` commits the saved message without opening an editor,
        // stripping the conflict comment block from the message.
        flags = (flags & !EDIT_MSG) | CLEANUP_MSG;
    }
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
    let sub_action: &[u8] = if apply_mode {
        b"pick"
    } else {
        b"continue"
    };
    if apply_mode && !final_fixup {
        let data = fs::read(&message_path).unwrap_or_default();
        let end = data.iter().position(|&byte| byte == b'\n').unwrap_or(data.len());
        let mut text = b"Applying: ".to_vec();
        text.extend_from_slice(&data[..end]);
        text.push(b'\n');
        session.write_out(&text)?;
    }
    let reflog_action = reflog_message(session, Some(sub_action), None);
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


fn tree_leaf_paths(
    odb: &crate::odb::Odb,
    tree_oid: &Oid,
    hash: crate::oid::HashKind,
) -> SResult<std::collections::BTreeSet<Vec<u8>>> {
    let mut leaves = std::collections::BTreeSet::new();
    let mut visit = |entry: &crate::tree::Entry<'_>, _base: &[u8], path: &[u8]| -> crate::Result<crate::tree::Visit> {
        if entry.mode.is_directory() {
            return Ok(crate::tree::Visit::Recurse);
        }
        leaves.insert(path.to_vec());
        Ok(crate::tree::Visit::Skip)
    };
    let _ = hash;
    crate::tree::read_tree(odb, tree_oid, &crate::pathspec::Pathspec::default(), i64::MAX, &mut visit)
        .map_err(Failure::Fatal)?;
    Ok(leaves)
}

/// Reports untracked worktree files that block a checkout to `target`, in upstream's wording.
pub fn report_untracked_overwrite(session: &mut Session<'_, '_>, target: &Oid) -> SResult<()> {
    let Some(target_commit) = session.odb.commit(target).map_err(Error::from).map_err(Failure::Fatal)? else {
        return Ok(());
    };
    let head_tree = match state::resolve_head(session).map_err(Failure::Fatal)? {
        Some(head) => match session.odb.commit(&head).map_err(Error::from).map_err(Failure::Fatal)? {
            Some(commit) => commit.tree,
            None => return Ok(()),
        },
        None => return Ok(()),
    };
    let target_leaves = tree_leaf_paths(session.odb, &target_commit.tree, session.hash)?;
    let head_leaves = tree_leaf_paths(session.odb, &head_tree, session.hash)?;
    let index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        &session.index_path,
        FullIndex::NotRequired,
    )
    .map_err(Failure::Fatal)?;
    let tracked: std::collections::BTreeSet<Vec<u8>> =
        index.entries().iter().map(|entry| entry.path.clone()).collect();
    let root = session
        .repository
        .work_tree
        .as_deref()
        .unwrap_or(session.repository.git_dir.as_path());
    let mut conflicting = Vec::new();
    for path in target_leaves {
        if head_leaves.contains(&path) || tracked.contains(&path) {
            continue;
        }
        if std::fs::symlink_metadata(root.join(std::ffi::OsStr::from_bytes(&path))).is_ok() {
            conflicting.push(path);
        }
    }
    if conflicting.is_empty() {
        return Ok(());
    }
    let mut text = b"The following untracked working tree files would be overwritten by checkout:\n".to_vec();
    for path in conflicting {
        text.push(b'\t');
        text.extend_from_slice(&path);
        text.push(b'\n');
    }
    text.extend_from_slice(b"Please move or remove them before you switch branches.\nAborting\n");
    session.error_line(&text)?;
    Ok(())
}
