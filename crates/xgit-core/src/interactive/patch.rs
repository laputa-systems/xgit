//! The hunk selector of `git add -p` and the patch editor of `git add -e`.
//!
//! Ported from upstream Git `add-patch.c`, with the diff itself produced by `xgit_core::diff`
//! and applied to the index by the local patch applier.

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, Write};
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;

use crate::diff::{self, Ignores};
use crate::editor;
use crate::environment::Environment;
use crate::error::message;
use crate::index::{RefreshOptions, Worktree};
use crate::odb::{Notices, Odb};
use crate::oid::Oid;
use crate::pathspec::Pathspec;
use crate::regex::{self, Flags as RegexFlags, Syntax};
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::stripspace;
use crate::{Error, Result};

use super::apply::apply_cached;
use super::config::{
    Config, WSEH_CONTEXT, WSEH_NEW, WSEH_OLD, WS_BLANK_AT_EOL, WS_CR_AT_EOL,
    WS_INDENT_WITH_NON_TAB, WS_INCOMPLETE_LINE, WS_SPACE_BEFORE_TAB, WS_TAB_IN_INDENT,
};
use super::session::{read_line, write_bytes, Session};

const SUMMARY_HEADER_WIDTH: usize = 20;
const SUMMARY_LINE_WIDTH: usize = 80;
const DISPLAY_HUNKS_LINES: usize = 20;

const ALLOW_GOTO_PREVIOUS_HUNK: u32 = 1 << 0;
const ALLOW_GOTO_PREVIOUS_UNDECIDED_HUNK: u32 = 1 << 1;
const ALLOW_GOTO_NEXT_HUNK: u32 = 1 << 2;
const ALLOW_GOTO_NEXT_UNDECIDED_HUNK: u32 = 1 << 3;
const ALLOW_SEARCH_AND_GOTO: u32 = 1 << 4;
const ALLOW_SPLIT: u32 = 1 << 5;
const ALLOW_EDIT: u32 = 1 << 6;
const ALLOW_GOTO_PREVIOUS_FILE: u32 = 1 << 7;
const ALLOW_GOTO_NEXT_FILE: u32 = 1 << 8;

const DISALLOW_EDIT: u32 = 1;

const HELP_PATCH_REMAINDER: &[&str] = &[
    "j - go to the next undecided hunk, roll over at the bottom",
    "J - go to the next hunk, roll over at the bottom",
    "k - go to the previous undecided hunk, roll over at the top",
    "K - go to the previous hunk, roll over at the top",
    "g - select a hunk to go to",
    "/ - search for a hunk matching the given regex",
    "s - split the current hunk into smaller hunks",
    "e - manually edit the current hunk",
    "p - print the current hunk",
    "P - print the current hunk using the pager",
    "> - go to the next file, roll over at the bottom",
    "< - go to the previous file, roll over at the top",
    "? - print help",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromptMode {
    ModeChange,
    Deletion,
    Addition,
    Hunk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Use {
    Undecided,
    Skip,
    Use,
}

#[derive(Clone, Debug, Default)]
struct HunkHeader {
    old_offset: usize,
    old_count: usize,
    new_offset: usize,
    new_count: usize,
    extra_start: usize,
    extra_end: usize,
    colored_extra_start: usize,
    colored_extra_end: usize,
    suppress_colored: bool,
}

#[derive(Clone, Debug, Default)]
struct Hunk {
    start: usize,
    end: usize,
    colored_start: usize,
    colored_end: usize,
    splittable_into: usize,
    delta: i64,
    use_: Use,
    header: HunkHeader,
}

impl Default for Use {
    fn default() -> Self {
        Use::Undecided
    }
}

#[derive(Clone, Debug, Default)]
struct FileDiff {
    head: Hunk,
    hunk: Vec<Hunk>,
    deleted: bool,
    added: bool,
    mode_change: bool,
    binary: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeKind {
    Add,
    ResetHead,
    ResetNotHead,
}

impl ModeKind {
    fn is_reverse(self) -> bool {
        matches!(self, ModeKind::ResetHead)
    }

    fn apply_reverse(self) -> bool {
        matches!(self, ModeKind::ResetHead)
    }

    fn index_only(self) -> bool {
        !matches!(self, ModeKind::Add)
    }

    fn prompts(self) -> [&'static str; 4] {
        match self {
            ModeKind::Add => [
                "Stage mode change%s [y,n,q,a,d%s,?]? ",
                "Stage deletion%s [y,n,q,a,d%s,?]? ",
                "Stage addition%s [y,n,q,a,d%s,?]? ",
                "Stage this hunk%s [y,n,q,a,d%s,?]? ",
            ],
            ModeKind::ResetHead => [
                "Unstage mode change%s [y,n,q,a,d%s,?]? ",
                "Unstage deletion%s [y,n,q,a,d%s,?]? ",
                "Unstage addition%s [y,n,q,a,d%s,?]? ",
                "Unstage this hunk%s [y,n,q,a,d%s,?]? ",
            ],
            ModeKind::ResetNotHead => [
                "Apply mode change to index%s [y,n,q,a,d%s,?]? ",
                "Apply deletion to index%s [y,n,q,a,d%s,?]? ",
                "Apply addition to index%s [y,n,q,a,d%s,?]? ",
                "Apply this hunk to index%s [y,n,q,a,d%s,?]? ",
            ],
        }
    }

    fn edit_hunk_hint(self) -> &'static str {
        match self {
            ModeKind::Add => {
                "If the patch applies cleanly, the edited hunk will immediately be marked for staging."
            }
            ModeKind::ResetHead => {
                "If the patch applies cleanly, the edited hunk will immediately be marked for unstaging."
            }
            ModeKind::ResetNotHead => {
                "If the patch applies cleanly, the edited hunk will immediately be marked for applying."
            }
        }
    }

    fn help_patch_text(self) -> &'static str {
        match self {
            ModeKind::Add => concat!(
                "y - stage this hunk\n",
                "n - do not stage this hunk\n",
                "q - quit; do not stage this hunk or any of the remaining ones\n",
                "a - stage this hunk and all later hunks in the file\n",
                "d - do not stage this hunk or any of the later hunks in the file\n",
            ),
            ModeKind::ResetHead => concat!(
                "y - unstage this hunk\n",
                "n - do not unstage this hunk\n",
                "q - quit; do not unstage this hunk or any of the remaining ones\n",
                "a - unstage this hunk and all later hunks in the file\n",
                "d - do not unstage this hunk or any of the later hunks in the file\n",
            ),
            ModeKind::ResetNotHead => concat!(
                "y - apply this hunk to index\n",
                "n - do not apply this hunk to index\n",
                "q - quit; do not apply this hunk or any of the remaining ones\n",
                "a - apply this hunk and all later hunks in the file\n",
                "d - do not apply this hunk or any of the later hunks in the file\n",
            ),
        }
    }
}

/// What the command line asks the hunk selector to do.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub context: i32,
    pub interhunkcontext: i32,
    pub auto_advance: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { context: -1, interhunkcontext: -1, auto_advance: true }
    }
}

struct State<'a> {
    session: &'a Session<'a>,
    cfg: Config,
    mode: ModeKind,
    reset_tree: Option<Oid>,
    reset_label: Option<Vec<u8>>,
    plain: Vec<u8>,
    colored: Vec<u8>,
    file_diff: Vec<FileDiff>,
    answer: Vec<u8>,
    buf: Vec<u8>,
    input: &'a mut dyn BufRead,
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
}

fn print_err(out: &mut dyn Write, cfg: &Config, text: &[u8]) -> Result<()> {
    write_bytes(out, &cfg.error_color)?;
    write_bytes(out, text)?;
    write_bytes(out, &cfg.reset_interactive)?;
    write_bytes(out, b"\n")
}

fn report_error(err: &mut dyn Write, text: &[u8]) -> Result<()> {
    write_bytes(err, b"error: ")?;
    write_bytes(err, text)?;
    write_bytes(err, b"\n")
}

fn color_fprintf(out: &mut dyn Write, color: &[u8], text: &[u8]) -> Result<()> {
    if !color.is_empty() {
        write_bytes(out, color)?;
        write_bytes(out, text)?;
        write_bytes(out, b"\x1b[m")
    } else {
        write_bytes(out, text)
    }
}

fn color_fprintf_ln(out: &mut dyn Write, color: &[u8], text: &[u8]) -> Result<()> {
    color_fprintf(out, color, text)?;
    write_bytes(out, b"\n")
}

fn find_next_line(data: &[u8], offset: usize) -> usize {
    if offset >= data.len() {
        return data.len();
    }
    data[offset..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(data.len(), |at| offset + at + 1)
}

fn normalize_marker(data: &[u8]) -> u8 {
    match data.first() {
        Some(b'\n') => b' ',
        Some(b'\r') if data.get(1) == Some(&b'\n') => b' ',
        Some(&byte) => byte,
        None => 0,
    }
}

fn parse_range(text: &[u8]) -> Option<(usize, usize, usize)> {
    let digits = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let offset: usize = std::str::from_utf8(&text[..digits]).ok()?.parse().ok()?;
    let mut used = digits;
    let count = if text.get(used) == Some(&b',') {
        used += 1;
        let count_digits = text[used..].iter().take_while(|byte| byte.is_ascii_digit()).count();
        if count_digits == 0 {
            return None;
        }
        let count: usize =
            std::str::from_utf8(&text[used..used + count_digits]).ok()?.parse().ok()?;
        used += count_digits;
        count
    } else {
        1
    };
    Some((offset, count, used))
}

fn is_octal(text: &[u8]) -> bool {
    !text.is_empty() && text.iter().all(|byte| (b'0'..=b'7').contains(byte))
}

fn parse_hunk_header(plain: &[u8], colored: &[u8], hunk: &mut Hunk) -> bool {
    let line_start = hunk.start;
    let line_end = find_next_line(plain, line_start);
    let line = &plain[line_start..line_end];
    let Some(rest) = line.strip_prefix(b"@@ -") else { return false };
    let Some((old_offset, old_count, used)) = parse_range(rest) else { return false };
    let mut at = line.len() - rest.len() + used;
    let Some(rest) = line[at..].strip_prefix(b" +") else { return false };
    at += 2;
    let Some((new_offset, new_count, used)) = parse_range(rest) else { return false };
    at += used;
    let Some(_rest) = line[at..].strip_prefix(b" @@") else { return false };
    at += 3;
    let extra_start = line_start + at;
    hunk.start = line_end;
    hunk.header.old_offset = old_offset;
    hunk.header.old_count = old_count;
    hunk.header.new_offset = new_offset;
    hunk.header.new_count = new_count;
    hunk.header.extra_start = extra_start;
    hunk.header.extra_end = line_end;

    if colored.is_empty() {
        hunk.header.colored_extra_start = 0;
        hunk.header.colored_extra_end = 0;
        return true;
    }

    let colored_start = hunk.colored_start;
    let colored_end = find_next_line(colored, colored_start);
    let colored_line = &colored[colored_start..colored_end];
    let first = colored_line.windows(4).position(|window| window == b"@@ -");
    let found = first.and_then(|at| {
        colored_line[at + 4..]
            .windows(3)
            .position(|window| window == b" @@")
            .map(|rel| at + 4 + rel + 3)
    });
    if let Some(end) = found {
        hunk.header.colored_extra_start = colored_start + end;
    } else {
        hunk.header.colored_extra_start = colored_start;
        hunk.header.suppress_colored = true;
    }
    hunk.colored_start = colored_end;
    hunk.header.colored_extra_end = colored_end;
    true
}

fn complete_file(marker: u8, hunk: &mut Hunk) {
    if marker == b'-' || marker == b'+' {
        hunk.splittable_into += 1;
    }
}

fn line_slice_with_newline<'a>(data: &'a [u8], start: usize) -> &'a [u8] {
    let end = find_next_line(data, start);
    &data[start..end]
}

