//! One step of an interactive rebase: pick, reword, edit, squash, fixup, exec, break,
//! label, reset, merge and update-ref, and the loop that drives them.
//!
//! Ported from upstream `sequencer.c` (`do_pick_commit`, `pick_commits`, `do_exec`,
//! `do_label`, `do_reset`, `do_merge`, `do_update_ref`, `update_squash_messages`,
//! `error_with_patch`, `write_author_script`).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::advice::Topic;
use crate::commit;
use crate::commit_object::Commit;
use crate::ident::{self, IdentFlags};
use crate::index::{FullIndex, Index, Stage};
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::pretty;
use crate::refs::{LogPolicy, NewValue, OldValue, RefUpdate, SymbolicPolicy};
use crate::run_command::ChildProcess;
use crate::trailer;

use crate::sequencer::commit::{
    self as replay_commit, ALLOW_EMPTY, AMEND_MSG, CREATE_ROOT_COMMIT, EDIT_MSG, VERIFY_MSG,
};
use crate::sequencer::merge;
use crate::sequencer::message;
use crate::sequencer::state;
use crate::sequencer::{Failure, SResult, Session};
use crate::Error;

use super::state as rebase_state;
use super::todo::{EDIT_FIXUP_MSG, REPLACE_FIXUP_MSG, TodoCommand, TodoItem};

#[derive(Clone, Debug, Default)]
pub struct ReplayCtx {
    pub current_fixups: Vec<u8>,
    pub current_fixup_count: u32,
    pub have_message: bool,
}

impl ReplayCtx {
    pub fn seen_squash(&self) -> bool {
        self.current_fixups.starts_with(b"squash")
            || self.current_fixups.windows(7).any(|window| window == b"\nsquash")
    }

    pub fn seen_fixup_edit_msg(&self) -> bool {
        self.current_fixups.starts_with(b"fixup -c")
            || self.current_fixups.windows(9).any(|window| window == b"\nfixup -c")
    }
}

pub const RESOLVE_MESSAGE: &[u8] = b"Resolve all conflicts manually, mark them as resolved with\n\"git add/rm <conflicted_files>\", then run \"git rebase --continue\".\nYou can instead skip this commit: run \"git rebase --skip\".\nTo abort and get back to the state before \"git rebase\", run \"git rebase --abort\".\n";

pub fn reflog_base(session: &Session<'_, '_>) -> Vec<u8> {
    if let Some(action) = &session.options.reflog_action {
        return action.clone();
    }
    if let Some(value) = session.environment.get("GIT_REFLOG_ACTION") {
        return value.as_bytes().to_vec();
    }
    b"rebase".to_vec()
}

pub fn reflog_message(
    session: &Session<'_, '_>,
    sub_action: Option<&[u8]>,
    text: Option<&[u8]>,
) -> Vec<u8> {
    let mut out = reflog_base(session);
    if let Some(sub) = sub_action {
        out.extend_from_slice(b" (");
        out.extend_from_slice(sub);
        out.push(b')');
    }
    if let Some(text) = text {
        out.extend_from_slice(b": ");
        out.extend_from_slice(text);
    }
    out
}

pub fn write_state(
    session: &Session<'_, '_>,
    name: &str,
    data: &[u8],
) -> SResult<()> {
    rebase_state::write_state(session.repository, name, data).map_err(Failure::Fatal)
}

pub fn unlink_state(session: &Session<'_, '_>, name: &str) {
    let _ = fs::remove_file(rebase_state::state_path(session.repository, name));
}

pub fn state_exists(session: &Session<'_, '_>, name: &str) -> bool {
    rebase_state::state_path(session.repository, name).exists()
}

fn read_state(session: &Session<'_, '_>, name: &str) -> Option<Vec<u8>> {
    fs::read(rebase_state::state_path(session.repository, name)).ok()
}

/// Upstream `write_author_script` for the value of an `author` header.
pub fn write_author_script(session: &Session<'_, '_>, author_line: &[u8]) -> SResult<()> {
    let rest = author_line;
    if rest.is_empty() {
        unlink_state(session, "author-script");
        return Ok(());
    }
    let mut out = Vec::new();
    out.extend_from_slice(b"GIT_AUTHOR_NAME=");
    let mut name = Vec::new();
    let mut at = 0usize;
    while at < rest.len() && rest[at] != b'\n' && rest[at] != b'\r' {
        if rest[at..].starts_with(b" <") {
            at += 2;
            break;
        }
        name.push(rest[at]);
        at += 1;
    }
    crate::quote::shell(&name, &mut out);
    out.extend_from_slice(b"\nGIT_AUTHOR_EMAIL=");
    let mut email = Vec::new();
    while at < rest.len() && rest[at] != b'\n' && rest[at] != b'\r' {
        if rest[at..].starts_with(b"> ") {
            at += 2;
            break;
        }
        email.push(rest[at]);
        at += 1;
    }
    crate::quote::shell(&email, &mut out);
    out.extend_from_slice(b"\nGIT_AUTHOR_DATE='@");
    let mut date = Vec::new();
    while at < rest.len() && rest[at] != b'\n' && rest[at] != b'\r' {
        if rest[at] == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            date.push(rest[at]);
        }
        at += 1;
    }
    out.extend_from_slice(&date);
    out.push(b'\'');
    write_state(session, "author-script", &out)
}

