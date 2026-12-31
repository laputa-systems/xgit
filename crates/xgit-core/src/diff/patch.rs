//! Patch output, ported from upstream `diff.c` (`builtin_diff`, `fill_metainfo`,
//! `emit_hunk_header`, `diff_flush_patch`).

use crate::convert::Converter;
use std::os::unix::ffi::OsStrExt as _;
use crate::object::ObjectKind;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::quote;
use std::path::Path;
use crate::run_command::{ChildProcess, Stream};
use crate::userdiff::{Funcname, TempBlob, Textconv, UserDiff};
use crate::{Error, Result};
use crate::xdiff;

use super::format::Formatting;
use super::whitespace;
use super::WordDiff;
use crate::regex::{Flags as RegexFlags, LineStart, Regex, Syntax};
use super::{
    DiffEnv, FilePair, FileSpec, Options, DEFAULT_ABBREV, DIFF_FORMAT_PATCH, SLOT_CONTEXT, SLOT_FRAGINFO,
    SLOT_FUNCINFO, SLOT_METAINFO, SLOT_NEW, SLOT_OLD, SLOT_WHITESPACE, WSEH_CONTEXT, WSEH_NEW,
    WSEH_OLD,
};

/// Start collecting moved-line records for a `--color-moved` patch flush.
pub(crate) fn begin_color_moved(options: &mut Options) {
    options.moved_state = Some(super::MovedCollector(std::rc::Rc::new(
        std::cell::RefCell::new(super::moved::MovedState::default()),
    )));
}

/// Recolor the moved lines collected since [`begin_color_moved`].
pub(crate) fn finish_color_moved(options: &mut Options, out: &mut Vec<u8>) {
    if let Some(state) = options.moved_state.take() {
        let borrowed = state.0.borrow();
        super::moved::apply(options, &borrowed, out);
    }
}

pub(crate) fn color_moved_other(options: &Options) {
    record_other(options);
}

pub const S_IFMT: u16 = 0o170_000;
pub const GITLINK: u16 = 0o160_000;
pub const DIRECTORY: u16 = 0o040_000;

fn big_file_threshold(options: &Options) -> Result<u64> {
    match options.runtime().and_then(|runtime| runtime.repository.as_ref()) {
        Some(repository) => repository.config.big_file_threshold(),
        None => Ok(crate::config::DEFAULT_BIG_FILE_THRESHOLD),
    }
}

pub fn side_bytes(options: &Options, odb: &Odb, spec: &FileSpec) -> Result<Vec<u8>> {
    if spec.mode == 0 {
        return Ok(Vec::new());
    }
    if spec.mode & S_IFMT == GITLINK {
        let mut text = b"Subproject commit ".to_vec();
        text.extend_from_slice(spec.oid.to_string().as_bytes());
        text.push(b'\n');
        return Ok(text);
    }
    // Upstream `diff_filespec_is_binary` marks blobs above `core.bigFileThreshold` binary
    // without reading them. A compact stand-in keeps binary detection true without
    // allocating the declared size; `side_size` reports the blob's real size.
    if options.output_format & DIFF_FORMAT_PATCH == 0
        && !spec.oid.is_null()
        && let Some(info) = odb.info(&spec.oid)?
        && info.kind == ObjectKind::Blob
        && info.size > big_file_threshold(options)?
    {
        let raw = spec.oid.as_raw();
        let mut data = vec![0u8; 1 + raw.len()];
        data[1..].copy_from_slice(raw);
        return Ok(data);
    }
    if !spec.oid.is_null()
        && let Some(object) = odb.read(&spec.oid)?
    {
        if object.kind != ObjectKind::Blob {
            return Err(Error::fatal(format!("unable to read blob object {}", spec.oid)));
        }
        return Ok(object.data);
    }
    if let Some(content) = options.content_of(&spec.path) {
        return Ok(content.to_vec());
    }
    // A tree entry may carry a null oid; only a side without a valid oid has worktree content.
    if !spec.oid_valid
        && let Some(runtime) = options.runtime()
        && let Some(repository) = &runtime.repository
        && let Some(root) = &repository.work_tree
    {
        let path = root.join(std::ffi::OsStr::from_bytes(&spec.path));
        if let Ok(metadata) = std::fs::symlink_metadata(&path) {
            let raw = if metadata.file_type().is_symlink() {
                std::fs::read_link(&path)
                    .map(|target| target.as_os_str().as_bytes().to_vec())
                    .unwrap_or_default()
            } else {
                std::fs::read(&path).unwrap_or_default()
            };
            let converter = Converter::load(
                &runtime.environment,
                &repository.config,
                Some(repository),
                &runtime.notices,
            )?;
            let sources = crate::attributes::Sources {
                repository: Some(repository),
                odb: Some(odb),
                index: None,
            };
            return converter.convert_to_git(
                sources,
                &spec.path,
                raw,
                crate::index::Storage::HashOnly,
            );
        }
    }
    Err(Error::fatal(format!("unable to read blob object {}", spec.oid)))
}

/// The byte size of a side, including blobs too large to materialise. Upstream uses the
/// object size for those without loading content (binary diffstat and dirstat).
pub fn side_size(options: &Options, odb: &Odb, spec: &FileSpec) -> Result<u64> {
    if spec.mode & S_IFMT != GITLINK
        && options.output_format & DIFF_FORMAT_PATCH == 0
        && !spec.oid.is_null()
        && let Some(info) = odb.info(&spec.oid)?
        && info.kind == ObjectKind::Blob
        && info.size > big_file_threshold(options)?
    {
        return Ok(info.size);
    }
    Ok(side_bytes(options, odb, spec)?.len() as u64)
}

pub(crate) fn side_bytes_for(
    options: &Options,
    odb: &Odb,
    spec: &FileSpec,
    dirty_submodule: u8,
) -> Result<Vec<u8>> {
    let mut data = side_bytes(options, odb, spec)?;
    if dirty_submodule != 0 && spec.mode & S_IFMT == GITLINK {
        if data.last() == Some(&b'\n') {
            let at = data.len() - 1;
            data.splice(at..at, b"-dirty".iter().copied());
        } else {
            data.extend_from_slice(b"-dirty");
        }
    }
    Ok(data)
}

pub(crate) fn quote_two(prefix: &[u8], path: &[u8], quote_path: bool) -> Vec<u8> {
    let mut qp = Vec::new();
    quote::quote_c_style(prefix, quote_path, &mut qp);
    let mut qpath = Vec::new();
    quote::quote_c_style(path, quote_path, &mut qpath);
    let needs = qp.starts_with(b"\"") || qpath.starts_with(b"\"");
    if !needs {
        let mut out = prefix.to_vec();
        out.extend_from_slice(path);
        return out;
    }
    let inner = |q: &[u8]| -> Vec<u8> {
        if q.len() >= 2 && q.first() == Some(&b'"') && q.last() == Some(&b'"') {
            q[1..q.len() - 1].to_vec()
        } else {
            q.to_vec()
        }
    };
    let mut out = Vec::new();
    out.push(b'"');
    out.extend_from_slice(&inner(&qp));
    out.extend_from_slice(&inner(&qpath));
    out.push(b'"');
    out
}

fn quoted(name: &[u8], quote_path: bool) -> Vec<u8> {
    let mut out = Vec::new();
    quote::quote_c_style(name, quote_path, &mut out);
    out
}

fn strip_leading_slash(path: &[u8]) -> &[u8] {
    path.strip_prefix(b"/").unwrap_or(path)
}