fn emit_line(out: &mut Vec<u8>, set_sign: &[u8], reset: &[u8], first: u8, line: &[u8]) {
    if line.is_empty() && first == 0 {
        return;
    }
    let mut body = line;
    let mut trailing_newline = false;
    let mut trailing_cr = false;
    if body.last() == Some(&b'\n') {
        trailing_newline = true;
        body = &body[..body.len() - 1];
    }
    if body.last() == Some(&b'\r') {
        trailing_cr = true;
        body = &body[..body.len() - 1];
    }
    let mut needs_reset = false;
    if !set_sign.is_empty() {
        out.extend_from_slice(set_sign);
        needs_reset = true;
    }
    if first != 0 {
        out.push(first);
    }
    if !body.is_empty() {
        out.extend_from_slice(body);
        needs_reset = true;
    }
    if needs_reset {
        out.extend_from_slice(reset);
    }
    if trailing_cr {
        out.push(b'\r');
    }
    if trailing_newline {
        out.push(b'\n');
    }
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

fn ws_check_emit(
    line: &[u8],
    ws_rule: u32,
    out: &mut Vec<u8>,
    set: &[u8],
    reset: &[u8],
    ws: &[u8],
) {
    let mut len = line.len();
    let trailing_newline = len > 0 && line[len - 1] == b'\n';
    if trailing_newline {
        len -= 1;
    }
    let mut trailing_carriage_return = false;
    if ws_rule & WS_CR_AT_EOL != 0 && len > 0 && line[len - 1] == b'\r' {
        trailing_carriage_return = true;
        len -= 1;
    }
    let mut trailing_whitespace: i64 = -1;
    if ws_rule & WS_BLANK_AT_EOL != 0 {
        let mut i = len as i64 - 1;
        while i >= 0 {
            if is_space(line[i as usize]) {
                trailing_whitespace = i;
            } else {
                break;
            }
            i -= 1;
        }
    }
    if trailing_whitespace == -1 {
        trailing_whitespace = len as i64;
    }
    let trailing_whitespace = trailing_whitespace as usize;

    let mut written = 0usize;
    let mut i = 0usize;
    while i < trailing_whitespace {
        if line[i] == b' ' {
            i += 1;
            continue;
        }
        if line[i] != b'\t' {
            break;
        }
        if ws_rule & WS_SPACE_BEFORE_TAB != 0 && written < i {
            out.extend_from_slice(ws);
            out.extend_from_slice(&line[written..i]);
            out.extend_from_slice(reset);
            out.push(line[i]);
        } else if ws_rule & WS_TAB_IN_INDENT != 0 {
            out.extend_from_slice(&line[written..i]);
            out.extend_from_slice(ws);
            out.push(line[i]);
            out.extend_from_slice(reset);
        } else {
            out.extend_from_slice(&line[written..i + 1]);
        }
        written = i + 1;
        i += 1;
    }

    let tab_width = (ws_rule & ((1 << 6) - 1)) as usize;
    if ws_rule & WS_INDENT_WITH_NON_TAB != 0 && i - written >= tab_width {
        out.extend_from_slice(ws);
        out.extend_from_slice(&line[written..i]);
        out.extend_from_slice(reset);
        written = i;
    }

    if trailing_whitespace > written {
        out.extend_from_slice(set);
        out.extend_from_slice(&line[written..trailing_whitespace]);
        out.extend_from_slice(reset);
    }
    if trailing_whitespace != len {
        out.extend_from_slice(ws);
        out.extend_from_slice(&line[trailing_whitespace..len]);
        out.extend_from_slice(reset);
    }
    if trailing_carriage_return {
        out.push(b'\r');
    }
    if trailing_newline {
        out.push(b'\n');
    }
}

/// A line of content: `sign` is the diff marker, `line` the text after it.
#[allow(clippy::too_many_arguments)]
fn emit_marked(
    out: &mut Vec<u8>,
    set: &[u8],
    reset: &[u8],
    sign: u8,
    line: &[u8],
    rule_bit: u32,
    highlight: u32,
    ws_rule: u32,
    ws_color: &[u8],
) {
    if highlight & rule_bit != 0 && !ws_color.is_empty() {
        if !set.is_empty() {
            out.extend_from_slice(set);
        }
        out.push(sign);
        out.extend_from_slice(reset);
        ws_check_emit(line, ws_rule, out, set, reset, ws_color);
    } else {
        let mut full = Vec::with_capacity(line.len() + 1);
        full.push(sign);
        full.extend_from_slice(line);
        emit_line(out, set, reset, 0, &full);
    }
}

fn meta_line(out: &mut Vec<u8>, meta: &[u8], reset: &[u8], line: &[u8]) {
    let body = line.strip_suffix(b"\n").unwrap_or(line);
    if !meta.is_empty() {
        out.extend_from_slice(meta);
        out.extend_from_slice(body);
        out.extend_from_slice(reset);
    } else {
        out.extend_from_slice(body);
    }
    out.push(b'\n');
}

fn meta_filepair(out: &mut Vec<u8>, meta: &[u8], reset: &[u8], line: &[u8]) {
    let body = line.strip_suffix(b"\n").unwrap_or(line);
    let (prefix, label) = if body.starts_with(b"--- ") {
        (&body[..4], &body[4..])
    } else {
        (&body[..4], &body[4..])
    };
    if !meta.is_empty() {
        out.extend_from_slice(meta);
    }
    out.extend_from_slice(prefix);
    out.extend_from_slice(label);
    if !meta.is_empty() {
        out.extend_from_slice(reset);
    }
    if label.contains(&b' ') {
        out.push(b'\t');
    }
    out.push(b'\n');
}

fn colored_hunk_header(out: &mut Vec<u8>, cfg: &Config, line: &[u8]) {
    let org_len = line.len();
    let mut len = org_len;
    if len > 0 && line[len - 1] == b'\n' {
        len -= 1;
    }
    if len > 0 && line[len - 1] == b'\r' {
        len -= 1;
    }
    let body = &line[..len];
    let find_atat = if body.len() >= 10 && body.starts_with(b"@@") {
        body[2..].windows(2).position(|window| window == b"@@")
    } else {
        None
    };
    let Some(rel) = find_atat else {
        emit_line(out, &cfg.context_color, &cfg.reset_diff, 0, line);
        return;
    };
    let ep = 2 + rel + 2;
    if !cfg.fraginfo_color.is_empty() {
        out.extend_from_slice(&cfg.fraginfo_color);
    }
    out.extend_from_slice(&body[..ep]);
    if !cfg.fraginfo_color.is_empty() {
        out.extend_from_slice(&cfg.reset_diff);
    }
    let mut blank_end = ep;
    while blank_end < len && (body[blank_end] == b' ' || body[blank_end] == b'\t') {
        blank_end += 1;
    }
    if blank_end != ep {
        if !cfg.context_color.is_empty() {
            out.extend_from_slice(&cfg.context_color);
        }
        out.extend_from_slice(&body[ep..blank_end]);
        if !cfg.context_color.is_empty() {
            out.extend_from_slice(&cfg.reset_diff);
        }
    }
    if blank_end < len {
        if !cfg.func_color.is_empty() {
            out.extend_from_slice(&cfg.func_color);
        }
        out.extend_from_slice(&body[blank_end..len]);
        if !cfg.func_color.is_empty() {
            out.extend_from_slice(&cfg.reset_diff);
        }
    }
    out.extend_from_slice(&line[len..org_len]);
}

fn colorize_diff(plain: &[u8], cfg: &Config) -> Vec<u8> {
    let mut out = Vec::with_capacity(plain.len() * 2);
    let reset: &[u8] = &cfg.reset_diff;
    let mut in_header = false;
    let mut at = 0usize;
    while at < plain.len() {
        let line = line_slice_with_newline(plain, at);
        at += line.len();
        if line.starts_with(b"diff --git ") {
            in_header = true;
            meta_line(&mut out, &cfg.meta_color, reset, line);
            continue;
        }
        if line.starts_with(b"* Unmerged path ")
            || line.starts_with(b"Binary files ")
            || line.starts_with(b"GIT binary patch")
        {
            out.extend_from_slice(line);
            continue;
        }
        if line.starts_with(b"@@ ") {
            in_header = false;
            colored_hunk_header(&mut out, cfg, line);
            continue;
        }
        if in_header {
            if line.starts_with(b"--- ") || line.starts_with(b"+++ ") {
                meta_filepair(&mut out, &cfg.meta_color, reset, line);
            } else {
                meta_line(&mut out, &cfg.meta_color, reset, line);
            }
            continue;
        }
        match line.first() {
            Some(b'+') => emit_marked(
                &mut out,
                &cfg.file_new_color,
                reset,
                b'+',
                &line[1..],
                WSEH_NEW,
                cfg.ws_error_highlight,
                cfg.whitespace_rule,
                &cfg.whitespace_color,
            ),
            Some(b'-') => emit_marked(
                &mut out,
                &cfg.file_old_color,
                reset,
                b'-',
                &line[1..],
                WSEH_OLD,
                cfg.ws_error_highlight,
                cfg.whitespace_rule,
                &cfg.whitespace_color,
            ),
            Some(b' ') => emit_marked(
                &mut out,
                &cfg.context_color,
                reset,
                b' ',
                &line[1..],
                WSEH_CONTEXT,
                cfg.ws_error_highlight,
                cfg.whitespace_rule,
                &cfg.whitespace_color,
            ),
            Some(b'\\') => {
                let color = if cfg.ws_error_highlight & WS_INCOMPLETE_LINE != 0
                    && !cfg.whitespace_color.is_empty()
                {
                    cfg.whitespace_color.as_slice()
                } else {
                    cfg.context_color.as_slice()
                };
                emit_line(&mut out, color, reset, 0, line);
            }
            _ => out.extend_from_slice(line),
        }
    }
    out
}

fn run_diff_filter(session: &Session<'_>, command: &[u8], input: &[u8]) -> Result<Vec<u8>> {
    let mut child = ChildProcess::new(session.environment, vec![OsString::from_vec(command.to_vec())]);
    child.shell = true;
    child.stdin = Stream::Pipe;
    child.stdout = Stream::Pipe;
    let notices = Notices::default();
    let mut running = child.start(&notices).map_err(|_| {
        Error::failed(message([&"failed to run '" as _, &command as _, &"'" as _]))
    })?;
    let exchange = running.exchange(input);
    let status = running.finish();
    let _ = notices.write_to(&mut std::io::stderr().lock());
    if status != 0 {
        return Err(Error::failed(message([&"failed to run '" as _, &command as _, &"'" as _])));
    }
    Ok(exchange.output)
}

fn parse_diff(state: &mut State<'_>, pathspec: &Pathspec) -> Result<()> {
    if let Some(algorithm) = state.cfg.diff_algorithm.clone() {
        match algorithm.as_slice() {
            b"myers" | b"minimal" => {}
            b"patience" | b"histogram" => {
                return Err(Error::unsupported("diff algorithm other than myers/minimal"));
            }
            _ => {
                return Err(Error::failed(
                    b"option diff-algorithm accepts \"myers\", \"minimal\", \"patience\" and \"histogram\"",
                ));
            }
        }
    }
    let mut options = state.session.diff_options();
    options.output_format = diff::DIFF_FORMAT_PATCH;
    options.detect_rename = 0;
    options.pathspec = pathspec.clone();
    if state.cfg.context != -1 {
        options.context = state.cfg.context as usize;
    }
    if state.cfg.interhunkcontext != -1 {
        options.interhunkcontext = state.cfg.interhunkcontext as usize;
    }
    options.ignore_submodule_set = true;
    options.ignore_submodules = Ignores::Dirty;
    options.finalize(state.session.odb.hash(), &state.session.repository.config)?;

    let plain = {
        let index = state.session.read_index()?;
        match state.mode {
            ModeKind::Add => {
                let flags = crate::diff_lib::DiffFilesOptions {
                    unmerged_stage: 2,
                    ita_invisible_in_index: true,
                    combine_merges: true,
                    dense_combined: true,
                    combined_all_paths: false,
                };
                state.session.diff_files_flags(&index, &mut options, &flags)?
            }
            ModeKind::ResetHead => {
                let tree = match state.session.head_tree()? {
                    Some(tree) => tree,
                    None => state.session.empty_tree()?,
                };
                state.session.diff_index_cached(&index, &tree, &mut options, true)?
            }
            ModeKind::ResetNotHead => {
                let tree = state.reset_tree.ok_or_else(|| Error::fatal("no revision to reset to"))?;
                let label = state.reset_label.clone().unwrap_or_default();
                state.session.diff_index_cached_labeled(&index, &tree, &label, &mut options, true)?
            }
        }
    };
    if plain.is_empty() {
        return Ok(());
    }
    state.plain = plain;
    if state.plain.last() != Some(&b'\n') {
        state.plain.push(b'\n');
    }

    if state.cfg.use_color_diff {
        let mut colored = colorize_diff(&state.plain, &state.cfg);
        if let Some(filter) = state.cfg.diff_filter.clone() {
            colored = run_diff_filter(state.session, &filter, &colored)?;
            if colored.last() != Some(&b'\n') && !colored.is_empty() {
                colored.push(b'\n');
            }
        }
        state.colored = colored;
    }

    let result = parse_diff_lines(&state.plain, &state.colored, &mut state.file_diff);
    result
}

fn current_hunk<'a>(
    file_diff: &'a mut [FileDiff],
    file_index: usize,
    hunk_is_head: bool,
    hunk_index: usize,
) -> &'a mut Hunk {
    if hunk_is_head {
        &mut file_diff[file_index].head
    } else {
        &mut file_diff[file_index].hunk[hunk_index]
    }
}

