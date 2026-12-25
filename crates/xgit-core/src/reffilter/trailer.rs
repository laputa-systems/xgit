//! Trailer parsing and formatting for `%(trailers)` and `%(contents:trailers)`.
//!
//! Ported from upstream Git `trailer.c`, `pretty.c` and the trailer part of `commit.c`.

use crate::ctype;

use super::atom::{match_arg_value, match_bool_arg};

#[derive(Clone, Debug, Default)]
pub struct TrailerOptions {
    pub no_divider: bool,
    pub only_trailers: bool,
    pub unfold: bool,
    pub key_only: bool,
    pub value_only: bool,
    pub filter_list: Vec<(Vec<u8>, usize)>,
    pub separator: Option<Vec<u8>>,
    pub key_value_separator: Option<Vec<u8>>,
}

pub enum OptionError {
    ExpectedKey,
    Unknown(Vec<u8>),
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn expand_string_arg(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len());
    let mut at = 0;
    while at < value.len() {
        if value[at] == b'%' {
            if value.get(at + 1) == Some(&b'%') {
                out.push(b'%');
                at += 2;
                continue;
            }
            if value.get(at + 1) == Some(&b'x')
                && let (Some(high), Some(low)) = (
                    value.get(at + 2).and_then(|&byte| hex_value(byte)),
                    value.get(at + 3).and_then(|&byte| hex_value(byte)),
                )
            {
                out.push(high << 4 | low);
                at += 4;
                continue;
            }
        }
        out.push(value[at]);
        at += 1;
    }
    out
}

/// Upstream `format_set_trailers_options`.
pub fn parse_options(arg: &[u8]) -> Result<TrailerOptions, OptionError> {
    let mut options = TrailerOptions { no_divider: true, ..TrailerOptions::default() };
    let mut rest = arg;
    while !rest.is_empty() {
        if let Some((tail, value)) = match_arg_value(rest, b"key") {
            let Some(value) = value else { return Err(OptionError::ExpectedKey) };
            let mut key = value.to_vec();
            if key.last() == Some(&b':') {
                key.pop();
            }
            let len = key.len();
            options.filter_list.push((key, len));
            options.only_trailers = true;
            rest = tail;
            continue;
        }
        if let Some((tail, value)) = match_arg_value(rest, b"separator") {
            options.separator = Some(expand_string_arg(value.unwrap_or_default()));
            rest = tail;
            continue;
        }
        if let Some((tail, value)) = match_arg_value(rest, b"key_value_separator") {
            options.key_value_separator = Some(expand_string_arg(value.unwrap_or_default()));
            rest = tail;
            continue;
        }
        if let Some((tail, value)) = match_bool_arg(rest, b"only") {
            options.only_trailers = value;
            rest = tail;
            continue;
        }
        if let Some((tail, value)) = match_bool_arg(rest, b"unfold") {
            options.unfold = value;
            rest = tail;
            continue;
        }
        if let Some((tail, value)) = match_bool_arg(rest, b"keyonly") {
            options.key_only = value;
            rest = tail;
            continue;
        }
        if let Some((tail, value)) = match_bool_arg(rest, b"valueonly") {
            options.value_only = value;
            rest = tail;
            continue;
        }
        let end = rest.iter().position(|&byte| byte == b',').unwrap_or(rest.len());
        return Err(OptionError::Unknown(rest[..end].to_vec()));
    }
    Ok(options)
}

fn trim(text: &[u8]) -> &[u8] {
    ctype::trim(text)
}

fn is_blank_line(line: &[u8]) -> bool {
    let mut at = 0;
    while at < line.len() && line[at] != b'\n' && ctype::is_space(line[at]) {
        at += 1;
    }
    at == line.len() || line[at] == b'\n'
}

fn next_line(text: &[u8], at: usize) -> usize {
    match text[at..].iter().position(|&byte| byte == b'\n') {
        Some(offset) => at + offset + 1,
        None => text.len(),
    }
}

fn last_line(text: &[u8]) -> isize {
    if text.is_empty() {
        return -1;
    }
    if text.len() == 1 {
        return 0;
    }
    for at in (0..text.len() - 1).rev() {
        if text[at] == b'\n' {
            return (at + 1) as isize;
        }
    }
    0
}