/// The metadata message `fill_metainfo` builds before `diff --git`. Returns `(msg, must_show_header)`.
fn metainfo(
    options: &Options,
    pair: &FilePair,
    env: &DiffEnv<'_>,
    userdiff: &UserDiff,
) -> Result<(Vec<u8>, bool)> {
    let odb = env.odb;
    let quote_path = env.quote_path;
    let mut msg = Vec::new();
    let mut must_show_header = true;
    let name_a = &pair.one.path;
    let name_b = &pair.two.path;
    let meta = options.slot(SLOT_METAINFO);
    let reset = options.reset();
    let meta_line = |msg: &mut Vec<u8>, body: &[u8]| {
        msg.extend_from_slice(&options.line_prefix);
        msg.extend_from_slice(meta);
        msg.extend_from_slice(body);
        msg.extend_from_slice(reset);
        msg.push(b'\n');
    };
    match pair.status {
        super::STATUS_COPIED => {
            meta_line(&mut msg, format!("similarity index {}%", pair.similarity_index()).as_bytes());
            let mut line = b"copy from ".to_vec();
            line.extend_from_slice(&quoted(name_a, quote_path));
            meta_line(&mut msg, &line);
            let mut line = b"copy to ".to_vec();
            line.extend_from_slice(&quoted(name_b, quote_path));
            meta_line(&mut msg, &line);
        }
        super::STATUS_RENAMED => {
            meta_line(&mut msg, format!("similarity index {}%", pair.similarity_index()).as_bytes());
            let mut line = b"rename from ".to_vec();
            line.extend_from_slice(&quoted(name_a, quote_path));
            meta_line(&mut msg, &line);
            let mut line = b"rename to ".to_vec();
            line.extend_from_slice(&quoted(name_b, quote_path));
            meta_line(&mut msg, &line);
        }
        super::STATUS_MODIFIED if pair.score != 0 => {
            meta_line(
                &mut msg,
                format!("dissimilarity index {}%", pair.similarity_index()).as_bytes(),
            );
        }
        super::STATUS_MODIFIED => {
            must_show_header = false;
        }
        _ => {
            must_show_header = false;
        }
    }
    if let Some(headers) = options
        .additional_path_headers
        .as_ref()
        .and_then(|headers| headers.get(name_a))
    {
        for header in headers {
            let mut rest = header.as_slice();
            while !rest.is_empty() {
                let (line, newline) = match rest.iter().position(|&byte| byte == b'\n') {
                    Some(at) => (&rest[..at], true),
                    None => (rest, false),
                };
                meta_line(&mut msg, line);
                if !newline {
                    break;
                }
                rest = &rest[line.len() + 1..];
            }
        }
        must_show_header = true;
    }
    if pair.one.oid != pair.two.oid {
        let hex_len = pair.one.oid.kind().hex_len();
        let mut abbrev = if options.abbrev != 0 { options.abbrev } else { DEFAULT_ABBREV };
        if options.full_index {
            abbrev = hex_len;
        }
        if options.binary {
            // Upstream fills the mmfile without `check_binary`, so only the driver or a NUL
            // in the first 8000 bytes makes a side binary; the size threshold is not applied.
            let side_is_binary = |spec: &FileSpec| -> Result<bool> {
                let Ok(data) = side_bytes(options, odb, spec) else {
                    return Ok(false);
                };
                match driver_for(userdiff, env, spec)?.binary {
                    Some(binary) => Ok(binary),
                    None => Ok(spec.is_valid() && xdiff::is_binary(&data)),
                }
            };
            if side_is_binary(&pair.one)? || side_is_binary(&pair.two)? {
                abbrev = hex_len;
            }
        }
        let formatting = Formatting::new(options, odb, quote_path, false);
        let mut line = b"index ".to_vec();
        line.extend_from_slice(&formatting.abbrev_oid(&pair.one.oid, abbrev)?);
        line.extend_from_slice(b"..");
        line.extend_from_slice(&formatting.abbrev_oid(&pair.two.oid, abbrev)?);
        if pair.one.mode == pair.two.mode {
            line.extend_from_slice(format!(" {:06o}", pair.one.mode).as_bytes());
        }
        meta_line(&mut msg, &line);
    }
    Ok((msg, must_show_header))
}

pub(super) fn prefixes(options: &Options) -> (Vec<u8>, Vec<u8>) {
    if options.reverse {
        (options.dst_prefix.clone(), options.src_prefix.clone())
    } else {
        (options.src_prefix.clone(), options.dst_prefix.clone())
    }
}

const EN85: &[u8; 85] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

fn encode_85(out: &mut Vec<u8>, mut data: &[u8]) {
    while !data.is_empty() {
        let mut acc: u32 = 0;
        let mut taken = 0usize;
        for shift in [24u32, 16, 8, 0] {
            if taken < data.len() {
                acc |= u32::from(data[taken]) << shift;
                taken += 1;
            }
        }
        data = &data[taken..];
        let mut buf = [0u8; 5];
        for slot in (0..5).rev() {
            buf[slot] = EN85[(acc % 85) as usize];
            acc /= 85;
        }
        out.extend_from_slice(&buf);
    }
}

fn deflate(data: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Write as _;
    let mut writer = crate::zlib::Writer::new(Vec::new(), -1);
    writer.write_all(data)?;
    writer.finish()
}

fn emit_binary_body(options: &Options, one: &[u8], two: &[u8], out: &mut Vec<u8>) {
    let compressed = match deflate(two) {
        Ok(bytes) => bytes,
        Err(_) => return,
    };
    out.extend_from_slice(&options.line_prefix);
    out.extend_from_slice(format!("literal {}\n", two.len()).as_bytes());
    let mut at = 0usize;
    while at < compressed.len() {
        let bytes = (compressed.len() - at).min(52);
        let header = if bytes <= 26 {
            b'A' + (bytes as u8) - 1
        } else {
            b'a' + (bytes as u8) - 26 - 1
        };
        out.extend_from_slice(&options.line_prefix);
        out.push(header);
        encode_85(out, &compressed[at..at + bytes]);
        out.push(b'\n');
        at += bytes;
    }
    out.extend_from_slice(&options.line_prefix);
    out.push(b'\n');
    let _ = one;
}

fn rewrite_count(out: &mut Vec<u8>, count: usize) {
    match count {
        0 => out.extend_from_slice(b"0,0"),
        1 => out.push(b'1'),
        _ => out.extend_from_slice(format!("1,{count}").as_bytes()),
    }
}

fn count_lines(data: &[u8]) -> usize {
    if data.is_empty() {
        return 0;
    }
    let mut count = data.iter().filter(|&&byte| byte == b'\n').count();
    if data.last() != Some(&b'\n') {
        count += 1;
    }
    count
}

/// Upstream `emit_line_0`: `set_sign` colors the leading marker, `set` the rest, and `reset`
/// ends any colored run.
#[allow(clippy::too_many_arguments)]
fn emit_line_0(
    options: &Options,
    out: &mut Vec<u8>,
    set_sign: Option<&[u8]>,
    set: Option<&[u8]>,
    reverse: bool,
    reset: &[u8],
    first: Option<u8>,
    line: &[u8],
) {
    out.extend_from_slice(&options.line_prefix);
    let mut len = line.len();
    let has_newline = len > 0 && line[len - 1] == b'\n';
    if has_newline {
        len -= 1;
    }
    let has_cr = len > 0 && line[len - 1] == b'\r';
    if has_cr {
        len -= 1;
    }
    let mut needs_reset = false;
    if len == 0 && first.is_none() {
        if has_cr {
            out.push(b'\r');
        }
        if has_newline {
            out.push(b'\n');
        }
        return;
    }
    if reverse && options.want_color() {
        out.extend_from_slice(b"\x1b[7m");
    }
    if let Some(sign) = set_sign {
        out.extend_from_slice(sign);
        needs_reset = true;
    } else if reverse && options.want_color() {
        needs_reset = true;
    }
    if let Some(ch) = first {
        out.push(ch);
    }
    if len > 0 {
        if let Some(set) = set {
            if let Some(sign) = set_sign
                && sign != set
            {
                out.extend_from_slice(reset);
            }
            out.extend_from_slice(set);
        }
        out.extend_from_slice(&line[..len]);
        needs_reset = true;
    }
    if needs_reset {
        out.extend_from_slice(reset);
    }
    if has_cr {
        out.push(b'\r');
    }
    if has_newline {
        out.push(b'\n');
    }
}

/// Upstream `emit_line`.
pub(super) fn emit_line(options: &Options, out: &mut Vec<u8>, set: &[u8], reset: &[u8], line: &[u8]) {
    emit_line_0(options, out, Some(set), None, false, reset, None, line);
}

/// Records a symbol that breaks a moved-line block.
pub(super) fn record_other(options: &Options) {
    if let Some(state) = &options.moved_state {
        state.0.borrow_mut().other();
    }
}

fn record_symbol(
    options: &Options,
    plus: bool,
    content: &[u8],
    range: (usize, usize),
    ws_rule: u32,
) {
    let Some(state) = &options.moved_state else { return };
    let slot = if plus { SLOT_NEW } else { SLOT_OLD };
    state.0.borrow_mut().line(plus, content, range, slot, ws_rule);
}

/// Upstream `emit_line_ws_markup`: a hunk line with its marker, coloring whitespace errors when
/// the line's kind is highlighted.
#[allow(clippy::too_many_arguments)]
fn emit_markup(
    options: &Options,
    ws_rule: u32,
    out: &mut Vec<u8>,
    set: &[u8],
    sign: Option<u8>,
    line: &[u8],
    highlight: u32,
    blank_at_eof: bool,
) {
    let reset = options.reset();
    let mut ws: &[u8] = b"";
    if options.ws_error_highlight & highlight != 0 {
        let color = options.slot(SLOT_WHITESPACE);
        if !color.is_empty() {
            ws = color;
        }
    }
    if ws.is_empty() {
        emit_line_0(options, out, Some(set), None, false, reset, sign, line);
    } else if blank_at_eof {
        emit_line_0(options, out, Some(ws), None, false, reset, sign, line);
    } else {
        emit_line_0(options, out, Some(set), None, false, reset, sign, b"");
        whitespace::ws_check_emit(line, ws_rule, out, set, reset, ws);
    }
}

fn with_newline(text: &[u8]) -> Option<Vec<u8>> {
    if text.last() == Some(&b'\n') {
        return None;
    }
    let mut line = text.to_vec();
    line.push(b'\n');
    Some(line)
}