fn parse_diff_lines(plain: &[u8], colored: &[u8], out: &mut Vec<FileDiff>) -> Result<()> {
    let pend = plain.len();
    let colored_present = !colored.is_empty();
    let colored_pend = colored.len();
    let mut colored_p = 0usize;
    let mut p = 0usize;
    let mut file_index = 0usize;
    let mut hunk_is_head = true;
    let mut hunk_index = 0usize;
    let mut marker = 0u8;
    while p < pend {
        let eol = plain[p..].iter().position(|&byte| byte == b'\n').map_or(pend, |at| p + at);
        let line = &plain[p..eol];
        let ch = normalize_marker(&plain[p..]);
        let mut mode_change = false;
        if line.starts_with(b"diff ") || line.starts_with(b"* Unmerged path ") {
            if !out.is_empty() && (marker == b'-' || marker == b'+') {
                current_hunk(out, file_index, hunk_is_head, hunk_index).splittable_into += 1;
            }
            out.push(FileDiff::default());
            file_index = out.len() - 1;
            hunk_is_head = true;
            hunk_index = 0;
            out[file_index].head.start = p;
            if colored_present {
                out[file_index].head.colored_start = colored_p;
            }
            marker = 0;
        } else if p == 0 {
            return Err(Error::fatal("diff starts with unexpected line"));
        } else if out[file_index].deleted {
            // keep the rest of the file in a single hunk
        } else if line.starts_with(b"@@ ") || (hunk_is_head && line.starts_with(b"deleted file")) {
            if marker == b'-' || marker == b'+' {
                current_hunk(out, file_index, hunk_is_head, hunk_index).splittable_into += 1;
            }
            out[file_index].hunk.push(Hunk::default());
            hunk_index = out[file_index].hunk.len() - 1;
            hunk_is_head = false;
            out[file_index].hunk[hunk_index].start = p;
            if colored_present {
                out[file_index].hunk[hunk_index].colored_start = colored_p;
            }
            if line.starts_with(b"deleted file") {
                out[file_index].deleted = true;
            } else {
                let hunk = &mut out[file_index].hunk[hunk_index];
                if !parse_hunk_header(plain, colored, hunk) {
                    let mut text = b"could not parse hunk header '".to_vec();
                    text.extend_from_slice(line);
                    text.push(b'\'');
                    return Err(Error::failed(text));
                }
            }
            marker = ch;
        } else if hunk_is_head && line.starts_with(b"new file") {
            out[file_index].added = true;
        } else if hunk_is_head
            && line.starts_with(b"old mode ")
            && is_octal(&line[b"old mode ".len()..])
        {
            if out[file_index].mode_change {
                return Err(Error::fatal("double mode change"));
            }
            if !out[file_index].hunk.is_empty() {
                return Err(Error::fatal("mode change in the middle"));
            }
            out[file_index].mode_change = true;
            out[file_index].hunk.push(Hunk::default());
            out[file_index].hunk[0].start = p;
            if colored_present {
                out[file_index].hunk[0].colored_start = colored_p;
            }
            mode_change = true;
        } else if hunk_is_head
            && line.starts_with(b"new mode ")
            && is_octal(&line[b"new mode ".len()..])
        {
            if !out[file_index].mode_change {
                return Err(Error::fatal("'new mode' without 'old mode'"));
            }
            if out[file_index].hunk.len() != 1 {
                return Err(Error::fatal("mode change in the middle"));
            }
            if p != out[file_index].hunk[0].end {
                return Err(Error::fatal("'new mode' does not immediately follow 'old mode'"));
            }
            mode_change = true;
        } else if hunk_is_head && line.starts_with(b"Binary files ") {
            out[file_index].binary = true;
        }

        let flags = usize::from(out[file_index].deleted)
            + usize::from(out[file_index].added)
            + usize::from(out[file_index].mode_change);
        if flags > 1 {
            return Err(Error::fatal("diff can only contain delete or add or a mode change"));
        }

        if (marker == b'-' || marker == b'+') && ch == b' ' {
            current_hunk(out, file_index, hunk_is_head, hunk_index).splittable_into += 1;
        }
        if marker != 0 && ch != b'\\' {
            marker = ch;
        }
        p = if eol == pend { pend } else { eol + 1 };
        current_hunk(out, file_index, hunk_is_head, hunk_index).end = p;

        if colored_present {
            if let Some(offset) = colored[colored_p..].iter().position(|&byte| byte == b'\n') {
                colored_p += offset + 1;
            } else if p != pend {
                return mismatched_output();
            } else if colored_p == colored_pend {
                return mismatched_output();
            } else {
                colored_p = colored_pend;
            }
            current_hunk(out, file_index, hunk_is_head, hunk_index).colored_end = colored_p;
        }

        if mode_change {
            if out[file_index].hunk.len() != 1 {
                return Err(Error::fatal("mode change in hunk"));
            }
            let hunk_end = current_hunk(out, file_index, hunk_is_head, hunk_index).end;
            let colored_end = current_hunk(out, file_index, hunk_is_head, hunk_index).colored_end;
            out[file_index].hunk[0].end = hunk_end;
            if colored_present {
                out[file_index].hunk[0].colored_end = colored_end;
            }
        }
    }
    if !out.is_empty() {
        let hunk = current_hunk(out, file_index, hunk_is_head, hunk_index);
        complete_file(marker, hunk);
    }
    if colored_present && colored_p != colored_pend {
        return mismatched_output();
    }
    Ok(())
}

