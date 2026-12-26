//! Parsing of the common diff options, matching upstream `diff_opt_parse`.

use crate::number;
use crate::{Error, Result};

use super::{
    Filter, Options, Pickaxe, PickaxeKind, DEFAULT_BREAK_SCORE, DEFAULT_RENAME_SCORE,
    DIFF_FORMAT_CHECKDIFF, DIFF_FORMAT_DIFFSTAT, DIFF_FORMAT_DIRSTAT, DIFF_FORMAT_NAME,
    DIFF_FORMAT_NAME_STATUS,
    DIFF_FORMAT_NO_OUTPUT, DIFF_FORMAT_NUMSTAT, DIFF_FORMAT_PATCH, DIFF_FORMAT_RAW,
    DIFF_FORMAT_SHORTSTAT, DIFF_FORMAT_SUMMARY, MAX_SCORE,
};

pub enum ShortOutcome {
    Consumed { took_rest: bool, consumed_next: bool },
}

fn bad_value(name: &str, value: &[u8]) -> Error {
    let mut text = format!("option `{name}' expects a numerical value: ");
    text.push_str(&String::from_utf8_lossy(value));
    Error::Failed { message: text.into_bytes(), status: 129 }
}

fn parse_unsigned_value(value: &[u8]) -> Option<u64> {
    if value.is_empty() || !value[0].is_ascii_digit() {
        return None;
    }
    let mut end = 0usize;
    while end < value.len() && value[end].is_ascii_digit() {
        end += 1;
    }
    let mut number: u64 = value[..end]
        .iter()
        .try_fold(0u64, |acc, &byte| acc.checked_mul(10)?.checked_add(u64::from(byte - b'0')))?;
    if end < value.len() {
        let factor = match value[end] {
            b'k' | b'K' => 1024u64,
            b'm' | b'M' => 1024 * 1024,
            b'g' | b'G' => 1024 * 1024 * 1024,
            _ => return None,
        };
        if end + 1 != value.len() {
            return None;
        }
        number = number.checked_mul(factor)?;
    }
    Some(number)
}

fn parse_uint(name: &str, value: &[u8]) -> Result<u64> {
    if value.is_empty() || !value.iter().all(|byte| byte.is_ascii_digit()) {
        return Err(bad_value(name, value));
    }
    let mut out: u64 = 0;
    for &byte in value {
        out = out
            .checked_mul(10)
            .and_then(|v| v.checked_add(u64::from(byte - b'0')))
            .ok_or_else(|| bad_value(name, value))?;
    }
    Ok(out)
}

fn parse_int(name: &str, value: &[u8]) -> Result<i64> {
    let (number, used) = number::leading_decimal(value).ok_or_else(|| bad_value(name, value))?;
    if used != value.len() || value.first().is_some_and(|byte| number::is_blank(*byte)) {
        return Err(bad_value(name, value));
    }
    Ok(number)
}

fn parse_score(text: &[u8]) -> (i32, &[u8]) {
    let mut num: i64 = 0;
    let mut scale: i64 = 1;
    let mut dot = false;
    let mut at = 0usize;
    while at < text.len() {
        let ch = text[at];
        if !dot && ch == b'.' {
            scale = 1;
            dot = true;
        } else if ch == b'%' {
            scale = if dot { scale * 100 } else { 100 };
            at += 1;
            break;
        } else if ch.is_ascii_digit() {
            if scale < 100_000 {
                scale *= 10;
                num = num * 10 + i64::from(ch - b'0');
            }
        } else {
            break;
        }
        at += 1;
    }
    let score = if num >= scale { MAX_SCORE } else { (MAX_SCORE as i64 * num / scale) as i32 };
    (score, &text[at..])
}

fn enable_patch(options: &mut Options) {
    options.output_format &= !DIFF_FORMAT_NO_OUTPUT;
    options.output_format |= DIFF_FORMAT_PATCH;
}

fn add_format(options: &mut Options, bits: u32) {
    options.output_format &= !DIFF_FORMAT_NO_OUTPUT;
    options.output_format |= bits;
}

fn value_for<'a>(
    name: &str,
    value: Option<&'a [u8]>,
    next: Option<&'a [u8]>,
) -> Result<(&'a [u8], bool)> {
    match (value, next) {
        (Some(value), _) => Ok((value, false)),
        (None, Some(next)) => Ok((next, true)),
        (None, None) => {
            let text = format!("error: option `{name}' requires a value").into_bytes();
            Err(Error::Failed { message: text, status: 129 })
        }
    }
}