fn incomplete_marker(options: &Options, ws_rule: u32, highlight: u32, out: &mut Vec<u8>) {
    let set = if ws_rule & whitespace::WS_INCOMPLETE_LINE != 0
        && options.ws_error_highlight & highlight != 0
    {
        options.slot(SLOT_WHITESPACE)
    } else {
        options.slot(SLOT_CONTEXT)
    };
    let reset = options.reset();
    emit_line(options, out, set, reset, b"\\ No newline at end of file\n");
}

fn emit_rewrite_lines(
    options: &Options,
    ws_rule: u32,
    out: &mut Vec<u8>,
    old: bool,
    data: &[u8],
) {
    let mut start = 0usize;
    while start < data.len() {
        let end = data[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(data.len(), |offset| start + offset + 1);
        let line = &data[start..end];
        let missing_newline = line.last() != Some(&b'\n');
        let padded = with_newline(line);
        let line = padded.as_deref().unwrap_or(line);
        if old {
            emit_markup(
                options,
                ws_rule,
                out,
                options.slot(SLOT_OLD),
                Some(b'-'),
                line,
                WSEH_OLD,
                false,
            );
        } else {
            emit_markup(
                options,
                ws_rule,
                out,
                options.slot(SLOT_NEW),
                Some(b'+'),
                line,
                WSEH_NEW,
                false,
            );
        }
        if missing_newline {
            incomplete_marker(options, ws_rule, if old { WSEH_OLD } else { WSEH_NEW }, out);
        }
        start = end;
    }
}

fn emit_filepair_lines(
    options: &Options,
    out: &mut Vec<u8>,
    minus: &[u8],
    plus: &[u8],
) {
    let meta = options.slot(SLOT_METAINFO);
    let reset = options.reset();
    for (marker, name) in [(&b"--- "[..], minus), (&b"+++ "[..], plus)] {
        out.extend_from_slice(&options.line_prefix);
        out.extend_from_slice(meta);
        out.extend_from_slice(marker);
        out.extend_from_slice(name);
        out.extend_from_slice(reset);
        if name.contains(&b' ') {
            out.push(b'\t');
        }
        out.push(b'\n');
    }
}

/// Upstream `sane_truncate_line`: the length of the longest prefix of `line` made of complete
/// UTF-8 characters. Upstream `pick_one_utf8_char` also refuses the two noncharacters.
fn sane_truncate_line(line: &[u8]) -> usize {
    let valid = match std::str::from_utf8(line) {
        Ok(_) => line.len(),
        Err(error) => error.valid_up_to(),
    };
    let prefix = &line[..valid];
    for (at, &byte) in prefix.iter().enumerate() {
        if byte == 0xef
            && prefix.get(at + 1) == Some(&0xbf)
            && prefix.get(at + 2).is_some_and(|&next| next & 0xfe == 0xbe)
        {
            return at;
        }
    }
    valid
}

/// Upstream `xdl_format_hunk_hdr` followed by `fn_out_consume`'s `sane_truncate_line` and
/// `emit_hunk_header`.
fn hunk_header_text(
    options: &Options,
    hunk: &xdiff::Hunk,
    out: &mut Vec<u8>,
    always_counts: bool,
) {
    let mut raw = Vec::new();
    raw.extend_from_slice(b"@@ -");
    raw.extend_from_slice(hunk.old_start.to_string().as_bytes());
    if always_counts || hunk.old_count != 1 {
        raw.extend_from_slice(format!(",{}", hunk.old_count).as_bytes());
    }
    raw.extend_from_slice(b" +");
    raw.extend_from_slice(hunk.new_start.to_string().as_bytes());
    if always_counts || hunk.new_count != 1 {
        raw.extend_from_slice(format!(",{}", hunk.new_count).as_bytes());
    }
    raw.extend_from_slice(b" @@");
    let header_end = raw.len();
    if !hunk.func.is_empty() {
        raw.push(b' ');
        // Upstream `xdl_format_hunk_hdr` formats into `char buf[128]`, keeping one byte for
        // the newline; the line-range path uses a strbuf instead.
        let room = if always_counts { hunk.func.len() } else { 127usize.saturating_sub(raw.len()) };
        raw.extend_from_slice(&hunk.func[..hunk.func.len().min(room)]);
    }
    raw.push(b'\n');
    let org_len = sane_truncate_line(&raw);
    let mut len = org_len;
    for i in 1..3 {
        if let Some(at) = len.checked_sub(i)
            && matches!(raw[at], b'\r' | b'\n')
        {
            len -= 1;
        }
    }
    let frag = options.slot(SLOT_FRAGINFO);
    let context = options.slot(SLOT_CONTEXT);
    let func_info = options.slot(SLOT_FUNCINFO);
    let reset = options.reset();
    out.extend_from_slice(&options.line_prefix);
    out.extend_from_slice(frag);
    out.extend_from_slice(&raw[..header_end]);
    out.extend_from_slice(reset);
    let mut blank_end = header_end;
    while blank_end < len && matches!(raw[blank_end], b' ' | b'\t') {
        blank_end += 1;
    }
    if blank_end > header_end {
        out.extend_from_slice(context);
        out.extend_from_slice(&raw[header_end..blank_end]);
        out.extend_from_slice(reset);
    }
    if blank_end < len {
        out.extend_from_slice(func_info);
        out.extend_from_slice(&raw[blank_end..len]);
        out.extend_from_slice(reset);
    }
    out.extend_from_slice(&raw[len..org_len]);
    if out.last() != Some(&b'\n') {
        out.push(b'\n');
    }
}

#[derive(Clone, Debug)]
struct StyleElem {
    prefix: &'static [u8],
    suffix: &'static [u8],
    color: Vec<u8>,
}

#[derive(Clone, Debug)]
struct WordStyle {
    new_word: StyleElem,
    old_word: StyleElem,
    ctx: StyleElem,
    newline: &'static [u8],
}

fn word_style(options: &Options) -> WordStyle {
    let (new_p, new_s, old_p, old_s, ctx_p, ctx_s, newline): (&[u8], &[u8], &[u8], &[u8], &[u8], &[u8], &[u8]) =
        match options.word_diff {
            WordDiff::Porcelain => (b"+", b"\n", b"-", b"\n", b" ", b"\n", b"~\n"),
            WordDiff::Plain => (b"{+", b"+}", b"[-", b"-]", b"", b"", b"\n"),
            WordDiff::Color | WordDiff::None => (b"", b"", b"", b"", b"", b"", b"\n"),
        };
    let color = |slot: usize| -> Vec<u8> {
        if options.want_color() { options.slot(slot).to_vec() } else { Vec::new() }
    };
    WordStyle {
        new_word: StyleElem { prefix: new_p, suffix: new_s, color: color(SLOT_NEW) },
        old_word: StyleElem { prefix: old_p, suffix: old_s, color: color(SLOT_OLD) },
        ctx: StyleElem { prefix: ctx_p, suffix: ctx_s, color: color(SLOT_CONTEXT) },
        newline,
    }
}

/// Upstream `fn_out_diff_words_write_helper`: one segment of word-diff text in `elem`'s style.
fn wd_write_helper(
    options: &Options,
    newline: &[u8],
    elem: &StyleElem,
    out: &mut Vec<u8>,
    data: &[u8],
) {
    let mut sb = Vec::new();
    let mut buf = data;
    let mut print = false;
    while !buf.is_empty() {
        if print {
            sb.extend_from_slice(&options.line_prefix);
        }
        let p = buf.iter().position(|&byte| byte == b'\n');
        let end = p.unwrap_or(buf.len());
        if end != 0 {
            let reset = !elem.color.is_empty();
            if reset {
                sb.extend_from_slice(&elem.color);
            }
            sb.extend_from_slice(elem.prefix);
            sb.extend_from_slice(&buf[..end]);
            sb.extend_from_slice(elem.suffix);
            if reset {
                sb.extend_from_slice(super::GIT_COLOR_RESET);
            }
        }
        let Some(p) = p else { break };
        sb.extend_from_slice(newline);
        buf = &buf[p + 1..];
        print = true;
        if !buf.is_empty() {
            out.extend_from_slice(&sb);
            sb.clear();
        }
    }
    if !sb.is_empty() {
        out.extend_from_slice(&sb);
    }
}

/// Upstream `find_word_boundaries`. `None` when no word starts at or after `begin`.
fn find_word_boundaries(
    text: &[u8],
    regex: Option<&Regex>,
    mut begin: usize,
) -> Option<(usize, usize)> {
    if let Some(regex) = regex {
        while begin < text.len() {
            let found = regex.find(&text[begin..], LineStart::Yes).ok().flatten();
            let Some(found) = found else { return None };
            let matched_begin = begin + found.start;
            let matched_end = begin + found.end;
            let line_break = text[matched_begin..matched_end]
                .iter()
                .position(|&byte| byte == b'\n')
                .map(|at| matched_begin + at);
            let end = line_break.unwrap_or(matched_end);
            begin = matched_begin;
            if begin == end {
                begin += 1;
            } else if begin > end {
                return None;
            } else {
                return Some((begin, end));
            }
        }
    }
    while begin < text.len() && xdiff_space(text[begin]) {
        begin += 1;
    }
    if begin >= text.len() {
        return None;
    }
    let mut end = begin + 1;
    while end < text.len() && !xdiff_space(text[end]) {
        end += 1;
    }
    Some((begin, end))
}

fn xdiff_space(byte: u8) -> bool {
    crate::ctype::is_space(byte)
}

/// Upstream `diff_words_fill`: the word list as records, and where each word sits in `text`.
/// Entry 0 is the empty word before the text.
fn diff_words_fill(text: &[u8], regex: Option<&Regex>) -> (Vec<u8>, Vec<(usize, usize)>) {
    let mut out = Vec::new();
    let mut orig = vec![(0usize, 0usize)];
    let mut at = 0usize;
    while at < text.len() {
        let Some((begin, end)) = find_word_boundaries(text, regex, at) else { break };
        orig.push((begin, end));
        out.extend_from_slice(&text[begin..end]);
        out.push(b'\n');
        at = end;
    }
    (out, orig)
}

struct WordDiffState<'a> {
    options: &'a Options,
    style: WordStyle,
    regex: Option<Regex>,
    minus: Vec<u8>,
    plus: Vec<u8>,
    current_plus: usize,
    last_minus: usize,
}