fn mismatched_output() -> Result<()> {
    Err(Error::failed(b"mismatched output from interactive.diffFilter"))
}

fn render_hunk(
    plain: &[u8],
    colored: &[u8],
    cfg: &Config,
    reverse: bool,
    hunk: &Hunk,
    delta: i64,
    want_colored: bool,
    out: &mut Vec<u8>,
) {
    let header = &hunk.header;
    if header.old_offset != 0 || header.new_offset != 0 {
        if !want_colored {
        } else if header.suppress_colored {
            out.extend_from_slice(&colored[header.colored_extra_start..header.colored_extra_end]);
            out.extend_from_slice(&colored[hunk.colored_start..hunk.colored_end]);
            return;
        } else {
            out.extend_from_slice(&cfg.fraginfo_color);
        }
        let mut old_offset = header.old_offset as i64;
        let mut new_offset = header.new_offset as i64;
        if reverse {
            old_offset -= delta;
        } else {
            new_offset += delta;
        }
        out.extend_from_slice(format!("@@ -{old_offset}").as_bytes());
        if header.old_count != 1 {
            out.extend_from_slice(format!(",{}", header.old_count).as_bytes());
        }
        out.extend_from_slice(format!(" +{new_offset}").as_bytes());
        if header.new_count != 1 {
            out.extend_from_slice(format!(",{}", header.new_count).as_bytes());
        }
        out.extend_from_slice(b" @@");
        let len = if !want_colored {
            header.extra_end - header.extra_start
        } else {
            header.colored_extra_end - header.colored_extra_start
        };
        if len != 0 {
            if want_colored {
                out.extend_from_slice(
                    &colored[header.colored_extra_start..header.colored_extra_end],
                );
            } else {
                out.extend_from_slice(&plain[header.extra_start..header.extra_end]);
            }
        } else if want_colored {
            out.extend_from_slice(&cfg.reset_diff);
            out.push(b'\n');
        } else {
            out.push(b'\n');
        }
    }
    if want_colored {
        out.extend_from_slice(&colored[hunk.colored_start..hunk.colored_end]);
    } else {
        out.extend_from_slice(&plain[hunk.start..hunk.end]);
    }
}

fn render_diff_header(
    plain: &[u8],
    colored: &[u8],
    cfg: &Config,
    reverse: bool,
    file_diff: &FileDiff,
    want_colored: bool,
    out: &mut Vec<u8>,
) {
    let skip_mode_change =
        file_diff.mode_change && file_diff.hunk.first().is_some_and(|h| h.use_ != Use::Use);
    let head = &file_diff.head;
    if !skip_mode_change {
        render_hunk(plain, colored, cfg, reverse, head, 0, want_colored, out);
        return;
    }
    let first = &file_diff.hunk[0];
    if want_colored {
        out.extend_from_slice(&colored[head.colored_start..first.colored_start]);
        out.extend_from_slice(&colored[first.colored_end..head.colored_end]);
    } else {
        out.extend_from_slice(&plain[head.start..first.start]);
        out.extend_from_slice(&plain[first.end..head.end]);
    }
}

fn merge_hunks(
    plain: &mut Vec<u8>,
    file_diff: &FileDiff,
    hunk_index: &mut usize,
    use_all: bool,
    merged: &mut Hunk,
) -> Result<bool> {
    let mut i = *hunk_index;
    if !use_all && file_diff.hunk[i].use_ != Use::Use {
        return Ok(false);
    }
    *merged = file_diff.hunk[i].clone();
    merged.colored_start = 0;
    merged.colored_end = 0;
    while i + 1 < file_diff.hunk.len() {
        let candidate = &file_diff.hunk[i + 1];
        let header_new_offset = merged.header.new_offset as i64;
        let header_new_count = merged.header.new_count as i64;
        let next = &candidate.header;
        if (!use_all && candidate.use_ != Use::Use)
            || header_new_offset >= next.new_offset as i64 + merged.delta
            || header_new_offset + header_new_count < next.new_offset as i64 + merged.delta
        {
            break;
        }
        i += 1;
        let hunk = &file_diff.hunk[i];
        let delta;
        if merged.start < hunk.start && merged.end > hunk.start {
            merged.end = hunk.end;
            merged.colored_end = hunk.colored_end;
            delta = 0i64;
        } else {
            let overlapping_line_count = header_new_offset + header_new_count
                - merged.delta
                - hunk.header.new_offset as i64;
            let mut overlap_end = hunk.start;
            let mut overlap_start = overlap_end;
            let mut j = 0i64;
            while j < overlapping_line_count {
                let overlap_next = find_next_line(plain, overlap_end);
                if overlap_next > hunk.end {
                    return Err(Error::fatal(format!(
                        "failed to find {overlapping_line_count} context lines"
                    )));
                }
                if normalize_marker(&plain[overlap_end..]) != b' ' {
                    let mut text = format!("expected context line #{} in\n", j + 1).into_bytes();
                    text.extend_from_slice(&plain[hunk.start..hunk.end]);
                    return Err(Error::failed(text));
                }
                overlap_start = overlap_end;
                overlap_end = overlap_next;
                j += 1;
            }
            let len = overlap_end - overlap_start;
            if len > merged.end - merged.start
                || plain[merged.end - len..merged.end] != plain[overlap_start..overlap_start + len]
            {
                let mut text = b"hunks do not overlap:\n".to_vec();
                text.extend_from_slice(&plain[merged.start..merged.end]);
                text.extend_from_slice(b"\n\tdoes not end with:\n");
                text.extend_from_slice(&plain[overlap_start..overlap_start + len]);
                return Err(Error::failed(text));
            }
            if merged.end != plain.len() {
                let start = plain.len();
                let slice = plain[merged.start..merged.end].to_vec();
                plain.extend_from_slice(&slice);
                merged.start = start;
                merged.end = plain.len();
            }
            let tail = plain[overlap_end..hunk.end].to_vec();
            plain.extend_from_slice(&tail);
            merged.end = plain.len();
            merged.splittable_into += hunk.splittable_into;
            delta = merged.delta;
            merged.delta += hunk.delta;
        }
        merged.header.old_count =
            hunk.header.old_offset + hunk.header.old_count - merged.header.old_offset;
        merged.header.new_count = (hunk.header.new_offset as i64
            + delta
            + hunk.header.new_count as i64
            - merged.header.new_offset as i64) as usize;
    }
    if i == *hunk_index {
        return Ok(false);
    }
    *hunk_index = i;
    Ok(true)
}

fn reassemble_patch(
    plain: &mut Vec<u8>,
    colored: &[u8],
    cfg: &Config,
    reverse: bool,
    file_diff: &FileDiff,
    use_all: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    let save_len = plain.len();
    let mut delta: i64 = 0;
    render_diff_header(plain, colored, cfg, reverse, file_diff, false, out);
    let mut i = usize::from(file_diff.mode_change);
    while i < file_diff.hunk.len() {
        if !use_all && file_diff.hunk[i].use_ != Use::Use {
            delta += file_diff.hunk[i].header.old_count as i64
                - file_diff.hunk[i].header.new_count as i64;
            i += 1;
            continue;
        }
        let mut merged = Hunk::default();
        let merged_delta;
        if merge_hunks(plain, file_diff, &mut i, use_all, &mut merged)? {
            render_hunk(plain, colored, cfg, reverse, &merged, delta, false, out);
            merged_delta = merged.delta;
        } else {
            let hunk = &file_diff.hunk[i];
            render_hunk(plain, colored, cfg, reverse, hunk, delta, false, out);
            merged_delta = hunk.delta;
        }
        plain.truncate(save_len);
        delta += merged_delta;
        i += 1;
    }
    Ok(())
}

fn split_hunk(plain: &[u8], colored: &[u8], file_diff: &mut FileDiff, hunk_index: usize) -> Result<()> {
    let colored_present = !colored.is_empty();
    let mut splittable_into = file_diff.hunk[hunk_index].splittable_into;
    if splittable_into < 2 {
        return Ok(());
    }
    let orig = file_diff.hunk[hunk_index].clone();
    let end = orig.end;
    let colored_end = orig.colored_end;
    let mut remaining = orig.header.clone();
    let mut new_hunks: Vec<Hunk> = vec![Hunk::default(); splittable_into];
    {
        let h = &mut new_hunks[0];
        h.start = orig.start;
        h.end = orig.end;
        h.colored_start = orig.colored_start;
        h.colored_end = orig.colored_end;
        h.header = orig.header.clone();
        h.header.old_count = 0;
        h.header.new_count = 0;
        h.splittable_into = 1;
        h.use_ = Use::Undecided;
        h.delta = orig.delta;
    }
    let mut hi = 0usize;
    let mut current = orig.start;
    let mut colored_current = if colored_present { orig.colored_start } else { 0 };
    let mut marker = 0u8;
    let mut context_line_count = 0usize;
    let mut first = true;
    while splittable_into > 1 {
        let ch = normalize_marker(&plain[current..]);
        if ch == 0 {
            return Err(Error::fatal("buffer overrun while splitting hunks"));
        }
        if (marker == b'-' || marker == b'+') && ch == b' ' {
            first = false;
            new_hunks[hi + 1].start = current;
            if colored_present {
                new_hunks[hi + 1].colored_start = colored_current;
            }
            context_line_count = 0;
        }
        if marker != b' ' || (ch != b'-' && ch != b'+') {
            let ch = if ch == b'\\' { if marker != 0 { marker } else { b' ' } } else { ch };
            match ch {
                b' ' => context_line_count += 1,
                b'-' => new_hunks[hi].header.old_count += 1,
                b'+' => new_hunks[hi].header.new_count += 1,
                _ => return Err(Error::fatal("unhandled diff marker")),
            }
            marker = ch;
            current = find_next_line(plain, current);
            if colored_present {
                colored_current = find_next_line(colored, colored_current);
            }
            continue;
        }
        if first {
            if new_hunks[hi].header.old_count != 0 || new_hunks[hi].header.new_count != 0 {
                return Err(Error::fatal("counts are off"));
            }
            new_hunks[hi].header.old_count = context_line_count;
            new_hunks[hi].header.new_count = context_line_count;
            context_line_count = 0;
            first = false;
            let ch = if ch == b'\\' { if marker != 0 { marker } else { b' ' } } else { ch };
            match ch {
                b' ' => context_line_count += 1,
                b'-' => new_hunks[hi].header.old_count += 1,
                b'+' => new_hunks[hi].header.new_count += 1,
                _ => return Err(Error::fatal("unhandled diff marker")),
            }
            marker = ch;
            current = find_next_line(plain, current);
            if colored_present {
                colored_current = find_next_line(colored, colored_current);
            }
            continue;
        }
        remaining.old_offset += new_hunks[hi].header.old_count;
        remaining.old_count -= new_hunks[hi].header.old_count;
        remaining.new_offset += new_hunks[hi].header.new_count;
        remaining.new_count -= new_hunks[hi].header.new_count;
        new_hunks[hi + 1].header.old_offset =
            new_hunks[hi].header.old_offset + new_hunks[hi].header.old_count;
        new_hunks[hi + 1].header.new_offset =
            new_hunks[hi].header.new_offset + new_hunks[hi].header.new_count;
        new_hunks[hi].header.old_count += context_line_count;
        new_hunks[hi].header.new_count += context_line_count;
        new_hunks[hi].end = current;
        if colored_present {
            new_hunks[hi].colored_end = colored_current;
        }
        hi += 1;
        new_hunks[hi].splittable_into = 1;
        new_hunks[hi].use_ = Use::Undecided;
        new_hunks[hi].header.old_count = context_line_count;
        new_hunks[hi].header.new_count = context_line_count;
        new_hunks[hi].header.extra_start = orig.header.extra_start;
        new_hunks[hi].header.extra_end = orig.header.extra_end;
        new_hunks[hi].header.colored_extra_start = orig.header.colored_extra_start;
        new_hunks[hi].header.colored_extra_end = orig.header.colored_extra_end;
        new_hunks[hi].header.suppress_colored = orig.header.suppress_colored;
        context_line_count = 0;
        splittable_into -= 1;
        marker = ch;
    }
    if new_hunks[hi].header.old_offset != remaining.old_offset {
        return Err(Error::fatal("miscounted old_offset"));
    }
    if new_hunks[hi].header.new_offset != remaining.new_offset {
        return Err(Error::fatal("miscounted new_offset"));
    }
    new_hunks[hi].header.old_count = remaining.old_count;
    new_hunks[hi].header.new_count = remaining.new_count;
    new_hunks[hi].end = end;
    if colored_present {
        new_hunks[hi].colored_end = colored_end;
    }
    file_diff.hunk.splice(hunk_index..hunk_index + 1, new_hunks);
    Ok(())
}