fn parse_filter(options: &mut Options, arg: &[u8]) -> Result<()> {
    let mut filter = options.filter.unwrap_or(Filter { include: 0, exclude: 0 });
    for &ch in arg {
        let (negate, letter) = if ch.is_ascii_lowercase() {
            (true, ch.to_ascii_uppercase())
        } else {
            (false, ch)
        };
        let bit = crate::diffcore::filter_bit(letter);
        if bit == 0 || !letter.is_ascii_uppercase() {
            let mut text = b"error: unknown change class '".to_vec();
            text.push(arg.iter().find(|&&c| c == ch).copied().unwrap_or(ch));
            text.extend_from_slice(b"' in --diff-filter=");
            text.extend_from_slice(arg);
            return Err(Error::Failed { message: text, status: 129 });
        }
        if negate {
            filter.exclude |= bit;
        } else {
            filter.include |= bit;
        }
    }
    options.filter = Some(filter);
    Ok(())
}

/// Upstream `parse_ws_error_highlight`: comma separated `none`, `default`, `all`, `new`,
/// `old` and `context`, in any order. `None` when a word is not one of them.
pub fn parse_ws_error_highlight(text: &[u8]) -> Option<u32> {
    let mut value = 0u32;
    for word in text.split(|&byte| byte == b',') {
        match word {
            b"none" => value = 0,
            b"default" => value = super::WSEH_NEW,
            b"all" => value = super::WSEH_ALL,
            b"new" => value |= super::WSEH_NEW,
            b"old" => value |= super::WSEH_OLD,
            b"context" => value |= super::WSEH_CONTEXT,
            _ => return None,
        }
    }
    Some(value)
}

/// Upstream `parse_dirstat_params`: applies comma separated parameters and returns the
/// error lines it produced, each ending in a newline.
pub fn parse_dirstat_params(options: &mut Options, params: &[u8]) -> Vec<u8> {
    let mut errors = Vec::new();
    if params.is_empty() {
        return errors;
    }
    for p in params.split(|&byte| byte == b',') {
        if p == b"changes" {
            options.dirstat_by_line = false;
            options.dirstat_by_file = false;
        } else if p == b"lines" {
            options.dirstat_by_line = true;
            options.dirstat_by_file = false;
        } else if p == b"files" {
            options.dirstat_by_line = false;
            options.dirstat_by_file = true;
        } else if p == b"noncumulative" {
            options.dirstat_cumulative = false;
        } else if p == b"cumulative" {
            options.dirstat_cumulative = true;
        } else if p.first().is_some_and(u8::is_ascii_digit) {
            let mut permille: i64 = 0;
            let mut at = 0usize;
            while at < p.len() && p[at].is_ascii_digit() {
                permille = permille.saturating_mul(10).saturating_add(i64::from(p[at] - b'0'));
                at += 1;
            }
            permille = permille.saturating_mul(10);
            if at < p.len() && p[at] == b'.' && at + 1 < p.len() && p[at + 1].is_ascii_digit() {
                permille += i64::from(p[at + 1] - b'0');
                at += 2;
                while at < p.len() && p[at].is_ascii_digit() {
                    at += 1;
                }
            }
            if at == p.len() {
                options.dirstat_permille = permille;
            } else {
                errors.extend_from_slice(b"  Failed to parse dirstat cut-off percentage '");
                errors.extend_from_slice(p);
                errors.extend_from_slice(b"'\n");
            }
        } else {
            errors.extend_from_slice(b"  Unknown dirstat parameter '");
            errors.extend_from_slice(p);
            errors.extend_from_slice(b"'\n");
        }
    }
    errors
}

fn dirstat_or_die(options: &mut Options, errors: &[u8]) -> Result<()> {
    let _ = options;
    if errors.is_empty() {
        return Ok(());
    }
    let mut text = b"Failed to parse --dirstat/-X option parameter:\n".to_vec();
    text.extend_from_slice(errors);
    while text.last() == Some(&b'\n') {
        text.pop();
    }
    Err(Error::Fatal(text))
}

/// Upstream `diff_opt_ignore_regex`: compiles one extended regex with `REG_NEWLINE`.
fn parse_ignore_regex(options: &mut Options, arg: &[u8]) -> Result<()> {
    let flags = crate::regex::Flags { ignore_case: false, newline: true, utf8: false };
    match crate::regex::Regex::compile(arg, crate::regex::Syntax::Extended, flags) {
        Ok(regex) => {
            options.ignore_regex.push(regex);
            Ok(())
        }
        Err(_) => {
            let mut text = b"error: invalid regex given to -I: '".to_vec();
            text.extend_from_slice(arg);
            text.extend_from_slice(b"'\n");
            Err(Error::Usage { text, requested: false })
        }
    }
}

fn parse_unified(value: &[u8]) -> Result<usize> {
    let text = std::str::from_utf8(value).ok().and_then(|text| text.parse::<i64>().ok());
    let Some(number) = text else {
        let text = b"error: --unified expects a numerical value".to_vec();
        return Err(Error::Failed { message: text, status: 129 });
    };
    if number < 0 {
        let text = b"error: --unified expects a non-negative integer".to_vec();
        return Err(Error::Failed { message: text, status: 129 });
    }
    Ok(number as usize)
}

