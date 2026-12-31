//! Interactive path selection for `git checkout -p` and `git restore -p`.
//!
//! Ported from upstream `add-patch.c` and the checkout patch modes of `builtin/checkout.c`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::BufRead;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use crate::attributes::{Attributes, Sources};
use crate::diff::{self, DiffEnv};
use crate::diff_lib::{self, DiffFilesOptions, DiffIndexOptions};
use crate::editor;
use crate::index::{AddOptions, Entry, FullIndex, RefreshOptions, Settings, Stage, Worktree};
use crate::lockfile::Lock;
use crate::loose;
use crate::object::ObjectKind;
use crate::oid::Oid;
use crate::run_command::ChildProcess;
use crate::tree::Mode;
use crate::{Error, Result};

use super::switch::BranchInfo;
use super::{Options, Session};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Use {
    Undecided,
    Skip,
    Use,
}

#[derive(Clone)]
struct Line {
    /// The normalized diff marker: ' ', '+', '-', '\\'.
    marker: u8,
    /// The line without its marker, including its line ending when it has one.
    content: Vec<u8>,
    /// The bytes as they appear in the diff.
    raw: Vec<u8>,
}

#[derive(Clone)]
struct Hunk {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    /// Bytes after `@@` on the hunk header line, newline included.
    extra: Vec<u8>,
    lines: Vec<Line>,
    splittable: usize,
    state: Use,
}

impl Hunk {
    fn old_lines(&self) -> Vec<&[u8]> {
        self.lines
            .iter()
            .filter(|line| line.marker == b' ' || line.marker == b'-')
            .map(|line| line.content.as_slice())
            .collect()
    }

    fn new_lines(&self) -> Vec<&[u8]> {
        self.lines
            .iter()
            .filter(|line| line.marker == b' ' || line.marker == b'+')
            .map(|line| line.content.as_slice())
            .collect()
    }

    fn render(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"@@ -");
        out.extend_from_slice(self.old_start.to_string().as_bytes());
        if self.old_count != 1 {
            out.extend_from_slice(b",");
            out.extend_from_slice(self.old_count.to_string().as_bytes());
        }
        out.extend_from_slice(b" +");
        out.extend_from_slice(self.new_start.to_string().as_bytes());
        if self.new_count != 1 {
            out.extend_from_slice(b",");
            out.extend_from_slice(self.new_count.to_string().as_bytes());
        }
        out.extend_from_slice(b" @@");
        if self.extra.is_empty() {
            out.extend_from_slice(b"\n");
        } else {
            out.extend_from_slice(&self.extra);
            if self.extra.last() != Some(&b'\n') {
                out.push(b'\n');
            }
        }
        for line in &self.lines {
            out.extend_from_slice(&line.raw);
        }
        out
    }
}

struct FilePatch {
    path: Vec<u8>,
    header: Vec<u8>,
    hunks: Vec<Hunk>,
    added: bool,
    deleted: bool,
    mode: Option<Mode>,
    /// Selection of the header's pseudo hunk for an added or deleted empty file.
    head_use: Use,
}

enum PromptKind {
    Deletion,
    Addition,
    Hunk,
}