fn recolor_hunk(plain: &[u8], colored: &mut Vec<u8>, cfg: &Config, hunk: &mut Hunk) {
    if colored.is_empty() {
        return;
    }
    hunk.colored_start = colored.len();
    let mut current = hunk.start;
    while current < hunk.end {
        let mut eol = current;
        while eol < hunk.end && plain[eol] != b'\n' {
            eol += 1;
        }
        let next = eol + usize::from(eol < hunk.end);
        if eol > current && plain[eol - 1] == b'\r' {
            eol -= 1;
        }
        let color = match plain[current] {
            b'-' => cfg.file_old_color.as_slice(),
            b'+' => cfg.file_new_color.as_slice(),
            _ => cfg.context_color.as_slice(),
        };
        colored.extend_from_slice(color);
        colored.extend_from_slice(&plain[current..eol]);
        colored.extend_from_slice(&cfg.reset_diff);
        if next > eol {
            colored.extend_from_slice(&plain[eol..next]);
        }
        current = next;
    }
    hunk.colored_end = colored.len();
}

fn commented(buf: &mut Vec<u8>, comment: &[u8], text: &[u8]) {
    let incomplete = !buf.is_empty() && *buf.last().unwrap() != b'\n';
    let added = stripspace::comment(text, comment);
    buf.extend_from_slice(&added);
    if incomplete {
        buf.pop();
    }
}

fn launch_editor(session: &Session<'_>, path: &Path) -> Result<bool> {
    let Some(command) = editor::command(session.environment, &session.repository.config)? else {
        report_error(&mut std::io::stderr().lock(), b"Terminal is dumb, but EDITOR unset")?;
        return Ok(false);
    };
    if command == b":" {
        return Ok(true);
    }
    let real = fs::canonicalize(path)
        .map_err(|_error| Error::fatal(format!("unable to resolve '{}'", path.display())))?;
    let arguments = vec![OsString::from_vec(command.clone()), real.into_os_string()];
    let mut process = ChildProcess::new(session.environment, arguments);
    process.shell = true;
    process.class = Some("editor");
    let notices = Notices::default();
    let status = process.run(&notices);
    let _ = notices.write_to(&mut std::io::stderr().lock());
    if status == -1 {
        let text = message([&"unable to start editor '" as _, &command as _, &"'" as _]);
        report_error(&mut std::io::stderr().lock(), &text)?;
        return Ok(false);
    }
    if status != 0 {
        let text = message([&"there was a problem with the editor '" as _, &command as _, &"'" as _]);
        report_error(&mut std::io::stderr().lock(), &text)?;
        return Ok(false);
    }
    Ok(true)
}

fn edit_interactively(session: &Session<'_>, name: &str, buf: &mut Vec<u8>) -> Result<bool> {
    let path = session.repository.git_dir.join(name);
    if let Err(error) = fs::write(&path, &buf[..]) {
        let text = message([
            &"could not open '" as _,
            &path.as_os_str().as_encoded_bytes() as _,
            &"' for writing" as _,
        ]);
        let _ = error;
        report_error(&mut std::io::stderr().lock(), &text)?;
        return Ok(false);
    }
    let launched = launch_editor(session, &path)?;
    let result = if launched { fs::read(&path) } else { Ok(Vec::new()) };
    let _ = fs::remove_file(&path);
    match result {
        Ok(data) => {
            *buf = data;
            Ok(launched)
        }
        Err(error) => {
            let text = format!("could not read file '{}': {}", path.display(), crate::error::errno_text(&error))
                .into_bytes();
            report_error(&mut std::io::stderr().lock(), &text)?;
            Ok(false)
        }
    }
}

fn edit_hunk_manually(
    state: &mut State<'_>,
    file_index: usize,
    hunk_index: usize,
) -> Result<i32> {
    let mut buf = Vec::new();
    let comment = state.cfg.comment_marker.clone();
    commented(
        &mut buf,
        &comment,
        b"Manual hunk edit mode -- see bottom for a quick guide.\n",
    );
    {
        let session = state.session;
        let cfg = &state.cfg;
        let hunk = &state.file_diff[file_index].hunk[hunk_index];
        render_hunk(
            &state.plain,
            &state.colored,
            cfg,
            state.mode.is_reverse(),
            hunk,
            0,
            false,
            &mut buf,
        );
        let _ = session;
    }
    let (first, second) = if state.mode.is_reverse() { ('+', '-') } else { ('-', '+') };
    let comment_text = String::from_utf8_lossy(&comment).into_owned();
    let guide = format!(
        "---\nTo remove '{first}' lines, make them ' ' lines (context).\nTo remove '{second}' lines, delete them.\nLines starting with {comment_text} will be removed.\n"
    );
    commented(&mut buf, &comment, guide.as_bytes());
    commented(&mut buf, &comment, state.mode.edit_hunk_hint().as_bytes());
    commented(
        &mut buf,
        &comment,
        b"If it does not apply cleanly, you will be given an opportunity to\nedit again.  If all lines of the hunk are removed, then the edit is\naborted and the hunk is left unchanged.\n",
    );
    if !edit_interactively(state.session, "addp-hunk-edit.diff", &mut buf)? {
        return Ok(-1);
    }
    let start = state.plain.len();
    let mut i = 0usize;
    while i < buf.len() {
        let next = find_next_line(&buf, i);
        if !buf[i..].starts_with(&comment) {
            state.plain.extend_from_slice(&buf[i..next]);
        }
        i = next;
    }
    let end = state.plain.len();
    state.file_diff[file_index].hunk[hunk_index].start = start;
    state.file_diff[file_index].hunk[hunk_index].end = end;
    if start == end {
        return Ok(0);
    }
    {
        let hunk = &mut state.file_diff[file_index].hunk[hunk_index];
        recolor_hunk(&state.plain, &mut state.colored, &state.cfg, hunk);
    }
    if state.plain[start] == b'@' {
        let hunk = &mut state.file_diff[file_index].hunk[hunk_index];
        if !parse_hunk_header(&state.plain, &state.colored, hunk) {
            report_error(state.err, b"could not parse hunk header")?;
            return Ok(-1);
        }
    }
    Ok(1)
}

fn recount_edited_hunk(plain: &[u8], hunk: &mut Hunk, orig_old_count: usize, orig_new_count: usize) -> i64 {
    hunk.splittable_into = 0;
    hunk.header.old_count = 0;
    hunk.header.new_count = 0;
    let mut marker = b' ';
    let mut i = hunk.start;
    while i < hunk.end {
        let ch = normalize_marker(&plain[i..]);
        match ch {
            b'-' => {
                hunk.header.old_count += 1;
                if marker == b' ' {
                    hunk.splittable_into += 1;
                }
                marker = ch;
            }
            b'+' => {
                hunk.header.new_count += 1;
                if marker == b' ' {
                    hunk.splittable_into += 1;
                }
                marker = ch;
            }
            b' ' => {
                hunk.header.old_count += 1;
                hunk.header.new_count += 1;
                marker = ch;
            }
            _ => {}
        }
        i = find_next_line(plain, i);
    }
    orig_old_count as i64 - orig_new_count as i64 - hunk.header.old_count as i64
        + hunk.header.new_count as i64
}

fn run_apply_check(state: &mut State<'_>, file_index: usize) -> Result<bool> {
    let mut patch = Vec::new();
    {
        let cfg = &state.cfg;
        let reverse = state.mode.is_reverse();
        let file_diff = &state.file_diff[file_index];
        reassemble_patch(&mut state.plain, &state.colored, cfg, reverse, file_diff, true, &mut patch)?;
    }
    let session = state.session;
    let mut index = session.read_index()?;
    let worktree = Worktree::open(session.repository, session.environment, session.odb)?;
    let reverse = state.mode.apply_reverse();
    let ok = apply_cached(
        session.repository,
        session.environment,
        session.odb,
        &mut index,
        &worktree,
        &patch,
        true,
        reverse,
        false,
    )?;
    if !ok {
        report_error(state.err, b"'git apply --cached' failed")?;
    }
    Ok(ok)
}

