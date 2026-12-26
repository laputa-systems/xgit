//! Reading and printing trailers: the parts of upstream `trailer.c` that
//! `pretty.c` placeholders and `interpret-trailers` need to display a
//! commit's trailer block.

#[derive(Default)]
pub struct Options {
    pub only_trailers: bool,
    pub unfold: bool,
    pub key_only: bool,
    pub value_only: bool,
    pub separator: Option<Vec<u8>>,
    pub key_value_separator: Option<Vec<u8>>,
    pub filter_keys: Vec<Vec<u8>>,
}

struct Item {
    token: Option<Vec<u8>>,
    value: Vec<u8>,
}

const SEPARATORS: &[u8] = b":";
const GIT_GENERATED_PREFIXES: [&[u8]; 2] = [b"Signed-off-by: ", b"(cherry picked from commit "];
const CUT_LINE: &[u8] = b"------------------------ >8 ------------------------\n";

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn trim_ws(text: &[u8]) -> Vec<u8> {
    let mut start = 0usize;
    let mut end = text.len();
    while start < end && is_space(text[start]) {
        start += 1;
    }
    while end > start && is_space(text[end - 1]) {
        end -= 1;
    }
    text[start..end].to_vec()
}

fn next_line(text: &[u8], at: usize) -> usize {
    match text[at..].iter().position(|&byte| byte == b'\n') {
        Some(offset) => at + offset + 1,
        None => text.len(),
    }
}

fn find_separator(line: &[u8]) -> isize {
    let mut whitespace_found = false;
    for (index, &byte) in line.iter().enumerate() {
        if SEPARATORS.contains(&byte) {
            if !whitespace_found && line[index..].starts_with(b"://") {
                return -1;
            }
            return index as isize;
        }
        if !whitespace_found && (byte.is_ascii_alphanumeric() || byte == b'-') {
            continue;
        }
        if index != 0 && (byte == b' ' || byte == b'\t') {
            whitespace_found = true;
            continue;
        }
        break;
    }
    -1
}

fn is_blank_line(line: &[u8]) -> bool {
    let mut at = 0usize;
    while at < line.len() && line[at] != b'\n' && is_space(line[at]) {
        at += 1;
    }
    at == line.len() || line[at] == b'\n'
}

fn last_line(buf: &[u8], len: usize) -> isize {
    if len == 0 {
        return -1;
    }
    if len == 1 {
        return 0;
    }
    let mut index = len as isize - 2;
    while index >= 0 {
        if buf[index as usize] == b'\n' {
            return index + 1;
        }
        index -= 1;
    }
    0
}

fn locate_cut(input: &[u8]) -> usize {
    let mut pattern = b"\n# ".to_vec();
    pattern.extend_from_slice(CUT_LINE);
    if input.starts_with(&pattern[1..]) {
        return 0;
    }
    match input.windows(pattern.len()).position(|window| window == pattern.as_slice()) {
        Some(at) if at + 1 < input.len() => at + 1,
        _ => input.len(),
    }
}

fn ignored_log_message_bytes(buf: &[u8], len: usize) -> usize {
    let cutoff = locate_cut(&buf[..len]);
    let mut boc = 0usize;
    let mut bol = 0usize;
    let mut in_old_conflicts_block = false;
    while bol < cutoff {
        let next = match buf[bol..cutoff].iter().position(|&byte| byte == b'\n') {
            Some(offset) => bol + offset + 1,
            None => cutoff,
        };
        let line = &buf[bol..next];
        if line.starts_with(b"#") || line.first() == Some(&b'\n') {
            if boc == 0 {
                boc = bol;
            }
        } else if line.starts_with(b"Conflicts:\n") {
            in_old_conflicts_block = true;
            if boc == 0 {
                boc = bol;
            }
        } else if in_old_conflicts_block && line.first() == Some(&b'\t') {
        } else if boc != 0 {
            boc = 0;
            in_old_conflicts_block = false;
        }
        bol = next;
    }
    if boc != 0 { len - boc } else { len - cutoff }
}

fn find_end_of_log_message(input: &[u8], no_divider: bool) -> usize {
    let mut end = input.len();
    if !no_divider {
        let mut at = 0usize;
        while at < input.len() {
            let line_end = next_line(input, at);
            let line = &input[at..line_end];
            if let Some(rest) = line.strip_prefix(b"---")
                && rest.first().is_some_and(|&byte| is_space(byte))
            {
                end = at;
                break;
            }
            at = line_end;
        }
    }
    end - ignored_log_message_bytes(input, end)
}