/// Reads the author script into an author identity line. `None` when the file is missing.
pub fn read_author_script(session: &mut Session<'_, '_>, allow_missing: bool) -> SResult<Option<Vec<u8>>> {
    let path = rebase_state::state_path(session.repository, "author-script");
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && allow_missing => return Ok(None),
        Err(error) => {
            let mut text = b"could not open '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.extend_from_slice(b"' for reading: ");
            text.extend_from_slice(crate::error::errno_text(&error).as_bytes());
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
    };
    let mut name = None;
    let mut email = None;
    let mut date = None;
    for line in data.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Some(eq) = line.iter().position(|&byte| byte == b'=') else {
            let mut text = b"no key present in '".to_vec();
            text.extend_from_slice(line);
            text.push(b'\'');
            session.error_line(&text)?;
            return Err(Failure::Printed);
        };
        let key = &line[..eq];
        let raw = &line[eq + 1..];
        let Some((value, rest)) = crate::quote::shell_unquote(raw) else {
            let mut text = b"unable to dequote value of '".to_vec();
            text.extend_from_slice(key);
            text.push(b'\'');
            session.error_line(&text)?;
            return Err(Failure::Printed);
        };
        if !rest.is_empty() {
            let mut text = b"unable to dequote value of '".to_vec();
            text.extend_from_slice(key);
            text.push(b'\'');
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
        match key {
            b"GIT_AUTHOR_NAME" => {
                if name.is_some() {
                    session.error_line(b"'GIT_AUTHOR_NAME' already given")?;
                    return Err(Failure::Printed);
                }
                name = Some(value);
            }
            b"GIT_AUTHOR_EMAIL" => {
                if email.is_some() {
                    session.error_line(b"'GIT_AUTHOR_EMAIL' already given")?;
                    return Err(Failure::Printed);
                }
                email = Some(value);
            }
            b"GIT_AUTHOR_DATE" => {
                if date.is_some() {
                    session.error_line(b"'GIT_AUTHOR_DATE' already given")?;
                    return Err(Failure::Printed);
                }
                date = Some(value);
            }
            _ => {
                let mut text = b"unknown variable '".to_vec();
                text.extend_from_slice(key);
                text.push(b'\'');
                session.error_line(&text)?;
            }
        }
    }
    let (name, email, date) = match (name, email, date) {
        (Some(name), Some(email), Some(date)) => (name, email, date),
        (name, email, date) => {
            if name.is_none() {
                session.error_line(b"missing 'GIT_AUTHOR_NAME'")?;
            }
            if email.is_none() {
                session.error_line(b"missing 'GIT_AUTHOR_EMAIL'")?;
            }
            if date.is_none() {
                session.error_line(b"missing 'GIT_AUTHOR_DATE'")?;
            }
            return Err(Failure::Printed);
        }
    };
    let identity = ident::fmt_ident(
        session.environment,
        &session.ident_settings,
        Some(&name[..]),
        Some(&email[..]),
        ident::Role::Author,
        Some(date.as_slice()),
        IdentFlags::STRICT,
    )
    .map_err(|failure| Failure::Fatal(ident::report_failure(failure)))?;
    Ok(Some(identity))
}

fn add_squash_combination_header(out: &mut Vec<u8>, n: usize, comment: &[u8]) {
    out.extend_from_slice(comment);
    out.extend_from_slice(format!(" This is a combination of {n} commits.").as_bytes());
}

fn add_squash_message_header(out: &mut Vec<u8>, n: usize, skip: bool, comment: &[u8]) {
    out.extend_from_slice(comment);
    out.push(b' ');
    if n == 1 {
        out.extend_from_slice(if skip {
            b"The 1st commit message will be skipped:"
        } else {
            b"This is the 1st commit message:"
        });
    } else if skip {
        out.extend_from_slice(format!("The commit message #{n} will be skipped:").as_bytes());
    } else {
        out.extend_from_slice(format!("This is the commit message #{n}:").as_bytes());
    }
}

fn squash_subject_comment_len(body: &[u8], squashing: bool) -> usize {
    if body.starts_with(b"amend!")
        || (squashing && (body.starts_with(b"squash!") || body.starts_with(b"fixup!")))
    {
        commit::commit_subject_length(body)
    } else {
        0
    }
}

fn add_commented_lines(out: &mut Vec<u8>, comment: &[u8], text: &[u8]) {
    super::todo::add_commented_lines(out, comment, text);
}

fn add_commented_lines_skipping_existing(out: &mut Vec<u8>, comment: &[u8], text: &[u8]) {
    let mut rest = text;
    while !comment.is_empty() && rest.starts_with(comment) {
        let count = rest
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(rest.len(), |offset| offset + 1);
        out.extend_from_slice(&rest[..count]);
        rest = &rest[count..];
    }
    add_commented_lines(out, comment, rest);
}

fn update_comment_bufs(buf1: &mut Vec<u8>, buf2: &mut Vec<u8>, n: usize, comment: &[u8]) {
    buf1.clear();
    buf1.extend_from_slice(comment);
    buf1.push(b' ');
    buf1.extend_from_slice(format!("This is the commit message #{n}:").as_bytes());
    buf1.push(b'\n');
    buf2.clear();
    buf2.extend_from_slice(comment);
    buf2.push(b' ');
    buf2.extend_from_slice(format!("The commit message #{n} will be skipped:").as_bytes());
    buf2.push(b'\n');
}