fn read_single_character(state: &mut State<'_>) -> Result<bool> {
    state.answer.clear();
    if state.cfg.use_single_key {
        let byte = {
            let buf = state.input.fill_buf().map_err(|error| {
                Error::fatal(format!("read error from stdin: {}", crate::error::errno_text(&error)))
            })?;
            buf.first().copied()
        };
        if let Some(byte) = byte {
            state.input.consume(1);
            state.answer.push(byte);
            write_bytes(state.out, &[byte, b'\n'])?;
        } else {
            write_bytes(state.out, b"\n")?;
            return Ok(false);
        }
        return Ok(true);
    }
    match read_line(state.input)? {
        Some(line) => {
            state.answer = line;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn prompt_yesno(state: &mut State<'_>, prompt: &str) -> Result<Option<bool>> {
    loop {
        {
            let cfg = &state.cfg;
            color_fprintf(state.out, &cfg.prompt_color, prompt.as_bytes())?;
        }
        state.out.flush().map_err(|error| {
            Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error)))
        })?;
        if !read_single_character(state)? {
            return Ok(None);
        }
        let first = state.answer.first().copied().unwrap_or(0).to_ascii_lowercase();
        match first {
            b'n' => return Ok(Some(false)),
            b'y' => return Ok(Some(true)),
            _ => continue,
        }
    }
}

fn edit_hunk_loop(state: &mut State<'_>, file_index: usize, hunk_index: usize) -> Result<i32> {
    let plain_len = state.plain.len();
    let colored_len = state.colored.len();
    let backup = state.file_diff[file_index].hunk[hunk_index].clone();
    loop {
        let res = edit_hunk_manually(state, file_index, hunk_index)?;
        if res == 0 {
            state.file_diff[file_index].hunk[hunk_index] = backup;
            return Ok(-1);
        }
        if res > 0 {
            let delta = {
                let hunk = &mut state.file_diff[file_index].hunk[hunk_index];
                recount_edited_hunk(&state.plain, hunk, backup.header.old_count, backup.header.new_count)
            };
            state.file_diff[file_index].hunk[hunk_index].delta += delta;
            if run_apply_check(state, file_index)? {
                return Ok(0);
            }
        }
        state.plain.truncate(plain_len);
        state.colored.truncate(colored_len);
        state.file_diff[file_index].hunk[hunk_index] = backup.clone();
        let yes = prompt_yesno(
            state,
            "Your edited hunk does not apply. Edit again (saying \"no\" discards!) [y/n]? ",
        )?;
        if yes != Some(true) {
            return Ok(-1);
        }
    }
}

fn summarize_hunk(plain: &[u8], hunk: &Hunk, out: &mut Vec<u8>) {
    let len = out.len();
    let header = &hunk.header;
    out.extend_from_slice(
        format!(
            " -{},{} +{},{} ",
            header.old_offset, header.old_count, header.new_offset, header.new_count
        )
        .as_bytes(),
    );
    while out.len() - len < SUMMARY_HEADER_WIDTH {
        out.push(b' ');
    }
    let mut i = hunk.start;
    while i < hunk.end {
        if plain[i] != b' ' {
            break;
        }
        i = find_next_line(plain, i);
    }
    if i < hunk.end {
        let end = find_next_line(plain, i);
        out.extend_from_slice(&plain[i..end]);
    }
    if out.len() - len > SUMMARY_LINE_WIDTH {
        out.truncate(len + SUMMARY_LINE_WIDTH);
    }
    if out.last() != Some(&b'\n') {
        out.push(b'\n');
    }
}

fn display_hunks(
    plain: &[u8],
    file_diff: &FileDiff,
    start_index: usize,
    out: &mut dyn Write,
) -> Result<usize> {
    let end_index = (start_index + DISPLAY_HUNKS_LINES).min(file_diff.hunk.len());
    let mut index = start_index;
    while index < end_index {
        let hunk = &file_diff.hunk[index];
        let mut buf = Vec::new();
        let mark = match hunk.use_ {
            Use::Use => b'+',
            Use::Skip => b'-',
            Use::Undecided => b' ',
        };
        buf.extend_from_slice(format!("{}{:2}: ", mark as char, index + 1).as_bytes());
        summarize_hunk(plain, hunk, &mut buf);
        write_bytes(out, &buf)?;
        index += 1;
    }
    Ok(end_index)
}

fn apply_patch(state: &mut State<'_>, file_index: usize) -> Result<()> {
    let selected = state.file_diff[file_index].hunk.iter().any(|h| h.use_ == Use::Use)
        || (state.file_diff[file_index].hunk.is_empty()
            && state.file_diff[file_index].head.use_ == Use::Use);
    if !selected {
        return Ok(());
    }
    let mut patch = Vec::new();
    {
        let cfg = &state.cfg;
        let reverse = state.mode.is_reverse();
        let file_diff = &state.file_diff[file_index];
        reassemble_patch(&mut state.plain, &state.colored, cfg, reverse, file_diff, false, &mut patch)?;
    }
    let session = state.session;
    let reverse = state.mode.apply_reverse();
    let applied = session.locked_index(false, |index, worktree| {
        let check = apply_cached(
            session.repository,
            session.environment,
            session.odb,
            index,
            worktree,
            &patch,
            true,
            reverse,
            false,
        )?;
        if !check {
            return Ok(false);
        }
        let ok = apply_cached(
            session.repository,
            session.environment,
            session.odb,
            index,
            worktree,
            &patch,
            false,
            reverse,
            false,
        )?;
        if ok {
            let _ = index.refresh(worktree, RefreshOptions::default())?;
        }
        Ok(ok)
    })?;
    if !applied {
        report_error(state.err, b"'git apply' failed")?;
    }
    Ok(())
}

fn dec_mod(a: usize, m: usize) -> usize {
    if a > 0 {
        a - 1
    } else {
        m - 1
    }
}

fn inc_mod(a: usize, m: usize) -> usize {
    if a < m - 1 {
        a + 1
    } else {
        0
    }
}

fn get_first_undecided(file_diff: &FileDiff) -> Option<usize> {
    file_diff.hunk.iter().position(|hunk| hunk.use_ == Use::Undecided)
}

fn page_bytes(state: &mut State<'_>, bytes: &[u8]) -> Result<()> {
    let pager = crate::pager::command(state.session.environment, &state.session.repository.config)?;
    match pager {
        Some(command) => {
            let mut child =
                ChildProcess::new(state.session.environment, vec![OsString::from_vec(command)]);
            child.shell = true;
            child.stdin = Stream::Pipe;
            let notices = Notices::default();
            if let Ok(mut running) = child.start(&notices) {
                let _ = running.exchange(bytes);
                let _ = running.finish();
            }
            let _ = notices.write_to(state.err);
        }
        None => write_bytes(state.out, bytes)?,
    }
    Ok(())
}

fn format_prompt(template: &str, decision: &[u8], commands: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut parts = template.split("%s");
    out.extend_from_slice(parts.next().unwrap_or("").as_bytes());
    out.extend_from_slice(decision);
    out.extend_from_slice(parts.next().unwrap_or("").as_bytes());
    out.extend_from_slice(commands);
    if let Some(rest) = parts.next() {
        out.extend_from_slice(rest.as_bytes());
    }
    out
}

