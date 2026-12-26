//! Whitespace rules and line fixing for `git apply`, ported from upstream `ws.c`.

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

pub fn marker_size(attributes: Option<&Attributes>, sources: Sources<'_>, path: &[u8]) -> usize {
    let Some(attributes) = attributes else { return 7 };
    let Ok(values) = attributes.get(sources, path) else { return 7 };
    let Some(Value::Value(value)) = values.get(b"conflict-marker-size".as_slice()) else {
        return 7;
    };
    let Some((parsed, used)) = crate::number::leading_decimal(value) else { return 7 };
    if used != value.len() || parsed <= 0 || parsed > i64::from(u32::MAX) {
        return 7;
    }
    parsed as usize
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

pub fn ws_blank_line(line: &[u8]) -> bool {
    line.iter().all(|&byte| is_space(byte))
}

pub fn ws_check(line: &[u8], ws_rule: u32) -> u32 {
    let mut result = 0u32;
    let mut len = line.len();
    let trailing_newline = len > 0 && line[len - 1] == b'\n';
    if trailing_newline {
        len -= 1;
    }
    let trailing_carriage_return = ws_rule & WS_CR_AT_EOL != 0 && len > 0 && line[len - 1] == b'\r';
    if trailing_carriage_return {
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

/// Appends `src` to `dst`, fixing whitespace errors. Returns true when the line changed.
pub fn ws_fix_copy(dst: &mut Vec<u8>, src: &[u8], ws_rule: u32) -> bool {
    let mut len = src.len();
    let mut add_nl_to_tail = false;
    let mut add_cr_to_tail = false;
    let mut fixed = false;
    let mut last_tab_in_indent: isize = -1;
    let mut last_space_in_indent: isize = -1;
    let mut need_fix_leading_space = false;

    if ws_rule & WS_INCOMPLETE_LINE != 0
        && len > 0
        && src[len - 1] != b'\n'
    {
        fixed = true;
        add_nl_to_tail = true;
    }

    if ws_rule & WS_BLANK_AT_EOL != 0 {
        if len > 0 && src[len - 1] == b'\n' {
            add_nl_to_tail = true;
            len -= 1;
            if len > 0 && src[len - 1] == b'\r' {
                add_cr_to_tail = ws_rule & WS_CR_AT_EOL != 0;
                len -= 1;
            }
        }
        if len > 0 && is_space(src[len - 1]) {
            while len > 0 && is_space(src[len - 1]) {
                len -= 1;
            }
            fixed = true;
        }
    }

    let mut i = 0usize;
    while i < len {
        let ch = src[i];
        if ch == b'\t' {
            last_tab_in_indent = i as isize;
            if ws_rule & WS_SPACE_BEFORE_TAB != 0 && last_space_in_indent >= 0 {
                need_fix_leading_space = true;
            }
        } else if ch == b' ' {
            last_space_in_indent = i as isize;
            if ws_rule & WS_INDENT_WITH_NON_TAB != 0
                && tab_width(ws_rule) as isize <= i as isize - last_tab_in_indent
            {
                need_fix_leading_space = true;
            }
        } else {
            break;
        }
        i += 1;
    }

    let mut src_start = 0usize;
    if need_fix_leading_space {
        let mut consecutive_spaces = 0usize;
        let mut last = last_tab_in_indent + 1;
        if ws_rule & WS_INDENT_WITH_NON_TAB != 0 {
            if last_tab_in_indent < last_space_in_indent {
                last = last_space_in_indent + 1;
            } else {
                last = last_tab_in_indent + 1;
            }
        }
        let last = last as usize;
        for &ch in &src[..last.min(len)] {
            if ch != b' ' {
                consecutive_spaces = 0;
                dst.push(ch);
            } else {
                consecutive_spaces += 1;
                if consecutive_spaces == tab_width(ws_rule) as usize {
                    dst.push(b'\t');
                    consecutive_spaces = 0;
                }
            }
        }
        while consecutive_spaces > 0 {
            dst.push(b' ');
            consecutive_spaces -= 1;
        }
        len = len.saturating_sub(last);
        src_start = last.min(src.len());
        fixed = true;
    } else if ws_rule & WS_TAB_IN_INDENT != 0 && last_tab_in_indent >= 0 {
        let start = dst.len();
        let last = (last_tab_in_indent + 1) as usize;
        for &ch in &src[..last.min(len)] {
            if ch == b'\t' {
                loop {
                    dst.push(b' ');
                    if (dst.len() - start) % tab_width(ws_rule) as usize == 0 {
                        break;
                    }
                }
            } else {
                dst.push(ch);
            }
        }
        len = len.saturating_sub(last);
        src_start = last.min(src.len());
        fixed = true;
    }

    dst.extend_from_slice(&src[src_start..src_start + len.min(src.len() - src_start)]);
    if add_cr_to_tail {
        dst.push(b'\r');
    }
    if add_nl_to_tail {
        dst.push(b'\n');
    }
    fixed
}
