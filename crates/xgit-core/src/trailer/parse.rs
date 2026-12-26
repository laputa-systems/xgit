//! Finding and parsing the trailer block of a message.

use crate::commit::ignored_log_message_bytes;
use crate::ctype;

use super::config::token_from_item;
use super::{Conf, Settings};

pub(crate) const GIT_GENERATED_PREFIXES: [&[u8]; 2] = [b"Signed-off-by: ", b"(cherry picked from commit "];

#[derive(Clone, Debug)]
pub(crate) struct TrailerBlock {
    pub start: usize,
    pub end: usize,
    pub blank_before: bool,
    pub trailers: Vec<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub(crate) struct TrailerItem {
    pub token: Option<Vec<u8>>,
    pub value: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) struct ArgItem {
    pub token: Vec<u8>,
    pub value: Vec<u8>,
    pub conf: Conf,
}

pub(crate) fn is_blank_line(line: &[u8]) -> bool {
    for &byte in line {
        if byte == b'\n' {
            return true;
        }
        if !ctype::is_space(byte) {
            return false;
        }
    }
    true
}

fn next_line(buf: &[u8], at: usize) -> usize {
    match buf[at..].iter().position(|&byte| byte == b'\n') {
        Some(offset) => at + offset + 1,
        None => buf.len(),
    }
}

fn last_line(buf: &[u8], len: usize) -> isize {
    if len == 0 {
        return -1;
    }
    if len == 1 {
        return 0;
    }
    for at in (0..=len - 2).rev() {
        if buf[at] == b'\n' {
            return (at + 1) as isize;
        }
    }
    0
}

pub(crate) fn find_separator(line: &[u8], separators: &[u8]) -> isize {
    let mut whitespace_found = false;
    for (at, &byte) in line.iter().enumerate() {
        if separators.contains(&byte) {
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

fn line_matches_item(line: &[u8], conf: &Conf, length: usize) -> bool {
    let matches = |candidate: &[u8]| {
        candidate.len() >= length && line.len() >= length && candidate[..length].eq_ignore_ascii_case(&line[..length])
    };
    matches(&conf.name) || conf.key.as_deref().is_some_and(matches)
}

fn token_matches_item(token: &[u8], conf: &Conf, length: usize) -> bool {
    let matches = |candidate: &[u8]| {
        candidate.len() >= length && token.len() >= length && candidate[..length].eq_ignore_ascii_case(&token[..length])
    };
    matches(&conf.name) || conf.key.as_deref().is_some_and(matches)
}

pub(crate) fn parse_trailer(settings: &Settings, line: &[u8], separator_pos: isize) -> (Vec<u8>, Vec<u8>, Conf) {
    let (mut token, value) = if separator_pos != -1 {
        let at = separator_pos as usize;
        (ctype::trim(&line[..at]).to_vec(), ctype::trim(&line[at + 1..]).to_vec())
    } else {
        (ctype::trim(line).to_vec(), Vec::new())
    };
    let tok_len = super::token_len_without_separator(&token);
    let mut conf = settings.default_conf.clone();
    for item in &settings.items {
        if token_matches_item(&token, item, tok_len) {
            let old = token.clone();
            token = token_from_item(item, Some(old));
            conf = item.clone();
            break;
        }
    }
    (token, value, conf)
}

fn find_trailer_block_start(buf: &[u8], settings: &Settings) -> usize {
    let len = buf.len();
    let mut only_spaces = true;
    let mut recognized_prefix = false;
    let mut trailer_lines: i64 = 0;
    let mut non_trailer_lines: i64 = 0;
    let mut possible_continuation_lines: i64 = 0;

    let mut scan = 0usize;
    while scan < len {
        let line = &buf[scan..];
        if !settings.comment_line.is_empty() && line.starts_with(&settings.comment_line) {
            scan = next_line(buf, scan);
            continue;
        }
        if is_blank_line(line) {
            break;
        }
        scan = next_line(buf, scan);
    }
    let end_of_title = scan;

    let mut line_pos = last_line(buf, len);
    while line_pos >= 0 && line_pos as usize >= end_of_title {
        let bol = line_pos as usize;
        let line = &buf[bol..];
        if !settings.comment_line.is_empty() && line.starts_with(&settings.comment_line) {
            non_trailer_lines += possible_continuation_lines;
            possible_continuation_lines = 0;
            line_pos = last_line(buf, bol);
            continue;
        }
        if is_blank_line(line) {
            if only_spaces {
                line_pos = last_line(buf, bol);
                continue;
            }
            non_trailer_lines += possible_continuation_lines;
            if recognized_prefix && trailer_lines * 3 >= non_trailer_lines
                || trailer_lines != 0 && non_trailer_lines == 0
            {
                return next_line(buf, bol);
            }
            return len;
        }
        only_spaces = false;
        let mut recognized = false;
        for prefix in GIT_GENERATED_PREFIXES {
            if line.starts_with(prefix) {
                trailer_lines += 1;
                possible_continuation_lines = 0;
                recognized_prefix = true;
                recognized = true;
                break;
            }
        }
        if recognized {
            line_pos = last_line(buf, bol);
            continue;
        }
        let separator_pos = find_separator(line, &settings.separators);
        if separator_pos >= 1 && !ctype::is_space(line[0]) {
            trailer_lines += 1;
            possible_continuation_lines = 0;
            if !recognized_prefix
                && settings
                    .items
                    .iter()
                    .any(|item| line_matches_item(line, item, separator_pos as usize))
            {
                recognized_prefix = true;
            }
        } else if ctype::is_space(line[0]) {
            possible_continuation_lines += 1;
        } else {
            non_trailer_lines += 1;
            non_trailer_lines += possible_continuation_lines;
            possible_continuation_lines = 0;
        }
        line_pos = last_line(buf, bol);
    }
    len
}

fn ends_with_blank_line(buf: &[u8], len: usize) -> bool {
    let last = last_line(buf, len);
    if last < 0 {
        return false;
    }
    let bol = last as usize;
    is_blank_line(&buf[bol..len])
}

fn unfold_value(value: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len());
    let mut at = 0usize;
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
    ctype::trim(&out).to_vec()
}

pub(crate) fn find_end_of_log_message(input: &[u8], no_divider: bool, comment_line: &[u8]) -> usize {
    let mut end = input.len();
    if !no_divider {
        let mut at = 0usize;
        while at < input.len() {
            if input[at..].starts_with(b"---")
                && input.get(at + 3).is_some_and(|&byte| ctype::is_space(byte))
            {
                end = at;
                break;
            }
            let next = next_line(input, at);
            if next >= input.len() {
                break;
            }
            at = next;
        }
    }
    if comment_line.is_empty() {
        end
    } else {
        end - ignored_log_message_bytes(&input[..end], comment_line)
    }
}

fn trailer_block_get(settings: &Settings, no_divider: bool, input: &[u8]) -> TrailerBlock {
    let end_of_log_message = find_end_of_log_message(input, no_divider, &settings.comment_line);
    let trailer_block_start = find_trailer_block_start(&input[..end_of_log_message], settings);
    let mut raw_lines: Vec<Vec<u8>> = Vec::new();
    let mut at = trailer_block_start;
    while at < end_of_log_message {
        let next = next_line(&input[..end_of_log_message], at);
        raw_lines.push(input[at..next].to_vec());
        at = next;
    }
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut last: Option<usize> = None;
    for line in raw_lines {
        if let Some(index) = last
            && line.first().is_some_and(|&byte| ctype::is_space(byte))
        {
            lines[index].extend_from_slice(&line);
            continue;
        }
        let is_trailer = find_separator(&line, &settings.separators) >= 1;
        lines.push(line);
        last = is_trailer.then(|| lines.len() - 1);
    }
    let blank_before = ends_with_blank_line(input, trailer_block_start);
    TrailerBlock { start: trailer_block_start, end: end_of_log_message, blank_before, trailers: lines }
}

pub(crate) fn parse_trailers(
    settings: &Settings,
    opts: &super::ProcessOptions,
    input: &[u8],
) -> (TrailerBlock, Vec<TrailerItem>) {
    let block = trailer_block_get(settings, opts.no_divider, input);
    let mut items = Vec::new();
    for line in &block.trailers {
        if !settings.comment_line.is_empty() && line.starts_with(&settings.comment_line) {
            continue;
        }
        let separator = find_separator(line, &settings.separators);
        if separator >= 1 {
            let (token, mut value, _) = parse_trailer(settings, line, separator);
            if opts.unfold {
                value = unfold_value(value);
            }
            items.push(TrailerItem { token: Some(token), value });
        } else if !opts.only_trailers {
            let mut value = line.clone();
            if value.last() == Some(&b'\n') {
                value.pop();
            }
            items.push(TrailerItem { token: None, value });
        }
    }
    (block, items)
}

pub(crate) fn raw_trailer_lines(settings: &Settings, opts: &super::ProcessOptions, input: &[u8]) -> Vec<Vec<u8>> {
    trailer_block_get(settings, opts.no_divider, input).trailers
}