fn parse_diff_algorithm(options: &mut Options, name: &str, value: Option<&[u8]>) -> Result<()> {
    let value = value.unwrap_or(name.as_bytes());
    if options.set_algorithm(value) {
        Ok(())
    } else {
        let text = "error: option diff-algorithm accepts \"myers\", \"minimal\", \"patience\" and \"histogram\"";
        Err(Error::Failed { message: text.as_bytes().to_vec(), status: 129 })
    }
}

fn parse_break(options: &mut Options, value: Option<&[u8]>) -> Result<()> {
    let text = value.unwrap_or(b"");
    let (score1, rest) = parse_score(text);
    let score1 = if value.is_none() { DEFAULT_BREAK_SCORE } else { score1 };
    let score2 = if rest.is_empty() {
        0
    } else if rest[0] == b'/' {
        let (second, after) = parse_score(&rest[1..]);
        if !after.is_empty() {
            return Err(Error::Failed {
                message: b"error: --break-rewrites expects <n>/<m> form".to_vec(),
                status: 129,
            });
        }
        second
    } else {
        return Err(Error::Failed {
            message: b"error: --break-rewrites expects <n>/<m> form".to_vec(),
            status: 129,
        });
    };
    options.break_opt = score1 | (score2 << 16);
    Ok(())
}

fn parse_rename_score_arg(name: &str, value: Option<&[u8]>) -> Result<i32> {
    let text = value.unwrap_or(b"");
    let (score, rest) = parse_score(text);
    if !rest.is_empty() {
        return Err(Error::Failed {
            message: format!("error: invalid argument to {name}").into_bytes(),
            status: 129,
        });
    }
    Ok(score)
}

fn optional_attached(value: Option<&[u8]>) -> Option<&[u8]> {
    value
}

