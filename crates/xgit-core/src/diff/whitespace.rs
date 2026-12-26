//! Whitespace rules and `--check` line checks, ported from upstream `ws.c` and the checkdiff
//! part of `diff.c`.

use crate::attributes::{Attributes, Sources, Value};
use crate::config::Config;
use crate::Result;

pub const WS_BLANK_AT_EOL: u32 = 1 << 6;
pub const WS_SPACE_BEFORE_TAB: u32 = 1 << 7;
pub const WS_INDENT_WITH_NON_TAB: u32 = 1 << 8;
pub const WS_CR_AT_EOL: u32 = 1 << 9;
pub const WS_BLANK_AT_EOF: u32 = 1 << 10;
pub const WS_TAB_IN_INDENT: u32 = 1 << 11;
pub const WS_INCOMPLETE_LINE: u32 = 1 << 12;
pub const WS_TRAILING_SPACE: u32 = WS_BLANK_AT_EOL | WS_BLANK_AT_EOF;
pub const WS_DEFAULT_RULE: u32 = WS_TRAILING_SPACE | WS_SPACE_BEFORE_TAB | 8;
pub const WS_TAB_WIDTH_MASK: u32 = (1 << 6) - 1;

pub fn tab_width(rule: u32) -> u32 {
    rule & WS_TAB_WIDTH_MASK
}

struct RuleName {
    name: &'static [u8],
    bits: u32,
    loosens: bool,
    exclude_default: bool,
}

const RULES: &[RuleName] = &[
    RuleName { name: b"trailing-space", bits: WS_TRAILING_SPACE, loosens: false, exclude_default: false },
    RuleName { name: b"space-before-tab", bits: WS_SPACE_BEFORE_TAB, loosens: false, exclude_default: false },
    RuleName { name: b"indent-with-non-tab", bits: WS_INDENT_WITH_NON_TAB, loosens: false, exclude_default: false },
    RuleName { name: b"cr-at-eol", bits: WS_CR_AT_EOL, loosens: true, exclude_default: false },
    RuleName { name: b"blank-at-eol", bits: WS_BLANK_AT_EOL, loosens: false, exclude_default: false },
    RuleName { name: b"blank-at-eof", bits: WS_BLANK_AT_EOF, loosens: false, exclude_default: false },
    RuleName { name: b"tab-in-indent", bits: WS_TAB_IN_INDENT, loosens: false, exclude_default: true },
    RuleName { name: b"incomplete-line", bits: WS_INCOMPLETE_LINE, loosens: false, exclude_default: false },
];

/// Upstream `parse_whitespace_rule`.
pub fn parse_rule(mut text: &[u8]) -> Result<u32> {
    let mut rule = WS_DEFAULT_RULE;
    while !text.is_empty() {
        while let Some(&byte) = text.first() {
            if matches!(byte, b',' | b' ' | b'\t' | b'\n' | b'\r') {
                text = &text[1..];
            } else {
                break;
            }
        }
        if text.is_empty() {
            break;
        }
        let end = text.iter().position(|&b| b == b',').unwrap_or(text.len());
        let mut word = &text[..end];
        text = &text[end..];
        let negated = word.first() == Some(&b'-');
        if negated {
            word = &word[1..];
        }
        if word.is_empty() {
            break;
        }
        for name in RULES {
            if name.name.starts_with(word) {
                if negated {
                    rule &= !name.bits;
                } else {
                    rule |= name.bits;
                }
                break;
            }
        }
        if let Some(arg) = word.strip_prefix(b"tabwidth=")
            && let Some((value, used)) = crate::number::leading_decimal(arg)
            && used == arg.len()
            && value > 0
            && value < 0o100
        {
            rule &= !WS_TAB_WIDTH_MASK;
            rule |= value as u32;
        }
    }
    if rule & WS_TAB_IN_INDENT != 0 && rule & WS_INDENT_WITH_NON_TAB != 0 {
        return Err(crate::Error::fatal("cannot enforce both tab-in-indent and indent-with-non-tab"));
    }
    Ok(rule)
}

pub fn config_rule(config: &Config) -> Result<u32> {
    match config.string("core.whitespace")? {
        Some(value) => parse_rule(value),
        None => Ok(WS_DEFAULT_RULE),
    }
}