fn find_trailer_block_start(buf: &[u8], len: usize) -> usize {
    let mut only_spaces = true;
    let mut recognized_prefix = false;
    let mut trailer_lines = 0i32;
    let mut non_trailer_lines = 0i32;
    let mut possible_continuation_lines = 0i32;

    let mut at = 0usize;
    while at < len {
        let line = &buf[at..len];
        if line.starts_with(b"#") {
            at = next_line(buf, at).min(len);
            continue;
        }
        if is_blank_line(line) {
            break;
        }
        at = next_line(buf, at).min(len);
    }
    let end_of_title = at;

    let mut line_start = last_line(buf, len);
    while line_start >= end_of_title as isize {
        let start = line_start as usize;
        let line = &buf[start..len];
        if line.starts_with(b"#") {
            non_trailer_lines += possible_continuation_lines;
            possible_continuation_lines = 0;
        } else if is_blank_line(line) {
            if only_spaces {
                line_start = last_line(buf, start);
                continue;
            }
            non_trailer_lines += possible_continuation_lines;
            if (recognized_prefix && trailer_lines * 3 >= non_trailer_lines)
                || (trailer_lines != 0 && non_trailer_lines == 0)
            {
                return next_line(buf, start).min(len);
            }
            return len;
        } else {
            only_spaces = false;
            let mut generated = false;
            for prefix in GIT_GENERATED_PREFIXES {
                if line.starts_with(prefix) {
                    trailer_lines += 1;
                    possible_continuation_lines = 0;
                    recognized_prefix = true;
                    generated = true;
                    break;
                }
            }
            if !generated {
                let separator = find_separator(line);
                if separator >= 1 && !is_space(line[0]) {
                    trailer_lines += 1;
                    possible_continuation_lines = 0;
                } else if is_space(line[0]) {
                    possible_continuation_lines += 1;
                } else {
                    non_trailer_lines += 1;
                    non_trailer_lines += possible_continuation_lines;
                    possible_continuation_lines = 0;
                }
            }
        }
        line_start = last_line(buf, start);
    }
    len
}

fn unfold_value(value: &mut Vec<u8>) {
    let mut out = Vec::with_capacity(value.len());
    let mut at = 0usize;
    while at < value.len() {
        let mut byte = value[at];
        at += 1;
        if byte == b'\n' {
            while at < value.len() && is_space(value[at]) {
                at += 1;
            }
            byte = b' ';
        }
        out.push(byte);
    }
    *value = trim_ws(&out);
}

fn parse_items(input: &[u8], options: &Options) -> Vec<Item> {
    let end = find_end_of_log_message(input, true);
    let start = find_trailer_block_start(input, end);
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut last: Option<usize> = None;
    let mut at = start;
    while at < end {
        let line_end = next_line(input, at).min(end);
        let line = input[at..line_end].to_vec();
        at = line_end;
        if let Some(last_index) = last
            && line.first().is_some_and(|&byte| is_space(byte))
        {
            lines[last_index].extend_from_slice(&line);
            continue;
        }
        let is_trailer = find_separator(&line) >= 1;
        lines.push(line);
        last = if is_trailer { Some(lines.len() - 1) } else { None };
    }
    let mut items = Vec::new();
    for line in lines {
        if line.starts_with(b"#") {
            continue;
        }
        let separator = find_separator(&line);
        if separator >= 1 {
            let separator = separator as usize;
            let token = trim_ws(&line[..separator]);
            let mut value = trim_ws(&line[separator + 1..]);
            if options.unfold {
                unfold_value(&mut value);
            }
            items.push(Item { token: Some(token), value });
        } else if !options.only_trailers {
            let mut value = line;
            if value.last() == Some(&b'\n') {
                value.pop();
            }
            items.push(Item { token: None, value });
        }
    }
    items
}

fn key_matches(filters: &[Vec<u8>], token: &[u8]) -> bool {
    filters.iter().any(|filter| filter.len() == token.len() && filter.eq_ignore_ascii_case(token))
}

fn last_non_space_char(text: &[u8]) -> u8 {
    text.iter().rev().copied().find(|&byte| !is_space(byte)).unwrap_or(0)
}

/// Upstream `format_trailers_from_commit`.
pub fn format_trailers_from_commit(options: &Options, input: &[u8], out: &mut Vec<u8>) {
    let expected_end = find_end_of_log_message(input, true);
    let expected_start = find_trailer_block_start(input, expected_end);
    if !options.only_trailers
        && !options.unfold
        && options.filter_keys.is_empty()
        && options.separator.is_none()
        && !options.key_only
        && !options.value_only
        && options.key_value_separator.is_none()
    {
        out.extend_from_slice(&input[expected_start..expected_end]);
        return;
    }
    let items = parse_items(input, options);
    let origlen = out.len();
    for item in &items {
        if let Some(token) = &item.token {
            if !options.filter_keys.is_empty() && !key_matches(&options.filter_keys, token) {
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
                } else {
                    let last = last_non_space_char(token);
                    if last != 0 && !SEPARATORS.contains(&last) {
                        out.push(SEPARATORS[0]);
                        out.push(b' ');
                    }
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
                while out.last().is_some_and(|&byte| is_space(byte)) {
                    out.pop();
                }
            } else {
                out.push(b'\n');
            }
        }
    }
}
