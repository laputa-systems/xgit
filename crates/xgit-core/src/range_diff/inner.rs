//! The diff between two normalized patches, printed by `range-diff`.
//!
//! Ported from the `patch_diff` path of upstream `range-diff.c` together with the
//! hunk-header, line and dual-color emission of `diff.c`.

use crate::attributes::Sources;
use crate::config::Config;
use crate::ctype;
use crate::diff::{self, DiffEnv, FilePair, FileSpec, Options as DiffOptions};
use crate::oid::Oid;
use crate::tree::Mode;
use crate::xdiff::{self, EmitOptions, Hunk};
use crate::{Error, Result};

const PREFIX: &[u8] = b"    ";
const REVERSE: &[u8] = b"\x1b[7m";

fn default_color(slot: &[u8]) -> &'static [u8] {
    match slot {
        b"reset" => b"\x1b[m",
        b"context" => b"",
        b"meta" => b"\x1b[1m",
        b"frag" => b"\x1b[36m",
        b"old" => b"\x1b[31m",
        b"new" => b"\x1b[32m",
        b"commit" => b"\x1b[33m",
        b"whitespace" => b"\x1b[41m",
        b"func" => b"",
        b"contextdimmed" => b"\x1b[2m",
        b"olddimmed" => b"\x1b[2;31m",
        b"newdimmed" => b"\x1b[2;32m",
        b"contextbold" => b"\x1b[1m",
        b"oldbold" => b"\x1b[1;31m",
        b"newbold" => b"\x1b[1;32m",
        _ => b"",
    }
}

/// The diff color slots, with `color.diff.<slot>` / `diff.color.<slot>` applied.
pub struct Palette {
    pub reset: Vec<u8>,
    pub context: Vec<u8>,
    pub meta: Vec<u8>,
    pub frag: Vec<u8>,
    pub old: Vec<u8>,
    pub new: Vec<u8>,
    pub commit: Vec<u8>,
    pub func: Vec<u8>,
    pub context_dimmed: Vec<u8>,
    pub old_dimmed: Vec<u8>,
    pub new_dimmed: Vec<u8>,
    pub context_bold: Vec<u8>,
    pub old_bold: Vec<u8>,
    pub new_bold: Vec<u8>,
    pub use_color: bool,
}

impl Palette {
    pub fn new(config: &Config, use_color: bool) -> Self {
        let mut palette = Palette {
            reset: Vec::new(),
            context: Vec::new(),
            meta: Vec::new(),
            frag: Vec::new(),
            old: Vec::new(),
            new: Vec::new(),
            commit: Vec::new(),
            func: Vec::new(),
            context_dimmed: Vec::new(),
            old_dimmed: Vec::new(),
            new_dimmed: Vec::new(),
            context_bold: Vec::new(),
            old_bold: Vec::new(),
            new_bold: Vec::new(),
            use_color,
        };
        if !use_color {
            return palette;
        }
        for (slot, value) in [
            (b"reset".as_slice(), &mut palette.reset),
            (b"context".as_slice(), &mut palette.context),
            (b"meta".as_slice(), &mut palette.meta),
            (b"frag".as_slice(), &mut palette.frag),
            (b"old".as_slice(), &mut palette.old),
            (b"new".as_slice(), &mut palette.new),
            (b"commit".as_slice(), &mut palette.commit),
            (b"func".as_slice(), &mut palette.func),
            (b"contextdimmed".as_slice(), &mut palette.context_dimmed),
            (b"olddimmed".as_slice(), &mut palette.old_dimmed),
            (b"newdimmed".as_slice(), &mut palette.new_dimmed),
            (b"contextbold".as_slice(), &mut palette.context_bold),
            (b"oldbold".as_slice(), &mut palette.old_bold),
            (b"newbold".as_slice(), &mut palette.new_bold),
        ] {
            *value = default_color(slot).to_vec();
            for entry in config.entries() {
                let Some(name) = entry
                    .key
                    .strip_prefix(b"color.diff.")
                    .or_else(|| entry.key.strip_prefix(b"diff.color."))
                else {
                    continue;
                };
                if name.eq_ignore_ascii_case(slot)
                    && let Some(parsed) = crate::color::parse(entry.value.as_deref().unwrap_or(b""))
                {
                    *value = parsed;
                }
            }
        }
        palette
    }
}