/// Upstream `whitespace_rule`: the rule for one path from its `whitespace` attribute.
pub fn rule_for(
    attributes: Option<&Attributes>,
    sources: Sources<'_>,
    path: &[u8],
    config_rule: u32,
) -> Result<u32> {
    let Some(attributes) = attributes else { return Ok(config_rule) };
    let values = attributes.get(sources, path)?;
    match values.get(b"whitespace".as_slice()) {
        Some(Value::True) => {
            let mut all = tab_width(config_rule);
            for name in RULES {
                if !name.loosens && !name.exclude_default {
                    all |= name.bits;
                }
            }
            Ok(all)
        }
        Some(Value::False) => Ok(tab_width(config_rule)),
        Some(Value::Unset) | None => Ok(config_rule),
        Some(Value::Value(value)) => parse_rule(value),
    }
}

/// Upstream `ll_merge_marker_size`.
pub fn marker_size(
    attributes: Option<&Attributes>,
    sources: Sources<'_>,
    path: &[u8],
) -> u32 {
    let Some(attributes) = attributes else { return 7 };
    let Ok(values) = attributes.get(sources, path) else { return 7 };
    let Some(Value::Value(value)) = values.get(b"conflict-marker-size".as_slice()) else {
        return 7;
    };
    let Some((parsed, used)) = crate::number::leading_decimal(value) else { return 7 };
    if used != value.len() || parsed <= 0 || parsed > i64::from(u32::MAX) {
        return 7;
    }
    parsed as u32
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Upstream `ws_check`.
pub fn ws_check(line: &[u8], ws_rule: u32) -> u32 {
    let mut result = 0u32;
    let mut len = line.len();
    let trailing_newline = len > 0 && line[len - 1] == b'\n';
    if trailing_newline {
        len -= 1;
    }
    if ws_rule & WS_CR_AT_EOL != 0 && len > 0 && line[len - 1] == b'\r' {
        len -= 1;
    }
    let mut trailing_whitespace: isize = -1;
    if ws_rule & WS_BLANK_AT_EOL != 0 {
        let mut i = len as isize - 1;
        while i >= 0 {
            if is_space(line[i as usize]) {
                trailing_whitespace = i;
                result |= WS_BLANK_AT_EOL;
            } else {
                break;
            }
            i -= 1;
        }
    }
    if trailing_whitespace == -1 {
        trailing_whitespace = len as isize;
    }
    if !trailing_newline && ws_rule & WS_INCOMPLETE_LINE != 0 {
        result |= WS_INCOMPLETE_LINE;
    }
    let mut written = 0usize;
    let mut i = 0usize;
    while (i as isize) < trailing_whitespace {
        if line[i] == b' ' {
            i += 1;
            continue;
        }
        if line[i] != b'\t' {
            break;
        }
        if ws_rule & WS_SPACE_BEFORE_TAB != 0 && written < i {
            result |= WS_SPACE_BEFORE_TAB;
        } else if ws_rule & WS_TAB_IN_INDENT != 0 {
            result |= WS_TAB_IN_INDENT;
        }
        written = i + 1;
        i += 1;
    }
    if ws_rule & WS_INDENT_WITH_NON_TAB != 0
        && i.saturating_sub(written) >= tab_width(ws_rule) as usize
    {
        result |= WS_INDENT_WITH_NON_TAB;
    }
    result
}

/// Upstream `whitespace_error_string`.
pub fn error_string(ws: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let append = |out: &mut Vec<u8>, text: &[u8]| {
        if !out.is_empty() {
            out.extend_from_slice(b", ");
        }
        out.extend_from_slice(text);
    };
    if ws & WS_TRAILING_SPACE == WS_TRAILING_SPACE {
        out.extend_from_slice(b"trailing whitespace");
    } else {
        if ws & WS_BLANK_AT_EOL != 0 {
            out.extend_from_slice(b"trailing whitespace");
        }
        if ws & WS_BLANK_AT_EOF != 0 {
            if !out.is_empty() {
                out.extend_from_slice(b", ");
            }
            out.extend_from_slice(b"new blank line at EOF");
        }
    }
    if ws & WS_SPACE_BEFORE_TAB != 0 {
        append(&mut out, b"space before tab in indent");
    }
    if ws & WS_INDENT_WITH_NON_TAB != 0 {
        append(&mut out, b"indent with spaces");
    }
    if ws & WS_TAB_IN_INDENT != 0 {
        append(&mut out, b"tab in indent");
    }
    if ws & WS_INCOMPLETE_LINE != 0 {
        append(&mut out, b"no newline at the end of file");
    }
    out
}

/// Upstream `is_conflict_marker_line`.
pub fn is_conflict_marker_line(line: &[u8], marker_size: u32) -> bool {
    let marker_size = marker_size as usize;
    if line.len() < marker_size + 1 {
        return false;
    }
    let first = line[0];
    if !matches!(first, b'=' | b'>' | b'<' | b'|') {
        return false;
    }
    if line[1..marker_size].iter().any(|&byte| byte != first) {
        return false;
    }
    if (first == b'<' || first == b'>') && line[marker_size] != b' ' {
        return false;
    }
    is_space(line[marker_size])
}

pub fn count_lines(data: &[u8]) -> usize {
    let mut count = data.iter().filter(|&&byte| byte == b'\n').count();
    if data.last() != Some(&b'\n') {
        count += 1;
    }
    count
}

fn ws_blank_line(line: &[u8]) -> bool {
    line.iter().all(|&byte| is_space(byte))
}

pub fn count_trailing_blank(data: &[u8]) -> usize {
    let mut cnt = 0usize;
    if data.is_empty() {
        return cnt;
    }
    let mut ptr = data.len() as isize - 1;
    if data[ptr as usize] == b'\n' {
        ptr -= 1;
    }
    while ptr > 0 {
        let mut prev_eol = ptr;
        while prev_eol >= 0 {
            if data[prev_eol as usize] == b'\n' {
                break;
            }
            prev_eol -= 1;
        }
        let start = (prev_eol + 1) as usize;
        let end = ptr as usize + 1;
        if start > end || !ws_blank_line(&data[start..end]) {
            break;
        }
        cnt += 1;
        ptr = prev_eol - 1;
    }
    cnt
}

/// Blank-at-eof line number reported by upstream `check_blank_at_eof`, when the postimage has
/// more trailing blank lines than the preimage.
pub fn blank_at_eof(data1: &[u8], data2: &[u8]) -> Option<usize> {
    let l1 = count_trailing_blank(data1);
    let l2 = count_trailing_blank(data2);
    if l2 <= l1 {
        return None;
    }
    let at2 = count_lines(data2);
    let post = (at2 as isize - l2 as isize) + 1;
    (post > 0).then_some(post as usize)
}

/// Upstream `ws_check_emit`: writes `line` with whitespace errors highlighted, and returns
/// the rules that matched. `set` colors ordinary text, `ws` the offending spaces.
pub fn ws_check_emit(
    line: &[u8],
    ws_rule: u32,
    out: &mut Vec<u8>,
    set: &[u8],
    reset: &[u8],
    ws: &[u8],
) -> u32 {
    let mut result = 0u32;
    let mut written = 0usize;
    let mut trailing_whitespace: isize = -1;
    let mut trailing_newline = false;
    let mut trailing_carriage_return = false;
    let mut len = line.len();
    if len > 0 && line[len - 1] == b'\n' {
        trailing_newline = true;
        len -= 1;
    }
    if ws_rule & WS_CR_AT_EOL != 0 && len > 0 && line[len - 1] == b'\r' {
        trailing_carriage_return = true;
        len -= 1;
    }
    if ws_rule & WS_BLANK_AT_EOL != 0 {
        let mut i = len as isize - 1;
        while i >= 0 {
            if is_space(line[i as usize]) {
                trailing_whitespace = i;
                result |= WS_BLANK_AT_EOL;
            } else {
                break;
            }
            i -= 1;
        }
    }
    if trailing_whitespace == -1 {
        trailing_whitespace = len as isize;
    }
    if !trailing_newline && ws_rule & WS_INCOMPLETE_LINE != 0 {
        result |= WS_INCOMPLETE_LINE;
    }
    let mut i = 0usize;
    while (i as isize) < trailing_whitespace {
        if line[i] == b' ' {
            i += 1;
            continue;
        }
        if line[i] != b'\t' {
            break;
        }
        if ws_rule & WS_SPACE_BEFORE_TAB != 0 && written < i {
            result |= WS_SPACE_BEFORE_TAB;
            out.extend_from_slice(ws);
            out.extend_from_slice(&line[written..i]);
            out.extend_from_slice(reset);
            out.push(line[i]);
        } else if ws_rule & WS_TAB_IN_INDENT != 0 {
            result |= WS_TAB_IN_INDENT;
            out.extend_from_slice(&line[written..i]);
            out.extend_from_slice(ws);
            out.push(line[i]);
            out.extend_from_slice(reset);
        } else {
            out.extend_from_slice(&line[written..=i]);
        }
        written = i + 1;
        i += 1;
    }
    if ws_rule & WS_INDENT_WITH_NON_TAB != 0
        && i.saturating_sub(written) >= tab_width(ws_rule) as usize
    {
        result |= WS_INDENT_WITH_NON_TAB;
        out.extend_from_slice(ws);
        out.extend_from_slice(&line[written..i]);
        out.extend_from_slice(reset);
        written = i;
    }
    let trailing_whitespace = trailing_whitespace as usize;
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
    result
}
