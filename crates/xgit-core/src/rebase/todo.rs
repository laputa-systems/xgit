//! The rebase instruction sheet: parsing, writing, help text, autosquash rearrangement,
//! exec insertion and editing.
//!
//! Ported from upstream `sequencer.c` (`parse_insn_line`, `todo_list_parse_insn_buffer`,
//! `todo_list_to_strbuf`, `sequencer_make_script`, `todo_list_rearrange_squash`) and
//! `rebase-interactive.c`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;

use crate::commit;
use crate::config::Config;
use crate::editor;
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, Options as NameOptions};
use crate::oid::Oid;
use crate::pretty::{self, CommitFormat, PrettyCommit, PrettyContext};
use crate::refname::{self, RefNameOptions};
use crate::revwalk::{PATCHSAME, Revision, SortOrder};
use crate::run_command::ChildProcess;

use crate::sequencer::{Failure, SResult, Session};
use crate::Error;

pub const KEEP_EMPTY: u32 = 1 << 0;
pub const SHORTEN_IDS: u32 = 1 << 1;
pub const ABBREVIATE_CMDS: u32 = 1 << 2;
pub const REBASE_MERGES: u32 = 1 << 3;
pub const REBASE_COUSINS: u32 = 1 << 4;
pub const APPEND_TODO_HELP: u32 = 1 << 5;
pub const ROOT_WITH_ONTO: u32 = 1 << 6;
pub const REAPPLY_CHERRY_PICKS: u32 = 1 << 7;
pub const WARN_SKIPPED_CHERRY_PICKS: u32 = 1 << 8;

pub const EDIT_MERGE_MSG: u32 = 1 << 0;
pub const REPLACE_FIXUP_MSG: u32 = 1 << 1;
pub const EDIT_FIXUP_MSG: u32 = 1 << 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TodoCommand {
    Pick,
    Revert,
    Edit,
    Reword,
    Fixup,
    Squash,
    Exec,
    Break,
    Label,
    Reset,
    Merge,
    UpdateRef,
    Noop,
    Drop,
    Comment,
    Invalid,
}

const COMMANDS: &[(TodoCommand, Option<u8>, &[u8])] = &[
    (TodoCommand::Pick, Some(b'p'), b"pick"),
    (TodoCommand::Revert, None, b"revert"),
    (TodoCommand::Edit, Some(b'e'), b"edit"),
    (TodoCommand::Reword, Some(b'r'), b"reword"),
    (TodoCommand::Fixup, Some(b'f'), b"fixup"),
    (TodoCommand::Squash, Some(b's'), b"squash"),
    (TodoCommand::Exec, Some(b'x'), b"exec"),
    (TodoCommand::Break, Some(b'b'), b"break"),
    (TodoCommand::Label, Some(b'l'), b"label"),
    (TodoCommand::Reset, Some(b't'), b"reset"),
    (TodoCommand::Merge, Some(b'm'), b"merge"),
    (TodoCommand::UpdateRef, Some(b'u'), b"update-ref"),
    (TodoCommand::Noop, None, b"noop"),
    (TodoCommand::Drop, Some(b'd'), b"drop"),
];

impl TodoCommand {
    pub fn name(self) -> &'static [u8] {
        if let Some((_, _, name)) = COMMANDS.iter().find(|(command, _, _)| *command == self) {
            name
        } else if self == TodoCommand::Comment {
            b"#"
        } else {
            b""
        }
    }

    pub fn letter(self) -> Option<u8> {
        COMMANDS
            .iter()
            .find(|(command, _, _)| *command == self)
            .and_then(|(_, letter, _)| *letter)
    }

    pub fn from_name(name: &[u8]) -> Option<Self> {
        COMMANDS.iter().find(|(_, _, text)| *text == name).map(|(command, _, _)| *command)
    }

    pub fn is_noop(self) -> bool {
        matches!(self, Self::Noop | Self::Drop | Self::Comment | Self::Invalid)
    }

    pub fn is_fixup(self) -> bool {
        matches!(self, Self::Fixup | Self::Squash)
    }

    pub fn is_pick_or_similar(self) -> bool {
        matches!(
            self,
            Self::Pick | Self::Revert | Self::Edit | Self::Reword | Self::Fixup | Self::Squash
        )
    }
}

#[derive(Clone, Debug)]
pub struct TodoItem {
    pub command: TodoCommand,
    pub commit: Option<Oid>,
    pub flags: u32,
    /// Byte offset of the line's first character in the list buffer.
    pub offset: usize,
    /// Byte offset of the argument in the list buffer.
    pub arg_offset: usize,
    pub arg_len: usize,
}

#[derive(Clone, Debug, Default)]
pub struct TodoList {
    pub buf: Vec<u8>,
    pub items: Vec<TodoItem>,
    pub current: usize,
    pub total_nr: usize,
    pub done_nr: usize,
    pub had_error: bool,
}

impl TodoList {
    pub fn arg(&self, item: &TodoItem) -> &[u8] {
        &self.buf[item.arg_offset..item.arg_offset + item.arg_len]
    }

    pub fn line_offset(&self, index: usize) -> usize {
        if index < self.items.len() {
            self.items[index].offset
        } else {
            self.buf.len()
        }
    }

    pub fn line(&self, index: usize) -> &[u8] {
        if index >= self.items.len() {
            return b"";
        }
        let start = self.items[index].offset;
        let end = self.line_offset(index + 1);
        &self.buf[start..end]
    }

    pub fn count_commands(&self) -> usize {
        self.items.iter().filter(|item| item.command != TodoCommand::Comment).count()
    }

    pub fn peek_command(&self, offset: usize) -> Option<TodoCommand> {
        let mut index = self.current + offset;
        while index < self.items.len() {
            let command = self.items[index].command;
            if !command.is_noop() {
                return Some(command);
            }
            index += 1;
        }
        None
    }

    pub fn is_final_fixup(&self) -> bool {
        let current = self.current;
        let Some(item) = self.items.get(current) else { return false };
        if !item.command.is_fixup() {
            return false;
        }
        let mut index = current + 1;
        while index < self.items.len() {
            let command = self.items[index].command;
            if command.is_fixup() {
                return false;
            }
            if !command.is_noop() {
                break;
            }
            index += 1;
        }
        true
    }
}

fn is_delimiter(byte: Option<u8>) -> bool {
    match byte {
        None => true,
        Some(byte) => matches!(byte, b' ' | b'\t' | b'\n' | b'\r'),
    }
}

fn parse_command<'a>(line: &'a [u8]) -> Option<(TodoCommand, &'a [u8])> {
    for (command, letter, name) in COMMANDS {
        if let Some(rest) = line.strip_prefix(*name) {
            if is_delimiter(rest.first().copied()) {
                return Some((*command, rest));
            }
        }
        if let Some(short) = letter
            && line.first() == Some(short)
            && is_delimiter(line.get(1).copied())
        {
            return Some((*command, &line[1..]));
        }
    }
    None
}