impl<'a> WordDiffState<'a> {
    fn new(options: &'a Options, regex: Option<&Regex>) -> Self {
        Self {
            options,
            style: word_style(options),
            regex: regex.cloned(),
            minus: Vec::new(),
            plus: Vec::new(),
            current_plus: 0,
            last_minus: 0,
        }
    }

    fn graph_prefix(&self) -> bool {
        (self.last_minus == 0 && self.current_plus == 0)
            || (self.current_plus > 0 && self.plus[self.current_plus - 1] == b'\n')
    }

    #[allow(clippy::too_many_arguments)]
    fn aux(
        &mut self,
        out: &mut Vec<u8>,
        minus_first: usize,
        minus_len: usize,
        plus_first: usize,
        plus_len: usize,
        minus_orig: &[(usize, usize)],
        plus_orig: &[(usize, usize)],
    ) {
        let (minus_begin, minus_end) = if minus_len > 0 {
            (minus_orig[minus_first].0, minus_orig[minus_first + minus_len - 1].1)
        } else {
            let end = minus_orig[minus_first].1;
            (end, end)
        };
        let (plus_begin, plus_end) = if plus_len > 0 {
            (plus_orig[plus_first].0, plus_orig[plus_first + plus_len - 1].1)
        } else {
            let end = plus_orig[plus_first].1;
            (end, end)
        };
        if self.graph_prefix() {
            out.extend_from_slice(&self.options.line_prefix);
        }
        if self.current_plus != plus_begin {
            let ctx = self.style.ctx.clone();
            wd_write_helper(
                self.options,
                self.style.newline,
                &ctx,
                out,
                &self.plus[self.current_plus..plus_begin],
            );
        }
        if minus_begin != minus_end {
            let old = self.style.old_word.clone();
            wd_write_helper(
                self.options,
                self.style.newline,
                &old,
                out,
                &self.minus[minus_begin..minus_end],
            );
        }
        if plus_begin != plus_end {
            let new = self.style.new_word.clone();
            wd_write_helper(
                self.options,
                self.style.newline,
                &new,
                out,
                &self.plus[plus_begin..plus_end],
            );
        }
        self.current_plus = plus_end;
        self.last_minus = minus_first;
    }

    /// Upstream `diff_words_show`: shows the words gathered since the last context line.
    fn show(&mut self, out: &mut Vec<u8>) {
        if self.plus.is_empty() && self.minus.is_empty() {
            return;
        }
        if self.plus.is_empty() {
            out.extend_from_slice(&self.options.line_prefix);
            let old = self.style.old_word.clone();
            wd_write_helper(self.options, self.style.newline, &old, out, &self.minus);
            self.minus.clear();
            return;
        }
        self.current_plus = 0;
        self.last_minus = 0;
        let (minus_words, minus_orig) = diff_words_fill(&self.minus, self.regex.as_ref());
        let (plus_words, plus_orig) = diff_words_fill(&self.plus, self.regex.as_ref());
        let emit = xdiff::EmitOptions {
            ctxlen: 0,
            interhunkctxlen: 0,
            funcnames: false,
            funccontext: false,
            find_func: None,
        };
        let hunks = xdiff::diff(&minus_words, &plus_words, 0, &emit);
        for hunk in &hunks {
            self.aux(
                out,
                hunk.old_start,
                hunk.old_count,
                hunk.new_start,
                hunk.new_count,
                &minus_orig,
                &plus_orig,
            );
        }
        if self.current_plus != self.plus.len() {
            if self.graph_prefix() {
                out.extend_from_slice(&self.options.line_prefix);
            }
            let ctx = self.style.ctx.clone();
            wd_write_helper(
                self.options,
                self.style.newline,
                &ctx,
                out,
                &self.plus[self.current_plus..],
            );
        }
        self.minus.clear();
        self.plus.clear();
    }
}

/// The word-splitting regex a pair uses: the option, then the drivers of each side, then the
/// configuration. Upstream `init_diff_words_data`.
fn word_regex_for(
    options: &Options,
    env: &DiffEnv<'_>,
    userdiff: &UserDiff,
    one: &FileSpec,
    two: &FileSpec,
) -> Result<Option<Regex>> {
    let mut chosen = options.word_regex.clone();
    if chosen.is_none() {
        for side in [one, two] {
            if !side.is_valid() {
                continue;
            }
            let driver = driver_for(userdiff, env, side)?;
            if driver.word_regex.is_some() {
                chosen = driver.word_regex;
                break;
            }
        }
    }
    if chosen.is_none() {
        chosen = options.word_regex_config.clone();
    }
    let Some(pattern) = chosen else { return Ok(None) };
    let flags = RegexFlags { ignore_case: false, newline: true, utf8: false };
    match Regex::compile(&pattern, Syntax::Extended, flags) {
        Ok(regex) => Ok(Some(regex)),
        Err(_) => {
            let mut text = b"invalid regular expression: ".to_vec();
            text.extend_from_slice(&pattern);
            Err(Error::Fatal(text))
        }
    }
}

/// Upstream `GIT_DIFF_OPTS`: `--unified=<n>` or `-u<n>` changes the context length.
fn env_context(options: &Options) -> Option<usize> {
    let environment = options.environment()?;
    let value = environment.get("GIT_DIFF_OPTS")?;
    let bytes = value.as_bytes();
    let rest = bytes
        .strip_prefix(b"--unified=")
        .or_else(|| bytes.strip_prefix(b"-u"))?;
    let end = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    Some(
        std::str::from_utf8(&rest[..end])
            .ok()
            .and_then(|text| text.parse::<usize>().ok())
            .unwrap_or(0),
    )
}

fn ws_blank_line(line: &[u8]) -> bool {
    line.iter().all(|&byte| crate::ctype::is_space(byte))
}

/// Upstream `count_trailing_blank`.
fn count_trailing_blank(data: &[u8]) -> usize {
    if data.is_empty() {
        return 0;
    }
    let mut ptr = data.len() as isize - 1;
    if data[ptr as usize] == b'\n' {
        ptr -= 1;
    }
    let mut count = 0usize;
    while ptr > 0 {
        let mut prev_eol = ptr;
        while prev_eol >= 0 {
            if data[prev_eol as usize] == b'\n' {
                break;
            }
            prev_eol -= 1;
        }
        let start = (prev_eol + 1) as usize;
        let end = (ptr + 1) as usize;
        if start > end || !ws_blank_line(&data[start..end]) {
            break;
        }
        count += 1;
        ptr = prev_eol - 1;
    }
    count
}

/// Upstream `check_blank_at_eof`: the pre- and post-image thresholds from which added blank
/// lines are new blank lines at EOF.
fn blank_at_eof_thresholds(data1: &[u8], data2: &[u8]) -> Option<(i64, i64)> {
    let l1 = count_trailing_blank(data1);
    let l2 = count_trailing_blank(data2);
    if l2 <= l1 {
        return None;
    }
    let pre = (count_lines(data1) as i64 - l1 as i64) + 1;
    let post = (count_lines(data2) as i64 - l2 as i64) + 1;
    Some((pre, post))
}