fn patch_update_file(state: &mut State<'_>, idx: usize, flags: u32) -> Result<usize> {
    let mut hunk_index = 0usize;
    let mut rendered_hunk_index: i64 = -1;
    let mut use_pager = false;
    let mut all_decided = false;
    let mut patch_update_resp = idx;
    let colored = !state.colored.is_empty();
    let file_diff_nr = state.file_diff.len();

    if state.file_diff[idx].hunk.is_empty() && !state.file_diff[idx].added {
        return Ok(patch_update_resp + 1);
    }

    {
        state.buf.clear();
        let mut header = Vec::new();
        {
            let cfg = &state.cfg;
            let file_diff = &state.file_diff[idx];
            render_diff_header(
                &state.plain,
                &state.colored,
                cfg,
                state.mode.is_reverse(),
                file_diff,
                colored,
                &mut header,
            );
        }
        state.buf = header;
        write_bytes(state.out, &state.buf)?;
        state.buf.clear();
    }

    loop {
        let mut decision: Vec<u8> = Vec::new();
        let mut permitted: u32 = 0;
        let hunk_nr = state.file_diff[idx].hunk.len();
        if hunk_index >= hunk_nr {
            hunk_index = 0;
        }
        let mut undecided_previous: i64 = -1;
        let mut undecided_next: i64 = -1;
        if hunk_nr > 0 {
            if hunk_nr > 1 {
                let mut i = dec_mod(hunk_index, hunk_nr);
                while i != hunk_index {
                    if state.file_diff[idx].hunk[i].use_ == Use::Undecided {
                        undecided_previous = i as i64;
                        break;
                    }
                    i = dec_mod(i, hunk_nr);
                }
                let mut i = inc_mod(hunk_index, hunk_nr);
                while i != hunk_index {
                    if state.file_diff[idx].hunk[i].use_ == Use::Undecided {
                        undecided_next = i as i64;
                        break;
                    }
                    i = inc_mod(i, hunk_nr);
                }
            }
        }
        let head_use = if hunk_nr == 0 {
            state.file_diff[idx].head.use_
        } else {
            state.file_diff[idx].hunk[hunk_index].use_
        };
        if undecided_previous < 0 && undecided_next < 0 && head_use != Use::Undecided {
            if !state.cfg.auto_advance {
                all_decided = true;
            } else {
                patch_update_resp += 1;
                break;
            }
        }

        state.buf.clear();
        if hunk_nr > 0 {
            if rendered_hunk_index != hunk_index as i64 {
                let mut rendered = Vec::new();
                {
                    let cfg = &state.cfg;
                    let reverse = state.mode.is_reverse();
                    let hunk = &state.file_diff[idx].hunk[hunk_index];
                    render_hunk(&state.plain, &state.colored, cfg, reverse, hunk, 0, colored, &mut rendered);
                }
                if use_pager {
                    page_bytes(state, &rendered)?;
                    use_pager = false;
                } else {
                    write_bytes(state.out, &rendered)?;
                }
                rendered_hunk_index = hunk_index as i64;
            }

            state.buf.clear();
            let mut commands: Vec<u8> = Vec::new();
            if undecided_previous >= 0 {
                permitted |= ALLOW_GOTO_PREVIOUS_UNDECIDED_HUNK;
                commands.extend_from_slice(b",k");
            }
            if hunk_nr > 1 {
                permitted |= ALLOW_GOTO_PREVIOUS_HUNK;
                commands.extend_from_slice(b",K");
            }
            if undecided_next >= 0 {
                permitted |= ALLOW_GOTO_NEXT_UNDECIDED_HUNK;
                commands.extend_from_slice(b",j");
            }
            if hunk_nr > 1 {
                permitted |= ALLOW_GOTO_NEXT_HUNK;
                commands.extend_from_slice(b",J");
            }
            if hunk_nr > 1 {
                permitted |= ALLOW_SEARCH_AND_GOTO;
                commands.extend_from_slice(b",g,/");
            }
            if state.file_diff[idx].hunk[hunk_index].splittable_into > 1 {
                permitted |= ALLOW_SPLIT;
                commands.extend_from_slice(b",s");
            }
            if flags & DISALLOW_EDIT == 0
                && hunk_index + 1 > usize::from(state.file_diff[idx].mode_change)
                && !state.file_diff[idx].deleted
            {
                permitted |= ALLOW_EDIT;
                commands.extend_from_slice(b",e");
            }
            if !state.cfg.auto_advance && file_diff_nr > 1 {
                permitted |= ALLOW_GOTO_NEXT_FILE;
                commands.extend_from_slice(b",>");
            }
            if !state.cfg.auto_advance && file_diff_nr > 1 {
                permitted |= ALLOW_GOTO_PREVIOUS_FILE;
                commands.extend_from_slice(b",<");
            }
            commands.extend_from_slice(b",p,P");
            state.buf = commands;
        }
        let file_diff = &state.file_diff[idx];
        let prompt_mode = if file_diff.deleted {
            PromptMode::Deletion
        } else if file_diff.added {
            PromptMode::Addition
        } else if file_diff.mode_change && hunk_index == 0 {
            PromptMode::ModeChange
        } else {
            PromptMode::Hunk
        };
        let mode_index = match prompt_mode {
            PromptMode::ModeChange => 0,
            PromptMode::Deletion => 1,
            PromptMode::Addition => 2,
            PromptMode::Hunk => 3,
        };
        let template = state.mode.prompts()[mode_index];
        let hunk_nr_display = if hunk_nr > 0 { hunk_nr } else { 1 };
        {
            let cfg = &state.cfg;
            let mut prefix = format!("({}/{}) ", hunk_index + 1, hunk_nr_display).into_bytes();
            if !cfg.prompt_color.is_empty() {
                let mut painted = cfg.prompt_color.clone();
                painted.extend_from_slice(&prefix);
                prefix = painted;
            }
            write_bytes(state.out, &prefix)?;
        }
        let use_decision_status = if hunk_nr == 0 {
            state.file_diff[idx].head.use_
        } else {
            state.file_diff[idx].hunk[hunk_index].use_
        };
        if use_decision_status != Use::Undecided {
            decision.extend_from_slice(if use_decision_status == Use::Use {
                b" (was: y)"
            } else {
                b" (was: n)"
            });
        }
        let commands = state.buf.clone();
        let prompt = format_prompt(template, &decision, &commands);
        write_bytes(state.out, &prompt)?;
        if !state.cfg.reset_interactive.is_empty() {
            let reset = state.cfg.reset_interactive.clone();
            write_bytes(state.out, &reset)?;
        }
        state.out.flush().map_err(|error| {
            Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error)))
        })?;

        if !read_single_character(state)? {
            patch_update_resp = file_diff_nr;
            break;
        }
        if state.answer.is_empty() {
            continue;
        }
        let first = state.answer[0].to_ascii_lowercase();
        if state.answer.len() != 1 && first != b'g' && first != b'/' {
            let mut text = b"Only one letter is expected, got '".to_vec();
            text.extend_from_slice(&state.answer);
            text.push(b'\'');
            print_err(state.out, &state.cfg, &text)?;
            continue;
        }
        if first == b'y' {
            if hunk_nr > 0 {
                state.file_diff[idx].hunk[hunk_index].use_ = Use::Use;
            } else {
                state.file_diff[idx].head.use_ = Use::Use;
            }
            hunk_index = if undecided_next < 0 {
                state.file_diff[idx].hunk.len()
            } else {
                undecided_next as usize
            };
        } else if first == b'n' {
            if hunk_nr > 0 {
                state.file_diff[idx].hunk[hunk_index].use_ = Use::Skip;
            } else {
                state.file_diff[idx].head.use_ = Use::Skip;
            }
            hunk_index = if undecided_next < 0 {
                state.file_diff[idx].hunk.len()
            } else {
                undecided_next as usize
            };
        } else if first == b'a' {
            if hunk_nr > 0 {
                while hunk_index < state.file_diff[idx].hunk.len() {
                    if state.file_diff[idx].hunk[hunk_index].use_ == Use::Undecided {
                        state.file_diff[idx].hunk[hunk_index].use_ = Use::Use;
                    }
                    hunk_index += 1;
                }
                match get_first_undecided(&state.file_diff[idx]) {
                    Some(next) => hunk_index = next,
                    None => hunk_index = 0,
                }
            } else if state.file_diff[idx].head.use_ == Use::Undecided {
                state.file_diff[idx].head.use_ = Use::Use;
            }
        } else if first == b'd' {
            if hunk_nr > 0 {
                while hunk_index < state.file_diff[idx].hunk.len() {
                    if state.file_diff[idx].hunk[hunk_index].use_ == Use::Undecided {
                        state.file_diff[idx].hunk[hunk_index].use_ = Use::Skip;
                    }
                    hunk_index += 1;
                }
                match get_first_undecided(&state.file_diff[idx]) {
                    Some(next) => hunk_index = next,
                    None => hunk_index = 0,
                }
            } else if state.file_diff[idx].head.use_ == Use::Undecided {
                state.file_diff[idx].head.use_ = Use::Skip;
            }
        } else if first == b'q' {
            patch_update_resp = file_diff_nr;
            break;
        } else if !state.cfg.auto_advance && state.answer[0] == b'>' {
            if permitted & ALLOW_GOTO_NEXT_FILE != 0 {
                if patch_update_resp == file_diff_nr - 1 {
                    patch_update_resp = 0;
                } else {
                    patch_update_resp += 1;
                }
                break;
            } else {
                print_err(state.out, &state.cfg, b"No next file")?;
                continue;
            }
        } else if !state.cfg.auto_advance && state.answer[0] == b'<' {
            if permitted & ALLOW_GOTO_PREVIOUS_FILE != 0 {
                if patch_update_resp == 0 {
                    patch_update_resp = file_diff_nr - 1;
                } else {
                    patch_update_resp -= 1;
                }
                break;
            } else {
                print_err(state.out, &state.cfg, b"No previous file")?;
                continue;
            }
        } else if state.answer[0] == b'K' {
            if permitted & ALLOW_GOTO_PREVIOUS_HUNK != 0 {
                hunk_index = dec_mod(hunk_index, hunk_nr);
            } else {
                print_err(state.out, &state.cfg, b"No other hunk")?;
            }
        } else if state.answer[0] == b'J' {
            if permitted & ALLOW_GOTO_NEXT_HUNK != 0 {
                hunk_index += 1;
            } else {
                print_err(state.out, &state.cfg, b"No other hunk")?;
            }
        } else if state.answer[0] == b'k' {
            if permitted & ALLOW_GOTO_PREVIOUS_UNDECIDED_HUNK != 0 {
                hunk_index = undecided_previous as usize;
            } else {
                print_err(state.out, &state.cfg, b"No other undecided hunk")?;
            }
        } else if state.answer[0] == b'j' {
            if permitted & ALLOW_GOTO_NEXT_UNDECIDED_HUNK != 0 {
                hunk_index = undecided_next as usize;
            } else {
                print_err(state.out, &state.cfg, b"No other undecided hunk")?;
            }
        } else if state.answer[0] == b'g' {
            if permitted & ALLOW_SEARCH_AND_GOTO == 0 {
                print_err(state.out, &state.cfg, b"No other hunks to goto")?;
                continue;
            }
            state.answer.remove(0);
            trim_whitespace(&mut state.answer);
            let mut i = hunk_index as i64 - (DISPLAY_HUNKS_LINES as i64) / 2;
            if i < i64::from(state.file_diff[idx].mode_change) {
                i = i64::from(state.file_diff[idx].mode_change);
            }
            let mut i = i as usize;
            let mut shown = 0usize;
            while state.answer.is_empty() {
                i = display_hunks(&state.plain, &state.file_diff[idx], i, state.out)?;
                if i < state.file_diff[idx].hunk.len() {
                    write_bytes(state.out, b"go to which hunk (<ret> to see more)? ")?;
                } else {
                    write_bytes(state.out, b"go to which hunk? ")?;
                }
                state.out.flush().map_err(|error| {
                    Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error)))
                })?;
                match read_line(state.input)? {
                    Some(line) => {
                        state.answer = line;
                        let line_len = state.answer.len();
                        if state.answer.last() == Some(&b'\n') {
                            state.answer.truncate(line_len - 1);
                        }
                    }
                    None => break,
                }
                let _ = shown;
                shown += 1;
                if shown > 1000 {
                    break;
                }
            }
            trim_whitespace(&mut state.answer);
            let response = parse_unsigned(&state.answer);
            if response.is_none() {
                let mut text = b"Invalid number: '".to_vec();
                text.extend_from_slice(&state.answer);
                text.push(b'\'');
                print_err(state.out, &state.cfg, &text)?;
            } else {
                let response = response.unwrap();
                if response > 0 && response <= state.file_diff[idx].hunk.len() {
                    hunk_index = response - 1;
                } else {
                    let count = state.file_diff[idx].hunk.len();
                    let text = if count == 1 {
                        format!("Sorry, only {count} hunk available.")
                    } else {
                        format!("Sorry, only {count} hunks available.")
                    };
                    print_err(state.out, &state.cfg, text.as_bytes())?;
                }
            }
        } else if state.answer[0] == b'/' {
            if permitted & ALLOW_SEARCH_AND_GOTO == 0 {
                print_err(state.out, &state.cfg, b"No other hunks to search")?;
                continue;
            }
            state.answer.remove(0);
            if state.answer.last() == Some(&b'\n') {
                let len = state.answer.len();
                state.answer.truncate(len - 1);
            }
            if state.answer.is_empty() {
                write_bytes(state.out, b"search for regex? ")?;
                state.out.flush().map_err(|error| {
                    Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error)))
                })?;
                match read_line(state.input)? {
                    Some(line) => {
                        state.answer = line;
                        if state.answer.last() == Some(&b'\n') {
                            let len = state.answer.len();
                            state.answer.truncate(len - 1);
                        }
                    }
                    None => break,
                }
                if state.answer.is_empty() {
                    continue;
                }
            }
            let pattern = state.answer.clone();
            let flags = RegexFlags { newline: true, ..RegexFlags::default() };
            let compiled = match regex::Regex::compile(&pattern, Syntax::Extended, flags) {
                Ok(re) => re,
                Err(error) => {
                    let reason: &[u8] = match error {
                        regex::CompileError::Invalid(text) => text.as_bytes(),
                        regex::CompileError::Unsupported(text) => text.as_bytes(),
                    };
                    let mut text = b"Malformed search regexp ".to_vec();
                    text.extend_from_slice(&pattern);
                    text.extend_from_slice(b": ");
                    text.extend_from_slice(reason);
                    print_err(state.out, &state.cfg, &text)?;
                    continue;
                }
            };
            let mut i = hunk_index;
            let mut attempt = 0usize;
            loop {
                let mut scratch = Vec::new();
                {
                    let cfg = &state.cfg;
                    let reverse = state.mode.is_reverse();
                    let hunk = &state.file_diff[idx].hunk[i];
                    render_hunk(&state.plain, &state.colored, cfg, reverse, hunk, 0, false, &mut scratch);
                }
                match compiled.is_match(&scratch) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(error) => return Err(error),
                }
                i += 1;
                if i == state.file_diff[idx].hunk.len() {
                    i = 0;
                }
                attempt += 1;
                if attempt > state.file_diff[idx].hunk.len() {
                    print_err(state.out, &state.cfg, b"No hunk matches the given pattern")?;
                    break;
                }
            }
            hunk_index = i;
        } else if state.answer[0] == b's' {
            if permitted & ALLOW_SPLIT == 0 {
                print_err(state.out, &state.cfg, b"Sorry, cannot split this hunk")?;
            } else {
                let splittable_into = state.file_diff[idx].hunk[hunk_index].splittable_into;
                split_hunk(&state.plain, &state.colored, &mut state.file_diff[idx], hunk_index)?;
                let text = format!("Split into {splittable_into} hunks.");
                color_fprintf_ln(state.out, &state.cfg.header_color, text.as_bytes())?;
                rendered_hunk_index = -1;
            }
        } else if state.answer[0] == b'e' {
            if permitted & ALLOW_EDIT == 0 {
                print_err(state.out, &state.cfg, b"Sorry, cannot edit this hunk")?;
            } else {
                let res = edit_hunk_loop(state, idx, hunk_index)?;
                if res >= 0 {
                    state.file_diff[idx].hunk[hunk_index].use_ = Use::Use;
                    hunk_index = if undecided_next < 0 {
                        state.file_diff[idx].hunk.len()
                    } else {
                        undecided_next as usize
                    };
                }
            }
        } else if first == b'p' {
            rendered_hunk_index = -1;
            use_pager = state.answer[0] == b'P';
        } else if state.answer[0] == b'?' {
            color_fprintf(state.out, &state.cfg.help_color, state.mode.help_patch_text().as_bytes())?;
            for line in HELP_PATCH_REMAINDER {
                if line.as_bytes()[0] != b'?' && !state.buf.contains(&line.as_bytes()[0]) {
                    continue;
                }
                color_fprintf_ln(state.out, &state.cfg.help_color, line.as_bytes())?;
            }
            if all_decided {
                let total = state.file_diff[idx].hunk.len();
                let used = state
                    .file_diff[idx]
                    .hunk
                    .iter()
                    .filter(|hunk| hunk.use_ == Use::Use)
                    .count();
                let skipped = state
                    .file_diff[idx]
                    .hunk
                    .iter()
                    .filter(|hunk| hunk.use_ == Use::Skip)
                    .count();
                let text = format!("HUNKS SUMMARY - Hunks: {total}, USE: {used}, SKIP: {skipped}");
                color_fprintf_ln(state.out, &state.cfg.help_color, text.as_bytes())?;
            }
        } else {
            let mut text = b"Unknown command '".to_vec();
            text.extend_from_slice(&state.answer);
            text.extend_from_slice(b"' (use '?' for help)");
            print_err(state.out, &state.cfg, &text)?;
        }
    }

    if state.cfg.auto_advance {
        apply_patch(state, idx)?;
    }
    write_bytes(state.out, b"\n")?;
    Ok(patch_update_resp)
}