fn update_squash_message_for_fixup(msg: &mut Vec<u8>, comment: &[u8]) {
    let orig = msg.clone();
    msg.clear();
    let mut buf1 = super::todo::commented_lines(comment, b"This is the 1st commit message:");
    let mut buf2 = super::todo::commented_lines(comment, b"The 1st commit message will be skipped:");
    let mut i = 1usize;
    let mut copy_commented = false;
    let mut start = 0usize;
    let mut at = 0usize;
    let copy = |out: &mut Vec<u8>, from: usize, to: usize, commented: bool, comment: &[u8]| {
        if commented {
            add_commented_lines_skipping_existing(out, comment, &orig[from..to]);
        } else {
            out.extend_from_slice(&orig[from..to]);
        }
    };
    while at < orig.len() {
        if orig[at..].starts_with(&buf1) {
            let mut next = at + buf1.len();
            let off = usize::from(at > start + 1 && orig[at - 2] == b'\n');
            copy(msg, start, at - off, copy_commented, comment);
            if off != 0 {
                msg.push(b'\n');
            }
            msg.extend_from_slice(&buf2);
            if orig.get(next) == Some(&b'\n') {
                msg.push(b'\n');
                next += 1;
            }
            start = next;
            at = next;
            copy_commented = true;
            i += 1;
            update_comment_bufs(&mut buf1, &mut buf2, i, comment);
        } else if orig[at..].starts_with(&buf2) {
            let next = at + buf2.len();
            let off = usize::from(at > start + 1 && orig[at - 2] == b'\n');
            copy(msg, start, at - off, copy_commented, comment);
            start = at - off;
            at = next;
            copy_commented = false;
            i += 1;
            update_comment_bufs(&mut buf1, &mut buf2, i, comment);
        } else {
            at = orig[at..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(orig.len(), |offset| at + offset + 1);
        }
    }
    copy(msg, start, orig.len(), copy_commented, comment);
}

fn append_squash_message(
    session: &mut Session<'_, '_>,
    ctx: &mut ReplayCtx,
    buf: &mut Vec<u8>,
    body: &[u8],
    command: TodoCommand,
    flags: u32,
) -> SResult<()> {
    let comment = session.comment_line.clone();
    let commented_len = squash_subject_comment_len(body, command == TodoCommand::Squash || ctx.seen_squash());
    buf.push(b'\n');
    ctx.current_fixup_count += 1;
    add_squash_message_header(buf, ctx.current_fixup_count as usize + 1, false, &comment);
    buf.extend_from_slice(b"\n\n");
    add_commented_lines(buf, &comment, &body[..commented_len]);
    let fixup_off = buf.len();
    buf.extend_from_slice(&body[commented_len..]);
    let is_fixup_flag = command == TodoCommand::Fixup
        && (flags & (REPLACE_FIXUP_MSG | EDIT_FIXUP_MSG) != 0);
    if is_fixup_flag && !ctx.seen_squash() {
        if session.options.signoff {
            let committer = commit::committer_name(session.environment, &session.ident_settings)
                .map_err(|error| Failure::Fatal(error))?;
            trailer::append_signoff(
                buf,
                0,
                false,
                &session.repository.config,
                session.environment,
                &comment,
                &committer,
            )
            .map_err(Failure::Fatal)?;
        }
        if !session.options.trailer_args.is_empty() {
            trailer::amend_strbuf_with_trailers(
                buf,
                &session.repository.config,
                session.environment,
                &comment,
                &session.options.trailer_args,
            )
            .map_err(Failure::Fatal)?;
        }
        if command == TodoCommand::Fixup
            && flags & REPLACE_FIXUP_MSG != 0
            && (state_exists(session, "message-fixup") || !state_exists(session, "message-squash"))
        {
            let fixup_msg = commit::skip_blank_lines(&buf[fixup_off..]).to_vec();
            write_state(session, "message-fixup", &fixup_msg)?;
        } else {
            unlink_state(session, "message-fixup");
        }
    } else {
        unlink_state(session, "message-fixup");
    }
    Ok(())
}

/// Upstream `update_squash_messages`.
pub fn update_squash_messages(
    session: &mut Session<'_, '_>,
    ctx: &mut ReplayCtx,
    command: TodoCommand,
    commit_oid: &Oid,
    flags: u32,
) -> SResult<()> {
    let comment = session.comment_line.clone();
    let output_encoding =
        pretty::commit_output_encoding(&session.repository.config).map_err(Failure::Fatal)?;
    let mut buf = Vec::new();
    let mut ctx = ctx;
    if ctx.current_fixup_count > 0 {
        let Some(existing) = read_state(session, "message-squash") else {
            session.error_line(b"could not read 'rebase-merge/message-squash'")?;
            return Err(Failure::Printed);
        };
        let eol = if existing.starts_with(&comment) {
            existing.iter().position(|&byte| byte == b'\n').unwrap_or(existing.len())
        } else {
            0
        };
        let mut header = Vec::new();
        add_squash_combination_header(&mut header, ctx.current_fixup_count as usize + 2, &comment);
        buf.extend_from_slice(&header[..]);
        buf.extend_from_slice(&existing[eol..]);
        if command == TodoCommand::Fixup
            && flags & (REPLACE_FIXUP_MSG | EDIT_FIXUP_MSG) != 0
            && !ctx.seen_squash()
        {
            update_squash_message_for_fixup(&mut buf, &comment);
        }
    } else {
        let Some(head_oid) = state::resolve_head(session).map_err(Failure::Fatal)? else {
            session.error_line(b"need a HEAD to fixup")?;
            return Err(Failure::Printed);
        };
        let Some(head_commit) = session.odb.commit(&head_oid).map_err(Error::from).map_err(Failure::Fatal)? else {
            session.error_line(b"could not read HEAD")?;
            return Err(Failure::Printed);
        };
        let head_message = pretty::logmsg_reencode(
            &session
                .odb
                .read(&head_oid)
                .map_err(Error::from)
                .map_err(Failure::Fatal)?
                .map(|object| object.data)
                .unwrap_or_default(),
            Some(&output_encoding),
        )
        .0;
        let head_parsed =
            Commit::parse(&head_message, session.hash).map_err(Failure::Fatal)?;
        let body = commit::skip_blank_lines(&head_parsed.message).to_vec();
        let is_fixup_flag =
            command == TodoCommand::Fixup && flags & (REPLACE_FIXUP_MSG | EDIT_FIXUP_MSG) != 0;
        if command == TodoCommand::Fixup && flags & (REPLACE_FIXUP_MSG | EDIT_FIXUP_MSG) == 0 {
            write_state(session, "message-fixup", &body)?;
        }
        add_squash_combination_header(&mut buf, 2, &comment);
        buf.push(b'\n');
        add_squash_message_header(&mut buf, 1, is_fixup_flag, &comment);
        buf.extend_from_slice(b"\n\n");
        if is_fixup_flag {
            add_commented_lines(&mut buf, &comment, &body);
        } else {
            buf.extend_from_slice(&body);
        }
        let _ = head_commit;
    }
    let message = pretty::logmsg_reencode(
        &session
            .odb
            .read(commit_oid)
            .map_err(Error::from)
            .map_err(Failure::Fatal)?
            .map(|object| object.data)
            .unwrap_or_default(),
        Some(&output_encoding),
    )
    .0;
    let parsed = Commit::parse(&message, session.hash).map_err(Failure::Fatal)?;
    let body = commit::skip_blank_lines(&parsed.message);
    let is_fixup_flag = command == TodoCommand::Fixup
        && flags & (REPLACE_FIXUP_MSG | EDIT_FIXUP_MSG) != 0;
    if command == TodoCommand::Squash || is_fixup_flag {
        append_squash_message(session, &mut ctx, &mut buf, body, command, flags)?;
    } else if command == TodoCommand::Fixup {
        buf.push(b'\n');
        ctx.current_fixup_count += 1;
        add_squash_message_header(&mut buf, ctx.current_fixup_count as usize + 1, true, &comment);
        buf.extend_from_slice(b"\n\n");
        add_commented_lines(&mut buf, &comment, body);
    }
    write_state(session, "message-squash", &buf)?;
    let fixup_flag = if is_fixup_flag && flags & EDIT_FIXUP_MSG != 0 { " -c" } else { "" };
    if !ctx.current_fixups.is_empty() {
        ctx.current_fixups.push(b'\n');
    }
    ctx.current_fixups.extend_from_slice(command.name());
    ctx.current_fixups.extend_from_slice(fixup_flag.as_bytes());
    ctx.current_fixups.push(b' ');
    ctx.current_fixups.extend_from_slice(commit_oid.to_string().as_bytes());
    write_state(session, "current-fixups", &ctx.current_fixups)?;
    Ok(())
}

pub fn record_in_rewritten(session: &Session<'_, '_>, oid: &Oid, next: Option<TodoCommand>) {
    let path = rebase_state::state_path(session.repository, "rewritten-pending");
    let mut data = oid.to_string().into_bytes();
    data.push(b'\n');
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(&data);
    }
    let is_fixup = next.is_some_and(|command| command.is_fixup());
    if !is_fixup {
        flush_rewritten_pending(session);
    }
}

pub fn flush_rewritten_pending(session: &Session<'_, '_>) {
    let pending = rebase_state::state_path(session.repository, "rewritten-pending");
    let Ok(data) = fs::read(&pending) else { return };
    let Ok(crate::refs::Resolution::Found { oid: new_oid, .. }) =
        session.refs.resolve(b"HEAD")
    else {
        return;
    };
    let list = rebase_state::state_path(session.repository, "rewritten-list");
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&list) {
        for line in data.split(|&byte| byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let _ = file.write_all(line);
            let _ = file.write_all(b" ");
            let _ = file.write_all(new_oid.to_string().as_bytes());
            let _ = file.write_all(b"\n");
        }
    }
    let _ = fs::remove_file(&pending);
}