/// Upstream `line_range_line_fn` and `line_range_hunk_fn`: clip xdiff hunks to the
/// tracked line ranges of the post-image. `hunks` were produced with an inflated context
/// length so all changes inside a range are grouped together.
fn clip_hunks(hunks: Vec<xdiff::Hunk>, ranges: &[(i64, i64)]) -> Vec<xdiff::Hunk> {
    struct Clipper<'a> {
        ranges: &'a [(i64, i64)],
        cur_range: usize,
        lno_pre: i64,
        lno_post: i64,
        func: Vec<u8>,
        rhunk_active: bool,
        rhunk_has_changes: bool,
        rhunk_old_begin: i64,
        rhunk_old_count: i64,
        rhunk_new_begin: i64,
        rhunk_new_count: i64,
        rhunk_lines: Vec<xdiff::HunkLine>,
        pending_rm: Vec<xdiff::HunkLine>,
        pending_rm_count: i64,
        pending_rm_pre_begin: i64,
        out: Vec<xdiff::Hunk>,
    }

    impl Clipper<'_> {
        fn discard_pending(&mut self) {
            self.pending_rm.clear();
            self.pending_rm_count = 0;
        }

        fn flush_rhunk(&mut self) {
            if !self.rhunk_active {
                return;
            }
            if self.pending_rm_count > 0 {
                self.rhunk_lines.append(&mut self.pending_rm);
                self.rhunk_old_count += self.pending_rm_count;
                self.rhunk_has_changes = true;
                self.pending_rm_count = 0;
            }
            if !self.rhunk_has_changes {
                self.rhunk_active = false;
                self.rhunk_lines.clear();
                return;
            }
            self.out.push(xdiff::Hunk {
                old_start: self.rhunk_old_begin as usize,
                old_count: self.rhunk_old_count as usize,
                new_start: self.rhunk_new_begin as usize,
                new_count: self.rhunk_new_count as usize,
                func: self.func.clone(),
                lines: std::mem::take(&mut self.rhunk_lines),
            });
            self.rhunk_active = false;
            self.rhunk_lines.clear();
        }
    }

    let mut clipper = Clipper {
        ranges,
        cur_range: 0,
        lno_pre: 0,
        lno_post: 0,
        func: Vec::new(),
        rhunk_active: false,
        rhunk_has_changes: false,
        rhunk_old_begin: 0,
        rhunk_old_count: 0,
        rhunk_new_begin: 0,
        rhunk_new_count: 0,
        rhunk_lines: Vec::new(),
        pending_rm: Vec::new(),
        pending_rm_count: 0,
        pending_rm_pre_begin: 0,
        out: Vec::new(),
    };
    for hunk in hunks {
        clipper.lno_post = hunk.new_start as i64;
        clipper.lno_pre = hunk.old_start as i64;
        clipper.func = hunk.func.clone();
        for line in hunk.lines {
            match line.kind {
                xdiff::LineKind::Delete => {
                    if clipper.pending_rm_count == 0 {
                        clipper.pending_rm_pre_begin = clipper.lno_pre;
                    }
                    clipper.lno_pre += 1;
                    clipper.pending_rm.push(line);
                    clipper.pending_rm_count += 1;
                }
                xdiff::LineKind::Context | xdiff::LineKind::Insert => {
                    let lno_0 = clipper.lno_post - 1;
                    let cur_pre = clipper.lno_pre;
                    clipper.lno_post += 1;
                    if line.kind == xdiff::LineKind::Context {
                        clipper.lno_pre += 1;
                    }
                    while clipper.cur_range < clipper.ranges.len()
                        && lno_0 >= clipper.ranges[clipper.cur_range].1
                    {
                        if clipper.rhunk_active {
                            clipper.flush_rhunk();
                        }
                        clipper.discard_pending();
                        clipper.cur_range += 1;
                    }
                    if clipper.cur_range >= clipper.ranges.len() {
                        clipper.discard_pending();
                        continue;
                    }
                    let (start, _end) = clipper.ranges[clipper.cur_range];
                    if lno_0 < start {
                        clipper.discard_pending();
                        continue;
                    }
                    if !clipper.rhunk_active {
                        clipper.rhunk_active = true;
                        clipper.rhunk_has_changes = false;
                        clipper.rhunk_new_begin = lno_0 + 1;
                        clipper.rhunk_old_begin = if clipper.pending_rm_count > 0 {
                            clipper.pending_rm_pre_begin
                        } else {
                            cur_pre
                        };
                        clipper.rhunk_old_count = 0;
                        clipper.rhunk_new_count = 0;
                        clipper.rhunk_lines.clear();
                    }
                    if clipper.pending_rm_count > 0 {
                        clipper.rhunk_lines.append(&mut clipper.pending_rm);
                        clipper.rhunk_old_count += clipper.pending_rm_count;
                        clipper.rhunk_has_changes = true;
                        clipper.pending_rm_count = 0;
                    }
                    let is_insert = line.kind == xdiff::LineKind::Insert;
                    clipper.rhunk_lines.push(line);
                    clipper.rhunk_new_count += 1;
                    if is_insert {
                        clipper.rhunk_has_changes = true;
                    } else {
                        clipper.rhunk_old_count += 1;
                    }
                }
            }
        }
    }
    clipper.flush_rhunk();
    clipper.out
}

#[allow(clippy::too_many_arguments)]
fn emit_text_diff(
    options: &Options,
    xdl_flags: u32,
    ws_rule: u32,
    funcname: Option<&Funcname>,
    word_regex: Option<&Regex>,
    data1: &[u8],
    data2: &[u8],
    lbl0: &[u8],
    lbl1: &[u8],
    base: usize,
    out: &mut Vec<u8>,
    line_ranges: Option<&[(i64, i64)]>,
) -> Result<bool> {
    let find = |line: &[u8]| funcname.and_then(|funcname| funcname.find(line));
    let mut ctxlen = env_context(options).unwrap_or(options.context);
    if let Some(ranges) = line_ranges {
        let max_span = ranges
            .iter()
            .map(|&(start, end)| (end - start).max(0) as usize)
            .max()
            .unwrap_or(0);
        if max_span > ctxlen {
            ctxlen = max_span;
        }
    }
    let emit_options = xdiff::EmitOptions {
        ctxlen,
        interhunkctxlen: options.interhunkcontext,
        funcnames: true,
        funccontext: options.funccontext,
        find_func: funcname.map(|_| &find as &dyn Fn(&[u8]) -> Option<Vec<u8>>),
    };
    let mut hunks = xdiff::diff_ignoring(
        data1,
        data2,
        xdl_flags,
        &emit_options,
        &options.ignore_regex,
        &options.anchors,
    );
    if let Some(ranges) = line_ranges {
        hunks = clip_hunks(hunks, ranges);
    }
    if hunks.is_empty() {
        return Ok(false);
    }
    record_other(options);
    emit_filepair_lines(options, out, lbl0, lbl1);
    let mut words = (options.word_diff != WordDiff::None)
        .then(|| WordDiffState::new(options, word_regex));
    let eof_thresholds = if ws_rule & whitespace::WS_BLANK_AT_EOF != 0 {
        blank_at_eof_thresholds(data1, data2)
    } else {
        None
    };
    for hunk in &hunks {
        if let Some(state) = &mut words {
            state.show(out);
        }
        record_other(options);
        hunk_header_text(options, hunk, out, line_ranges.is_some());
        let mut lno_pre = hunk.old_start as i64;
        let mut lno_post = hunk.new_start as i64;
        for line in &hunk.lines {
            let missing_newline = line.text.last() != Some(&b'\n');
            let padded = with_newline(&line.text);
            let text = padded.as_deref().unwrap_or(&line.text);
            if let Some(state) = &mut words {
                match line.kind {
                    xdiff::LineKind::Delete => {
                        state.minus.extend_from_slice(text);
                        continue;
                    }
                    xdiff::LineKind::Insert => {
                        state.plus.extend_from_slice(text);
                        continue;
                    }
                    xdiff::LineKind::Context => {
                        state.show(out);
                        let set = options.slot(SLOT_CONTEXT);
                        let reset = options.reset();
                        if options.word_diff == WordDiff::Porcelain {
                            let mut with_sign = Vec::with_capacity(text.len() + 1);
                            with_sign.push(b' ');
                            with_sign.extend_from_slice(text);
                            emit_line(options, out, set, reset, &with_sign);
                            out.extend_from_slice(b"~\n");
                        } else {
                            emit_line(options, out, set, reset, text);
                        }
                        record_other(options);
                        continue;
                    }
                }
            }
            let (set, sign, highlight) = match line.kind {
                xdiff::LineKind::Context => {
                    (options.slot(SLOT_CONTEXT), options.output_indicators[2], WSEH_CONTEXT)
                }
                xdiff::LineKind::Delete => {
                    (options.slot(SLOT_OLD), options.output_indicators[1], WSEH_OLD)
                }
                xdiff::LineKind::Insert => {
                    (options.slot(SLOT_NEW), options.output_indicators[0], WSEH_NEW)
                }
            };
            let mut blank_at_eof = false;
            match line.kind {
                xdiff::LineKind::Context => {
                    lno_pre += 1;
                    lno_post += 1;
                }
                xdiff::LineKind::Delete => lno_pre += 1,
                xdiff::LineKind::Insert => {
                    lno_post += 1;
                    if let Some((pre, post)) = eof_thresholds
                        && pre <= lno_pre
                        && post <= lno_post
                        && ws_blank_line(&line.text)
                    {
                        blank_at_eof = true;
                    }
                }
            }
            let first = if options.suppress_blank_empty
                && line.kind == xdiff::LineKind::Context
                && text == b"\n"
            {
                None
            } else {
                Some(sign)
            };
            let line_start = out.len() + base;
            emit_markup(options, ws_rule, out, set, first, text, highlight, blank_at_eof);
            let line_end = out.len() + base;
            match line.kind {
                xdiff::LineKind::Insert => {
                    record_symbol(options, true, text, (line_start, line_end), ws_rule);
                }
                xdiff::LineKind::Delete => {
                    record_symbol(options, false, text, (line_start, line_end), ws_rule);
                }
                xdiff::LineKind::Context => record_other(options),
            }
            if missing_newline {
                incomplete_marker(options, ws_rule, highlight, out);
                record_other(options);
            }
        }
    }
    if let Some(state) = &mut words {
        state.show(out);
    }
    Ok(true)
}