fn resolve_commit(session: &mut Session<'_, '_>, text: &[u8]) -> Option<Oid> {
    let options = NameOptions { hint: Hint::Any, ..NameOptions::default() };
    match session.names.resolve(text, &options) {
        Ok(Answer::Found(named)) => {
            session.odb.read_peeled(&named.oid, ObjectKind::Commit).ok().flatten().map(|(oid, _)| oid)
        }
        _ => None,
    }
}

fn check_merge_commit_insn(session: &mut Session<'_, '_>, command: TodoCommand) -> SResult<()> {
    let mut text = b"'".to_vec();
    text.extend_from_slice(command.name());
    text.extend_from_slice(b"' does not accept merge commits");
    match command {
        TodoCommand::Pick | TodoCommand::Reword | TodoCommand::Edit => {
            session.error_line(&text)?;
            let advice: &[u8] = match command {
                TodoCommand::Pick => {
                    b"'pick' does not take a merge commit. If you wanted to\nreplay the merge, use 'merge -C' on the commit."
                }
                TodoCommand::Reword => {
                    b"'reword' does not take a merge commit. If you wanted to\nreplay the merge and reword the commit message, use\n'merge -c' on the commit"
                }
                _ => {
                    b"'edit' does not take a merge commit. If you wanted to\nreplay the merge, use 'merge -C' on the commit, and then\n'break' to give the control back to you so that you can\ndo 'git commit --amend && git rebase --continue'."
                }
            };
            session.advise(crate::advice::Topic::RebaseTodoError, advice)?;
            Err(Failure::Printed)
        }
        TodoCommand::Fixup | TodoCommand::Squash => {
            session.error_line(b"cannot squash merge commit into another commit")?;
            Err(Failure::Printed)
        }
        _ => Ok(()),
    }
}

fn check_label_or_ref_arg(command: TodoCommand, arg: &[u8]) -> Result<(), Vec<u8>> {
    match command {
        TodoCommand::Label => {
            if arg == b"#" || !refname::check_refname_format(arg, RefNameOptions { allow_onelevel: true, ..Default::default() }) {
                let mut text = b"'".to_vec();
                text.extend_from_slice(arg);
                text.extend_from_slice(b"' is not a valid label");
                return Err(text);
            }
        }
        TodoCommand::UpdateRef => {
            if !refname::check_refname_format(arg, RefNameOptions { allow_onelevel: true, ..Default::default() }) {
                let mut text = b"'".to_vec();
                text.extend_from_slice(arg);
                text.extend_from_slice(b"' is not a valid refname");
                return Err(text);
            }
            if !refname::check_refname_format(arg, RefNameOptions::default()) {
                let mut text = b"update-ref requires a fully qualified refname e.g. refs/heads/".to_vec();
                text.extend_from_slice(arg);
                return Err(text);
            }
        }
        _ => {}
    }
    Ok(())
}

struct ParsedLine {
    command: TodoCommand,
    commit: Option<Oid>,
    flags: u32,
    arg_offset: usize,
    arg_len: usize,
}