pub fn sift_rewritten(session: &Session<'_, '_>) {
    let list = rebase_state::state_path(session.repository, "rewritten-list");
    let Ok(data) = fs::read(&list) else { return };
    if data.is_empty() {
        return;
    }
    let notes = match crate::notes::Notes::new(
        session.repository,
        session.environment,
        session.refs,
        session.odb,
        session.directory,
    ) {
        Ok(notes) => notes,
        Err(_) => return,
    };
    if let Ok(Some(mut rewrite)) =
        crate::notes::init_copy_notes_for_rewrite(&notes, b"rebase")
    {
        for line in data.split(|&byte| byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let mut parts = line.split(|&byte| byte == b' ').filter(|part| !part.is_empty());
            let from = parts.next().and_then(|text| Oid::from_hex(session.hash, text));
            let to = parts.next().and_then(|text| Oid::from_hex(session.hash, text));
            if let (Some(from), Some(to)) = (from, to) {
                let _ = rewrite.copy_note_for_rewrite(&notes, &from, &to);
            }
        }
        let _ = rewrite.finish_copy_notes_for_rewrite(&notes, b"Notes added by 'git notes copy'");
    }
    let root = session
        .repository
        .work_tree
        .as_deref()
        .unwrap_or(session.repository.git_dir.as_path());
    run_post_rewrite_hook(session, &list, root);
}

fn run_post_rewrite_hook(session: &Session<'_, '_>, list: &Path, root: &Path) {
    use std::ffi::OsStr;
    let env = session.environment;
    let place = crate::hooks::Place {
        repository: Some(session.repository),
        directory: root,
        prefix: OsString::new(),
    };
    let notices = crate::odb::Notices::default();
    let Ok(advises) = crate::hooks::advises(&session.repository.config) else { return };
    let Ok(hooks) = crate::hooks::Hooks::load(
        place,
        &session.repository.config,
        env,
        advises,
        &notices,
    ) else {
        return;
    };
    let arguments = [OsString::from("rebase")];
    let options = crate::hooks::RunOptions {
        arguments: &arguments,
        stdin: Some(list),
        ..Default::default()
    };
    let _ = hooks.run(OsStr::new("post-rewrite"), &options);
}

fn render_patch(
    session: &Session<'_, '_>,
    parent_tree: Oid,
    commit_tree: Oid,
    full_index: bool,
) -> SResult<Vec<u8>> {
    let attributes = crate::attributes::Attributes::load(
        session.environment,
        &session.repository.config,
        session.repository.work_tree.as_deref(),
        Some(&session.repository.common_dir),
    )
    .map_err(Failure::Fatal)?;
    let quote_path = session
        .repository
        .config
        .flag("core.quotepath")
        .map_err(Failure::Fatal)?
        .unwrap_or(true);
    let diff_env = crate::diff::DiffEnv {
        odb: session.odb,
        config: &session.repository.config,
        attributes: Some(&attributes),
        sources: crate::attributes::Sources {
            repository: Some(session.repository),
            odb: Some(session.odb),
            index: None,
        },
        quote_path,
        ellipsis: false,
    };
    let mut options = crate::diff::Options::new();
    options.output_format = crate::diff::DIFF_FORMAT_PATCH;
    options.full_index = full_index;
    options.finalize(session.hash, &session.repository.config).map_err(Failure::Fatal)?;
    let mut pairs = Vec::new();
    crate::diff::diff_trees(
        session.odb,
        &mut pairs,
        Some(parent_tree),
        Some(commit_tree),
        b"",
        &mut options,
        2048,
    )
    .map_err(Failure::Fatal)?;
    crate::diffcore::standard(&mut options, &mut pairs, session.odb).map_err(Failure::Fatal)?;
    let mut patch = Vec::new();
    crate::diff::flush(&mut options, &pairs, &diff_env, &mut patch).map_err(Failure::Fatal)?;
    Ok(patch)
}

enum PatchApply {
    Applied,
    Rejected,
    Fixed { base_tree: Oid, their_tree: Oid },
}

fn run_patch_apply(
    session: &Session<'_, '_>,
    environment: &crate::environment::Environment,
    patch: &[u8],
    options: crate::apply::Options,
) -> crate::Result<(u8, Vec<u8>, Vec<u8>)> {
    let mut input = patch;
    let mut output = Vec::new();
    let mut errors = Vec::new();
    let status = crate::apply::run(crate::apply::Run {
        environment,
        repository: Some(session.repository),
        odb: Some(session.odb),
        config: &session.repository.config,
        prefix: b"",
        directory: session.directory,
        options,
        arguments: vec![b"-".to_vec()],
        stdin: &mut input,
        stdout: &mut output,
        stderr: &mut errors,
    })?;
    Ok((status, output, errors))
}

fn write_index_tree(session: &Session<'_, '_>, path: &Path) -> SResult<Oid> {
    let mut index = Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        path,
        FullIndex::NotRequired,
    )
    .map_err(Failure::Fatal)?;
    match crate::cache_tree::write_tree(
        &mut index,
        session.odb,
        &session.writer,
        crate::cache_tree::WriteFlags::default(),
        None,
    )
    .map_err(Failure::Fatal)?
    {
        crate::cache_tree::Answer::Tree(oid) => Ok(oid),
        _ => Err(Failure::Printed),
    }
}

/// Rebuilds the base and whitespace-fixed result trees through a temporary index, as upstream
/// `git am`'s three-way fallback does.
fn fixed_patch_trees(session: &mut Session<'_, '_>, patch: &[u8]) -> SResult<Option<(Oid, Oid)>> {
    let whitespace = session.options.whitespace.clone();
    let ignore_whitespace = session.options.apply_ignore_whitespace;
    let temp_path = rebase_state::state_path(session.repository, "patch-merge-index");
    let _ = fs::remove_file(&temp_path);
    let mut ancestor_options = crate::apply::Options::default();
    ancestor_options.fake_ancestor = Some(temp_path.as_os_str().as_bytes().to_vec());
    ancestor_options.whitespace = whitespace.clone();
    if ignore_whitespace {
        ancestor_options.ignore_whitespace = Some(true);
    }
    let Ok((status, _, _)) = run_patch_apply(session, session.environment, patch, ancestor_options) else {
        let _ = fs::remove_file(&temp_path);
        return Ok(None);
    };
    if status != 0 {
        let _ = fs::remove_file(&temp_path);
        return Ok(None);
    }
    let base_tree = match write_index_tree(session, &temp_path) {
        Ok(tree) => tree,
        Err(_) => {
            let _ = fs::remove_file(&temp_path);
            return Ok(None);
        }
    };
    let mut environment = session.environment.clone();
    environment.set("GIT_INDEX_FILE", OsStr::from_bytes(temp_path.as_os_str().as_bytes()));
    let mut cached_options = crate::apply::Options::default();
    cached_options.cached = true;
    cached_options.whitespace = whitespace;
    if ignore_whitespace {
        cached_options.ignore_whitespace = Some(true);
    }
    let Ok((status, _, _)) = run_patch_apply(session, &environment, patch, cached_options) else {
        let _ = fs::remove_file(&temp_path);
        return Ok(None);
    };
    if status != 0 {
        let _ = fs::remove_file(&temp_path);
        return Ok(None);
    }
    let their_tree = match write_index_tree(session, &temp_path) {
        Ok(tree) => tree,
        Err(_) => {
            let _ = fs::remove_file(&temp_path);
            return Ok(None);
        }
    };
    let _ = fs::remove_file(&temp_path);
    Ok(Some((base_tree, their_tree)))
}