/// The diff algorithm a pair uses: the attribute's driver algorithm unless an explicit
/// `--diff-algorithm` won. Upstream `run_diff_cmd`'s `set_diff_algorithm`.
fn pair_xdl_flags(
    options: &Options,
    env: &DiffEnv<'_>,
    userdiff: &UserDiff,
    one: &FileSpec,
) -> Result<u32> {
    driver_algorithm_flags(options, env, userdiff, &one.path)
}

pub(crate) fn driver_algorithm_flags(
    options: &Options,
    env: &DiffEnv<'_>,
    userdiff: &UserDiff,
    path: &[u8],
) -> Result<u32> {
    let mut flags = options.xdl_flags;
    if options.ignore_driver_algorithm {
        return Ok(flags);
    }
    let driver = match env.attributes {
        Some(attributes) => userdiff.find_by_path(attributes, env.sources, path)?,
        None => None,
    };
    let Some(algorithm) = driver.and_then(|driver| driver.algorithm) else {
        return Ok(flags);
    };
    let value = if algorithm.eq_ignore_ascii_case(b"myers")
        || algorithm.eq_ignore_ascii_case(b"default")
    {
        Some(0)
    } else if algorithm.eq_ignore_ascii_case(b"minimal") {
        Some(crate::xdiff::XDF_NEED_MINIMAL)
    } else if algorithm.eq_ignore_ascii_case(b"patience") {
        Some(crate::xdiff::XDF_PATIENCE_DIFF)
    } else if algorithm.eq_ignore_ascii_case(b"histogram") {
        Some(crate::xdiff::XDF_HISTOGRAM_DIFF)
    } else {
        None
    };
    if let Some(value) = value {
        flags &= !crate::xdiff::XDF_DIFF_ALGORITHM_MASK;
        flags |= value;
    }
    Ok(flags)
}

/// Upstream `diff_filespec_load_driver` for one side of a pair.
fn driver_for<'u>(
    userdiff: &'u UserDiff,
    env: &DiffEnv<'_>,
    spec: &FileSpec,
) -> Result<crate::userdiff::Driver> {
    match env.attributes {
        Some(attributes) => userdiff.load_driver(attributes, env.sources, &spec.path, spec.mode),
        None => Ok(userdiff.find_by_name(b"default").unwrap_or_default()),
    }
}

/// Whether a side is binary: the driver's `binary` setting when it has one, else a NUL in the
/// first 8000 bytes.
fn filespec_is_binary(
    env: &DiffEnv<'_>,
    userdiff: &UserDiff,
    spec: &FileSpec,
    data: &[u8],
) -> Result<bool> {
    if !spec.is_valid() {
        return Ok(false);
    }
    let driver = driver_for(userdiff, env, spec)?;
    match driver.binary {
        Some(binary) => Ok(binary),
        None => super::is_binary_data(env, data),
    }
}

/// Upstream `fill_textconv`: replaces `data` with what the path's textconv command prints, and
/// says whether it ran. Only a regular file is converted.
fn apply_textconv(
    options: &Options,
    env: &DiffEnv<'_>,
    userdiff: &UserDiff,
    spec: &FileSpec,
    data: &mut Vec<u8>,
) -> Result<bool> {
    if !options.allow_textconv || !spec.is_valid() || spec.mode & S_IFMT != 0o100_000 {
        return Ok(false);
    }
    let (Some(attributes), Some(environment)) = (env.attributes, options.environment()) else {
        return Ok(false);
    };
    let notices = env.odb.notices();
    let converter = Converter::load(environment, env.config, env.sources.repository, notices)?;
    let context = Textconv {
        attributes,
        sources: env.sources,
        environment,
        converter: &converter,
        notices,
    };
    let Some(converted) =
        userdiff.textconv_oid_valid(&context, &spec.path, spec.oid, spec.oid_valid, data)?
    else {
        return Ok(false);
    };
    *data = converted;
    Ok(true)
}

/// The hunk header pattern of whichever side has one. Upstream `diff_funcname_pattern`.
fn funcname_for(
    env: &DiffEnv<'_>,
    userdiff: &UserDiff,
    one: &FileSpec,
    two: &FileSpec,
) -> Result<Option<Funcname>> {
    let mut spec = None;
    for side in [one, two] {
        if !side.is_valid() {
            continue;
        }
        let driver = driver_for(userdiff, env, side)?;
        if let Some(pattern) = driver.funcname {
            spec = Some(pattern);
            break;
        }
    }
    match spec {
        Some(pattern) => Ok(Some(Funcname::compile(&pattern)?)),
        None => Ok(None),
    }
}

/// The external diff command that applies to `path`, if any. Upstream `external_diff`,
/// `run_diff_cmd`'s driver check and `GIT_EXTERNAL_DIFF`.
fn external_program(
    options: &Options,
    env: &DiffEnv<'_>,
    userdiff: &UserDiff,
    path: &[u8],
) -> Result<Option<(Vec<u8>, bool)>> {
    if !options.allow_external {
        return Ok(None);
    }
    if let Some(attributes) = env.attributes
        && let Some(driver) = userdiff.find_by_path(attributes, env.sources, path)?
        && let Some(command) = driver.command
    {
        return Ok(Some((command, driver.trust_exit_code)));
    }
    if let Some(environment) = options.environment()
        && let Some(command) = environment.get("GIT_EXTERNAL_DIFF")
    {
        let trust = environment.flag("GIT_EXTERNAL_DIFF_TRUST_EXIT_CODE", false)?;
        return Ok(Some((command.as_bytes().to_vec(), trust)));
    }
    if let Some(command) = &options.external_command {
        return Ok(Some((command.clone(), options.external_trust_exit_code)));
    }
    Ok(None)
}

/// Upstream `prepare_temp_file`: what an external diff program reads for one side.
fn external_side(
    options: &Options,
    env: &DiffEnv<'_>,
    spec: &FileSpec,
    temps: &mut Vec<TempBlob>,
) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    if !spec.is_valid() {
        return Ok((b"/dev/null".to_vec(), b".".to_vec(), b".".to_vec()));
    }
    let hash = spec.oid.kind();
    let null = Oid::null(hash);
    let hex = if spec.oid_valid { spec.oid } else { null };
    let mode = format!("{:06o}", spec.mode).into_bytes();
    let gitlink = spec.mode & S_IFMT == 0o160_000;
    if !gitlink && !spec.oid_valid {
        let path_bytes = match (&options.prefix, options.relative_name && options.prefix_length > 0) {
            (Some(prefix), true) => {
                let mut joined = prefix.clone();
                if joined.last() != Some(&b'/') {
                    joined.push(b'/');
                }
                joined.extend_from_slice(&spec.path);
                joined
            }
            _ => spec.path.clone(),
        };
        let path = Path::new(std::ffi::OsStr::from_bytes(&path_bytes));
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((b"/dev/null".to_vec(), b".".to_vec(), b".".to_vec()));
            }
            Err(error) => return Err(Error::io("stat", path, &error)),
        };
        if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(path).map_err(|error| Error::io("readlink", path, &error))?;
            let data = target.as_os_str().as_bytes();
            let oid = if spec.oid_valid { spec.oid } else { null };
            let mode_bits = if spec.oid_valid { spec.mode } else { 0o120_000 };
            let blob = make_temp_blob(options, env, &spec.path, data, oid, temps)?;
            return Ok((blob, hex.to_string().into_bytes(), format!("{:06o}", mode_bits).into_bytes()));
        }
        return Ok((path_bytes, hex.to_string().into_bytes(), mode));
    }
    let data = side_bytes(options, env.odb, spec)?;
    let blob = make_temp_blob(options, env, &spec.path, &data, hex, temps)?;
    Ok((blob, hex.to_string().into_bytes(), mode))
}