fn trim_trailing_space(mut text: Vec<u8>) -> Vec<u8> {
    while text.last().is_some_and(|&byte| ctype::is_space(byte)) {
        text.pop();
    }
    text
}

/// The `section_headers` funcname driver of `range-diff.c`:
/// `^ ## (.*) ##$` and `^.?@@ (.*)$`, tried in that order.
fn section_func(line: &[u8]) -> Option<Vec<u8>> {
    let mut text = line;
    if text.last() == Some(&b'\n') {
        text = &text[..text.len() - 1];
        if text.last() == Some(&b'\r') {
            text = &text[..text.len() - 1];
        }
    }
    if text.starts_with(b" ## ") && text.ends_with(b" ##") && text.len() >= 7 {
        return Some(trim_trailing_space(text[4..text.len() - 3].to_vec()));
    }
    let rest = if let Some(rest) = text.strip_prefix(b"@@ ") {
        rest
    } else if text.len() >= 4 && text[1..].starts_with(b"@@ ") {
        &text[4..]
    } else {
        return None;
    };
    Some(trim_trailing_space(rest.to_vec()))
}

fn emit_line_0(
    out: &mut Vec<u8>,
    set_sign: Option<&[u8]>,
    set: Option<&[u8]>,
    reverse: bool,
    reset: &[u8],
    first: u8,
    raw: &[u8],
    use_color: bool,
) {
    out.extend_from_slice(PREFIX);
    let mut len = raw.len();
    let has_newline = len > 0 && raw[len - 1] == b'\n';
    if has_newline {
        len -= 1;
    }
    let has_cr = len > 0 && raw[len - 1] == b'\r';
    if has_cr {
        len -= 1;
    }
    let line = &raw[..len];
    if len == 0 && first == 0 {
        if has_cr {
            out.push(b'\r');
        }
        if has_newline {
            out.push(b'\n');
        }
        return;
    }
    let reverse_written = reverse && use_color;
    if reverse_written {
        out.extend_from_slice(REVERSE);
    }
    let sign_written = set_sign.is_some();
    if let Some(color) = set_sign {
        out.extend_from_slice(color);
    }
    if first != 0 {
        out.push(first);
    }
    if len > 0 {
        if let Some(color) = set {
            if set_sign.is_some_and(|sign| sign != color) {
                out.extend_from_slice(reset);
            }
            out.extend_from_slice(color);
        }
        out.extend_from_slice(line);
    }
    if len > 0 || reverse_written || sign_written {
        out.extend_from_slice(reset);
    }
    if has_cr {
        out.push(b'\r');
    }
    if has_newline {
        out.push(b'\n');
    }
}

fn emit_hunk_header(out: &mut Vec<u8>, palette: &Palette, dual: bool, func: &[u8]) {
    out.extend_from_slice(PREFIX);
    if dual && palette.use_color {
        out.extend_from_slice(REVERSE);
    }
    out.extend_from_slice(&palette.frag);
    out.extend_from_slice(b"@@");
    out.extend_from_slice(&palette.reset);
    if !func.is_empty() {
        out.extend_from_slice(&palette.context);
        out.push(b' ');
        out.extend_from_slice(&palette.reset);
        out.extend_from_slice(&palette.func);
        out.extend_from_slice(func);
        out.extend_from_slice(&palette.reset);
    }
    out.push(b'\n');
}