/// Applies one commit patch with the rebase apply backend's patch options.
fn apply_patch(session: &mut Session<'_, '_>, patch: &[u8]) -> SResult<PatchApply> {
    let mut options = crate::apply::Options::default();
    options.index = true;
    options.whitespace = session.options.whitespace.clone();
    if session.options.apply_ignore_whitespace {
        options.ignore_whitespace = Some(true);
    }
    let (status, output, errors) = match run_patch_apply(session, session.environment, patch, options) {
        Ok(result) => result,
        Err(error) => return Err(Failure::Fatal(error)),
    };
    match status {
        0 => {
            let index = Index::read_with_sparsity(
                session.repository,
                session.environment,
                session.odb,
                &session.index_path,
                FullIndex::NotRequired,
            )
            .map_err(Failure::Fatal)?;
            session.index = index;
            Ok(PatchApply::Applied)
        }
        1 => {
            if session.options.whitespace.is_none() {
                return Ok(PatchApply::Rejected);
            }
            match fixed_patch_trees(session, patch)? {
                Some((base_tree, their_tree)) => Ok(PatchApply::Fixed { base_tree, their_tree }),
                None => Ok(PatchApply::Rejected),
            }
        }
        _ => {
            let _ = session.out.write_all(&output);
            let _ = session.err.write_all(&errors);
            Err(Failure::Printed)
        }
    }
}

pub fn write_patch(session: &mut Session<'_, '_>, commit_oid: &Oid) -> SResult<()> {
    write_state(session, "stopped-sha", format!("{commit_oid}\n").as_bytes())?;
    replay_commit::write_rebase_head(session, commit_oid)?;
    let message_path = rebase_state::state_path(session.repository, "message");
    if !message_path.exists() {
        let info = message::load_commit(session, commit_oid)?;
        write_state(session, "message", &info.message_from_subject)?;
    }
    let info = message::load_commit(session, commit_oid)?;
    let parent_tree = match info.commit.parents.first() {
        Some(parent) => replay_commit::read_commit(session, parent)?.tree,
        None => merge::empty_tree_oid(session.hash).map_err(Failure::Fatal)?,
    };
    let patch = render_patch(session, parent_tree, info.commit.tree, false)?;
    write_state(session, "patch", &patch)
}

pub fn error_with_patch(
    session: &mut Session<'_, '_>,
    ctx: &mut ReplayCtx,
    commit_oid: Option<&Oid>,
    subject: &[u8],
    exit_code: i32,
    to_amend: bool,
) -> SResult<i32> {
    if ctx.have_message && !state_exists(session, "message") {
        let message = session.message.clone();
        write_state(session, "message", &message)?;
    }
    if let Some(oid) = commit_oid {
        write_patch(session, oid)?;
    }
    if to_amend {
        let Some(head) = state::resolve_head(session).map_err(Failure::Fatal)? else {
            session.error_line(b"cannot read HEAD")?;
            return Err(Failure::Printed);
        };
        write_state(session, "amend", head.to_string().as_bytes())?;
        let gpg_opt = match &session.options.gpg_sign {
            Some(sign) => {
                let mut text = b" ".to_vec();
                let mut argument = b"-S".to_vec();
                argument.extend_from_slice(sign);
                crate::quote::shell(&argument, &mut text);
                text
            }
            None => Vec::new(),
        };
        let mut text = b"You can amend the commit now, with\n\n  git commit --amend".to_vec();
        text.extend_from_slice(&gpg_opt);
        text.extend_from_slice(
            b"\n\nOnce you are satisfied with your changes, run\n\n  git rebase --continue\n",
        );
        session.write_err(&text)?;
    } else if exit_code != 0 {
        let mut text = if let Some(oid) = commit_oid {
            let short = session
                .names
                .abbreviate(oid, None)
                .map_err(Failure::Fatal)?;
            let mut text = b"Could not apply ".to_vec();
            text.extend_from_slice(&short);
            text.extend_from_slice(b"... ");
            text
        } else {
            b"Could not merge ".to_vec()
        };
        text.extend_from_slice(subject);
        text.push(b'\n');
        session.write_err(&text)?;
    }
    Ok(exit_code)
}

pub fn error_failed_squash(
    session: &mut Session<'_, '_>,
    ctx: &mut ReplayCtx,
    commit_oid: &Oid,
    subject: &[u8],
) -> SResult<i32> {
    let squash = rebase_state::state_path(session.repository, "message-squash");
    let message_path = rebase_state::state_path(session.repository, "message");
    let data = fs::read(&squash).unwrap_or_default();
    write_state(session, "message", &data)?;
    let _ = message_path;
    let merge_msg = session.repository.git_dir.join("MERGE_MSG");
    let _ = fs::remove_file(&merge_msg);
    write_file(&merge_msg, &data)?;
    error_with_patch(session, ctx, Some(commit_oid), subject, 1, true)
}

fn write_file(path: &Path, data: &[u8]) -> SResult<()> {
    crate::sequencer::write_atomic(path, data)
}

/// Upstream `print_advice` for an interactive rebase.
pub fn print_advice(session: &mut Session<'_, '_>) -> SResult<()> {
    if session.advice.is_enabled(Topic::MergeConflict) {
        session.advise_plain(Topic::MergeConflict, RESOLVE_MESSAGE)?;
    }
    let _ = state::delete_ref(
        session.repository,
        session.environment,
        session.odb,
        session.refs,
        b"CHERRY_PICK_HEAD",
    );
    Ok(())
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
        Err(error @ crate::Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(_) => Ok(()),
    }
}