fn make_temp_blob(
    options: &Options,
    env: &DiffEnv<'_>,
    path: &[u8],
    data: &[u8],
    oid: Oid,
    temps: &mut Vec<TempBlob>,
) -> Result<Vec<u8>> {
    let (Some(attributes), Some(environment)) = (env.attributes, options.environment()) else {
        return Err(Error::fatal(format!("cannot create temp-file for {}", String::from_utf8_lossy(path))));
    };
    let _ = attributes;
    let notices = env.odb.notices();
    let converter = Converter::load(environment, env.config, env.sources.repository, notices)?;
    let blob = TempBlob::create(environment, &converter, env.sources, path, data, oid)?;
    let bytes = blob.path().as_os_str().as_bytes().to_vec();
    temps.push(blob);
    Ok(bytes)
}

/// Upstream `run_external_diff`.
#[allow(clippy::too_many_arguments)]
fn run_external_diff(
    options: &mut Options,
    env: &DiffEnv<'_>,
    command: &[u8],
    trust_exit_code: bool,
    name: &[u8],
    other: Option<&[u8]>,
    pair: &FilePair,
    xfrm_msg: Option<&[u8]>,
    out: &mut Vec<u8>,
) -> Result<bool> {
    let suppressed = options.quick || options.output_format & super::DIFF_FORMAT_NO_OUTPUT != 0;
    if !trust_exit_code && suppressed {
        return Ok(true);
    }
    let mut temps = Vec::new();
    let (path1, hex1, mode1) = external_side(options, env, &pair.one, &mut temps)?;
    let (path2, hex2, mode2) = external_side(options, env, &pair.two, &mut temps)?;
    options.diff_path_counter += 1;
    let environment = options.environment();
    let Some(environment) = environment else {
        return Err(Error::fatal(format!(
            "external diff cannot run without an environment"
        )));
    };
    let mut child_environment = environment.clone();
    child_environment.set("GIT_DIFF_PATH_COUNTER", options.diff_path_counter.to_string());
    child_environment.set("GIT_DIFF_PATH_TOTAL", options.diff_path_total.to_string());
    let mut arguments: Vec<std::ffi::OsString> = Vec::new();
    arguments.push(std::ffi::OsString::from(std::ffi::OsStr::from_bytes(command)));
    arguments.push(std::ffi::OsString::from(std::ffi::OsStr::from_bytes(name)));
    for (path, hex, mode) in [(&path1, &hex1, &mode1), (&path2, &hex2, &mode2)] {
        arguments.push(std::ffi::OsString::from(std::ffi::OsStr::from_bytes(path)));
        arguments.push(std::ffi::OsString::from(std::ffi::OsStr::from_bytes(hex)));
        arguments.push(std::ffi::OsString::from(std::ffi::OsStr::from_bytes(mode)));
    }
    if let Some(other) = other {
        arguments.push(std::ffi::OsString::from(std::ffi::OsStr::from_bytes(other)));
        if let Some(msg) = xfrm_msg {
            arguments.push(std::ffi::OsString::from(std::ffi::OsStr::from_bytes(msg)));
        }
    }
    let process = ChildProcess {
        shell: true,
        stdout: Stream::Pipe,
        ..ChildProcess::new(&child_environment, arguments)
    };
    let mut child = process.start(env.odb.notices()).map_err(|error| {
        Error::Fatal(format!("cannot run external diff: {error}").into_bytes())
    })?;
    let exchange = child.exchange(b"");
    let status = child.finish();
    let rc = status;
    if !suppressed && !exchange.output.is_empty() {
        out.extend_from_slice(&exchange.output);
    }
    drop(temps);
    if !trust_exit_code && rc == 0 {
        Ok(true)
    } else if trust_exit_code && rc == 0 {
        Ok(false)
    } else if trust_exit_code && rc == 1 {
        Ok(true)
    } else {
        let mut text = b"external diff died, stopping at ".to_vec();
        text.extend_from_slice(name);
        Err(Error::Fatal(text))
    }
}

/// Emits one file pair as a patch. Returns whether `found_changes` should be set.
pub fn process_pair(
    options: &mut Options,
    pair: &FilePair,
    env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
) -> Result<bool> {
    process_pair_impl(options, pair, env, out, None)
}

/// Like [`process_pair`], emitting only hunks that touch the given 0-based half-open
/// line ranges of the post-image, as upstream `line_ranges` does for `-L`.
pub(crate) fn process_pair_ranged(
    options: &mut Options,
    pair: &FilePair,
    env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
    line_ranges: &[(i64, i64)],
) -> Result<bool> {
    process_pair_impl(options, pair, env, out, Some(line_ranges))
}