struct ModeInfo {
    /// Prompt before "mode change", "deletion", "addition" or "this hunk".
    prefixes: [&'static str; 4],
    edit_hint: &'static str,
    help: &'static str,
}


const CHECKOUT_WORKTREE: ModeInfo = ModeInfo {
    prefixes: [
        "Discard mode change from worktree",
        "Discard deletion from worktree",
        "Discard addition from worktree",
        "Discard this hunk from worktree",
    ],
    edit_hint: "If the patch applies cleanly, the edited hunk will immediately be marked for discarding.",
    help: "y - discard this hunk from worktree\nn - do not discard this hunk from worktree\nq - quit\na - discard this hunk and all later hunks in the file\nd - do not discard this hunk or any of the later hunks in the file\ns - split the current hunk into smaller hunks\ne - manually edit the current hunk\n",
};

const CHECKOUT_HEAD: ModeInfo = ModeInfo {
    prefixes: [
        "Discard mode change from index and worktree",
        "Discard deletion from index and worktree",
        "Discard addition from index and worktree",
        "Discard this hunk from index and worktree",
    ],
    edit_hint: "If the patch applies cleanly, the edited hunk will immediately be marked for discarding.",
    help: "y - discard this hunk from index and worktree\nn - do not discard this hunk from index and worktree\nq - quit\na - discard this hunk and all later hunks in the file\nd - do not discard this hunk or any of the later hunks in the file\ns - split the current hunk into smaller hunks\ne - manually edit the current hunk\n",
};

const CHECKOUT_NOTHEAD: ModeInfo = ModeInfo {
    prefixes: [
        "Apply mode change to index and worktree",
        "Apply deletion to index and worktree",
        "Apply addition to index and worktree",
        "Apply this hunk to index and worktree",
    ],
    edit_hint: "If the patch applies cleanly, the edited hunk will immediately be marked for applying.",
    help: "y - apply this hunk to index and worktree\nn - do not apply this hunk to index and worktree\nq - quit\na - apply this hunk and all later hunks in the file\nd - do not apply this hunk or any of the later hunks in the file\ns - split the current hunk into smaller hunks\ne - manually edit the current hunk\n",
};

const RESTORE_WORKTREE_HEAD: ModeInfo = ModeInfo {
    prefixes: [
        "Discard mode change from worktree",
        "Discard deletion from worktree",
        "Discard addition from worktree",
        "Discard this hunk from worktree",
    ],
    edit_hint: "If the patch applies cleanly, the edited hunk will immediately be marked for discarding.",
    help: "y - discard this hunk from worktree\nn - do not discard this hunk from worktree\nq - quit\na - discard this hunk and all later hunks in the file\nd - do not discard this hunk or any of the later hunks in the file\ns - split the current hunk into smaller hunks\ne - manually edit the current hunk\n",
};

const RESTORE_WORKTREE_NOTHEAD: ModeInfo = ModeInfo {
    prefixes: [
        "Apply mode change to worktree",
        "Apply deletion to worktree",
        "Apply addition to worktree",
        "Apply this hunk to worktree",
    ],
    edit_hint: "If the patch applies cleanly, the edited hunk will immediately be marked for applying.",
    help: "y - apply this hunk to worktree\nn - do not apply this hunk to worktree\nq - quit\na - apply this hunk and all later hunks in the file\nd - do not apply this hunk or any of the later hunks in the file\ns - split the current hunk into smaller hunks\ne - manually edit the current hunk\n",
};

const RESET_HEAD: ModeInfo = ModeInfo {
    prefixes: [
        "Unstage mode change",
        "Unstage deletion",
        "Unstage addition",
        "Unstage this hunk",
    ],
    edit_hint: "If the patch applies cleanly, the edited hunk will immediately be marked for unstaging.",
    help: "y - unstage this hunk\nn - do not unstage this hunk\nq - quit\na - unstage this hunk and all later hunks in the file\nd - do not unstage this hunk or any of the later hunks in the file\ns - split the current hunk into smaller hunks\ne - manually edit the current hunk\n",
};

const RESET_NOTHEAD: ModeInfo = ModeInfo {
    prefixes: [
        "Apply mode change to index",
        "Apply deletion to index",
        "Apply addition to index",
        "Apply this hunk to index",
    ],
    edit_hint: "If the patch applies cleanly, the edited hunk will immediately be marked for applying.",
    help: "y - apply this hunk to index\nn - do not apply this hunk to index\nq - quit\na - apply this hunk and all later hunks in the file\nd - do not apply this hunk or any of the later hunks in the file\ns - split the current hunk into smaller hunks\ne - manually edit the current hunk\n",
};

fn parse_range(bytes: &[u8]) -> Option<(usize, usize, &[u8])> {
    let mut number = 0usize;
    let mut at = 0usize;
    while at < bytes.len() && bytes[at].is_ascii_digit() {
        number = number.checked_mul(10)?.checked_add(usize::from(bytes[at] - b'0'))?;
        at += 1;
    }
    if at == 0 {
        return None;
    }
    let mut count = 1usize;
    let mut rest = &bytes[at..];
    if let Some(tail) = rest.strip_prefix(b",") {
        count = 0;
        let mut index = 0;
        while index < tail.len() && tail[index].is_ascii_digit() {
            count = count.checked_mul(10)?.checked_add(usize::from(tail[index] - b'0'))?;
            index += 1;
        }
        if index == 0 {
            return None;
        }
        rest = &tail[index..];
    }
    Some((number, count, rest))
}

fn parse_hunk_header(line: &[u8]) -> Option<(usize, usize, usize, usize, Vec<u8>)> {
    let rest = line.strip_prefix(b"@@ -")?;
    let (old_start, old_count, rest) = parse_range(rest)?;
    let rest = rest.strip_prefix(b" +")?;
    let (new_start, new_count, rest) = parse_range(rest)?;
    let extra = rest.strip_prefix(b" @@")?;
    Some((old_start, old_count, new_start, new_count, extra.to_vec()))
}

fn strip_ab(text: &[u8]) -> &[u8] {
    text.strip_prefix(b"a/").or_else(|| text.strip_prefix(b"b/")).unwrap_or(text)
}

fn quoted_path(text: &[u8]) -> Vec<u8> {
    let line = text.strip_suffix(b"\n").unwrap_or(text);
    if line.first() == Some(&b'"')
        && let Some((unquoted, _)) = crate::quote::unquote_c_style(line)
    {
        return unquoted;
    }
    line.to_vec()
}

fn diff_git_paths(line: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let rest = line.strip_prefix(b"diff --git ")?;
    let rest = rest.strip_suffix(b"\n").unwrap_or(rest);
    let mut tokens: Vec<Vec<u8>> = Vec::new();
    let mut at = 0usize;
    while at < rest.len() {
        while at < rest.len() && rest[at] == b' ' {
            at += 1;
        }
        if at >= rest.len() {
            break;
        }
        if rest[at] == b'"' {
            let Some((unquoted, consumed)) = crate::quote::unquote_c_style(&rest[at..]) else { break };
            tokens.push(unquoted);
            at += consumed;
        } else {
            let end = rest[at..]
                .iter()
                .position(|&byte| byte == b' ')
                .map_or(rest.len(), |offset| at + offset);
            tokens.push(rest[at..end].to_vec());
            at = end;
        }
    }
    if tokens.len() == 2 {
        let strip = |path: Vec<u8>| {
            path.strip_prefix(b"a/")
                .or_else(|| path.strip_prefix(b"b/"))
                .unwrap_or(&path)
                .to_vec()
        };
        return Some((strip(tokens[0].clone()), strip(tokens[1].clone())));
    }
    None
}

fn normalize_line(raw: &[u8]) -> Line {
    if raw == b"\n" || raw == b"\r\n" {
        return Line { marker: b' ', content: raw.to_vec(), raw: raw.to_vec() };
    }
    let (marker, content) = raw.split_first().map_or((b' ', raw), |(m, rest)| (*m, rest));
    Line { marker, content: content.to_vec(), raw: raw.to_vec() }
}

fn parse_patch(data: &[u8], hash: crate::oid::HashKind) -> Vec<FilePatch> {
    let lines: Vec<&[u8]> = data.split_inclusive(|&byte| byte == b'\n').collect();
    let mut files = Vec::new();
    let mut at = 0usize;
    while at < lines.len() {
        if !lines[at].starts_with(b"diff ") && !lines[at].starts_with(b"* Unmerged path ") {
            at += 1;
            continue;
        }
        let start = at;
        at += 1;
        while at < lines.len() && !lines[at].starts_with(b"diff ") && !lines[at].starts_with(b"* Unmerged path ") {
            at += 1;
        }
        let block = &lines[start..at];
        let mut path = Vec::new();
        let mut old_path = Vec::new();
        let mut added = false;
        let mut deleted = false;
        let mut mode: Option<Mode> = None;
        let mut header_end = block.len();
        let mut hunks: Vec<Hunk> = Vec::new();
        let mut index = 0usize;
        if let Some((_, right)) = diff_git_paths(block[0]) {
            path = right;
        }
        while index < block.len() {
            let line = block[index];
            if line.starts_with(b"@@ ") {
                header_end = header_end.min(index);
                let Some((old_start, old_count, new_start, new_count, extra)) = parse_hunk_header(line) else {
                    index += 1;
                    continue;
                };
                let mut hunk = Hunk {
                    old_start,
                    old_count,
                    new_start,
                    new_count,
                    extra,
                    lines: Vec::new(),
                    splittable: 0,
                    state: Use::Undecided,
                };
                index += 1;
                while index < block.len() {
                    let raw = block[index];
                    if raw.starts_with(b"@@ ") || raw.starts_with(b"diff ") {
                        break;
                    }
                    hunk.lines.push(normalize_line(raw));
                    index += 1;
                }
                let mut marker = b'@';
                for entry in &hunk.lines {
                    let ch = entry.marker;
                    if (marker == b'-' || marker == b'+') && ch == b' ' {
                        hunk.splittable += 1;
                    }
                    if ch != b'\\' {
                        marker = ch;
                    }
                }
                if marker == b'-' || marker == b'+' {
                    hunk.splittable += 1;
                }
                hunks.push(hunk);
                continue;
            }
            if let Some(rest) = line.strip_prefix(b"+++ ") {
                if !rest.starts_with(b"/dev/null") {
                    let rest = strip_ab(rest);
                    path = quoted_path(rest);
                }
            } else if let Some(rest) = line.strip_prefix(b"--- ") {
                if !rest.starts_with(b"/dev/null") {
                    let rest = strip_ab(rest);
                    old_path = quoted_path(rest);
                }
            } else if let Some(rest) = line.strip_prefix(b"new file mode ") {
                added = true;
                let text = rest.strip_suffix(b"\n").unwrap_or(rest);
                if let Ok(text) = std::str::from_utf8(text)
                    && let Ok(bits) = u16::from_str_radix(text, 8)
                {
                    mode = Some(Mode::from_bits(bits));
                }
            } else if let Some(rest) = line.strip_prefix(b"deleted file mode ") {
                deleted = true;
                let text = rest.strip_suffix(b"\n").unwrap_or(rest);
                if let Ok(text) = std::str::from_utf8(text)
                    && let Ok(bits) = u16::from_str_radix(text, 8)
                {
                    mode = Some(Mode::from_bits(bits));
                }
            } else if let Some(rest) = line.strip_prefix(b"old mode ") {
                let text = rest.strip_suffix(b"\n").unwrap_or(rest);
                if let Ok(text) = std::str::from_utf8(text)
                    && let Ok(bits) = u16::from_str_radix(text, 8)
                {
                    mode = Some(Mode::from_bits(bits));
                }
            }
            let _ = hash;
            index += 1;
        }
        if path.is_empty() {
            path = old_path;
        }
        let header: Vec<u8> = block[..header_end].concat();
        if !path.is_empty() {
            files.push(FilePatch {
                path,
                header,
                hunks,
                added,
                deleted,
                mode,
                head_use: Use::Undecided,
            });
        }
    }
    files
}

fn split_hunk(hunk: &Hunk) -> Option<Vec<Hunk>> {
    if hunk.splittable < 2 {
        return None;
    }
    let lines = &hunk.lines;
    let mut remaining_old_start = hunk.old_start;
    let mut remaining_old_count = hunk.old_count;
    let mut remaining_new_start = hunk.new_start;
    let mut remaining_new_count = hunk.new_count;
    let mut offsets: Vec<(usize, usize, usize, usize)> = vec![(hunk.old_start, 0, hunk.new_start, 0)];
    let mut starts: Vec<usize> = vec![0];
    let mut ends: Vec<usize> = Vec::new();
    let mut current = 0usize;
    let mut marker = 0u8;
    let mut first = true;
    let mut context = 0usize;
    let mut splittable_into = hunk.splittable;
    let mut next_start = 0usize;
    while splittable_into > 1 {
        if current >= lines.len() {
            return None;
        }
        let mut ch = lines[current].marker;
        if (marker == b'-' || marker == b'+') && ch == b' ' {
            first = false;
            next_start = current;
            context = 0;
        }
        if marker != b' ' || (ch != b'-' && ch != b'+') {
            if ch == b'\\' {
                ch = if marker != 0 { marker } else { b' ' };
            }
            let last = offsets.last_mut().unwrap();
            match ch {
                b' ' => context += 1,
                b'-' => last.1 += 1,
                b'+' => last.3 += 1,
                _ => return None,
            }
            marker = ch;
            current += 1;
            continue;
        }
        if first {
            let last = offsets.last_mut().unwrap();
            last.1 = context;
            last.3 = context;
            context = 0;
            first = false;
            if ch == b'\\' {
                ch = if marker != 0 { marker } else { b' ' };
            }
            let last = offsets.last_mut().unwrap();
            match ch {
                b' ' => context += 1,
                b'-' => last.1 += 1,
                b'+' => last.3 += 1,
                _ => return None,
            }
            marker = ch;
            current += 1;
            continue;
        }
        let cur_old_start = offsets.last().unwrap().0;
        let cur_old_count = offsets.last().unwrap().1;
        let cur_new_start = offsets.last().unwrap().2;
        let cur_new_count = offsets.last().unwrap().3;
        remaining_old_start += cur_old_count;
        remaining_old_count = remaining_old_count.checked_sub(cur_old_count)?;
        remaining_new_start += cur_new_count;
        remaining_new_count = remaining_new_count.checked_sub(cur_new_count)?;
        let next_old_start = cur_old_start + cur_old_count;
        let next_new_start = cur_new_start + cur_new_count;
        ends.push(current);
        let last = offsets.last_mut().unwrap();
        last.1 += context;
        last.3 += context;
        starts.push(next_start);
        offsets.push((next_old_start, context, next_new_start, context));
        context = 0;
        splittable_into -= 1;
        marker = ch;
    }
    let last = offsets.last_mut().unwrap();
    last.1 = remaining_old_count;
    last.3 = remaining_new_count;
    ends.push(lines.len());
    let _ = (remaining_old_start, remaining_new_start);
    let mut out = Vec::with_capacity(offsets.len());
    for index in 0..offsets.len() {
        let (old_start, old_count, new_start, new_count) = offsets[index];
        let start = starts[index].min(lines.len());
        let end = ends[index].min(lines.len());
        if start > end {
            return None;
        }
        out.push(Hunk {
            old_start,
            old_count,
            new_start,
            new_count,
            extra: hunk.extra.clone(),
            lines: lines[start..end].to_vec(),
            splittable: 1,
            state: Use::Undecided,
        });
    }
    Some(out)
}

fn next_undecided(hunks: &[Hunk], from: usize) -> usize {
    let len = hunks.len();
    for offset in 1..=len {
        let index = (from + offset) % len;
        if hunks[index].state == Use::Undecided {
            return index;
        }
    }
    len
}

fn lines_of(content: Option<&[u8]>) -> Vec<&[u8]> {
    content
        .map(|bytes| bytes.split_inclusive(|&byte| byte == b'\n').collect())
        .unwrap_or_default()
}

/// Applies the selected hunks to `content`. With `forward`, the hunks transform
/// old to new; otherwise they transform new back to old. `None` means the file is absent.
fn apply_selected(
    content: Option<&[u8]>,
    hunks: &[Hunk],
    forward: bool,
    added: bool,
    deleted: bool,
) -> Option<Option<Vec<u8>>> {
    let mut lines: Vec<Vec<u8>> = lines_of(content).into_iter().map(<[u8]>::to_vec).collect();
    let mut indices: Vec<usize> = hunks
        .iter()
        .enumerate()
        .filter(|(_, hunk)| hunk.state == Use::Use)
        .map(|(index, _)| index)
        .collect();
    let start_of = |hunk: &Hunk| if forward { hunk.old_start } else { hunk.new_start };
    let count_of = |hunk: &Hunk| if forward { hunk.old_count } else { hunk.new_count };
    indices.sort_by_key(|&index| std::cmp::Reverse(start_of(&hunks[index])));
    for index in indices {
        let hunk = &hunks[index];
        let old = hunk.old_lines();
        let new = hunk.new_lines();
        let (pattern, replacement) = if forward { (old, new) } else { (new, old) };
        let count = count_of(hunk);
        let start = if count == 0 { start_of(hunk) } else { start_of(hunk).saturating_sub(1) };
        if start > lines.len() || start + pattern.len() > lines.len() {
            return None;
        }
        for (offset, expected) in pattern.iter().enumerate() {
            if lines[start + offset].as_slice() != *expected {
                return None;
            }
        }
        let replacement: Vec<Vec<u8>> = replacement.into_iter().map(<[u8]>::to_vec).collect();
        lines.splice(start..start + pattern.len(), replacement);
    }
    let bytes: Vec<u8> = lines.concat();
    let absent = if forward {
        deleted && bytes.is_empty()
    } else {
        added && bytes.is_empty()
    };
    if absent { Some(None) } else { Some(Some(bytes)) }
}

fn read_answer(input: &mut dyn BufRead) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    let read = input.read_until(b'\n', &mut line).ok()?;
    if read == 0 {
        return None;
    }
    while matches!(line.last(), Some(b'\n' | b'\r')) {
        line.pop();
    }
    Some(line)
}