fn find_separator(line: &[u8]) -> isize {
    let mut whitespace_found = false;
    for at in 0..line.len() {
        let byte = line[at];
        if byte == b':' {
            if !whitespace_found && line[at..].starts_with(b"://") {
                return -1;
            }
            return at as isize;
        }
        if !whitespace_found && (byte.is_ascii_alphanumeric() || byte == b'-') {
            continue;
        }
        if at != 0 && (byte == b' ' || byte == b'\t') {
            whitespace_found = true;
            continue;
        }
        break;
    }
    -1
}

fn starts_with_comment(line: &[u8]) -> bool {
    line.starts_with(b"#")
}

/// Upstream `ignored_log_message_bytes`, for the tail of a message without a scissors line.
fn ignored_log_message_bytes(buf: &[u8]) -> usize {
    let len = buf.len();
    let mut boc = 0usize;
    let mut bol = 0usize;
    let mut in_conflicts = false;
    while bol < len {
        let next = match buf[bol..].iter().position(|&byte| byte == b'\n') {
            Some(offset) => bol + offset + 1,
            None => len,
        };
        let line = &buf[bol..len];
        if starts_with_comment(line) || buf[bol] == b'\n' {
            if boc == 0 {
                boc = bol;
            }
        } else if line.starts_with(b"Conflicts:\n") {
            in_conflicts = true;
            if boc == 0 {
                boc = bol;
            }
        } else if in_conflicts && buf[bol] == b'\t' {
        } else if boc != 0 {
            boc = 0;
            in_conflicts = false;
        }
        bol = next;
    }
    if boc != 0 { len - boc } else { 0 }
}

fn find_end_of_log_message(input: &[u8], no_divider: bool) -> usize {
    let mut end = input.len();
    if !no_divider {
        let mut at = 0;
        while at < input.len() {
            let line_end = input[at..].iter().position(|&byte| byte == b'\n').map_or(input.len(), |offset| at + offset);
            if input[at..].starts_with(b"---") {
                let next = input.get(at + 3).copied().unwrap_or(0);
                if ctype::is_space(next) {
                    end = at;
                    break;
                }
            }
            if line_end >= input.len() {
                break;
            }
            at = line_end + 1;
        }
    }
    end - ignored_log_message_bytes(&input[..end])
}

fn find_trailer_block_start(buf: &[u8]) -> usize {
    let len = buf.len();
    let mut end_of_title = len;
    let mut at = 0;
    while at < len {
        if starts_with_comment(&buf[at..len]) {
            at = next_line(buf, at);
            continue;
        }
        if is_blank_line(&buf[at..]) {
            end_of_title = at;
            break;
        }
        at = next_line(buf, at);
    }
    if at >= len {
        end_of_title = len;
    }
    let mut only_spaces = true;
    let mut recognized_prefix = false;
    let mut trailer_lines = 0i64;
    let mut non_trailer_lines = 0i64;
    let mut possible_continuation = 0i64;
    let mut line = last_line(&buf[..len]);
    while line >= 0 && line as usize >= end_of_title {
        let bol = line as usize;
        let rest = &buf[bol..len];
        if starts_with_comment(rest) {
            non_trailer_lines += possible_continuation;
            possible_continuation = 0;
            line = last_line(&buf[..bol]);
            continue;
        }
        if is_blank_line(rest) {
            if only_spaces {
                line = last_line(&buf[..bol]);
                continue;
            }
            non_trailer_lines += possible_continuation;
            if recognized_prefix && trailer_lines * 3 >= non_trailer_lines {
                return next_line(buf, bol);
            }
            if trailer_lines != 0 && non_trailer_lines == 0 {
                return next_line(buf, bol);
            }
            return len;
        }
        only_spaces = false;
        if rest.starts_with(b"Signed-off-by: ") || rest.starts_with(b"(cherry picked from commit ") {
            trailer_lines += 1;
            possible_continuation = 0;
            recognized_prefix = true;
            line = last_line(&buf[..bol]);
            continue;
        }
        let separator = find_separator(rest);
        if separator >= 1 && !ctype::is_space(rest[0]) {
            trailer_lines += 1;
            possible_continuation = 0;
        } else if ctype::is_space(rest[0]) {
            possible_continuation += 1;
        } else {
            non_trailer_lines += 1;
            non_trailer_lines += possible_continuation;
            possible_continuation = 0;
        }
        let _ = recognized_prefix;
        line = last_line(&buf[..bol]);
    }
    len
}

