//! `--check` output, ported from upstream `builtin_checkdiff` and `checkdiff_consume` in
//! `diff.c`.

use crate::Result;

use super::patch::side_bytes;
use super::whitespace;
use super::{DiffEnv, FilePair, Options};
use crate::xdiff;

const WS_INCOMPLETE_LINE: u32 = whitespace::WS_INCOMPLETE_LINE;
const WS_BLANK_AT_EOF: u32 = whitespace::WS_BLANK_AT_EOF;
const S_IFMT: u16 = 0o170_000;
const S_IFLNK: u16 = 0o120_000;

fn emit_error(out: &mut Vec<u8>, line_prefix: &[u8], filename: &[u8], lineno: i64, message: &[u8]) {
    out.extend_from_slice(line_prefix);
    out.extend_from_slice(filename);
    out.push(b':');
    out.extend_from_slice(lineno.to_string().as_bytes());
    out.extend_from_slice(b": ");
    out.extend_from_slice(message);
    out.extend_from_slice(b".\n");
}

/// Returns whether any check failed.
pub fn check_pair(
    options: &Options,
    pair: &FilePair,
    env: &DiffEnv<'_>,
    out: &mut Vec<u8>,
) -> Result<bool> {
    if pair.is_unmerged || pair.status == super::STATUS_UNKNOWN {
        return Ok(false);
    }
    if (pair.one.is_valid() && pair.one.mode & S_IFMT == super::patch::DIRECTORY)
        || (pair.two.is_valid() && pair.two.mode & S_IFMT == super::patch::DIRECTORY)
    {
        return Ok(false);
    }
    let data1 = if pair.one.is_valid() { side_bytes(env.odb, &pair.one)? } else { Vec::new() };
    let data2 = if pair.two.is_valid() { side_bytes(env.odb, &pair.two)? } else { Vec::new() };
    if xdiff::is_binary(&data2) {
        return Ok(false);
    }
    let filename = if pair.one.path != pair.two.path {
        pair.two.path.clone()
    } else {
        pair.one.path.clone()
    };
    let attr_path = filename.as_slice();
    let config_rule = whitespace::config_rule(env.config)?;
    let mut ws_rule = whitespace::rule_for(env.attributes, env.sources, attr_path, config_rule)?;
    if pair.two.is_valid() && pair.two.mode & S_IFMT == S_IFLNK {
        ws_rule &= !WS_INCOMPLETE_LINE;
    }
    let marker_size = whitespace::marker_size(env.attributes, env.sources, attr_path);
    let emit = xdiff::EmitOptions {
        ctxlen: 1,
        interhunkctxlen: 0,
        funcnames: false,
        funccontext: false,
        find_func: None,
    };
    let hunks = xdiff::diff(&data1, &data2, 0, &emit);
    let mut status = 0u32;
    for hunk in &hunks {
        let mut lineno = hunk.new_start as i64 - 1;
        let mut last_line_kind = 0u8;
        for line in &hunk.lines {
            let kind = match line.kind {
                xdiff::LineKind::Context => b' ',
                xdiff::LineKind::Delete => b'-',
                xdiff::LineKind::Insert => b'+',
            };
            let previous = last_line_kind;
            last_line_kind = kind;
            match kind {
                b'+' => {
                    lineno += 1;
                    if whitespace::is_conflict_marker_line(&line.text, marker_size) {
                        status |= 1;
                        emit_error(
                            out,
                            &options.line_prefix,
                            &filename,
                            lineno,
                            b"leftover conflict marker",
                        );
                    }
                    let bad = whitespace::ws_check(&line.text, ws_rule);
                    if bad != 0 {
                        status |= bad;
                        let message = whitespace::error_string(bad);
                        emit_error(
                            out,
                            &options.line_prefix,
                            &filename,
                            lineno,
                            &message,
                        );
                        out.extend_from_slice(&options.line_prefix);
                        out.push(b'+');
                        out.extend_from_slice(&line.text);
                        if line.text.last() != Some(&b'\n') {
                            // The incomplete-line message follows the unfinished line.
                            if ws_rule & WS_INCOMPLETE_LINE != 0 {
                                status |= WS_INCOMPLETE_LINE;
                                let message = whitespace::error_string(WS_INCOMPLETE_LINE);
                                emit_error(
                                    out,
                                    &options.line_prefix,
                                    &filename,
                                    lineno,
                                    &message,
                                );
                            }
                        }
                    } else if line.text.last() != Some(&b'\n') && ws_rule & WS_INCOMPLETE_LINE != 0 {
                        status |= WS_INCOMPLETE_LINE;
                        let message = whitespace::error_string(WS_INCOMPLETE_LINE);
                        emit_error(
                            out,
                            &options.line_prefix,
                            &filename,
                            lineno,
                            &message,
                        );
                    }
                }
                b' ' => {
                    lineno += 1;
                }
                b'-' => {
                    if line.text.last() != Some(&b'\n') {
                        let _ = previous;
                    }
                }
                _ => {}
            }
        }
    }
    if ws_rule & WS_BLANK_AT_EOF != 0 {
        if let Some(at) = whitespace::blank_at_eof(&data1, &data2) {
            out.extend_from_slice(&filename);
            out.push(b':');
            out.extend_from_slice(at.to_string().as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(&whitespace::error_string(WS_BLANK_AT_EOF));
            out.extend_from_slice(b".\n");
            status = 1;
        }
    }
    Ok(status != 0)
}