fn parse_insn_line(
    session: &mut Session<'_, '_>,
    buf: &[u8],
    start: usize,
    end: usize,
    is_rebase: bool,
) -> SResult<ParsedLine> {
    let mut trimmed = start;
    while trimmed < end && (buf[trimmed] == b' ' || buf[trimmed] == b'\t') {
        trimmed += 1;
    }
    let rest = &buf[trimmed..end];
    let command = if rest.starts_with(session.comment_line.as_slice()) || rest.is_empty() {
        Some((TodoCommand::Comment, rest))
    } else {
        parse_command(rest)
    };
    let Some((command, after)) = command else {
        let token_end = rest
            .iter()
            .position(|&byte| is_delimiter(Some(byte)))
            .unwrap_or(rest.len());
        let mut text = b"invalid command '".to_vec();
        text.extend_from_slice(&rest[..token_end]);
        text.push(b'\'');
        session.error_line(&text)?;
        return Err(Failure::Printed);
    };
    if command == TodoCommand::Comment {
        return Ok(ParsedLine {
            command,
            commit: None,
            flags: 0,
            arg_offset: trimmed,
            arg_len: end - trimmed,
        });
    }
    let padding = after.iter().take_while(|&&byte| byte == b' ' || byte == b'\t').count();
    let arg_start = trimmed + (rest.len() - after.len()) + padding;
    if command == TodoCommand::Noop || command == TodoCommand::Break {
        let arg = &buf[arg_start..end];
        if !arg.is_empty() {
            let mut text = command.name().to_vec();
            text.extend_from_slice(b" does not accept arguments: '");
            text.extend_from_slice(arg);
            text.push(b'\'');
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
        return Ok(ParsedLine {
            command,
            commit: None,
            flags: 0,
            arg_offset: arg_start,
            arg_len: 0,
        });
    }
    if padding == 0 {
        let mut text = b"missing arguments for ".to_vec();
        text.extend_from_slice(command.name());
        session.error_line(&text)?;
        return Err(Failure::Printed);
    }
    if matches!(
        command,
        TodoCommand::Exec | TodoCommand::Label | TodoCommand::Reset | TodoCommand::UpdateRef
    ) {
        let arg = &buf[arg_start..end];
        if matches!(command, TodoCommand::Label | TodoCommand::UpdateRef)
            && let Err(text) = check_label_or_ref_arg(command, arg)
        {
            session.error_line(&text)?;
            return Err(Failure::Printed);
        }
        return Ok(ParsedLine {
            command,
            commit: None,
            flags: 0,
            arg_offset: arg_start,
            arg_len: end - arg_start,
        });
    }
    let mut argument_start = arg_start;
    let mut flags = 0u32;
    if command == TodoCommand::Fixup {
        if buf[argument_start..end].starts_with(b"-C") {
            argument_start += 2;
            while argument_start < end && matches!(buf[argument_start], b' ' | b'\t') {
                argument_start += 1;
            }
            flags |= REPLACE_FIXUP_MSG;
        } else if buf[argument_start..end].starts_with(b"-c") {
            argument_start += 2;
            while argument_start < end && matches!(buf[argument_start], b' ' | b'\t') {
                argument_start += 1;
            }
            flags |= EDIT_FIXUP_MSG;
        }
    }
    if command == TodoCommand::Merge {
        if buf[argument_start..end].starts_with(b"-C") {
            argument_start += 2;
            while argument_start < end && matches!(buf[argument_start], b' ' | b'\t') {
                argument_start += 1;
            }
        } else if buf[argument_start..end].starts_with(b"-c") {
            argument_start += 2;
            while argument_start < end && matches!(buf[argument_start], b' ' | b'\t') {
                argument_start += 1;
            }
            flags |= EDIT_MERGE_MSG;
        } else {
            flags |= EDIT_MERGE_MSG;
            return Ok(ParsedLine {
                command,
                commit: None,
                flags,
                arg_offset: argument_start,
                arg_len: end - argument_start,
            });
        }
    }
    let token_end = buf[argument_start..end]
        .iter()
        .position(|&byte| matches!(byte, b' ' | b'\t' | b'\n'))
        .map_or(end, |offset| argument_start + offset);
    let token = &buf[argument_start..token_end];
    let Some(oid) = resolve_commit(session, token) else {
        let mut text = b"could not parse '".to_vec();
        text.extend_from_slice(token);
        text.push(b'\'');
        session.error_line(&text)?;
        return Err(Failure::Printed);
    };
    let mut arg = token_end;
    while arg < end && (buf[arg] == b' ' || buf[arg] == b'\t') {
        arg += 1;
    }
    if is_rebase {
        let parents = session
            .odb
            .commit(&oid)
            .ok()
            .flatten()
            .map(|commit| commit.parents)
            .unwrap_or_default();
        if parents.len() > 1 {
            check_merge_commit_insn(session, command)?;
        }
    }
    Ok(ParsedLine {
        command,
        commit: Some(oid),
        flags,
        arg_offset: arg,
        arg_len: end - arg,
    })
}

/// Upstream `todo_list_parse_insn_buffer`. Errors are printed; `had_error` is set.
pub fn parse_insn_buffer(
    session: &mut Session<'_, '_>,
    buf: &[u8],
    is_rebase: bool,
    fixup_okay: bool,
) -> SResult<TodoList> {
    let mut list = TodoList { buf: buf.to_vec(), ..TodoList::default() };
    let mut at = 0usize;
    let mut number = 1usize;
    let mut fixup_okay = fixup_okay;
    while at < buf.len() {
        let mut end = buf[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(buf.len(), |offset| at + offset);
        let next = if end < buf.len() { end + 1 } else { end };
        if end > at && buf[end - 1] == b'\r' {
            end -= 1;
        }
        let offset = at;
        let mut item = match parse_insn_line(session, buf, at, end, is_rebase) {
            Ok(parsed) => TodoItem {
                command: parsed.command,
                commit: parsed.commit,
                flags: parsed.flags,
                offset,
                arg_offset: parsed.arg_offset,
                arg_len: parsed.arg_len,
            },
            Err(Failure::Printed) => {
                let mut text = format!("invalid line {number}: ").into_bytes();
                text.extend_from_slice(&buf[at..end]);
                session.error_line(&text)?;
                list.had_error = true;
                TodoItem {
                    command: TodoCommand::Invalid,
                    commit: None,
                    flags: 0,
                    offset,
                    arg_offset: at,
                    arg_len: end - at,
                }
            }
            Err(other) => return Err(other),
        };
        if item.command != TodoCommand::Comment {
            list.total_nr += 1;
        }
        if !fixup_okay {
            if item.command.is_fixup() {
                let mut text = b"cannot '".to_vec();
                text.extend_from_slice(item.command.name());
                text.extend_from_slice(b"' without a previous commit");
                session.error_line(&text)?;
                list.had_error = true;
            } else if !item.command.is_noop() {
                fixup_okay = true;
            }
        }
        let _ = &mut item;
        list.items.push(item);
        at = next;
        number += 1;
    }
    Ok(list)
}

pub fn add_commented_lines(out: &mut Vec<u8>, comment: &[u8], text: &[u8]) {
    let mut at = 0usize;
    while at < text.len() {
        let next = text[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(text.len(), |offset| at + offset + 1);
        out.extend_from_slice(comment);
        if !matches!(text.get(at), None | Some(b'\n') | Some(b'\t')) {
            out.push(b' ');
        }
        out.extend_from_slice(&text[at..next]);
        at = next;
    }
    commit::complete_line(out);
}

pub fn commented_lines(comment: &[u8], text: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    add_commented_lines(&mut out, comment, text);
    out
}

fn missing_commit_check_level(config: &Config, notices: &crate::odb::Notices) -> u8 {
    let Some(entry) = config.get("rebase.missingcommitscheck") else { return 0 };
    let value: &[u8] = match entry.value.as_deref() {
        Some(value) if !value.is_empty() => value,
        _ => {
            notices.warning(
                b"missing value for option rebase.missingCommitsCheck. Ignoring.".to_vec(),
            );
            return 0;
        }
    };
    if value.eq_ignore_ascii_case(b"ignore") {
        0
    } else if value.eq_ignore_ascii_case(b"warn") {
        1
    } else if value.eq_ignore_ascii_case(b"error") {
        2
    } else {
        let mut text = b"unrecognized setting ".to_vec();
        text.extend_from_slice(value);
        text.extend_from_slice(b" for option rebase.missingCommitsCheck. Ignoring.");
        notices.warning(text);
        0
    }
}

/// Upstream `append_todo_help`.
pub fn append_todo_help(
    session: &Session<'_, '_>,
    command_count: usize,
    shortrevisions: Option<&[u8]>,
    shortonto: Option<&[u8]>,
    out: &mut Vec<u8>,
) {
    let comment = &session.comment_line;
    let msg: &[u8] = b"\nCommands:\n\
p, pick <commit> = use commit\n\
r, reword <commit> = use commit, but edit the commit message\n\
e, edit <commit> = use commit, but stop for amending\n\
s, squash <commit> = use commit, but meld into previous commit\n\
f, fixup [-C | -c] <commit> = like \"squash\" but keep only the previous\n\
                   commit's log message, unless -C is used, in which case\n\
                   keep only this commit's message; -c is same as -C but\n\
                   opens the editor\n\
x, exec <command> = run command (the rest of the line) using shell\n\
b, break = stop here (continue rebase later with 'git rebase --continue')\n\
d, drop <commit> = remove commit\n\
l, label <label> = label current HEAD with a name\n\
t, reset <label> = reset HEAD to a label\n\
m, merge [-C <commit> | -c <commit>] <label> [# <oneline>]\n\
        create a merge commit using the original merge commit's\n\
        message (or the oneline, if no original merge commit was\n\
        specified); use -c <commit> to reword the commit message\n\
u, update-ref <ref> = track a placeholder for the <ref> to be updated\n\
                      to this position in the new commits. The <ref> is\n\
                      updated at the end of the rebase\n\
\n\
These lines can be re-ordered; they are executed from top to bottom.\n";
    let edit_todo = shortrevisions.is_none() || shortonto.is_none();
    if !edit_todo {
        out.push(b'\n');
        let mut line = if command_count == 1 {
            b"Rebase ".to_vec()
        } else {
            b"Rebase ".to_vec()
        };
        line.extend_from_slice(shortrevisions.unwrap_or_default());
        line.extend_from_slice(b" onto ");
        line.extend_from_slice(shortonto.unwrap_or_default());
        if command_count == 1 {
            line.extend_from_slice(b" (1 command)\n");
        } else {
            line.extend_from_slice(format!(" ({command_count} commands)\n").as_bytes());
        }
        // Upstream uses Q_ so the singular and plural texts differ only in "command(s)".
        if command_count == 1 {
            let mut single = b"Rebase ".to_vec();
            single.extend_from_slice(shortrevisions.unwrap_or_default());
            single.extend_from_slice(b" onto ");
            single.extend_from_slice(shortonto.unwrap_or_default());
            single.extend_from_slice(b" (1 command)\n");
            add_commented_lines(out, comment, &single);
        } else {
            add_commented_lines(out, comment, &line);
        }
    }
    add_commented_lines(out, comment, msg);
    let level = missing_commit_check_level(&session.repository.config, session.odb.notices());
    let tail: &[u8] = if level == 2 {
        b"\nDo not remove any line. Use 'drop' explicitly to remove a commit.\n"
    } else {
        b"\nIf you remove a line here THAT COMMIT WILL BE LOST.\n"
    };
    add_commented_lines(out, comment, tail);
    let final_msg: &[u8] = if edit_todo {
        b"\nYou are editing the todo file of an ongoing interactive rebase.\nTo continue rebase after editing, run:\n    git rebase --continue\n\n"
    } else {
        b"\nHowever, if you remove everything, the rebase will be aborted.\n\n"
    };
    add_commented_lines(out, comment, final_msg);
}

/// Upstream `todo_list_to_strbuf`.
pub fn todo_list_to_strbuf(
    session: &mut Session<'_, '_>,
    list: &TodoList,
    out: &mut Vec<u8>,
    num: i64,
    flags: u32,
) -> SResult<()> {
    let max = if num > 0 && (num as usize) < list.items.len() {
        num as usize
    } else {
        list.items.len()
    };
    for item in list.items.iter().take(max) {
        if matches!(item.command, TodoCommand::Comment | TodoCommand::Invalid) {
            out.extend_from_slice(&list.buf[item.arg_offset..item.arg_offset + item.arg_len]);
            out.push(b'\n');
            continue;
        }
        if flags & ABBREVIATE_CMDS != 0
            && let Some(letter) = item.command.letter()
        {
            out.push(letter);
        } else {
            out.extend_from_slice(item.command.name());
        }
        if let Some(commit) = &item.commit {
            if item.command == TodoCommand::Fixup {
                if item.flags & EDIT_FIXUP_MSG != 0 {
                    out.extend_from_slice(b" -c");
                } else if item.flags & REPLACE_FIXUP_MSG != 0 {
                    out.extend_from_slice(b" -C");
                }
            }
            if item.command == TodoCommand::Merge {
                if item.flags & EDIT_MERGE_MSG != 0 {
                    out.extend_from_slice(b" -c");
                } else {
                    out.extend_from_slice(b" -C");
                }
            }
            out.push(b' ');
            let oid = if flags & SHORTEN_IDS != 0 {
                session.names.abbreviate(commit, None).map_err(Failure::Fatal)?
            } else {
                commit.to_string().into_bytes()
            };
            out.extend_from_slice(&oid);
        }
        if item.arg_len == 0 {
            out.push(b'\n');
        } else {
            out.push(b' ');
            out.extend_from_slice(&list.buf[item.arg_offset..item.arg_offset + item.arg_len]);
            out.push(b'\n');
        }
    }
    Ok(())
}

pub fn todo_list_write_to_file(
    session: &mut Session<'_, '_>,
    list: &TodoList,
    path: &std::path::Path,
    shortrevisions: Option<&[u8]>,
    shortonto: Option<&[u8]>,
    num: i64,
    flags: u32,
) -> SResult<()> {
    let mut out = Vec::new();
    todo_list_to_strbuf(session, list, &mut out, num, flags)?;
    if flags & APPEND_TODO_HELP != 0 {
        append_todo_help(session, list.count_commands(), shortrevisions, shortonto, &mut out);
    }
    crate::sequencer::write_atomic(path, &out)
}

/// Upstream `parse_key_value_squoted`-like splitting is not needed here; `todo_list_check`.
pub fn todo_list_check(
    session: &mut Session<'_, '_>,
    old: &TodoList,
    new: &TodoList,
) -> SResult<bool> {
    let level = missing_commit_check_level(&session.repository.config, session.odb.notices());
    if level == 0 {
        return Ok(false);
    }
    let seen: Vec<Oid> = new.items.iter().filter_map(|item| item.commit).collect();
    let mut missing = Vec::new();
    let mut reported: Vec<Oid> = Vec::new();
    for item in old.items.iter().rev() {
        let Some(commit) = item.commit else { continue };
        if seen.contains(&commit) || reported.contains(&commit) {
            continue;
        }
        reported.push(commit);
        let short = session
            .names
            .abbreviate(&commit, None)
            .map_err(Failure::Fatal)?;
        let arg = &old.buf[item.arg_offset..item.arg_offset + item.arg_len];
        missing.extend_from_slice(b" - ");
        missing.extend_from_slice(&short);
        missing.push(b' ');
        missing.extend_from_slice(arg);
        missing.push(b'\n');
    }
    if missing.is_empty() {
        return Ok(false);
    }
    let result = level == 2;
    let mut text = b"Warning: some commits may have been dropped accidentally.\nDropped commits (newer to older):\n".to_vec();
    text.extend_from_slice(&missing);
    text.extend_from_slice(
        b"To avoid this message, use \"drop\" to explicitly remove a commit.\n\nUse 'git config rebase.missingCommitsCheck' to change the level of warnings.\nThe possible behaviours are: ignore, warn, error.\n\n",
    );
    session.write_err(&text)?;
    session.write_err(EDIT_TODO_ADVICE)?;
    Ok(result)
}

const EDIT_TODO_ADVICE: &[u8] = b"You can fix this with 'git rebase --edit-todo' and then run 'git rebase --continue'.\nOr you can abort the rebase with 'git rebase --abort'.\n";

fn launch_sequence_editor(
    session: &mut Session<'_, '_>,
    path: &std::path::Path,
) -> crate::Result<()> {
    use std::os::unix::ffi::OsStringExt as _;
    let Some(command) = editor::sequence_command(session.environment, &session.repository.config)? else {
        let _ = session.err.write_all(b"error: Terminal is dumb, but EDITOR unset\n");
        return Err(crate::Error::Status(1));
    };
    if command != b":" {
        let real = std::fs::canonicalize(path).map_err(|error| {
            crate::Error::fatal(format!(
                "Invalid path '{}': {}",
                path.display(),
                crate::error::errno_text(&error)
            ))
        })?;
        let _ = session.out.flush();
        let arguments =
            vec![OsString::from_vec(command.clone()), real.into_os_string()];
        let process = ChildProcess {
            shell: true,
            class: Some("editor"),
            ..ChildProcess::new(session.environment, arguments)
        };
        let notices = crate::odb::Notices::default();
        let status = process.run(&notices);
        let _ = notices.write_to(&mut std::io::stderr().lock());
        if status != 0 {
            let mut text = b"error: there was a problem with the editor '".to_vec();
            text.extend_from_slice(&command);
            text.extend_from_slice(b"'\n");
            let _ = session.err.write_all(&text);
            return Err(crate::Error::Status(1));
        }
    }
    Ok(())
}

/// What editing the todo list ended with, as upstream `edit_todo_list`'s return codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditOutcome {
    Ok,
    EditorFailed,
    NothingToDo,
    Incorrect,
}

/// Upstream `edit_todo_list`.
pub fn edit_todo_list(
    session: &mut Session<'_, '_>,
    list: &mut TodoList,
    shortrevisions: Option<&[u8]>,
    shortonto: Option<&[u8]>,
    flags: u32,
    use_editor: bool,
) -> SResult<EditOutcome> {
    let todo_file = super::state::state_path(session.repository, "git-rebase-todo");
    let backup = super::state::state_path(session.repository, "git-rebase-todo.backup");
    let dropped = super::state::state_path(session.repository, "dropped");
    let initial = shortrevisions.is_some() && shortonto.is_some();
    let mut incorrect: i32 = 0;
    if !initial {
        let done_exists = super::state::state_path(session.repository, "done").exists();
        let parsed = parse_insn_buffer(session, &list.buf, true, done_exists)?;
        incorrect = if parsed.had_error {
            -1
        } else if dropped.exists() {
            1
        } else {
            0
        };
        *list = parsed;
    }
    if todo_list_write_to_file(
        session,
        list,
        &todo_file,
        shortrevisions,
        shortonto,
        -1,
        flags | SHORTEN_IDS | APPEND_TODO_HELP,
    )
    .is_err()
    {
        session.error_line(b"could not write 'git-rebase-todo'")?;
        return Err(Failure::Printed);
    }
    if incorrect == 0
        && todo_list_write_to_file(
            session,
            list,
            &backup,
            shortrevisions,
            shortonto,
            -1,
            (flags | APPEND_TODO_HELP) & !SHORTEN_IDS,
        )
        .is_err()
    {
        session.error_line(b"could not write 'git-rebase-todo.backup'")?;
        return Err(Failure::Printed);
    }
    if use_editor {
        if let Err(error) = launch_sequence_editor(session, &todo_file) {
            match error {
                crate::Error::Status(_) => return Ok(EditOutcome::EditorFailed),
                other => return Err(Failure::Fatal(other)),
            }
        }
    }
    let mut new_buf = fs::read(&todo_file).map_err(|error| {
        Failure::Fatal(crate::Error::io("could not read", &todo_file, &error))
    })?;
    new_buf = crate::stripspace::strip(&new_buf, Some(&session.comment_line));
    if initial && new_buf.is_empty() {
        return Ok(EditOutcome::NothingToDo);
    }
    let done_exists = super::state::state_path(session.repository, "done").exists();
    let new_list = parse_insn_buffer(session, &new_buf, true, done_exists)?;
    if new_list.had_error {
        session.write_err(EDIT_TODO_ADVICE)?;
        return Ok(EditOutcome::Incorrect);
    }
    if incorrect != 0 {
        if backup.exists() {
            if let Some(data) = super::state::read_file(&backup).map_err(Failure::Fatal)?
                && !data.is_empty()
            {
                let old = parse_insn_buffer(session, &data, true, true)?;
                if todo_list_check(session, &old, &new_list)? {
                    let _ = super::state::write_file(&dropped, b"");
                    return Ok(EditOutcome::Incorrect);
                }
            }
        }
        if incorrect > 0 {
            let _ = fs::remove_file(&dropped);
        }
    } else if todo_list_check(session, list, &new_list)? {
        let _ = super::state::write_file(&dropped, b"");
        return Ok(EditOutcome::Incorrect);
    }
    super::ops::todo_list_filter_update_refs(session, &new_list)?;
    *list = new_list;
    Ok(EditOutcome::Ok)
}

fn is_original_commit_empty(session: &mut Session<'_, '_>, oid: &Oid) -> SResult<bool> {
    let Some(commit) = session.odb.commit(oid).map_err(Error::from).map_err(Failure::Fatal)? else {
        return Ok(false);
    };
    let parent_tree = match commit.parents.first() {
        Some(parent) => match session.odb.commit(parent).map_err(Error::from).map_err(Failure::Fatal)? {
            Some(commit) => commit.tree,
            None => return Ok(false),
        },
        None => crate::object::hash_object(session.hash, ObjectKind::Tree, b"")
            .map_err(Failure::Fatal)?,
    };
    Ok(parent_tree == commit.tree)
}

fn instruction_format(config: &Config) -> Result<Vec<u8>, crate::Error> {
    let configured = config.string("rebase.instructionformat")?;
    let format = match configured {
        Some(value) if !value.is_empty() => value.to_vec(),
        _ => b"# %s".to_vec(),
    };
    if format.first() != Some(&b'#') {
        let mut prefixed = b"# ".to_vec();
        prefixed.extend_from_slice(&format);
        Ok(prefixed)
    } else {
        Ok(format)
    }
}

fn pretty_oneline(
    session: &mut Session<'_, '_>,
    oid: Oid,
    flags: u32,
    format: &[u8],
    output_encoding: &[u8],
    now: i64,
) -> SResult<Vec<u8>> {
    let pretty_commit = PrettyCommit::load(session.odb, oid, flags).map_err(Failure::Fatal)?;
    let names = crate::object_name::ObjectNames::new(
        session.repository,
        session.environment,
        session.directory,
        session.refs,
        session.odb,
    );
    let context = PrettyContext {
        format: CommitFormat::UserFormat,
        user_format: format,
        date_mode: crate::date::DateMode::default(),
        date_mode_explicit: false,
        abbrev: -1,
        use_color: false,
        expand_tabs_in_log: 0,
        output_encoding: output_encoding.to_vec(),
        graph_width: 0,
        mailmap: None,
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
        names: &names,
        now,
        rev_nr: None,
        subject_prefix: Vec::new(),
    };
    let mut formatted = Vec::new();
    pretty::format_commit_message(&context, &pretty_commit, format, &mut formatted)
        .map_err(Failure::Fatal)?;
    Ok(formatted)
}

/// Upstream `sequencer_make_script` for a linear todo list.
pub fn make_script(
    session: &mut Session<'_, '_>,
    revisions: &[u8],
    restrict: Option<Oid>,
    onto: Option<Oid>,
    flags: u32,
) -> SResult<Vec<u8>> {
    let keep_empty = flags & KEEP_EMPTY != 0;
    let abbreviate = flags & ABBREVIATE_CMDS != 0;
    let rebase_merges = flags & REBASE_MERGES != 0;
    let reapply = flags & REAPPLY_CHERRY_PICKS != 0;
    let insn: &[u8] = if abbreviate { b"p" } else { b"pick" };
    let format = instruction_format(&session.repository.config).map_err(Failure::Fatal)?;
    if !format.contains(&b'%') {
        let mut text = b"invalid --pretty format: ".to_vec();
        text.extend_from_slice(&format);
        return Err(Failure::Fatal(crate::Error::Fatal(text)));
    }
    let output_encoding =
        pretty::output_encoding(&session.repository.config, None).map_err(Failure::Fatal)?;

    let mut revs = Revision::new(
        session.odb,
        session.repository,
        session.environment,
        session.directory,
        session.refs,
        &session.repository.config,
    );
    {
        let options = revs.options_mut();
        options.verbose_header = true;
        if !rebase_merges {
            options.max_parents = 1;
        }
        options.cherry_mark = !reapply;
        options.limited = true;
        options.reverse = true;
        options.right_only = true;
        options.sort_order = SortOrder::GraphOrder;
        options.topo_order = true;
    }
    revs.add_revision_arg(revisions, 0).map_err(Failure::Fatal)?;
    if let Some(restrict) = restrict {
        revs.add_revision_arg(format!("^{restrict}").as_bytes(), 0)
            .map_err(Failure::Fatal)?;
    }
    revs.prepare().map_err(Failure::Fatal)?;
    let now = crate::date::now(session.environment);
    if rebase_merges {
        return make_script_with_merges(
            session,
            &mut revs,
            onto,
            flags,
            &format,
            &output_encoding,
            now,
        );
    }
    let mut out = Vec::new();
    let mut skipped_commit = false;
    while let Some(entry) = revs.next_commit().map_err(Failure::Fatal)? {
        let is_empty = is_original_commit_empty(session, &entry.oid)?;
        if !is_empty && entry.flags & PATCHSAME != 0 {
            if flags & WARN_SKIPPED_CHERRY_PICKS != 0 {
                let short = session
                    .names
                    .abbreviate(&entry.oid, None)
                    .map_err(Failure::Fatal)?;
                let mut text = b"skipped previously applied commit ".to_vec();
                text.extend_from_slice(&short);
                session.warning_line(&text)?;
            }
            skipped_commit = true;
            continue;
        }
        if is_empty && !keep_empty {
            continue;
        }
        out.extend_from_slice(insn);
        out.push(b' ');
        out.extend_from_slice(entry.oid.to_string().as_bytes());
        out.push(b' ');
        let formatted = pretty_oneline(
            session,
            entry.oid,
            entry.flags,
            &format,
            &output_encoding,
            now,
        )?;
        out.extend_from_slice(&formatted);
        if is_empty {
            out.push(b' ');
            out.extend_from_slice(&session.comment_line);
            out.extend_from_slice(b" empty");
        }
        out.push(b'\n');
    }
    if skipped_commit {
        session.advise(
            crate::advice::Topic::SkippedCherryPicks,
            b"use --reapply-cherry-picks to include skipped commits",
        )?;
    }
    Ok(out)
}

const DEFAULT_MAX_LABEL_LENGTH: usize = 234;

struct LabelState {
    commit2label: HashMap<Oid, Vec<u8>>,
    labels: HashSet<Vec<u8>>,
    max_label_length: usize,
}

impl LabelState {
    fn new(max_label_length: usize) -> Self {
        Self { commit2label: HashMap::new(), labels: HashSet::new(), max_label_length }
    }

    fn key(label: &[u8]) -> Vec<u8> {
        label.iter().map(|byte| byte.to_ascii_lowercase()).collect()
    }

    fn has_label(&self, label: &[u8]) -> bool {
        self.labels.contains(&Self::key(label))
    }

    fn add(&mut self, oid: Oid, label: Vec<u8>) -> Vec<u8> {
        self.labels.insert(Self::key(&label));
        self.commit2label.insert(oid, label.clone());
        label
    }
}

fn utf8_sequence_len(first: u8, rest: &[u8]) -> Option<usize> {
    let len = match first {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return None,
    };
    if rest.len() + 1 < len || !rest[..len - 1].iter().all(|byte| byte & 0xC0 == 0x80) {
        return None;
    }
    Some(len)
}

fn label_oid(
    state: &mut LabelState,
    session: &mut Session<'_, '_>,
    oid: &Oid,
    label: Option<&[u8]>,
) -> SResult<Vec<u8>> {
    if let Some(existing) = state.commit2label.get(oid) {
        return Ok(existing.clone());
    }
    let mut buf = Vec::new();
    if let Some(raw) = label {
        let mut at = 0usize;
        let mut utf8 = true;
        let max = state.max_label_length;
        while at < raw.len() && buf.len() + 1 < max {
            let byte = raw[at];
            if byte.is_ascii_alphanumeric() {
                buf.push(byte);
                at += 1;
            } else if byte & 0x80 != 0 {
                if utf8 {
                    match utf8_sequence_len(byte, &raw[at + 1..]) {
                        Some(len) if buf.len() + len <= max => {
                            buf.extend_from_slice(&raw[at..at + len]);
                            at += len;
                        }
                        Some(_) => break,
                        None => {
                            utf8 = false;
                            buf.push(byte);
                            at += 1;
                        }
                    }
                } else {
                    buf.push(byte);
                    at += 1;
                }
            } else {
                if !buf.is_empty() && buf.last() != Some(&b'-') {
                    buf.push(b'-');
                }
                at += 1;
            }
        }
        if buf.is_empty() {
            let abbrev = session.names.abbreviate(oid, None).map_err(Failure::Fatal)?;
            buf.extend_from_slice(b"rev-");
            buf.extend_from_slice(&abbrev);
        }
        let hex_len = session.hash.hex_len();
        if (buf.len() == hex_len && Oid::from_hex(session.hash, &buf).is_some())
            || (buf.len() == 1 && buf[0] == b'#')
            || state.has_label(&buf)
        {
            let base = buf.clone();
            let mut number = 2usize;
            loop {
                buf = base.clone();
                buf.extend_from_slice(format!("-{number}").as_bytes());
                if !state.has_label(&buf) {
                    break;
                }
                number += 1;
            }
        }
    } else {
        let mut abbrev = session.names.abbreviate(oid, None).map_err(Failure::Fatal)?;
        if state.has_label(&abbrev) {
            let full = oid.to_string().into_bytes();
            let mut length = abbrev.len() + 1;
            loop {
                if length > full.len() {
                    abbrev = full.clone();
                    break;
                }
                abbrev = full[..length].to_vec();
                if !state.has_label(&abbrev) {
                    break;
                }
                length += 1;
            }
        }
        buf = abbrev;
    }
    Ok(state.add(*oid, buf))
}

fn label_from_merge_message(oneline: &[u8]) -> Vec<u8> {
    if let Some(rest) = oneline.strip_prefix(b"# Merge ") {
        if let Some(start) = rest.iter().position(|&byte| byte == b'\'') {
            let after = &rest[start + 1..];
            if let Some(end) = after.iter().position(|&byte| byte == b'\'') {
                return after[..end].to_vec();
            }
        }
    } else if let Some(rest) = oneline.strip_prefix(b"# Merge pull request ") {
        if let Some(at) = rest.windows(b" from ".len()).position(|window| window == b" from ") {
            return rest[at + 6..].to_vec();
        }
    }
    oneline.to_vec()
}

#[allow(clippy::too_many_arguments)]
fn make_script_with_merges(
    session: &mut Session<'_, '_>,
    revs: &mut Revision<'_>,
    onto: Option<Oid>,
    flags: u32,
    format: &[u8],
    output_encoding: &[u8],
    now: i64,
) -> SResult<Vec<u8>> {
    let keep_empty = flags & KEEP_EMPTY != 0;
    let rebase_cousins = flags & REBASE_COUSINS != 0;
    let root_with_onto = flags & ROOT_WITH_ONTO != 0;
    let abbreviate = flags & ABBREVIATE_CMDS != 0;
    let cmd_pick: &[u8] = if abbreviate { b"p" } else { b"pick" };
    let cmd_label: &[u8] = if abbreviate { b"l" } else { b"label" };
    let cmd_reset: &[u8] = if abbreviate { b"t" } else { b"reset" };
    let cmd_merge: &[u8] = if abbreviate { b"m" } else { b"merge" };
    let max_label_length = match session.repository.config.integer("rebase.maxlabellength") {
        Ok(Some(value)) if value > 0 => {
            usize::try_from(value).unwrap_or(DEFAULT_MAX_LABEL_LENGTH)
        }
        Ok(_) => DEFAULT_MAX_LABEL_LENGTH,
        Err(error) => return Err(Failure::Fatal(error)),
    };
    let mut state = LabelState::new(max_label_length);
    if let Some(onto) = onto {
        state.add(onto, b"onto".to_vec());
    }
    let mut decorations: HashMap<Oid, Vec<u8>> = HashMap::new();
    if let Ok(refs) = session.refs.list(b"refs/heads/") {
        for reference in refs {
            let name = reference
                .name
                .strip_prefix(b"refs/heads/")
                .unwrap_or(&reference.name)
                .to_vec();
            decorations.entry(reference.oid).or_insert(name);
        }
    }
    let mut commits: Vec<Oid> = Vec::new();
    let mut parents_of: HashMap<Oid, Vec<Oid>> = HashMap::new();
    let mut interesting: HashSet<Oid> = HashSet::new();
    let mut commit2todo: HashMap<Oid, Vec<u8>> = HashMap::new();
    let mut tips: Vec<Oid> = Vec::new();
    let mut skipped_commit = false;
    while let Some(entry) = revs.next_commit().map_err(Failure::Fatal)? {
        commits.push(entry.oid);
        parents_of.insert(entry.oid, entry.parents.clone());
        interesting.insert(entry.oid);
        let is_empty = is_original_commit_empty(session, &entry.oid)?;
        if !is_empty && entry.flags & PATCHSAME != 0 {
            if flags & WARN_SKIPPED_CHERRY_PICKS != 0 {
                let short = session
                    .names
                    .abbreviate(&entry.oid, Some(crate::diff::DEFAULT_ABBREV))
                    .map_err(Failure::Fatal)?;
                let mut text = b"skipped previously applied commit ".to_vec();
                text.extend_from_slice(&short);
                session.warning_line(&text)?;
            }
            skipped_commit = true;
            continue;
        }
        if is_empty && !keep_empty {
            continue;
        }
        let oneline = pretty_oneline(session, entry.oid, entry.flags, format, output_encoding, now)?;
        if entry.parents.len() <= 1 {
            let mut line = Vec::new();
            line.extend_from_slice(cmd_pick);
            line.push(b' ');
            line.extend_from_slice(entry.oid.to_string().as_bytes());
            line.push(b' ');
            line.extend_from_slice(&oneline);
            if is_empty {
                line.push(b' ');
                line.extend_from_slice(&session.comment_line);
                line.extend_from_slice(b" empty");
            }
            commit2todo.insert(entry.oid, line);
            continue;
        }
        let label_from_message = label_from_merge_message(&oneline);
        let mut line = Vec::new();
        line.extend_from_slice(cmd_merge);
        line.extend_from_slice(b" -C ");
        line.extend_from_slice(entry.oid.to_string().as_bytes());
        for parent in &entry.parents[1..] {
            line.push(b' ');
            let mut label = label_from_message.clone();
            if let Some(decoration) = decorations.get(parent) {
                label = decoration.clone();
            }
            if !interesting.contains(parent) {
                line.extend_from_slice(&label_oid(&mut state, session, parent, None)?);
            } else {
                tips.push(*parent);
                line.extend_from_slice(&label_oid(&mut state, session, parent, Some(&label))?);
            }
        }
        line.push(b' ');
        line.extend_from_slice(&oneline);
        commit2todo.insert(entry.oid, line);
    }
    if skipped_commit {
        session.advise(
            crate::advice::Topic::SkippedCherryPicks,
            b"use --reapply-cherry-picks to include skipped commits",
        )?;
    }
    let mut child_seen: HashSet<Oid> = HashSet::new();
    for (at, &oid) in commits.iter().enumerate() {
        if let Some(parents) = parents_of.get(&oid).cloned() {
            for parent in parents {
                if !interesting.contains(&parent) {
                    continue;
                }
                if !child_seen.insert(parent) {
                    label_oid(&mut state, session, &parent, Some(b"branch-point"))?;
                }
            }
        }
        if at + 1 == commits.len() {
            tips.push(oid);
        }
    }
    let mut out = Vec::new();
    out.extend_from_slice(cmd_label);
    out.extend_from_slice(b" onto\n");
    let mut shown: HashSet<Oid> = HashSet::new();
    for tip in tips {
        if shown.contains(&tip) {
            continue;
        }
        if let Some(label) = state.commit2label.get(&tip).cloned() {
            out.push(b'\n');
            out.extend_from_slice(&session.comment_line);
            out.extend_from_slice(b" Branch ");
            out.extend_from_slice(&label);
            out.push(b'\n');
        } else {
            out.push(b'\n');
        }
        let mut list: Vec<Oid> = Vec::new();
        let mut boundary = Some(tip);
        while let Some(oid) = boundary {
            if !interesting.contains(&oid) || shown.contains(&oid) {
                break;
            }
            list.push(oid);
            match parents_of.get(&oid).and_then(|parents| parents.first()).copied() {
                Some(parent) => boundary = Some(parent),
                None => {
                    boundary = None;
                    break;
                }
            }
        }
        match boundary {
            None => {
                out.extend_from_slice(cmd_reset);
                out.push(b' ');
                if rebase_cousins || root_with_onto {
                    out.extend_from_slice(b"onto\n");
                } else {
                    out.extend_from_slice(b"[new root]\n");
                }
            }
            Some(oid) => {
                let mut to = state.commit2label.get(&oid).cloned();
                if to.is_none() && !rebase_cousins {
                    to = Some(label_oid(&mut state, session, &oid, None)?);
                }
                let onto_label = to.as_deref().is_none_or(|label| label == b"onto");
                if onto_label {
                    out.extend_from_slice(cmd_reset);
                    out.extend_from_slice(b" onto\n");
                } else if let Some(label) = to {
                    let oneline = pretty_oneline(session, oid, 0, format, output_encoding, now)?;
                    out.extend_from_slice(cmd_reset);
                    out.push(b' ');
                    out.extend_from_slice(&label);
                    out.push(b' ');
                    out.extend_from_slice(&oneline);
                    out.push(b'\n');
                }
            }
        }
        for oid in list.iter().rev() {
            if let Some(line) = commit2todo.get(oid) {
                out.extend_from_slice(line);
                out.push(b'\n');
            }
            if let Some(label) = state.commit2label.get(oid) {
                out.extend_from_slice(cmd_label);
                out.push(b' ');
                out.extend_from_slice(label);
                out.push(b'\n');
            }
            shown.insert(*oid);
        }
    }
    Ok(out)
}

/// Upstream `todo_list_add_exec_commands`.
pub fn add_exec_commands(list: &mut TodoList, commands: &[Vec<u8>]) {
    if commands.is_empty() {
        return;
    }
    let base_offset = list.buf.len();
    let mut base_items = Vec::new();
    let mut offset = base_offset;
    for command in commands {
        list.buf.extend_from_slice(command);
        list.buf.push(b'\n');
        base_items.push(TodoItem {
            command: TodoCommand::Exec,
            commit: None,
            flags: 0,
            offset,
            arg_offset: offset,
            arg_len: command.len(),
        });
        offset += command.len() + 1;
    }
    let mut items = Vec::new();
    let mut insert = false;
    for item in list.items.clone() {
        if insert && !item.command.is_fixup() {
            items.extend(base_items.iter().cloned());
            insert = false;
        }
        let command = item.command;
        items.push(item);
        if matches!(command, TodoCommand::Pick | TodoCommand::Merge) {
            insert = true;
        }
    }
    if insert {
        items.extend(base_items);
    }
    list.items = items;
}

/// Upstream `todo_list_rearrange_squash`.
pub fn rearrange_squash(session: &mut Session<'_, '_>, list: &mut TodoList) -> SResult<()> {
    let count = list.items.len();
    let mut next: Vec<Option<usize>> = vec![None; count];
    let mut tail: Vec<Option<usize>> = vec![None; count];
    let mut subjects: Vec<Option<Vec<u8>>> = vec![None; count];
    let mut subject_to_item: std::collections::HashMap<Vec<u8>, usize> =
        std::collections::HashMap::new();
    let mut commit_to_item: std::collections::HashMap<Oid, usize> =
        std::collections::HashMap::new();
    let mut rearranged = false;
    for index in 0..count {
        let item = &list.items[index];
        let Some(commit_oid) = item.commit else { continue };
        if item.command == TodoCommand::Drop {
            continue;
        }
        if item.command.is_fixup() {
            session.error_line(b"the script was already rearranged.")?;
            return Err(Failure::Printed);
        }
        let Some(commit) = session.odb.commit(&commit_oid).map_err(Error::from).map_err(Failure::Fatal)? else {
            continue;
        };
        let output_encoding =
            pretty::output_encoding(&session.repository.config, None).map_err(Failure::Fatal)?;
        let (converted, _) = pretty::logmsg_reencode(
            &session
                .odb
                .read(&commit_oid)
                .map_err(Error::from)
                .map_err(Failure::Fatal)?
                .map(|object| object.data)
                .unwrap_or_default(),
            Some(&output_encoding),
        );
        let parsed_commit = crate::commit_object::Commit::parse(&converted, session.hash)
            .map_err(Failure::Fatal)?;
        let subject_full =
            commit::format_subject(&commit::skip_blank_lines(&parsed_commit.message), b" ");
        let subject = subject_full.clone();
        let mut target: Option<usize> = None;
        if let Some(mut rest) = skip_fixupish(&subject) {
            loop {
                while let Some(first) = rest.first().copied()
                    && matches!(first, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
                {
                    rest = &rest[1..];
                }
                if let Some(more) = skip_fixupish(rest) {
                    rest = more;
                } else {
                    break;
                }
            }
            if let Some(&found) = subject_to_item.get(rest) {
                target = Some(found);
            } else {
                let mut found_by_commit = false;
                if !rest.contains(&b' ') {
                    if let Some(found) = resolve_commit(session, rest) {
                        if let Some(&position) = commit_to_item.get(&found) {
                            target = Some(position);
                            found_by_commit = true;
                        }
                    }
                }
                if !found_by_commit {
                    for (earlier, candidate) in subjects.iter().enumerate().take(index) {
                        if let Some(candidate) = candidate
                            && candidate.starts_with(rest)
                        {
                            target = Some(earlier);
                            break;
                        }
                    }
                }
            }
        }
        if let Some(target) = target {
            rearranged = true;
            let command = if subject.starts_with(b"fixup!") {
                TodoCommand::Fixup
            } else if subject.starts_with(b"amend!") {
                list.items[index].flags = REPLACE_FIXUP_MSG;
                TodoCommand::Fixup
            } else {
                TodoCommand::Squash
            };
            list.items[index].command = command;
            if tail[target].is_none() {
                next[index] = next[target];
                next[target] = Some(index);
            } else {
                let last = tail[target].unwrap();
                next[index] = next[last];
                next[last] = Some(index);
            }
            tail[target] = Some(index);
        } else if !subject_to_item.contains_key(&subject) {
            subject_to_item.insert(subject.clone(), index);
        }
        subjects[index] = Some(subject);
        commit_to_item.entry(commit_oid).or_insert(index);
        let _ = commit;
    }
    if rearranged {
        let mut items = Vec::with_capacity(count);
        for index in 0..count {
            let command = list.items[index].command;
            if command.is_fixup() {
                continue;
            }
            let mut current = Some(index);
            while let Some(at_index) = current {
                items.push(list.items[at_index].clone());
                current = next[at_index];
            }
        }
        list.items = items;
    }
    Ok(())
}

fn skip_fixupish(subject: &[u8]) -> Option<&[u8]> {
    subject
        .strip_prefix(b"fixup! ")
        .or_else(|| subject.strip_prefix(b"amend! "))
        .or_else(|| subject.strip_prefix(b"squash! "))
}