fn trim_whitespace(bytes: &mut Vec<u8>) {
    let start = bytes.iter().position(|byte| !byte.is_ascii_whitespace()).unwrap_or(bytes.len());
    if start > 0 {
        bytes.drain(..start);
    }
    while bytes.last().is_some_and(|byte| byte.is_ascii_whitespace()) {
        bytes.pop();
    }
}

fn parse_unsigned(text: &[u8]) -> Option<usize> {
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

fn run_mode(
    session: &Session<'_>,
    cfg: &Config,
    mode: ModeKind,
    reset_tree: Option<Oid>,
    reset_label: Option<Vec<u8>>,
    pathspec: &Pathspec,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    if !mode.index_only() {
        let _ = session.locked_index(true, |index, worktree| {
            let _ = index.refresh(worktree, RefreshOptions::default())?;
            Ok(())
        })?;
    }
    let mut state = State {
        session,
        cfg: cfg.clone(),
        mode,
        reset_tree,
        reset_label,
        plain: Vec::new(),
        colored: Vec::new(),
        file_diff: Vec::new(),
        answer: Vec::new(),
        buf: Vec::new(),
        input,
        out,
        err,
    };
    parse_diff(&mut state, pathspec)?;

    let mut binary_count = 0usize;
    let mut i = 0usize;
    while i < state.file_diff.len() {
        if state.file_diff[i].binary && state.file_diff[i].hunk.is_empty() {
            binary_count += 1;
            i += 1;
            continue;
        }
        i = patch_update_file(&mut state, i, 0)?;
        if i == state.file_diff.len() {
            break;
        }
    }

    if !state.cfg.auto_advance {
        for index in 0..state.file_diff.len() {
            apply_patch(&mut state, index)?;
        }
    }
    let file_count = state.file_diff.len();
    if file_count == 0 {
        print_err(state.out, &state.cfg, b"No changes.")?;
    } else if binary_count == file_count {
        print_err(state.out, &state.cfg, b"Only binary files changed.")?;
    }
    Ok(0)
}

pub(crate) fn run_add_p_with_config(
    session: &Session<'_>,
    cfg: &Config,
    pathspec: &Pathspec,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32> {
    run_mode(session, cfg, ModeKind::Add, None, None, pathspec, input, out, err)
}

#[allow(clippy::too_many_arguments)]
pub fn run_add_p(
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    directory: &Path,
    prefix: &[u8],
    pathspec: &Pathspec,
    options: Options,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    let cfg = Config::load(
        environment,
        repository,
        options.context,
        options.interhunkcontext,
        options.auto_advance,
    )?;
    let session = Session::new(environment, repository, odb, directory, prefix);
    let result = run_mode(&session, &cfg, ModeKind::Add, None, None, pathspec, input, out, err)?;
    Ok(u8::from(result < 0))
}

#[allow(clippy::too_many_arguments)]
pub fn run_reset_p(
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    directory: &Path,
    prefix: &[u8],
    revision: &[u8],
    tree: &Oid,
    pathspec: &Pathspec,
    options: Options,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    let cfg = Config::load(
        environment,
        repository,
        options.context,
        options.interhunkcontext,
        options.auto_advance,
    )?;
    let session = Session::new(environment, repository, odb, directory, prefix);
    let head = revision == b"HEAD";
    let mode = if head { ModeKind::ResetHead } else { ModeKind::ResetNotHead };
    let (reset_tree, reset_label) = if head {
        (None, None)
    } else {
        (Some(*tree), Some(revision.to_vec()))
    };
    let result = run_mode(&session, &cfg, mode, reset_tree, reset_label, pathspec, input, out, err)?;
    Ok(u8::from(result < 0))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_edit(
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    directory: &Path,
    prefix: &[u8],
    pathspec: &Pathspec,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8> {
    let session = Session::new(environment, repository, odb, directory, prefix);
    let mut options = session.diff_options();
    options.output_format = diff::DIFF_FORMAT_PATCH;
    options.detect_rename = 0;
    options.context = 7;
    options.pathspec = pathspec.clone();
    options.ignore_submodule_set = true;
    options.ignore_submodules = Ignores::Dirty;
    options.finalize(odb.hash(), &repository.config)?;
    let diff_bytes = {
        let index = session.read_index()?;
        session.diff_files(&index, &mut options, false)?
    };
    let path = repository.git_dir.join("ADD_EDIT.patch");
    if let Err(error) = fs::write(&path, &diff_bytes) {
        return Err(Error::fatal(format!("could not write '{}': {}", path.display(), crate::error::errno_text(&error))));
    }
    if !launch_editor(&session, &path)? {
        let _ = fs::remove_file(&path);
        return Err(Error::fatal("editing patch failed"));
    }
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) => {
            return Err(Error::fatal(format!("could not stat '{}': {}", path.display(), crate::error::errno_text(&error))));
        }
    };
    if data.is_empty() {
        let _ = fs::remove_file(&path);
        return Err(Error::fatal("empty patch. aborted"));
    }
    let applied = session.locked_index(false, |index, worktree| {
        let check = apply_cached(
            repository,
            environment,
            odb,
            index,
            worktree,
            &data,
            true,
            false,
            true,
        )?;
        if !check {
            return Ok(false);
        }
        let ok = apply_cached(repository, environment, odb, index, worktree, &data, false, false, true)?;
        if ok {
            let _ = index.refresh(worktree, RefreshOptions::default())?;
        }
        Ok(ok)
    })?;
    let _ = fs::remove_file(&path);
    if !applied {
        let _ = out;
        let _ = err;
        return Err(Error::fatal(format!("could not apply '{}'", path.display())));
    }
    Ok(0)
}