fn process_pair_impl(
    options: &mut Options,
    pair: &FilePair,
    env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
    line_ranges: Option<&[(i64, i64)]>,
) -> Result<bool> {
    let original = pair;
    let mut filled;
    let pair = if pair.one.is_valid() && !pair.one.oid_valid
        || pair.two.is_valid() && !pair.two.oid_valid
    {
        filled = pair.clone();
        for side in [&mut filled.one, &mut filled.two] {
            if side.is_valid()
                && !side.oid_valid
                && let Some(oid) = options.content_oids.get(&side.path).copied()
                && !oid.is_null()
            {
                side.oid = oid;
                side.oid_valid = true;
            }
        }
        &filled
    } else {
        pair
    };
    let odb = env.odb;
    let quote_path = env.quote_path;
    let one = &pair.one;
    let two = &pair.two;
    if (one.is_valid() && one.mode & S_IFMT == DIRECTORY)
        || (two.is_valid() && two.mode & S_IFMT == DIRECTORY)
    {
        return Ok(false);
    }
    let loaded;
    let userdiff = match options.runtime() {
        Some(runtime) => &runtime.userdiff,
        None => {
            loaded = UserDiff::load(env.config)?;
            &loaded
        }
    };
    let attr_path = if one.is_valid() { &one.path } else { &two.path };
    if let Some((command, trust)) = external_program(options, env, userdiff, attr_path)? {
        let name = one.path.clone();
        let other = (two.path != one.path).then(|| two.path.clone());
        let xfrm = if other.is_some() {
            let mut plain = options.clone();
            plain.color = false;
            let (msg, _) = metainfo(&plain, pair, env, userdiff)?;
            (!msg.is_empty()).then_some(msg)
        } else {
            None
        };
        return run_external_diff(
            options,
            env,
            &command,
            trust,
            &name,
            other.as_deref(),
            original,
            xfrm.as_deref(),
            out,
        );
    }
    if one.is_valid()
        && two.is_valid()
        && (one.mode ^ two.mode) & S_IFMT != 0
    {
        let hash = one.oid.kind();
        let mut delete = pair.clone();
        delete.two = FileSpec::absent(two.path.clone(), hash);
        delete.status = super::STATUS_DELETED;
        delete.score = 0;
        delete.renamed_pair = false;
        let mut add = pair.clone();
        add.one = FileSpec::absent(one.path.clone(), hash);
        add.status = super::STATUS_ADDED;
        add.score = 0;
        add.renamed_pair = false;
        let first = process_pair_impl(options, &delete, env, out, line_ranges)?;
        let second = process_pair_impl(options, &add, env, out, line_ranges)?;
        return Ok(first || second);
    }
    if (options.submodule_log || options.submodule_diff)
        && super::submodule::is_submodule_pair(options, pair)
    {
        if options.submodule_log {
            super::submodule::log(options, env, pair, out)?;
        } else {
            super::submodule::inline_diff(options, env, pair, out)?;
        }
        return Ok(true);
    }
    let (msg, mut must_show_header) = metainfo(options, pair, env, userdiff)?;
    let (a_prefix, b_prefix) = prefixes(options);
    let name_a = if one.is_valid() { &one.path } else { &two.path };
    let name_b = if two.is_valid() { &two.path } else { &one.path };
    let a_one = quote_two(&a_prefix, strip_leading_slash(name_a), quote_path);
    let b_two = quote_two(&b_prefix, strip_leading_slash(name_b), quote_path);
    let phoney = !one.is_valid() && !two.is_valid() && !pair.is_unmerged;
    let lbl0 = if one.is_valid() || phoney { a_one.clone() } else { b"/dev/null".to_vec() };
    let lbl1 = if two.is_valid() || phoney { b_two.clone() } else { b"/dev/null".to_vec() };

    let meta = options.slot(SLOT_METAINFO);
    let reset = options.reset();
    let mut header = Vec::new();
    let meta_line = |header: &mut Vec<u8>, body: &[u8]| {
        header.extend_from_slice(&options.line_prefix);
        header.extend_from_slice(meta);
        header.extend_from_slice(body);
        header.extend_from_slice(reset);
        header.push(b'\n');
    };
    let mut diff_line = b"diff --git ".to_vec();
    diff_line.extend_from_slice(&a_one);
    diff_line.push(b' ');
    diff_line.extend_from_slice(&b_two);
    meta_line(&mut header, &diff_line);

    let mut found_changes = false;
    if lbl0.first() == Some(&b'/') {
        meta_line(&mut header, format!("new file mode {:06o}", two.mode).as_bytes());
        header.extend_from_slice(&msg);
        found_changes = true;
        must_show_header = true;
    } else if lbl1.first() == Some(&b'/') {
        meta_line(&mut header, format!("deleted file mode {:06o}", one.mode).as_bytes());
        header.extend_from_slice(&msg);
        found_changes = true;
        must_show_header = true;
    } else {
        if one.mode != two.mode {
            meta_line(&mut header, format!("old mode {:06o}", one.mode).as_bytes());
            meta_line(&mut header, format!("new mode {:06o}", two.mode).as_bytes());
            found_changes = true;
            must_show_header = true;
        }
        header.extend_from_slice(&msg);
        if (one.mode ^ two.mode) & S_IFMT != 0 {
            return Ok(found_changes);
        }
    }

    let mut data1 = side_bytes_for(options, odb, one, pair.one_dirty_submodule)?;
    let mut data2 = side_bytes_for(options, odb, two, pair.two_dirty_submodule)?;
    if options.irreversible_delete && lbl1.first() == Some(&b'/') {
        out.extend_from_slice(&header);
        return Ok(found_changes);
    }
    let converted1 = apply_textconv(options, env, userdiff, one, &mut data1)?;
    let converted2 = apply_textconv(options, env, userdiff, two, &mut data2)?;
    let binary1 = !converted1 && filespec_is_binary(env, userdiff, one, &data1)?;
    let binary2 = !converted2 && filespec_is_binary(env, userdiff, two, &data2)?;
    let binary = !options.text && (binary1 || binary2);
    let funcname = funcname_for(env, userdiff, one, two)?;
    let xdl_flags = pair_xdl_flags(options, env, userdiff, one)?;
    let word_regex = if options.word_diff != WordDiff::None {
        word_regex_for(options, env, userdiff, one, two)?
    } else {
        None
    };
    let whitespace_path = if two.is_valid() { &two.path } else { &one.path };
    let config_rule = whitespace::config_rule(env.config)?;
    let mut ws_rule =
        whitespace::rule_for(env.attributes, env.sources, whitespace_path, config_rule)?;
    if two.is_valid() && two.mode & S_IFMT == 0o120_000 {
        ws_rule &= !whitespace::WS_INCOMPLETE_LINE;
    }

    let complete_rewrite = pair.status == super::STATUS_MODIFIED && pair.score != 0;

    if binary {
        let mut header_written = false;
        if must_show_header {
            out.extend_from_slice(&header);
            header_written = true;
        }
        if data1 == data2 {
            return Ok(found_changes);
        }
        if !header_written {
            out.extend_from_slice(&header);
        }
        if options.binary {
            out.extend_from_slice(&options.line_prefix);
            out.extend_from_slice(b"GIT binary patch\n");
            emit_binary_body(options, &data1, &data2, out);
            emit_binary_body(options, &data2, &data1, out);
            return Ok(true);
        }
        out.extend_from_slice(&options.line_prefix);
        out.extend_from_slice(b"Binary files ");
        out.extend_from_slice(&lbl0);
        out.extend_from_slice(b" and ");
        out.extend_from_slice(&lbl1);
        out.extend_from_slice(b" differ\n");
        return Ok(true);
    }

    if complete_rewrite {
        if must_show_header {
            out.extend_from_slice(&header);
        }
        emit_filepair_lines(options, out, &lbl0, &lbl1);
        let mut rewrite = Vec::new();
        rewrite.extend_from_slice(b"@@ -");
        rewrite_count(&mut rewrite, count_lines(&data1));
        rewrite.extend_from_slice(b" +");
        rewrite_count(&mut rewrite, count_lines(&data2));
        rewrite.extend_from_slice(b" @@\n");
        emit_line(options, out, options.slot(SLOT_FRAGINFO), reset, &rewrite);
        emit_rewrite_lines(options, ws_rule, out, true, &data1);
        emit_rewrite_lines(options, ws_rule, out, false, &data2);
        return Ok(true);
    }

    let mut pending = Vec::new();
    let emitted = {
        let mut body = Vec::new();
        let result = emit_text_diff(
            options,
            xdl_flags,
            ws_rule,
            funcname.as_ref(),
            word_regex.as_ref(),
            &data1,
            &data2,
            &lbl0,
            &lbl1,
            out.len() + header.len(),
            &mut body,
            line_ranges,
        )?;
        if result {
            pending.extend_from_slice(&body);
        }
        result
    };
    if emitted {
        out.extend_from_slice(&header);
        out.extend_from_slice(&pending);
        return Ok(true);
    }
    if must_show_header {
        out.extend_from_slice(&header);
        return Ok(true);
    }
    if found_changes {
        out.extend_from_slice(&header);
    }
    Ok(found_changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_attribute_makes_metainfo_index_full_length() {
        use crate::attributes::{Attributes, Sources};
        use crate::object::ObjectKind;
        use crate::oid::HashKind;
        use crate::tree::Mode;
        let fixture = crate::odb::tests::Fixture::new("diff-metainfo-binary", HashKind::Sha1);
        let old = fixture.put(ObjectKind::Blob, b"ab cd\n");
        let new = fixture.put(ObjectKind::Blob, b"ab cd\nb\n");
        std::fs::write(fixture.root().join(".gitattributes"), b"foo binary\n").unwrap();
        let attributes = Attributes::load(
            &fixture.environment,
            &fixture.repository.config,
            Some(fixture.root()),
            Some(&fixture.repository.common_dir),
        )
        .unwrap();
        let odb = fixture.odb();
        let config = &fixture.repository.config;
        let env = DiffEnv {
            odb: &odb,
            config,
            attributes: Some(&attributes),
            sources: Sources {
                repository: Some(&fixture.repository),
                odb: Some(&odb),
                index: None,
            },
            quote_path: true,
            ellipsis: false,
        };
        let userdiff = UserDiff::load(config).unwrap();
        let mut options = Options::new();
        options.binary = true;
        let pair = FilePair::new(
            FileSpec::present(b"foo".to_vec(), Mode::from_bits(0o100644), old),
            FileSpec::present(b"foo".to_vec(), Mode::from_bits(0o100644), new),
        );
        let (msg, _) = metainfo(&options, &pair, &env, &userdiff).unwrap();
        let expected = format!("index {old}..{new} 100644\n");
        assert!(String::from_utf8_lossy(&msg).contains(&expected), "{msg:?}");
    }

    #[test]
    fn binary_body_lines_carry_the_line_prefix() {
        let mut options = Options::new();
        options.line_prefix = b"XL ".to_vec();
        let mut out = Vec::new();
        emit_binary_body(&options, b"", b"binary data", &mut out);
        let lines: Vec<&[u8]> = out.split_inclusive(|&byte| byte == b'\n').collect();
        assert!(lines.len() >= 3);
        for line in lines {
            assert!(line.starts_with(b"XL "), "missing prefix on {line:?}");
        }
        assert!(out.ends_with(b"XL \n"));
    }

    #[test]
    fn hunk_header_funcname_ends_on_a_utf8_boundary() {
        let n = "日本語".as_bytes();
        let mut func = b"L  ".to_vec();
        for _ in 0..13 {
            func.extend_from_slice(n);
        }
        func.truncate(80);
        let hunk = xdiff::Hunk {
            old_start: 13,
            old_count: 7,
            new_start: 13,
            new_count: 7,
            func,
            lines: Vec::new(),
        };
        let mut out = Vec::new();
        hunk_header_text(&Options::new(), &hunk, &mut out, false);
        let mut expected = b"@@ -13,7 +13,7 @@ L  ".to_vec();
        for _ in 0..8 {
            expected.extend_from_slice(n);
        }
        expected.extend_from_slice("日".as_bytes());
        expected.push(b'\n');
        assert_eq!(out, expected);
    }

    #[test]
    fn sane_truncate_line_stops_before_invalid_utf8() {
        assert_eq!(sane_truncate_line(b"ab\xe6\x97\xa5\xe6\x9c"), 5);
        assert_eq!(sane_truncate_line(b"ab\xffcd"), 2);
        assert_eq!(sane_truncate_line(b"ab\xc0\xaf"), 2);
        assert_eq!(sane_truncate_line(b"\xed\xa0\x80"), 0);
        assert_eq!(sane_truncate_line(b"ab\xef\xbf\xbe"), 2);
        assert_eq!(sane_truncate_line("日本語".as_bytes()), 9);
    }

    #[test]
    fn output_indicators_replace_the_default_markers() {
        let mut options = Options::new();
        options.output_indicators = [b'>', b'<', b'#'];
        let mut out = Vec::new();
        let emitted = emit_text_diff(
            &options,
            0,
            0,
            None,
            None,
            b"one\ntwo\nthree\n",
            b"one\nTWO\nthree\nfour\n",
            b"a/f",
            b"b/f",
            0,
            &mut out,
            None,
        )
        .unwrap();
        assert!(emitted);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\n#one\n"), "{text}");
        assert!(text.contains("\n<two\n"), "{text}");
        assert!(text.contains("\n>TWO\n"), "{text}");
        assert!(text.contains("\n#three\n"), "{text}");
        assert!(text.contains("\n>four\n"), "{text}");
    }
}