fn write_blob(session: &Session<'_, '_>, oid: &Oid) -> Result<Option<Vec<u8>>> {
    if oid.is_null() {
        return Ok(None);
    }
    match session.odb.read(oid)? {
        Some(object) if object.kind == ObjectKind::Blob => Ok(Some(object.data)),
        _ => Ok(None),
    }
}


fn read_worktree(session: &Session<'_, '_>, path: &[u8]) -> Option<Vec<u8>> {
    let root = session.repository.work_tree.as_deref()?;
    let full = root.join(OsStr::from_bytes(path));
    match fs::symlink_metadata(&full) {
        Ok(meta) if meta.file_type().is_symlink() => fs::read_link(&full)
            .ok()
            .map(|target| target.as_os_str().as_bytes().to_vec()),
        Ok(_) => fs::read(&full).ok(),
        Err(_) => None,
    }
}

fn remove_worktree(session: &Session<'_, '_>, path: &[u8]) {
    let Some(root) = session.repository.work_tree.as_deref() else { return };
    let full = root.join(OsStr::from_bytes(path));
    let _ = fs::remove_file(&full);
}

impl Session<'_, '_> {
    fn run_editor(&mut self, path: &Path) -> Result<Vec<u8>> {
        let Some(command) = editor::command(self.environment, &self.repository.config)? else {
            self.error_line(b"Terminal is dumb, but EDITOR unset");
            return Err(Error::Status(1));
        };
        if command != b":" {
            let real = fs::canonicalize(path).map_err(|error| Error::io("failed to resolve", path, &error))?;
            let arguments = vec![OsString::from_vec(command.clone()), real.into_os_string()];
            let process = ChildProcess {
                shell: true,
                class: Some("editor"),
                ..ChildProcess::new(self.environment, arguments)
            };
            let notices = crate::odb::Notices::default();
            let status = process.run(&notices);
            let _ = notices.write_to(&mut std::io::stderr().lock());
            if status != 0 {
                let mut line = b"error: there was a problem with the editor '".to_vec();
                line.extend_from_slice(&command);
                line.extend_from_slice(b"'\n");
                self.write_err(&line);
                return Err(Error::Status(1));
            }
        }
        fs::read(path).map_err(|error| Error::io("could not read file", path, &error))
    }
}