struct TrailerItem {
    token: Option<Vec<u8>>,
    value: Vec<u8>,
}

fn unfold_value(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len());
    let mut at = 0;
    while at < value.len() {
        let byte = value[at];
        at += 1;
        if byte == b'\n' {
            while at < value.len() && ctype::is_space(value[at]) {
                at += 1;
            }
            out.push(b' ');
        } else {
            out.push(byte);
        }
    }
    trim(&out).to_vec()
}

fn parse_trailers(options: &TrailerOptions, text: &[u8]) -> (Vec<TrailerItem>, usize, usize) {
    let end = find_end_of_log_message(text, options.no_divider);
    let start = find_trailer_block_start(&text[..end]);
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut last_trailer: Option<usize> = None;
    let mut at = start;
    while at < end {
        let line_end = match text[at..end].iter().position(|&byte| byte == b'\n') {
            Some(offset) => at + offset + 1,
            None => end,
        };
        let line = &text[at..line_end];
        if let Some(index) = last_trailer
            && !line.is_empty()
            && ctype::is_space(line[0])
        {
            lines[index].extend_from_slice(line);
            at = line_end;
            continue;
        }
        lines.push(line.to_vec());
        let index = lines.len() - 1;
        last_trailer = (find_separator(line) >= 1).then_some(index);
        at = line_end;
    }
    let mut items = Vec::new();
    for line in lines {
        if starts_with_comment(&line) {
            continue;
        }
        let separator = find_separator(&line);
        if separator >= 1 {
            let separator = separator as usize;
            let token = trim(&line[..separator]).to_vec();
            let mut value = trim(&line[separator + 1..]).to_vec();
            if options.unfold {
                value = unfold_value(&value);
            }
            items.push(TrailerItem { token: Some(token), value });
        } else if !options.only_trailers {
            let mut value = line.clone();
            if value.last() == Some(&b'\n') {
                value.pop();
            }
            items.push(TrailerItem { token: None, value });
        }
    }
    (items, start, end)
}

fn last_non_space_char(text: &[u8]) -> Option<u8> {
    text.iter().rev().copied().find(|&byte| !ctype::is_space(byte))
}

fn filter_matches(options: &TrailerOptions, token: &[u8]) -> bool {
    if options.filter_list.is_empty() {
        return true;
    }
    options.filter_list.iter().any(|(key, len)| token.len() == *len && token.eq_ignore_ascii_case(key))
}

/// Upstream `format_trailers_from_commit`, the body of `%(trailers)`.
pub fn format_trailers_from_commit(options: &TrailerOptions, msg: &[u8]) -> Vec<u8> {
    let (items, start, end) = parse_trailers(options, msg);
    if !options.only_trailers
        && !options.unfold
        && options.filter_list.is_empty()
        && options.separator.is_none()
        && !options.key_only
        && !options.value_only
        && options.key_value_separator.is_none()
    {
        return msg[start..end].to_vec();
    }
    let mut out = Vec::new();
    let origlen = out.len();
    for item in items {
        if let Some(token) = &item.token {
            if !filter_matches(options, token) {
                continue;
            }
            if let Some(separator) = &options.separator
                && out.len() != origlen
            {
                out.extend_from_slice(separator);
            }
            if !options.value_only {
                out.extend_from_slice(token);
            }
            if !options.key_only && !options.value_only {
                if let Some(separator) = &options.key_value_separator {
                    out.extend_from_slice(separator);
                } else if let Some(last) = last_non_space_char(token)
                    && last != b':'
                {
                    out.extend_from_slice(b": ");
                }
            }
            if !options.key_only {
                out.extend_from_slice(&item.value);
            }
            if options.separator.is_none() {
                out.push(b'\n');
            }
        } else if !options.only_trailers {
            if let Some(separator) = &options.separator
                && out.len() != origlen
            {
                out.extend_from_slice(separator);
            }
            out.extend_from_slice(&item.value);
            if options.separator.is_some() {
                let trimmed = ctype::trim_end(&out).len();
                out.truncate(trimmed);
            } else {
                out.push(b'\n');
            }
        }
    }
    out
}