pub(crate) fn fast_forward_to(
    session: &mut Session<'_, '_>,
    to: &Oid,
    from: &Oid,
) -> SResult<bool> {
    if let Err(failure) = merge::checkout_fast_forward(session, from, to) {
        return Err(failure);
    }
    let mut message = b"rebase: fast-forward".to_vec();
    if let Some(action) = &session.options.reflog_action {
        message = action.clone();
        message.extend_from_slice(b": fast-forward");
    }
    let update = RefUpdate {
        name: b"HEAD".to_vec(),
        new: Some(NewValue::Oid(*to)),
        old: Some(OldValue::Oid(*from)),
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
        Ok(()) => Ok(true),
        Err(error @ crate::Error::Unsupported(_)) => Err(Failure::Fatal(error)),
        Err(error) => {
            session.flush_notices()?;
            let text = match &error {
                crate::Error::Fatal(text) | crate::Error::Failed { message: text, .. } => text.clone(),
                other => format!("{other:?}").into_bytes(),
            };
            session.error_line(&text)?;
            Ok(false)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickOutcome {
    Error,
    Ok,
    Conflicts,
    Dropped,
}

fn error_dirty_index(session: &mut Session<'_, '_>) -> SResult<()> {
    let unmerged = session.index.entries().iter().any(|entry| entry.stage != Stage::Merged);
    if unmerged {
        session.error_line(
            b"Rebasing is not possible because you have unmerged files.",
        )?;
        if session.advice.is_enabled(Topic::ResolveConflict) {
            session.advise_plain(
                Topic::ResolveConflict,
                b"Fix them up in the work tree, and then use 'git add/rm <file>'\nas appropriate to mark resolution and make a commit.",
            )?;
        }
    } else {
        session.error_line(b"your local changes would be overwritten by rebase.")?;
        if session.advice.is_enabled(Topic::CommitBeforeMerge) {
            session.advise_plain(
                Topic::CommitBeforeMerge,
                b"commit your changes or stash them to proceed.",
            )?;
        }
    }
    Ok(())
}

fn is_original_commit_empty(session: &mut Session<'_, '_>, commit: &Commit) -> bool {
    let parent_tree = match commit.parents.first() {
        Some(parent) => match session.odb.commit(parent) {
            Ok(Some(parent)) => parent.tree,
            _ => return false,
        },
        None => match crate::object::hash_object(session.hash, ObjectKind::Tree, b"") {
            Ok(tree) => tree,
            Err(_) => return false,
        },
    };
    parent_tree == commit.tree
}

/// Upstream `do_pick_commit` for an interactive rebase.
pub fn do_rebase_pick(
    session: &mut Session<'_, '_>,
    ctx: &mut ReplayCtx,
    item: &TodoItem,
    final_fixup: bool,
    check_todo: &mut bool,
) -> SResult<PickOutcome> {
    let command = item.command;
    let commit_oid = item.commit.unwrap_or_else(|| Oid::null(session.hash));
    let info = message::load_commit(session, &commit_oid)?;
    let reflog_action = reflog_message(session, Some(command.name()), None);
    let mut flags = if session.options.edit > 0 { EDIT_MSG } else { 0 };
    let mut msg_file: Option<PathBuf> = if session.options.edit > 0 {
        None
    } else {
        Some(session.repository.git_dir.join("MERGE_MSG"))
    };
    let mut reword = false;
    let head: Oid;
    let mut unborn = false;
    match state::resolve_head(session).map_err(Failure::Fatal)? {
        Some(oid) => {
            if command.is_pick_or_similar() && session.options.squash_onto == Some(oid) {
                if command.is_fixup() {
                    session.error_line(b"cannot fixup root commit")?;
                    return Err(Failure::Printed);
                }
                flags |= CREATE_ROOT_COMMIT;
                unborn = true;
            }
            head = oid;
        }
        None => {
            unborn = true;
            head = merge::empty_tree_oid(session.hash).map_err(Failure::Fatal)?;
        }
    }
    let head_tree = if unborn {
        merge::ensure_empty_tree(session)?
    } else {
        let tree = replay_commit::read_commit(session, &head)?.tree;
        if tree == merge::empty_tree_oid(session.hash).map_err(Failure::Fatal)? {
            merge::ensure_empty_tree(session)?
        } else {
            tree
        }
    };
    if !replay_commit::index_unchanged_against(session, &head_tree)? {
        error_dirty_index(session)?;
        return Err(Failure::Printed);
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
        && session.options.whitespace.is_none()
        && !command.is_fixup()
        && ((parent.is_some_and(|parent| parent == head)) || (parent.is_none() && unborn))
    {
        write_author_script(session, &info.commit.author)?;
        match fast_forward_to(session, &commit_oid, &head) {
            Ok(true) => {}
            Ok(false) | Err(Failure::Printed) => return Ok(PickOutcome::Error),
            Err(failure) => return Err(failure),
        }
        if command != TodoCommand::Reword {
            return Ok(PickOutcome::Ok);
        }
        let amend_flags = EDIT_MSG | VERIFY_MSG | AMEND_MSG | ALLOW_EMPTY;
        let status = replay_commit::do_commit(
            session,
            None,
            None,
            &reflog_action,
            amend_flags,
            Some(commit_oid),
        )?;
        *check_todo = true;
        return Ok(if status == 0 { PickOutcome::Ok } else { PickOutcome::Conflicts });
    }

    let mut author: Option<Vec<u8>> = None;
    let (base, next, base_label, next_label);
    if command == TodoCommand::Revert {
        base = Some(commit_oid);
        base_label = Some(info.label.clone());
        next = parent;
        next_label = Some(info.parent_label.clone());
        let parent_info = match parent {
            Some(parent) => Some(message::load_commit(session, &parent)?),
            None => None,
        };
        message::format_revert_message(
            session,
            &info,
            parent_info.as_ref(),
            session.options.commit_use_reference,
        )?;
    } else {
        base = parent;
        base_label = Some(info.parent_label.clone());
        next = Some(commit_oid);
        next_label = Some(info.label.clone());
        session.message = info.message_from_subject.clone();
        if session.options.record_origin {
            message::append_origin(session, &commit_oid)?;
        }
        if !command.is_fixup() {
            author = Some(info.author.clone());
        }
    }
    ctx.have_message = true;
    if command == TodoCommand::Reword {
        reword = true;
    } else if command.is_fixup() {
        if let Err(failure) = update_squash_messages(session, ctx, command, &commit_oid, item.flags)
        {
            return match failure {
                Failure::Fatal(error) => Err(Failure::Fatal(error)),
                Failure::Printed => Ok(PickOutcome::Error),
            };
        }
        flags |= AMEND_MSG;
        if !final_fixup {
            msg_file = Some(rebase_state::state_path(session.repository, "message-squash"));
        } else if state_exists(session, "message-fixup") {
            msg_file = Some(rebase_state::state_path(session.repository, "message-fixup"));
        } else {
            let dest = session.repository.git_dir.join("SQUASH_MSG");
            let data = read_state(session, "message-squash").unwrap_or_default();
            write_file(&dest, &data)?;
            let _ = fs::remove_file(session.repository.git_dir.join("MERGE_MSG"));
            msg_file = Some(dest);
            flags |= EDIT_MSG;
        }
    }
    if session.options.signoff && !command.is_fixup() {
        message::append_signoff(session)?;
    }
    if !session.options.trailer_args.is_empty() && !command.is_fixup() {
        let mut message = std::mem::take(&mut session.message);
        if let Err(error) = trailer::amend_strbuf_with_trailers(
            &mut message,
            &session.repository.config,
            session.environment,
            &session.comment_line,
            &session.options.trailer_args,
        ) {
            session.message = message;
            return Err(Failure::Fatal(error));
        }
        session.message = message;
    }
    if let Err(failure) = write_author_script(session, &info.commit.author) {
        return Err(failure);
    }
    let mut res: i32 = 0;
    let mut applied_patch = false;
    let mut fixed_trees: Option<(Oid, Oid)> = None;
    if session.options.whitespace.is_some() || session.options.apply_ignore_whitespace {
        let base_tree = match base {
            Some(oid) => merge::tree_of_oid(session, &oid)?,
            None => merge::ensure_empty_tree(session)?,
        };
        let next_tree = match next {
            Some(oid) => merge::tree_of_oid(session, &oid)?,
            None => merge::ensure_empty_tree(session)?,
        };
        let patch = render_patch(session, base_tree, next_tree, true)?;
        if patch.is_empty() {
            res = 0;
            applied_patch = true;
        } else {
            match apply_patch(session, &patch)? {
                PatchApply::Applied => {
                    res = 0;
                    applied_patch = true;
                }
                PatchApply::Rejected => {}
                PatchApply::Fixed { base_tree, their_tree } => {
                    fixed_trees = Some((base_tree, their_tree));
                }
            }
        }
        if applied_patch {
            let message = session.message.clone();
            write_file(&session.repository.git_dir.join("MERGE_MSG"), &message)?;
        }
    }
    if !applied_patch {
        let strategy = session.options.effective_strategy().map(<[u8]>::to_vec);
        let use_recursive = match strategy.as_deref() {
            None => true,
            Some(b"recursive") | Some(b"ort") => true,
            Some(_) => false,
        };
        if use_recursive {
            let merged = match fixed_trees {
                Some((base_tree, their_tree)) => {
                    let head_tree = merge::tree_of_oid(session, &head)?;
                    merge::do_recursive_merge_trees(
                        session,
                        base_tree,
                        their_tree,
                        head_tree,
                        b"constructed fake ancestor",
                        &info.subject,
                        merge::ConflictHint::Omit,
                    )
                }
                None if rebase_state::is_apply_backend(session.repository) => {
                    let base_tree = match base {
                        Some(oid) => merge::tree_of_oid(session, &oid)?,
                        None => merge::ensure_empty_tree(session)?,
                    };
                    let next_tree = match next {
                        Some(oid) => merge::tree_of_oid(session, &oid)?,
                        None => merge::ensure_empty_tree(session)?,
                    };
                    let head_tree = merge::tree_of_oid(session, &head)?;
                    merge::do_recursive_merge_trees(
                        session,
                        base_tree,
                        next_tree,
                        head_tree,
                        b"constructed fake ancestor",
                        &info.subject,
                        merge::ConflictHint::Append,
                    )
                }
                None => merge::do_recursive_merge(
                    session,
                    base.as_ref(),
                    next.as_ref(),
                    &head,
                    base_label.as_deref(),
                    next_label.as_deref(),
                ),
            };
            match merged {
                Ok(code) => res = code,
                Err(failure) => return Err(failure),
            }
            if res < 0 {
                return Ok(PickOutcome::Error);
            }
            let message = session.message.clone();
            write_file(&session.repository.git_dir.join("MERGE_MSG"), &message)?;
        } else {
            let message = session.message.clone();
            write_file(&session.repository.git_dir.join("MERGE_MSG"), &message)?;
            let empty = merge::ensure_empty_tree(session)?;
            let mut arguments = Vec::new();
            for xopt in &session.options.xopts {
                let mut word = b"--".to_vec();
                word.extend_from_slice(xopt);
                arguments.push(word);
            }
            arguments.push(match base {
                Some(oid) => oid.to_string().into_bytes(),
                None => empty.to_string().into_bytes(),
            });
            arguments.push(b"--".to_vec());
            arguments.push(head.to_string().into_bytes());
            arguments.push(match next {
                Some(oid) => oid.to_string().into_bytes(),
                None => empty.to_string().into_bytes(),
            });
            let status = {
                let Session { strategies, out, err, .. } = session;
                strategies.run(strategy.as_deref().unwrap_or(b""), &arguments, &mut **out, &mut **err)
            };
            res = match status {
                Ok(0) => 0,
                Ok(1) => 1,
                Ok(_) => -1,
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
        }
    }
    let is_pick_like = matches!(
        command,
        TodoCommand::Pick | TodoCommand::Reword | TodoCommand::Edit
    );
    if is_pick_like
        && !session.options.no_commit
        && (res == 0 || res == 1)
        && state::set_ref(
            session.repository,
            session.environment,
            session.odb,
            session.refs,
            b"CHERRY_PICK_HEAD",
            Some(&commit_oid),
        )
        .is_err()
    {
        res = -1;
    }
    if command == TodoCommand::Revert
        && ((session.options.no_commit && res == 0) || res == 1)
        && state::set_ref(
            session.repository,
            session.environment,
            session.odb,
            session.refs,
            b"REVERT_HEAD",
            Some(&commit_oid),
        )
        .is_err()
    {
        res = -1;
    }
    if res != 0 {
        let mut text = if command == TodoCommand::Revert {
            b"could not revert ".to_vec()
        } else {
            b"could not apply ".to_vec()
        };
        text.extend_from_slice(&info.short);
        text.extend_from_slice(b"... ");
        text.extend_from_slice(&info.subject);
        session.error_line(&text)?;
        if res == 1 {
            print_advice(session)?;
        }
        run_rerere(session)?;
        return Ok(if res < 0 { PickOutcome::Error } else { PickOutcome::Conflicts });
    }

    let unchanged = replay_commit::index_is_unchanged(session)?;
    let allow: i32 = if !unchanged {
        0
    } else if is_original_commit_empty(session, &info.commit) {
        if session.options.allow_empty { 1 } else { 0 }
    } else if session.options.keep_redundant_commits {
        1
    } else if session.options.drop_redundant_commits {
        2
    } else {
        0
    };
    let mut allow_flags = flags;
    let mut drop_commit = false;
    if allow == 1 {
        allow_flags |= ALLOW_EMPTY;
    } else if allow == 2 {
        drop_commit = true;
        let _ = state::delete_ref(
            session.repository,
            session.environment,
            session.odb,
            session.refs,
            b"CHERRY_PICK_HEAD",
        );
        let _ = fs::remove_file(session.repository.git_dir.join("MERGE_MSG"));
        let _ = state::delete_ref(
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
        if author.is_some() || command == TodoCommand::Revert || allow_flags & AMEND_MSG != 0 {
            let msg_path = msg_file
                .as_ref()
                .map(|path| path.as_os_str().as_bytes().to_vec());
            let status = replay_commit::do_commit(
                session,
                msg_path.as_deref(),
                author.as_deref(),
                &reflog_action,
                allow_flags,
                Some(commit_oid),
            )?;
            res = if status == 0 { 0 } else { 1 };
            *check_todo = allow_flags & EDIT_MSG != 0;
            if res == 0 && reword {
                let amend_flags = EDIT_MSG | VERIFY_MSG | AMEND_MSG | ALLOW_EMPTY;
                let status = replay_commit::do_commit(
                    session,
                    None,
                    None,
                    &reflog_action,
                    amend_flags,
                    Some(commit_oid),
                )?;
                *check_todo = true;
                res = if status == 0 { 0 } else { 1 };
            }
        } else {
            session.error_line(b"unable to parse commit author")?;
            res = 1;
        }
    } else {
        res = 0;
    }
    if res == 0 && final_fixup {
        unlink_state(session, "message-fixup");
        unlink_state(session, "message-squash");
        unlink_state(session, "current-fixups");
        ctx.current_fixups.clear();
        ctx.current_fixup_count = 0;
    }
    Ok(if res < 0 {
        PickOutcome::Error
    } else if res > 0 {
        PickOutcome::Conflicts
    } else if drop_commit {
        PickOutcome::Dropped
    } else {
        PickOutcome::Ok
    })
}

/// Upstream `do_exec`.
pub fn do_exec(session: &mut Session<'_, '_>, command_line: &[u8]) -> SResult<i32> {
    if !session.options.quiet {
        let mut text = b"Executing: ".to_vec();
        text.extend_from_slice(command_line);
        text.push(b'\n');
        session.write_err(&text)?;
    }
    let _ = session.out.flush();
    let mut environment = session.environment.clone();
    environment.remove("GIT_CHERRY_PICK_HELP");
    environment.push_config(b"maintenance.auto", Some(b"false"));
    let process = ChildProcess {
        shell: true,
        ..ChildProcess::new(&environment, vec![OsString::from(std::ffi::OsStr::from_bytes(command_line))])
    };
    let notices = crate::odb::Notices::default();
    let mut status = process.run(&notices);
    let mut buffer = Vec::new();
    let _ = notices.write_to(&mut buffer);
    if !buffer.is_empty() {
        session.write_err(&buffer)?;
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
    let dirty = rebase_state::worktree_dirty(session, b"rebase", None, true)?;
    if status != 0 {
        let mut text = b"execution failed: ".to_vec();
        text.extend_from_slice(command_line);
        text.push(b'\n');
        if dirty {
            text.extend_from_slice(
                b"and made changes to the index and/or the working tree.\n",
            );
        }
        text.extend_from_slice(b"You can fix the problem, and then run\n\n  git rebase --continue\n\n");
        session.warning_line(&text)?;
        if status == 127 {
            status = 1;
        }
    } else if dirty {
        let mut text = b"execution succeeded: ".to_vec();
        text.extend_from_slice(command_line);
        text.extend_from_slice(
            b"\nbut left changes to the index and/or the working tree.\nCommit or stash your changes, and then run\n\n  git rebase --continue\n\n",
        );
        session.warning_line(&text)?;
        status = 1;
    }
    Ok(status)
}

#[derive(Clone, Copy)]
enum DiffstatSummary {
    Omitted,
    Included,
}

fn render_tree_diffstat(
    session: &mut Session<'_, '_>,
    old_tree: Option<Oid>,
    new_tree: Oid,
    summary: DiffstatSummary,
) -> SResult<Vec<u8>> {
    let attributes = crate::attributes::Attributes::load(
        session.environment,
        &session.repository.config,
        session.repository.work_tree.as_deref(),
        Some(&session.repository.common_dir),
    )
    .map_err(Failure::Fatal)?;
    let quote_path = session
        .repository
        .config
        .flag("core.quotepath")
        .map_err(Failure::Fatal)?
        .unwrap_or(true);
    let diff_env = crate::diff::DiffEnv {
        odb: session.odb,
        config: &session.repository.config,
        attributes: Some(&attributes),
        sources: crate::attributes::Sources {
            repository: Some(session.repository),
            odb: Some(session.odb),
            index: None,
        },
        quote_path,
        ellipsis: false,
    };
    let mut options = crate::diff::Options::new();
    options.output_format = crate::diff::DIFF_FORMAT_DIFFSTAT;
    if matches!(summary, DiffstatSummary::Included) {
        options.output_format |= crate::diff::DIFF_FORMAT_SUMMARY;
        options.detect_rename = 1;
        options
            .init_stat_widths(&session.repository.config, session.environment)
            .map_err(Failure::Fatal)?;
    }
    options.finalize(session.hash, &session.repository.config).map_err(Failure::Fatal)?;
    let mut pairs = Vec::new();
    crate::diff::diff_trees(
        session.odb,
        &mut pairs,
        old_tree,
        Some(new_tree),
        b"",
        &mut options,
        2048,
    )
    .map_err(Failure::Fatal)?;
    crate::diffcore::standard(&mut options, &mut pairs, session.odb).map_err(Failure::Fatal)?;
    let mut output = Vec::new();
    crate::diff::flush(&mut options, &pairs, &diff_env, &mut output).map_err(Failure::Fatal)?;
    Ok(output)
}

/// Renders the diffstat between two trees, as upstream `rebased` verbose output asks.
pub fn render_diffstat(
    session: &mut Session<'_, '_>,
    old: &Oid,
    new: &Oid,
) -> SResult<Vec<u8>> {
    let old_commit = replay_commit::read_commit(session, old)?;
    let new_commit = replay_commit::read_commit(session, new)?;
    render_tree_diffstat(
        session,
        Some(old_commit.tree),
        new_commit.tree,
        DiffstatSummary::Omitted,
    )
}

/// Upstream `builtin/rebase.c` diffstat from the branch base (or the empty tree) to `onto`.
pub fn render_rebase_diffstat(
    session: &mut Session<'_, '_>,
    old: Option<&Oid>,
    new: &Oid,
) -> SResult<Vec<u8>> {
    let old_tree = match old {
        Some(oid) => Some(replay_commit::read_commit(session, oid)?.tree),
        None => None,
    };
    let new_commit = replay_commit::read_commit(session, new)?;
    render_tree_diffstat(
        session,
        old_tree,
        new_commit.tree,
        DiffstatSummary::Included,
    )
}