/// Parses one `--name` or `--name=value`. Returns `Ok(None)` when the option is not a diff
/// option, `Ok(Some(consumed_next))` when it was handled.
pub fn parse_long(
    options: &mut Options,
    name: &[u8],
    value: Option<&[u8]>,
    next: Option<&[u8]>,
) -> Result<Option<bool>> {
    let name_str = std::str::from_utf8(name).unwrap_or("");
    let name = name_str;
    let (negated, key) = if matches!(name, "no-patch" | "no-prefix" | "no-renames") {
        (false, name)
    } else {
        match name.strip_prefix("no-") {
            Some(rest) => (true, rest),
            None => (false, name),
        }
    };
    match key {
        "patch" => {
            if negated {
                options.output_format = DIFF_FORMAT_NO_OUTPUT;
            } else {
                enable_patch(options);
            }
        }
        "no-patch" => options.output_format = DIFF_FORMAT_NO_OUTPUT,
        "raw" => {
            if negated {
                options.output_format = DIFF_FORMAT_NO_OUTPUT;
            } else {
                add_format(options, DIFF_FORMAT_RAW);
            }
        }
        "patch-with-raw" => {
            if negated {
                options.output_format = DIFF_FORMAT_NO_OUTPUT;
            } else {
                add_format(options, DIFF_FORMAT_PATCH | DIFF_FORMAT_RAW);
            }
        }
        "patch-with-stat" => {
            if negated {
                options.output_format = DIFF_FORMAT_NO_OUTPUT;
            } else {
                add_format(options, DIFF_FORMAT_PATCH | DIFF_FORMAT_DIFFSTAT);
            }
        }
        "numstat" => {
            if negated {
                options.output_format = DIFF_FORMAT_NO_OUTPUT;
            } else {
                add_format(options, DIFF_FORMAT_NUMSTAT);
            }
        }
        "shortstat" => {
            if negated {
                options.output_format = DIFF_FORMAT_NO_OUTPUT;
            } else {
                add_format(options, DIFF_FORMAT_SHORTSTAT);
            }
        }
        "summary" => {
            if negated {
                options.output_format = DIFF_FORMAT_NO_OUTPUT;
            } else {
                add_format(options, DIFF_FORMAT_SUMMARY);
            }
        }
        "name-only" => {
            if negated {
                return Ok(None);
            }
            add_format(options, DIFF_FORMAT_NAME);
        }
        "name-status" => {
            if negated {
                return Ok(None);
            }
            add_format(options, DIFF_FORMAT_NAME_STATUS);
        }
        "check" => {
            if negated {
                return Ok(None);
            }
            add_format(options, DIFF_FORMAT_CHECKDIFF);
        }
        "stat" => {
            if negated {
                return Ok(None);
            }
            if let Some(value) = optional_attached(value) {
                let mut parts = value.split(|&b| b == b',');
                let width = parts.next().unwrap_or_default();
                options.stat_width = Some(parse_uint("--stat", width)? as usize);
                if let Some(nw) = parts.next() {
                    options.stat_name_width = Some(parse_uint("--stat", nw)? as usize);
                }
                if let Some(count) = parts.next() {
                    options.stat_count = Some(parse_uint("--stat", count)? as usize);
                }
                if parts.next().is_some() {
                    return Err(Error::Failed {
                        message: b"error: invalid --stat value".to_vec(),
                        status: 129,
                    });
                }
            }
            add_format(options, DIFF_FORMAT_DIFFSTAT);
        }
        "stat-width" | "stat-name-width" | "stat-graph-width" | "stat-count" => {
            let (val, consumed) = value_for(name, value, next)?;
            let parsed = parse_uint(name, val)? as usize;
            match key {
                "stat-width" => options.stat_width = Some(parsed),
                "stat-name-width" => options.stat_name_width = Some(parsed),
                "stat-graph-width" => options.stat_graph_width = Some(parsed),
                _ => options.stat_count = Some(parsed),
            }
            return Ok(Some(consumed));
        }
        "compact-summary" => {
            if negated {
                options.compact_summary = false;
            } else {
                options.compact_summary = true;
                add_format(options, DIFF_FORMAT_DIFFSTAT);
            }
        }
        "binary" => {
            if negated {
                return Ok(None);
            }
            enable_patch(options);
            options.binary = true;
        }
        "full-index" => options.full_index = !negated,
        "color" => {
            let value = value.unwrap_or(if negated { b"never" } else { b"always" });
            if value.is_empty() || value.eq_ignore_ascii_case(b"always") {
                options.color = !negated;
            } else if value.eq_ignore_ascii_case(b"never") || value.eq_ignore_ascii_case(b"auto") {
                options.color = false;
            } else {
                return Err(Error::unsupported("diff --color value"));
            }
        }
        "abbrev" => {
            if negated {
                options.abbrev = 0;
            } else if let Some(value) = value {
                if value.is_empty() {
                    return Err(bad_value("abbrev", value));
                }
                let mut len = parse_uint("abbrev", value)? as usize;
                if len < 4 {
                    len = 4;
                }
                options.abbrev = len;
            } else {
                options.abbrev = 7;
            }
        }
        "src-prefix" | "dst-prefix" | "line-prefix" => {
            let (val, consumed) = value_for(name, value, next)?;
            match key {
                "src-prefix" => {
                    options.src_prefix = val.to_vec();
                    options.src_prefix_fixed = true;
                }
                "dst-prefix" => {
                    options.dst_prefix = val.to_vec();
                    options.dst_prefix_fixed = true;
                }
                _ => options.line_prefix = val.to_vec(),
            }
            return Ok(Some(consumed));
        }
        "no-prefix" => options.set_no_prefix(),
        "default-prefix" => options.set_default_prefix(),
        "inter-hunk-context" => {
            let (val, consumed) = value_for(name, value, next)?;
            let Some(value) = parse_unsigned_value(val) else {
                return Err(Error::Failed {
                    message: b"error: option `inter-hunk-context' expects a non-negative integer value with an optional k/m/g suffix".to_vec(),
                    status: 129,
                });
            };
            options.interhunkcontext = value as usize;
            return Ok(Some(consumed));
        }
        "relative" => {
            if negated {
                options.relative_name = false;
            } else {
                options.relative_name = true;
                if let Some(value) = value {
                    options.prefix = Some(value.to_vec());
                }
            }
        }
        "unified" => {
            if negated {
                return Ok(None);
            }
            if let Some(value) = optional_attached(value) {
                options.context = parse_unified(value)?;
            }
            enable_patch(options);
        }
        "function-context" => options.funccontext = !negated,
        "irreversible-delete" => {
            if negated {
                return Ok(None);
            }
            options.irreversible_delete = true;
        }
        "text" => options.text = !negated,
        "reverse" => options.reverse = !negated,
        "exit-code" => options.exit_with_status = !negated,
        "quiet" => options.quick = !negated,
        "find-renames" => {
            if negated {
                return Ok(None);
            }
            options.rename_score = parse_rename_score_arg("--find-renames", value)?;
            options.detect_rename = 1;
        }
        "find-copies" => {
            if negated {
                return Ok(None);
            }
            options.rename_score = parse_rename_score_arg("--find-copies", value)?;
            if options.detect_rename == 2 {
                options.find_copies_harder = true;
            } else {
                options.detect_rename = 2;
            }
        }
        "find-copies-harder" => options.find_copies_harder = !negated,
        "break-rewrites" => {
            if negated {
                return Ok(None);
            }
            parse_break(options, value)?;
        }
        "no-renames" => options.detect_rename = 0,
        "rename-empty" => options.rename_empty = !negated,
        "rename-limit" => {}
        "diff-algorithm" => {
            let (val, consumed) = value_for(name, value, next)?;
            parse_diff_algorithm(options, name, Some(val))?;
            options.ignore_driver_algorithm = true;
            return Ok(Some(consumed));
        }
        "minimal" => {
            parse_diff_algorithm(options, "minimal", None)?;
            options.ignore_driver_algorithm = true;
        }
        "patience" => {
            options.anchors.clear();
            options.ignore_driver_algorithm = true;
            parse_diff_algorithm(options, "patience", None)?;
        }
        "histogram" => {
            options.ignore_driver_algorithm = true;
            parse_diff_algorithm(options, "histogram", None)?;
        }
        "anchored" => {
            let (val, consumed) = value_for(name, value, next)?;
            options.set_algorithm(b"patience");
            options.anchors.push(val.to_vec());
            return Ok(Some(consumed));
        }
        "ignore-all-space" => {
            if negated {
                options.xdl_flags &= !crate::xdiff::XDF_IGNORE_WHITESPACE;
            } else {
                options.xdl_flags |= crate::xdiff::XDF_IGNORE_WHITESPACE;
            }
        }
        "ignore-space-change" => {
            if negated {
                options.xdl_flags &= !crate::xdiff::XDF_IGNORE_WHITESPACE_CHANGE;
            } else {
                options.xdl_flags |= crate::xdiff::XDF_IGNORE_WHITESPACE_CHANGE;
            }
        }
        "ignore-space-at-eol" => {
            if negated {
                options.xdl_flags &= !crate::xdiff::XDF_IGNORE_WHITESPACE_AT_EOL;
            } else {
                options.xdl_flags |= crate::xdiff::XDF_IGNORE_WHITESPACE_AT_EOL;
            }
        }
        "ignore-cr-at-eol" => {
            if negated {
                options.xdl_flags &= !crate::xdiff::XDF_IGNORE_CR_AT_EOL;
            } else {
                options.xdl_flags |= crate::xdiff::XDF_IGNORE_CR_AT_EOL;
            }
        }
        "ignore-blank-lines" => {
            if negated {
                options.xdl_flags &= !crate::xdiff::XDF_IGNORE_BLANK_LINES;
            } else {
                options.xdl_flags |= crate::xdiff::XDF_IGNORE_BLANK_LINES;
            }
        }
        "indent-heuristic" => {
            options.indent_heuristic = !negated;
            if options.indent_heuristic {
                options.xdl_flags |= crate::xdiff::XDF_INDENT_HEURISTIC;
            } else {
                options.xdl_flags &= !crate::xdiff::XDF_INDENT_HEURISTIC;
            }
        }
        "textconv" => options.allow_textconv = !negated,
        "submodule" => {
            if negated {
                return Ok(None);
            }
            let value = value.unwrap_or(b"log");
            if value == b"log" || value == b"diff" || value == b"short" {
                options.submodule_log = value == b"log";
                options.submodule_diff = value == b"diff";
            } else {
                let mut text = b"error: failed to parse --submodule option parameter: '".to_vec();
                text.extend_from_slice(value);
                text.extend_from_slice(b"'");
                return Err(Error::Failed { message: text, status: 129 });
            }
        }
        "ignore-submodules" => {
            if negated {
                return Ok(None);
            }
            options.override_submodule_config = true;
            handle_ignore_submodules_arg(options, value.unwrap_or(b"all"))?;
        }
        "pickaxe-all" => options.pickaxe_all = !negated,
        "pickaxe-regex" => options.pickaxe_regex = !negated,
        "diff-filter" => {
            let (val, consumed) = value_for(name, value, next)?;
            parse_filter(options, val)?;
            return Ok(Some(consumed));
        }
        "max-depth" => {
            let (val, consumed) = value_for(name, value, next)?;
            let depth = parse_int("--max-depth", val)?;
            options.max_depth = Some(depth);
            options.max_depth_valid = depth >= 0;
            options.recursive = true;
            return Ok(Some(consumed));
        }
        "find-object" => {
            let _ = value_for(name, value, next)?;
            return Err(Error::unsupported("--find-object"));
        }
        "rotate-to" | "skip-to" => {
            let (val, consumed) = value_for(name, value, next)?;
            options.skip_instead_of_rotate = key == "skip-to";
            options.rotate_to = Some(val.to_vec());
            return Ok(Some(consumed));
        }
        "output" => {
            let (val, consumed) = value_for(name, value, next)?;
            options.output_file = Some(val.to_vec());
            return Ok(Some(consumed));
        }
        "ext-diff" => options.allow_external = !negated,
        "dirstat" | "cumulative" | "dirstat-by-file" => {
            if negated {
                return Ok(None);
            }
            if key == "cumulative" {
                if value.is_some() {
                    return Err(Error::Failed {
                        message: b"error: --cumulative takes no value".to_vec(),
                        status: 129,
                    });
                }
                let errors = parse_dirstat_params(options, b"cumulative");
                dirstat_or_die(options, &errors)?;
            } else {
                if key == "dirstat-by-file" {
                    let errors = parse_dirstat_params(options, b"files");
                    dirstat_or_die(options, &errors)?;
                }
                let errors = parse_dirstat_params(options, value.unwrap_or_default());
                dirstat_or_die(options, &errors)?;
            }
            add_format(options, super::DIFF_FORMAT_DIRSTAT);
        }
        "word-diff" => {
            if negated {
                return Ok(None);
            }
            match value {
                Some(b"plain") => options.word_diff = super::WordDiff::Plain,
                Some(b"color") => {
                    options.color = true;
                    options.word_diff = super::WordDiff::Color;
                }
                Some(b"porcelain") => options.word_diff = super::WordDiff::Porcelain,
                Some(b"none") => options.word_diff = super::WordDiff::None,
                Some(other) => {
                    let mut text = b"error: bad --word-diff argument: ".to_vec();
                    text.extend_from_slice(other);
                    return Err(Error::Failed { message: text, status: 129 });
                }
                None => {
                    if options.word_diff == super::WordDiff::None {
                        options.word_diff = super::WordDiff::Plain;
                    }
                }
            }
        }
        "word-diff-regex" => {
            let (val, consumed) = value_for(name, value, next)?;
            if options.word_diff == super::WordDiff::None {
                options.word_diff = super::WordDiff::Plain;
            }
            options.word_regex = Some(val.to_vec());
            return Ok(Some(consumed));
        }
        "color-words" => {
            if negated {
                return Ok(None);
            }
            options.color = true;
            options.word_diff = super::WordDiff::Color;
            if let Some(value) = value {
                options.word_regex = Some(value.to_vec());
            }
        }
        "color-moved" => {
            if negated {
                options.color_moved = super::ColorMoved::No;
            } else if let Some(value) = value {
                let Some(moved) = super::moved::parse_color_moved(value) else {
                    let mut text = super::moved::COLOR_MOVED_ERROR.to_vec();
                    text.extend_from_slice(b"\nerror: bad --color-moved argument: ");
                    text.extend_from_slice(value);
                    return Err(Error::Failed { message: text, status: 129 });
                };
                options.color_moved = moved;
            } else if options.color_moved == super::ColorMoved::No {
                options.color_moved = super::ColorMoved::Zebra;
            }
        }
        "color-moved-ws" => {
            if negated {
                options.color_moved_ws = 0;
            } else {
                let (value, consumed) = value_for(name, value, next)?;
                let moved = match super::moved::parse_color_moved_ws_detailed(value) {
                    Ok(moved) => moved,
                    Err(detail) => {
                        let mut text = detail;
                        text.extend_from_slice(b"\nerror: invalid mode '");
                        text.extend_from_slice(value);
                        text.extend_from_slice(b"' in --color-moved-ws");
                        return Err(Error::Failed { message: text, status: 129 });
                    }
                };
                options.color_moved_ws = moved;
                return Ok(Some(consumed));
            }
        }
        "ws-error-highlight" => {
            let (val, consumed) = value_for(name, value, next)?;
            options.ws_error_highlight = parse_ws_error_highlight(val).ok_or_else(|| {
                let mut text = b"error: unknown value after ws-error-highlight=".to_vec();
                text.extend_from_slice(val);
                Error::Failed { message: text, status: 129 }
            })?;
            return Ok(Some(consumed));
        }
        "ignore-matching-lines" => {
            let (val, consumed) = value_for(name, value, next)?;
            parse_ignore_regex(options, val)?;
            return Ok(Some(consumed));
        }
        "output-indicator-new" | "output-indicator-old" | "output-indicator-context"
        | "follow" => {
            return Err(Error::unsupported(format!("--{key}")));
        }
        "ita-invisible-in-index" | "ita-visible-in-index" => {}
        _ => return Ok(None),
    }
    let _ = (Pickaxe { kind: PickaxeKind::String, pattern: Vec::new() }, DEFAULT_RENAME_SCORE);
    Ok(Some(false))
}