fn parse_edited_hunk(data: &[u8]) -> Option<Hunk> {
    let mut hunk: Option<Hunk> = None;
    for raw in data.split_inclusive(|&byte| byte == b'\n') {
        if raw.starts_with(b"#") {
            continue;
        }
        if raw.starts_with(b"@@ ") {
            let (old_start, _, new_start, _, extra) = parse_hunk_header(raw)?;
            hunk = Some(Hunk {
                old_start,
                old_count: 0,
                new_start,
                new_count: 0,
                extra,
                lines: Vec::new(),
                splittable: 0,
                state: Use::Undecided,
            });
            continue;
        }
        let Some(current) = hunk.as_mut() else { continue };
        current.lines.push(normalize_line(raw));
    }
    let mut hunk = hunk?;
    let mut marker = b' ';
    for line in &hunk.lines {
        match line.marker {
            b'-' => {
                hunk.old_count += 1;
                if marker == b' ' {
                    hunk.splittable += 1;
                }
                marker = b'-';
            }
            b'+' => {
                hunk.new_count += 1;
                if marker == b' ' {
                    hunk.splittable += 1;
                }
                marker = b'+';
            }
            b' ' => {
                hunk.old_count += 1;
                hunk.new_count += 1;
                marker = b' ';
            }
            _ => {}
        }
    }
    Some(hunk)
}