fn emit_hunk(
    out: &mut Vec<u8>,
    palette: &Palette,
    dual: bool,
    indicators: [u8; 3],
    hunk: &Hunk,
) {
    emit_hunk_header(out, palette, dual, &hunk.func);
    for line in &hunk.lines {
        match line.kind {
            xdiff::LineKind::Context => {
                let first = line.text.first().copied().unwrap_or(0);
                let mut set = palette.context.as_slice();
                if dual {
                    if first == b'+' {
                        set = &palette.new;
                    } else if first == b'@' {
                        set = &palette.frag;
                    } else if first == b'-' {
                        set = &palette.old;
                    }
                }
                emit_line_0(
                    out,
                    Some(set),
                    None,
                    false,
                    &palette.reset,
                    indicators[2],
                    &line.text,
                    palette.use_color,
                );
            }
            xdiff::LineKind::Insert => {
                let first = line.text.first().copied().unwrap_or(0);
                if dual {
                    let set = if first == b'-' {
                        &palette.old_bold
                    } else if first == b'@' {
                        &palette.frag
                    } else if first == b'+' {
                        &palette.new_bold
                    } else {
                        &palette.context_bold
                    };
                    emit_line_0(
                        out,
                        Some(&palette.new),
                        Some(set),
                        true,
                        &palette.reset,
                        indicators[0],
                        &line.text,
                        palette.use_color,
                    );
                } else {
                    emit_line_0(
                        out,
                        Some(&palette.new),
                        None,
                        false,
                        &palette.reset,
                        indicators[0],
                        &line.text,
                        palette.use_color,
                    );
                }
            }
            xdiff::LineKind::Delete => {
                let first = line.text.first().copied().unwrap_or(0);
                if dual {
                    let set = if first == b'+' {
                        &palette.new_dimmed
                    } else if first == b'@' {
                        &palette.frag
                    } else if first == b'-' {
                        &palette.old_dimmed
                    } else {
                        &palette.context_dimmed
                    };
                    emit_line_0(
                        out,
                        Some(&palette.old),
                        Some(set),
                        true,
                        &palette.reset,
                        indicators[1],
                        &line.text,
                        palette.use_color,
                    );
                } else {
                    emit_line_0(
                        out,
                        Some(&palette.old),
                        None,
                        false,
                        &palette.reset,
                        indicators[1],
                        &line.text,
                        palette.use_color,
                    );
                }
            }
        }
    }
}

fn render_patch(
    options: &DiffOptions,
    palette: &Palette,
    dual: bool,
    old: &[u8],
    new: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    if options.word_diff != diff::WordDiff::None {
        return Err(Error::unsupported("--word-diff with range-diff"));
    }
    if options.color_moved != diff::ColorMoved::No {
        return Err(Error::unsupported("--color-moved with range-diff"));
    }
    let (old, new) = if options.reverse { (new, old) } else { (old, new) };
    let find = |line: &[u8]| section_func(line);
    let emit_options = EmitOptions {
        ctxlen: options.context,
        interhunkctxlen: options.interhunkcontext,
        funcnames: true,
        funccontext: options.funccontext,
        find_func: Some(&find),
    };
    let hunks = xdiff::diff_ignoring(
        old,
        new,
        options.xdl_flags,
        &emit_options,
        &options.ignore_regex,
        &options.anchors,
    );
    for hunk in &hunks {
        emit_hunk(out, palette, dual, options.output_indicators, hunk);
    }
    Ok(())
}

fn run_diff(
    options: &mut DiffOptions,
    odb: &crate::odb::Odb,
    config: &Config,
    old: &[u8],
    new: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    options.remember_content(b"a", old.to_vec(), None);
    options.remember_content(b"b", new.to_vec(), None);
    let hash = odb.hash();
    let null = Oid::null(hash);
    let mut one = FileSpec::present(b"a".to_vec(), Mode::FILE, null);
    one.oid_valid = false;
    let mut two = FileSpec::present(b"b".to_vec(), Mode::FILE, null);
    two.oid_valid = false;
    let mut pair = FilePair::new(one, two);
    pair.status = diff::STATUS_MODIFIED;
    let env = DiffEnv {
        odb,
        config,
        attributes: None,
        sources: Sources::default(),
        quote_path: true,
        ellipsis: false,
    };
    diff::flush(options, &[pair], &env, out)
}

pub fn render_inner(
    config: &Config,
    odb: &crate::odb::Odb,
    template: &DiffOptions,
    palette: &Palette,
    dual: bool,
    old: &[u8],
    new: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    let format = if template.output_format == 0 {
        diff::DIFF_FORMAT_PATCH
    } else {
        template.output_format
    };
    let stat_bits = format & !diff::DIFF_FORMAT_PATCH;
    let mut separator = false;
    if stat_bits != 0 {
        let mut options = template.clone();
        options.output_format = stat_bits;
        options.line_prefix = Vec::new();
        options.color = palette.use_color;
        let mut rendered = Vec::new();
        run_diff(&mut options, odb, config, old, new, &mut rendered)?;
        if !rendered.is_empty() {
            for line in rendered.split_inclusive(|&byte| byte == b'\n') {
                out.extend_from_slice(PREFIX);
                out.extend_from_slice(line);
            }
            separator = true;
        }
    }
    if format & diff::DIFF_FORMAT_PATCH != 0 {
        if separator {
            out.extend_from_slice(PREFIX);
            out.push(b'\n');
        }
        render_patch(template, palette, dual, old, new, out)?;
    }
    Ok(())
}