fn required<'a>(
    name: &str,
    rest: &'a [u8],
    next: Option<&'a [u8]>,
) -> Result<(&'a [u8], bool, bool)> {
    if !rest.is_empty() {
        return Ok((rest, true, false));
    }
    match next {
        Some(value) => Ok((value, false, true)),
        None => Err(Error::Failed {
            message: format!("error: option `{name}' requires a value").into_bytes(),
            status: 129,
        }),
    }
}

/// Parses one short option character. `rest` is the part of the same word after it.
pub fn parse_short(
    options: &mut Options,
    ch: char,
    rest: &[u8],
    next: Option<&[u8]>,
) -> Result<Option<ShortOutcome>> {
    let consumed = |took_rest: bool, consumed_next: bool| {
        Ok(Some(ShortOutcome::Consumed { took_rest, consumed_next }))
    };
    match ch {
        'p' | 'u' => {
            enable_patch(options);
            consumed(false, false)
        }
        's' => {
            options.output_format = DIFF_FORMAT_NO_OUTPUT;
            consumed(false, false)
        }
        'W' => {
            options.funccontext = true;
            consumed(false, false)
        }
        'w' => {
            options.xdl_flags |= crate::xdiff::XDF_IGNORE_WHITESPACE;
            consumed(false, false)
        }
        'b' => {
            options.xdl_flags |= crate::xdiff::XDF_IGNORE_WHITESPACE_CHANGE;
            consumed(false, false)
        }
        'a' => {
            options.text = true;
            consumed(false, false)
        }
        'R' => {
            options.reverse = true;
            consumed(false, false)
        }
        'z' => {
            options.line_termination = 0;
            consumed(false, false)
        }
        'q' => {
            options.quick = true;
            consumed(false, false)
        }
        'D' => {
            options.irreversible_delete = true;
            consumed(false, false)
        }
        'U' => {
            if !rest.is_empty() {
                options.context = parse_unified(rest)?;
                enable_patch(options);
                return consumed(true, false);
            }
            enable_patch(options);
            consumed(false, false)
        }
        'B' => {
            let (value, took_rest) = if rest.is_empty() {
                (None, false)
            } else {
                (Some(rest), true)
            };
            parse_break(options, value)?;
            consumed(took_rest, false)
        }
        'M' => {
            let value = if rest.is_empty() { None } else { Some(rest) };
            options.rename_score = parse_rename_score_arg("-M", value)?;
            options.detect_rename = 1;
            consumed(!rest.is_empty(), false)
        }
        'C' => {
            let value = if rest.is_empty() { None } else { Some(rest) };
            options.rename_score = parse_rename_score_arg("-C", value)?;
            if options.detect_rename == 2 {
                options.find_copies_harder = true;
            } else {
                options.detect_rename = 2;
            }
            consumed(!rest.is_empty(), false)
        }
        'l' => {
            let (value, took_rest, took_next) = required("-l", rest, next)?;
            let parsed = parse_int("-l", value)?;
            options.rename_limit = parsed;
            consumed(took_rest, took_next)
        }
        'S' | 'G' => {
            let (value, took_rest, took_next) = required(&format!("-{ch}"), rest, next)?;
            if value.is_empty() {
                return Err(Error::Failed {
                    message: format!("error: -{ch} requires a non-empty argument").into_bytes(),
                    status: 129,
                });
            }
            options.pickaxe = Some(Pickaxe {
                kind: if ch == 'S' { PickaxeKind::String } else { PickaxeKind::Regex },
                pattern: value.to_vec(),
            });
            consumed(took_rest, took_next)
        }
        'O' => {
            let (value, took_rest, took_next) = required("-O", rest, next)?;
            options.orderfile = Some(value.to_vec());
            consumed(took_rest, took_next)
        }
        'I' => {
            let (value, took_rest, took_next) = required("-I", rest, next)?;
            parse_ignore_regex(options, value)?;
            consumed(took_rest, took_next)
        }
        'X' => {
            let errors = parse_dirstat_params(options, rest);
            dirstat_or_die(options, &errors)?;
            add_format(options, super::DIFF_FORMAT_DIRSTAT);
            consumed(!rest.is_empty(), false)
        }
        _ => Ok(None),
    }
}

