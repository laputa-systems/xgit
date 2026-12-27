//! The sequencer instruction sheet: picking commits into a todo list, saving progress,
//! and reading and validating it on resume.

use std::fs;
use std::os::unix::ffi::OsStrExt as _;

use crate::advice::Topic;
use crate::commit;
use crate::commit_object::Commit;
use crate::diff::DEFAULT_ABBREV;
use crate::error::errno_text;
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, Options as NameOptions};
use crate::oid::Oid;
use crate::pretty;
use crate::Error;

use super::options::Action;
use super::state::{seq_dir, todo_path};
use super::{Failure, SResult, Session};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TodoCommand {
    Pick,
    Revert,
    Other(Vec<u8>),
    Comment,
}

#[derive(Clone, Debug)]
pub(crate) struct TodoItem {
    pub command: TodoCommand,
    pub oid: Option<Oid>,
    pub offset: usize,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TodoList {
    pub buf: Vec<u8>,
    pub items: Vec<TodoItem>,
    pub current: usize,
    pub had_error: bool,
}

impl TodoList {
    pub(crate) fn line_offset(&self, index: usize) -> usize {
        if index < self.items.len() { self.items[index].offset } else { self.buf.len() }
    }
}

fn is_delimiter(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

fn command_name(first: &[u8]) -> Option<TodoCommand> {
    let known: &[&[u8]] = &[
        b"pick", b"revert", b"edit", b"reword", b"fixup", b"squash", b"exec", b"break",
        b"label", b"reset", b"merge", b"update-ref", b"noop", b"drop",
    ];
    if let Some(name) = known.iter().find(|name| **name == first) {
        return Some(match *name {
            b"pick" => TodoCommand::Pick,
            b"revert" => TodoCommand::Revert,
            other => TodoCommand::Other(other.to_vec()),
        });
    }
    let short: &[(u8, &[u8])] = &[
        (b'p', b"pick"), (b'e', b"edit"), (b'r', b"reword"), (b'f', b"fixup"),
        (b's', b"squash"), (b'x', b"exec"), (b'b', b"break"), (b'l', b"label"),
        (b't', b"reset"), (b'm', b"merge"), (b'u', b"update-ref"), (b'd', b"drop"),
    ];
    short.iter().find(|(letter, _)| first == [*letter]).map(|(_, name)| match *name {
        b"pick" => TodoCommand::Pick,
        other => TodoCommand::Other(other.to_vec()),
    })
}

fn token_before_delimiter(line: &[u8]) -> (&[u8], &[u8]) {
    let end = line.iter().position(|&byte| byte == b' ' || byte == b'\t').unwrap_or(line.len());
    (&line[..end], &line[end..])
}

fn emit_invalid(session: &mut Session<'_, '_>, number: usize, line: &[u8]) -> SResult<()> {
    let mut text = format!("invalid line {number}: ").into_bytes();
    text.extend_from_slice(line);
    session.error_line(&text)
}

fn parse_line(session: &mut Session<'_, '_>, buf: &[u8], start: usize, end: usize) -> SResult<(TodoCommand, Option<Oid>)> {
    let line = &buf[start..end];
    if line.is_empty() {
        return Ok((TodoCommand::Comment, None));
    }
    if line.starts_with(session.comment_line.as_slice()) {
        return Ok((TodoCommand::Comment, None));
    }
    let trimmed = line.iter().position(|&byte| byte != b' ' && byte != b'\t').map_or(line.len(), |at| at);
    let rest = &line[trimmed..];
    let (token, after) = token_before_delimiter(rest);
    let Some(command) = command_name(token) else {
        let mut text = b"invalid command '".to_vec();
        text.extend_from_slice(token);
        text.push(b'\'');
        session.error_line(&text)?;
        return Err(Failure::Printed);
    };
    match &command {
        TodoCommand::Pick | TodoCommand::Revert => {
            if after.is_empty() {
                session.error_line(b"missing arguments for pick")?;
                return Err(Failure::Printed);
            }
            let padding = after.iter().take_while(|&&byte| byte == b' ' || byte == b'\t').count();
            if padding == 0 {
                session.error_line(b"missing arguments for pick")?;
                return Err(Failure::Printed);
            }
            let object_start = start + trimmed + token.len() + padding;
            let object_end = buf[object_start..end]
                .iter()
                .position(|&byte| byte == b' ' || byte == b'\t' || byte == b'\n')
                .map_or(end, |offset| object_start + offset);
            let object = &buf[object_start..object_end];
            let options = NameOptions { hint: Hint::Any, ..NameOptions::default() };
            let resolved = match session.names.resolve(object, &options).map_err(Error::from) {
                Ok(Answer::Found(named)) => Some(named.oid),
                Ok(_) => None,
                Err(error @ Error::Unsupported(_)) => return Err(Failure::Fatal(error)),
                Err(_) => None,
            };
            let Some(oid) = resolved else {
                let mut text = b"could not parse '".to_vec();
                text.extend_from_slice(object);
                text.push(b'\'');
                session.error_line(&text)?;
                return Err(Failure::Printed);
            };
            match session.odb.read_peeled(&oid, ObjectKind::Commit).map_err(Error::from)? {
                Some(_) => Ok((command, Some(oid))),
                None => {
                    let mut text = b"could not parse '".to_vec();
                    text.extend_from_slice(object);
                    text.push(b'\'');
                    session.error_line(&text)?;
                    Err(Failure::Printed)
                }
            }
        }
        TodoCommand::Other(_) => Ok((command, None)),
        TodoCommand::Comment => Ok((TodoCommand::Comment, None)),
    }
}

/// Upstream `todo_list_parse_insn_buffer`.
pub(crate) fn parse_insn_buffer(session: &mut Session<'_, '_>, buf: &[u8]) -> SResult<TodoList> {
    let mut list = TodoList { buf: buf.to_vec(), items: Vec::new(), current: 0, had_error: false };
    let mut at = 0usize;
    let mut number = 1usize;
    while at < buf.len() {
        let mut end = buf[at..].iter().position(|&byte| byte == b'\n').map_or(buf.len(), |offset| at + offset);
        let next = if end < buf.len() { end + 1 } else { end };
        if end > at && buf[end - 1] == b'\r' {
            end -= 1;
        }
        let line = &buf[at..end];
        let parsed = parse_line(session, buf, at, end);
        let (command, oid) = match parsed {
            Ok((command, oid)) => (command, oid),
            Err(Failure::Printed) => {
                emit_invalid(session, number, line)?;
                list.had_error = true;
                (TodoCommand::Other(Vec::new()), None)
            }
            Err(Failure::Fatal(error)) => return Err(Failure::Fatal(error)),
        };
        list.items.push(TodoItem { command, oid, offset: at });
        at = next;
        number += 1;
    }
    Ok(list)
}

/// Upstream `sequencer_get_last_command`: the action the instruction sheet starts with.
pub(crate) fn last_command(session: &mut Session<'_, '_>) -> SResult<Option<Action>> {
    let path = todo_path(session.repository);
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            let mut text = b"unable to open '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.extend_from_slice(b"': ");
            text.extend_from_slice(errno_text(&error).as_bytes());
            session.error_line(&text)?;
            return Ok(None);
        }
    };
    let start = data.iter().position(|&byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n')).unwrap_or(data.len());
    let rest = &data[start..];
    let word_end = rest.iter().position(|&byte| is_delimiter(byte)).unwrap_or(rest.len());
    let word = &rest[..word_end];
    let delimiter_ok = rest.get(word_end).is_none_or(|&byte| is_delimiter(byte));
    if !delimiter_ok {
        return Ok(None);
    }
    match word {
        b"pick" => Ok(Some(Action::Pick)),
        b"revert" => Ok(Some(Action::Revert)),
        _ => Ok(None),
    }
}

/// Upstream `walk_revs_populate_todo` for the commits a revision walk produced.
pub(crate) fn build_buffer(session: &mut Session<'_, '_>, commits: &[Oid]) -> SResult<Vec<u8>> {
    let command: &[u8] = match session.options.action {
        Action::Pick | Action::Rebase => b"pick",
        Action::Revert => b"revert",
    };
    let encoding = pretty::output_encoding(&session.repository.config, None).map_err(Error::from)?;
    let mut buf = Vec::new();
    for oid in commits {
        let Some(object) = session.odb.read(oid).map_err(Error::from)? else {
            return Err(Failure::Fatal(Error::fatal(format!("could not read commit {oid}"))));
        };
        if object.kind != ObjectKind::Commit {
            return Err(Failure::Fatal(Error::fatal(format!("object {oid} is not a commit"))));
        }
        let (converted, _) = pretty::logmsg_reencode(&object.data, Some(&encoding));
        let commit = Commit::parse(&converted, session.hash).map_err(Error::from)?;
        let rest = commit::skip_blank_lines(&commit.message);
        let end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
        let short = session.names.abbreviate(oid, Some(DEFAULT_ABBREV)).map_err(Error::from)?;
        buf.extend_from_slice(command);
        buf.push(b' ');
        buf.extend_from_slice(&short);
        buf.push(b' ');
        buf.extend_from_slice(&rest[..end]);
        buf.push(b'\n');
    }
    Ok(buf)
}

/// Upstream `create_seq_dir`.
pub(crate) fn create_seq_dir(session: &mut Session<'_, '_>) -> SResult<()> {
    let action = last_command(session)?;
    let skip_ref = matches!(session.refs.resolve(b"REVERT_HEAD"), Ok(crate::refs::Resolution::Found { .. }))
        | matches!(session.refs.resolve(b"CHERRY_PICK_HEAD"), Ok(crate::refs::Resolution::Found { .. }));
    if let Some(existing) = action {
        let name = existing.name();
        let mut error = Vec::new();
        error.extend_from_slice(name);
        error.extend_from_slice(b" is already in progress");
        session.error_line(&error)?;
        if session.advice.is_enabled(Topic::SequencerInUse) {
            let mut hint = b"try \"git ".to_vec();
            hint.extend_from_slice(name);
            hint.extend_from_slice(b" (--continue | ");
            if skip_ref {
                hint.extend_from_slice(b"--skip | ");
            }
            hint.extend_from_slice(b"--abort | --quit)\"");
            session.advise_plain(Topic::SequencerInUse, &hint)?;
        }
        return Err(Failure::Printed);
    }
    let dir = seq_dir(session.repository);
    match fs::create_dir(&dir) {
        Ok(()) => Ok(()),
        Err(error) => {
            let mut text = b"could not create sequencer directory '".to_vec();
            text.extend_from_slice(dir.as_os_str().as_bytes());
            text.extend_from_slice(b"': ");
            text.extend_from_slice(errno_text(&error).as_bytes());
            session.error_line(&text)?;
            Err(Failure::Printed)
        }
    }
}

/// Upstream `save_todo`.
pub(crate) fn save_todo(session: &mut Session<'_, '_>, list: &TodoList) -> SResult<()> {
    let offset = list.line_offset(list.current);
    let path = todo_path(session.repository);
    super::write_atomic(&path, &list.buf[offset..])
}

/// Upstream `read_populate_todo` for non-rebase replays.
pub(crate) fn read_populate_todo(session: &mut Session<'_, '_>) -> SResult<TodoList> {
    let path = todo_path(session.repository);
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) => {
            let mut text = b"could not open '".to_vec();
            text.extend_from_slice(path.as_os_str().as_bytes());
            text.extend_from_slice(b"': ");
            text.extend_from_slice(errno_text(&error).as_bytes());
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
    };
    let list = parse_insn_buffer(session, &data)?;
    if list.had_error {
        let mut text = b"unusable instruction sheet: '".to_vec();
        text.extend_from_slice(path.as_os_str().as_bytes());
        text.push(b'\'');
        session.error_line(&text)?;
        return Err(Failure::Printed);
    }
    if list.items.iter().all(|item| matches!(item.command, TodoCommand::Comment)) && list.items.is_empty() {
        session.error_line(b"no commits parsed.")?;
        return Err(Failure::Printed);
    }
    let valid = match session.options.action {
        Action::Pick | Action::Rebase => TodoCommand::Pick,
        Action::Revert => TodoCommand::Revert,
    };
    for item in &list.items {
        if item.command == valid || item.command == TodoCommand::Comment {
            continue;
        }
        let message: &[u8] = match session.options.action {
            Action::Pick | Action::Rebase => b"cannot revert during a cherry-pick.",
            Action::Revert => b"cannot cherry-pick during a revert.",
        };
        session.error_line(message)?;
        return Err(Failure::Printed);
    }
    Ok(list)
}