fn edit_hunk(
    session: &mut Session<'_, '_>,
    hunk: &Hunk,
    info: &ModeInfo,
) -> Result<Option<Hunk>> {
    let path = session.repository.git_dir.join("addp-hunk-edit.diff");
    let comments = b"# Manual hunk edit mode -- see bottom for a quick guide.\n";
    let mut body = Vec::new();
    body.extend_from_slice(comments);
    body.extend_from_slice(&hunk.render());
    body.extend_from_slice(b"# To remove '+' lines, make them ' ' lines (context).\n# To remove '-' lines, delete them.\n# Lines starting with # will be removed.\n");
    let mut hint = b"# ".to_vec();
    hint.extend_from_slice(info.edit_hint.as_bytes());
    hint.push(b'\n');
    body.extend_from_slice(&hint);
    fs::write(&path, &body).map_err(|error| Error::io("could not write to", &path, &error))?;
    let edited = session.run_editor(&path)?;
    let _ = fs::remove_file(&path);
    Ok(parse_edited_hunk(&edited))
}

fn file_mode(index_entry: Option<&Entry>, file: &FilePatch) -> Mode {
    if let Some(entry) = index_entry {
        return entry.mode;
    }
    file.mode.unwrap_or(Mode::FILE)
}

pub fn checkout_patch(session: &mut Session<'_, '_>, options: &mut Options, info: &BranchInfo) -> Result<u8> {
    let policy = crate::index::WritePolicy::load(
        session.repository,
        session.environment,
        OsStr::from_bytes(&session.prefix),
        session.odb.notices(),
    )?;
    let lock = Lock::acquire(session.index_path, policy.lock_options())?;
    let mut index = crate::index::Index::read_with_sparsity(
        session.repository,
        session.environment,
        session.odb,
        session.index_path,
        FullIndex::NotRequired,
    )
    .map_err(|_| Error::failed("index file corrupt"))?;
    policy.prepare(&mut index)?;
    let settings = Settings::from_config(&session.repository.config)?;
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    index.refresh(
        &worktree,
        RefreshOptions { ignore_missing: true, ..RefreshOptions::default() },
    )?;
    let config = &session.repository.config;
    let mut diff_options = diff::Options::new();
    diff_options.read_basic_config(config)?;
    diff_options.output_format = diff::DIFF_FORMAT_PATCH;
    diff_options.recursive = true;
    diff_options.rotate_to_strict = true;
    diff::options::handle_ignore_submodules_arg(&mut diff_options, b"dirty")?;
    diff_options.pathspec = options.pathspec.clone();
    if options.patch_context >= 0 {
        diff_options.context = options.patch_context as usize;
    } else if let Some(value) = config.integer("diff.context")? {
        diff_options.context = value.max(0) as usize;
    }
    if options.patch_interhunk_context >= 0 {
        diff_options.interhunkcontext = options.patch_interhunk_context as usize;
    } else if let Some(value) = config.integer("diff.interhunkcontext")? {
        diff_options.interhunkcontext = value.max(0) as usize;
    }
    let use_index = options.checkout_index != 0;
    let use_worktree = options.checkout_worktree != 0;
    let source_tree = options.source_tree;
    let is_head = source_tree.is_some() && info.name.as_deref() == Some(b"HEAD");
    let reversed = source_tree.is_some() && !is_head;
    diff_options.reverse = reversed;
    diff_options.finalize(session.odb.hash(), config)?;
    let attributes = Attributes::load(
        session.environment,
        config,
        session.repository.work_tree.as_deref(),
        Some(&session.repository.common_dir),
    )?;
    let quote_path = config.flag("core.quotepath")?.unwrap_or(true);
    let sources = Sources {
        repository: Some(session.repository),
        odb: Some(session.odb),
        index: Some(&index),
    };
    let diff_env = DiffEnv {
        odb: session.odb,
        config,
        attributes: Some(&attributes),
        sources,
        quote_path,
        ellipsis: false,
    };
    let mut patch_text = Vec::new();
    if let Some(tree_oid) = source_tree {
        let flags = DiffIndexOptions {
            cached: !use_worktree,
            ..DiffIndexOptions::default()
        };
        diff_lib::run_diff_index(
            session.repository,
            session.environment,
            session.odb,
            &index,
            &tree_oid,
            b"",
            &flags,
            &mut diff_options,
            &diff_env,
            &mut patch_text,
        )?;
    } else {
        let flags = DiffFilesOptions {
            unmerged_stage: 2,
            ita_invisible_in_index: false,
            combine_merges: false,
            dense_combined: false,
            combined_all_paths: false,
        };
        diff_lib::run_diff_files(
            session.repository,
            session.environment,
            session.odb,
            &index,
            &flags,
            &mut diff_options,
            &diff_env,
            &mut patch_text,
        )?;
    }
    let mut files = parse_patch(&patch_text, session.odb.hash());
    if files.is_empty() {
        let _ = session.err.write_all(b"No changes.\n");
        drop(lock);
        return Ok(0);
    }
    let forward = reversed;
    let mode = if source_tree.is_none() {
        &CHECKOUT_WORKTREE
    } else if use_index && use_worktree {
        if is_head { &CHECKOUT_HEAD } else { &CHECKOUT_NOTHEAD }
    } else if use_index {
        if is_head { &RESET_HEAD } else { &RESET_NOTHEAD }
    } else if is_head {
        &RESTORE_WORKTREE_HEAD
    } else {
        &RESTORE_WORKTREE_NOTHEAD
    };
    let mut index_changed = false;
    let repository = session.repository;
    let config = &repository.config;
    let writer = loose::Writer::open(session.odb, config, session.environment)?;
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut quit_all = false;
    for file in &mut files {
        if quit_all {
            break;
        }
        if file.hunks.is_empty() && !file.added && !file.deleted {
            continue;
        }
        let kind_for = |file: &FilePatch, hunk_index: usize| -> PromptKind {
            if file.deleted {
                PromptKind::Deletion
            } else if file.added {
                PromptKind::Addition
            } else {
                let _ = hunk_index;
                PromptKind::Hunk
            }
        };
        session.write_out(&file.header);
        if file.hunks.is_empty() {
            let kind = kind_for(file, 0);
            let mut abort = false;
            loop {
                let prefix = match kind {
                    PromptKind::Deletion => mode.prefixes[1],
                    PromptKind::Addition => mode.prefixes[2],
                    PromptKind::Hunk => mode.prefixes[3],
                };
                let prompt = format!("(1/1) {} [y,n,q,a,d,?]? ", prefix).into_bytes();
                session.write_out(&prompt);
                let _ = session.out.flush();
                let Some(answer) = read_answer(&mut input) else {
                    abort = true;
                    break;
                };
                let Some(&first) = answer.first() else { continue };
                let ch = first.to_ascii_lowercase();
                match ch {
                    b'y' | b'a' => {
                        file.head_use = Use::Use;
                        break;
                    }
                    b'n' | b'd' => {
                        file.head_use = Use::Skip;
                        break;
                    }
                    b'q' => {
                        abort = true;
                        break;
                    }
                    b'?' => {
                        session.write_out(mode.help.as_bytes());
                    }
                    _ => {}
                }
            }
            let _ = abort;
            session.write_out(b"\n");
            if file.head_use != Use::Use {
                continue;
            }
            if use_worktree {
                match (file.added, file.deleted) {
                    (true, _) => {
                        let dest_mode = file.mode.unwrap_or(Mode::FILE);
                        super::paths::write_worktree(session, &file.path, b"", dest_mode)?;
                    }
                    (_, true) => remove_worktree(session, &file.path),
                    _ => {}
                }
            }
            if use_index && source_tree.is_some() {
                let icase = session.repository.config.flag("core.ignorecase")?.unwrap_or(false);
                index.expand_to_path(session.repository, session.environment, session.odb, &file.path, icase)?;
                if file.added && !file.deleted {
                    let empty = crate::object::hash_object(session.odb.hash(), ObjectKind::Blob, b"")?;
                    let dest_mode = file.mode.unwrap_or(Mode::FILE);
                    let entry = Entry::new(file.path.clone(), Stage::Merged, dest_mode, empty);
                    index.add(entry.clone(), AddOptions { add: true, replace: true }, &settings)?;
                    index_changed = true;
                    if use_worktree
                        && let Ok(meta) = worktree.lstat(&file.path)
                    {
                        index.record_written(&entry, &meta, &settings);
                    }
                } else if file.deleted {
                    index.remove(&file.path)?;
                    index_changed = true;
                }
            }
            continue;
        }
        let mut hunk_index = 0usize;
        let mut rendered = None;
        while hunk_index < file.hunks.len() {
            let undecided_remaining = file.hunks.iter().any(|hunk| hunk.state == Use::Undecided);
            if !undecided_remaining {
                break;
            }
            if rendered != Some(hunk_index) {
                let text = file.hunks[hunk_index].render();
                session.write_out(&text);
                rendered = Some(hunk_index);
            }
            let splittable = file.hunks[hunk_index].splittable > 1;
            let editable = !file.deleted;
            let mut extras = String::new();
            if splittable {
                extras.push_str(",s");
            }
            if editable {
                extras.push_str(",e");
            }
            extras.push_str(",p,P");
            let kind = kind_for(file, hunk_index);
            let decision = match file.hunks[hunk_index].state {
                Use::Use => " (was: y)",
                Use::Skip => " (was: n)",
                Use::Undecided => "",
            };
            let prefix = match kind {
                PromptKind::Deletion => mode.prefixes[1],
                PromptKind::Addition => mode.prefixes[2],
                PromptKind::Hunk => mode.prefixes[3],
            };
            let actual_prompt = format!(
                "({}/{}) {}{} [y,n,q,a,d{},?]? ",
                hunk_index + 1,
                file.hunks.len(),
                prefix,
                decision,
                extras
            )
            .into_bytes();
            session.write_out(&actual_prompt);
            let _ = session.out.flush();
            let Some(answer) = read_answer(&mut input) else {
                break;
            };
            let Some(&first) = answer.first() else { continue };
            let ch = first.to_ascii_lowercase();
            match ch {
                b'y' => {
                    file.hunks[hunk_index].state = Use::Use;
                    hunk_index = next_undecided(&file.hunks, hunk_index);
                }
                b'n' => {
                    file.hunks[hunk_index].state = Use::Skip;
                    hunk_index = next_undecided(&file.hunks, hunk_index);
                }
                b'a' => {
                    for hunk in &mut file.hunks[hunk_index..] {
                        if hunk.state == Use::Undecided {
                            hunk.state = Use::Use;
                        }
                    }
                    break;
                }
                b'd' => {
                    for hunk in &mut file.hunks[hunk_index..] {
                        if hunk.state == Use::Undecided {
                            hunk.state = Use::Skip;
                        }
                    }
                    break;
                }
                b'q' => {
                    quit_all = true;
                    break;
                }
                b's' => {
                    if !splittable {
                        session.write_out(b"Sorry, cannot split this hunk\n");
                        continue;
                    }
                    let Some(parts) = split_hunk(&file.hunks[hunk_index]) else { continue };
                    let count = parts.len();
                    file.hunks.splice(hunk_index..hunk_index + 1, parts);
                    session.write_out(format!("Split into {count} hunks.\n").as_bytes());
                    rendered = None;
                }
                b'e' => {
                    if !editable {
                        session.write_out(b"Sorry, cannot edit this hunk\n");
                        continue;
                    }
                    let original = file.hunks[hunk_index].clone();
                    match edit_hunk(session, &original, mode)? {
                        None => {
                            session.write_out(b"Your edited hunk does not apply. Edit again (saying \"no\" discards!) [y/n]? ");
                            continue;
                        }
                        Some(edited) => {
                            file.hunks[hunk_index] = edited;
                            file.hunks[hunk_index].state = Use::Use;
                            hunk_index = next_undecided(&file.hunks, hunk_index);
                            rendered = None;
                        }
                    }
                }
                b'p' | b'P' => {
                    rendered = None;
                }
                b'?' => {
                    session.write_out(mode.help.as_bytes());
                }
                _ => {}
            }
        }
        let _ = rendered;
        session.write_out(b"\n");
        if file.hunks.iter().all(|hunk| hunk.state != Use::Use) {
            continue;
        }
        let old_worktree = read_worktree(session, &file.path);
        let icase = session.repository.config.flag("core.ignorecase")?.unwrap_or(false);
        index.expand_to_path(session.repository, session.environment, session.odb, &file.path, icase)?;
        let old_index_entry = index.find(&file.path, Stage::Merged)?.cloned();
        let old_index_content = match &old_index_entry {
            Some(entry) => write_blob(session, &entry.oid)?,
            None => None,
        };
        if source_tree.is_some() && use_index {
            let transformed = apply_selected(
                old_index_content.as_deref(),
                &file.hunks,
                forward,
                file.added,
                file.deleted,
            );
            let Some(transformed) = transformed else {
                session.write_out(b"The selected hunks do not apply to the index!\nApply them to the worktree anyway? ");
                let _ = session.out.flush();
                let answer = read_answer(&mut input).map(|line| line.first().copied().unwrap_or(b'n'));
                if !matches!(answer, Some(b'y' | b'Y')) {
                    session.write_out(b"Nothing was applied.\n");
                    continue;
                }
                // fall through without index
                if use_worktree {
                    apply_worktree_only(session, file, old_worktree.as_deref(), forward, &old_index_entry)?;
                }
                continue;
            };
            match transformed {
                Some(new_content) => {
                    let dest_mode = file_mode(old_index_entry.as_ref(), file);
                    let oid = writer.write(ObjectKind::Blob, &new_content, || {
                        Error::fatal(format!(
                            "Unable to add merge result for '{}'",
                            String::from_utf8_lossy(&file.path)
                        ))
                    })?;
                    let entry = Entry::new(file.path.clone(), Stage::Merged, dest_mode, oid);
                    index.add(entry.clone(), AddOptions { add: true, replace: true }, &settings)?;
                    index_changed = true;
                    if use_worktree
                        && let Ok(meta) = worktree.lstat(&file.path)
                    {
                        index.record_written(&entry, &meta, &settings);
                    }
                }
                None => {
                    index.remove(&file.path)?;
                    index_changed = true;
                }
            }
        }
        if use_worktree {
            apply_worktree_only(session, file, old_worktree.as_deref(), forward, &old_index_entry)?;
        }
    }
    if index_changed {
        let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
        index.write(lock, &policy, &worktree, session.odb.notices(), || {
            Error::fatal("unable to write new index file")
        })?;
    } else {
        drop(lock);
    }
    Ok(0)
}

fn apply_worktree_only(
    session: &mut Session<'_, '_>,
    file: &FilePatch,
    old_worktree: Option<&[u8]>,
    forward: bool,
    old_index_entry: &Option<Entry>,
) -> Result<()> {
    let selected_hunks: Vec<Hunk> = file.hunks.clone();
    let Some(result) = apply_selected(old_worktree, &selected_hunks, forward, file.added, file.deleted)
    else {
        let _ = session.err.write_all(b"error: patch failed\n");
        return Ok(());
    };
    match result {
        None => remove_worktree(session, &file.path),
        Some(content) => {
            let dest_mode = file_mode(old_index_entry.as_ref(), file);
            if file.deleted && !forward && content.is_empty() {
                // recreate empty file
            }
            super::paths::write_worktree(session, &file.path, &content, dest_mode)?;
        }
    }
    Ok(())
}