impl Options {
    /// Upstream `diff_setup_done`.
    pub fn finalize(&mut self, hash: crate::oid::HashKind, config: &crate::config::Config) -> Result<()> {
        let check_mask = DIFF_FORMAT_NAME
            | DIFF_FORMAT_NAME_STATUS
            | DIFF_FORMAT_CHECKDIFF
            | DIFF_FORMAT_NO_OUTPUT;
        if (self.output_format & check_mask).count_ones() > 1 {
            return Err(Error::fatal(
                "options '--name-only', '--name-status', '--check', and '-s' cannot be used together",
            ));
        }
        if self.pickaxe.is_some() && self.find_object.is_some() {
            return Err(Error::fatal("options '-G', '-S', and '--find-object' cannot be used together"));
        }
        if self.pickaxe_regex && self.pickaxe.as_ref().is_some_and(|p| p.kind == PickaxeKind::Regex) {
            return Err(Error::fatal(
                "options '-G' and '--pickaxe-regex' cannot be used together, use '--pickaxe-regex' with '-S'",
            ));
        }
        if self.pickaxe_all && self.find_object.is_some() {
            return Err(Error::fatal(
                "options '--pickaxe-all' and '--find-object' cannot be used together, use '--pickaxe-all' with '-G' and '-S'",
            ));
        }
        self.diff_from_contents = (self.xdl_flags & crate::xdiff::XDF_WHITESPACE_FLAGS) != 0
            || !self.ignore_regex.is_empty();
        if self.output_format
            & (DIFF_FORMAT_NAME | DIFF_FORMAT_NAME_STATUS | DIFF_FORMAT_CHECKDIFF | DIFF_FORMAT_NO_OUTPUT)
            != 0
        {
            self.output_format &= !(DIFF_FORMAT_RAW
                | DIFF_FORMAT_NUMSTAT
                | DIFF_FORMAT_DIFFSTAT
                | DIFF_FORMAT_SHORTSTAT
                | DIFF_FORMAT_DIRSTAT
                | DIFF_FORMAT_SUMMARY
                | DIFF_FORMAT_PATCH);
        }
        if self.output_format
            & (DIFF_FORMAT_PATCH
                | DIFF_FORMAT_NUMSTAT
                | DIFF_FORMAT_DIFFSTAT
                | DIFF_FORMAT_SHORTSTAT
                | DIFF_FORMAT_DIRSTAT
                | DIFF_FORMAT_SUMMARY
                | DIFF_FORMAT_CHECKDIFF)
            != 0
        {
            self.recursive = true;
        }
        if self.pickaxe.is_some() || self.find_object.is_some() {
            self.recursive = true;
        }
        if self.find_object.is_some() {
            self.tree_in_recursive = true;
        }
        if self.find_copies_harder {
            self.detect_rename = 2;
        }
        if self.detect_rename != 0 && self.rename_limit < 0 {
            self.rename_limit = config.integer("diff.renamelimit")?.unwrap_or(1000);
        }
        let hex_len = hash.hex_len();
        if self.abbrev > hex_len {
            self.abbrev = hex_len;
        }
        if self.quick {
            self.output_format = DIFF_FORMAT_NO_OUTPUT;
            self.exit_with_status = true;
            self.detect_rename = 0;
            self.find_copies_harder = false;
        }
        if self.allow_external && self.exit_with_status {
            self.diff_from_contents = true;
        }
        if self.relative_name {
            if let Some(prefix) = &self.prefix {
                self.prefix_length = prefix.len();
            }
        } else {
            self.prefix = None;
            self.prefix_length = 0;
        }
        if self.pathspec.has_wildcard && self.max_depth_valid {
            return Err(Error::fatal("max-depth cannot be used with wildcard pathspecs"));
        }
        if self.output_format & DIFF_FORMAT_PATCH != 0 {
            self.dirty_submodules = true;
        }
        if !self.ignore_submodule_set {
            self.ignore_untracked_in_submodules = true;
        }
        Ok(())
    }
}

/// Upstream `handle_ignore_submodules_arg`: resets the submodule ignore flags and sets the one
/// the argument names.
pub fn handle_ignore_submodules_arg(options: &mut Options, arg: &[u8]) -> Result<()> {
    options.ignore_submodule_set = true;
    options.ignore_submodules = false;
    options.ignore_untracked_in_submodules = false;
    options.ignore_dirty_submodules = false;
    match arg {
        b"all" => options.ignore_submodules = true,
        b"untracked" => options.ignore_untracked_in_submodules = true,
        b"dirty" => options.ignore_dirty_submodules = true,
        b"none" => {}
        other => {
            let mut message = b"bad --ignore-submodules argument: ".to_vec();
            message.extend_from_slice(other);
            return Err(Error::Fatal(message));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&[u8]]) -> Options {
        let mut options = Options::new();
        let mut at = 0usize;
        while at < arguments.len() {
            let word = arguments[at];
            let (name, value) = match word.iter().position(|&byte| byte == b'=') {
                Some(eq) => (&word[..eq], Some(&word[eq + 1..])),
                None => (word, None),
            };
            let next = arguments.get(at + 1).copied();
            if let Some(consumed) = parse_long(&mut options, name, value, next).unwrap() {
                at += usize::from(consumed);
            }
            at += 1;
        }
        options
    }

    #[test]
    fn abbrev_zero_means_the_minimum_abbreviation() {
        assert_eq!(parse(&[b"abbrev=0"]).abbrev, 4);
        assert_eq!(parse(&[b"abbrev=1"]).abbrev, 4);
        assert_eq!(parse(&[b"abbrev=3"]).abbrev, 4);
        assert_eq!(parse(&[b"abbrev=4"]).abbrev, 4);
        assert_eq!(parse(&[b"abbrev=7"]).abbrev, 7);
        assert_eq!(parse(&[b"abbrev=100"]).abbrev, 100);
        assert_eq!(parse(&[b"no-abbrev"]).abbrev, 0);
        assert_eq!(parse(&[b"abbrev"]).abbrev, 7);
    }

    #[test]
    fn submodule_formats_are_distinct() {
        assert!(parse(&[b"submodule"]).submodule_log);
        assert!(parse(&[b"submodule=log"]).submodule_log);
        assert!(!parse(&[b"submodule=short"]).submodule_log);
        assert!(parse(&[b"submodule=diff"]).submodule_diff);
        assert!(!parse(&[b"submodule=diff"]).submodule_log);
    }

    #[test]
    fn color_moved_options_parse_and_refuse_unknown_values() {
        assert_eq!(parse(&[b"color-moved"]).color_moved, super::super::ColorMoved::Zebra);
        assert_eq!(parse(&[b"color-moved=plain"]).color_moved, super::super::ColorMoved::Plain);
        assert_eq!(parse(&[b"no-color-moved"]).color_moved, super::super::ColorMoved::No);
        let bad = parse_long(&mut Options::new(), b"color-moved", Some(b"bogus"), None);
        assert!(bad.is_err());
        let bad = parse_long(&mut Options::new(), b"color-moved-ws", Some(b"bogus"), None);
        assert!(bad.is_err());
        let mixed = parse_long(
            &mut Options::new(),
            b"color-moved-ws",
            Some(b"ignore-all-space,allow-indentation-change"),
            None,
        );
        assert!(mixed.is_err());
    }
}
