//! Commit message cleanup, emptiness checks and subject/body extraction.
//!
//! Ported from upstream `builtin/commit.c`, `sequencer.c`, `pretty.c` and `wt-status.c`.

use std::os::unix::ffi::OsStrExt as _;

use crate::ctype;
use crate::error::message;
use crate::stripspace;
use crate::{Error, Result};

/// How a commit message is cleaned before it is stored. Upstream
/// `enum commit_msg_cleanup_mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupMode {
    None,
    Space,
    All,
    Scissors,
}

pub const SIGN_OFF_HEADER: &[u8] = b"Signed-off-by: ";
pub const CUT_LINE: &[u8] = b"------------------------ >8 ------------------------\n";
pub const CUT_EXPLANATION: &[u8] = b"Do not modify or remove the line above.\nEverything below it will be ignored.";

/// Upstream `get_cleanup_mode`.
pub fn cleanup_mode(cleanup_arg: Option<&[u8]>, use_editor: bool) -> Result<CleanupMode> {
    match cleanup_arg {
        None | Some(b"default") => Ok(if use_editor { CleanupMode::All } else { CleanupMode::Space }),
        Some(b"verbatim") => Ok(CleanupMode::None),
        Some(b"whitespace") => Ok(CleanupMode::Space),
        Some(b"strip") => Ok(CleanupMode::All),
        Some(b"scissors") => Ok(if use_editor { CleanupMode::Scissors } else { CleanupMode::Space }),
        Some(other) => Err(Error::Fatal(message([&"Invalid cleanup mode " as _, &other as _]))),
    }
}

/// Upstream `wt_status_locate_end`.
pub fn locate_end(text: &[u8], comment_line: &[u8]) -> usize {
    let mut pattern = b"\n".to_vec();
    pattern.extend_from_slice(comment_line);
    pattern.push(b' ');
    pattern.extend_from_slice(CUT_LINE);
    let mut len = text.len();
    let first = &pattern[1..];
    if text.starts_with(first) {
        return 0;
    }
    if let Some(at) = find_subslice(text, &pattern) {
        let new_len = at + 1;
        if new_len < len {
            len = new_len;
        }
    }
    len
}

/// Upstream `wt_status_append_cut_line`.
pub fn append_cut_line(out: &mut Vec<u8>, comment_line: &[u8]) {
    out.extend_from_slice(comment_line);
    out.push(b' ');
    out.extend_from_slice(CUT_LINE);
    for line in CUT_EXPLANATION.split(|&byte| byte == b'\n') {
        out.extend_from_slice(comment_line);
        out.push(b' ');
        out.extend_from_slice(line);
        out.push(b'\n');
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// Upstream `ignored_log_message_bytes`: the trailing bytes of a message that are ignored for
/// the footer, including trailing comments, `Conflicts:` entries and anything below a cut line.
pub fn ignored_log_message_bytes(buf: &[u8], comment_line: &[u8]) -> usize {
    let len = buf.len();
    let cutoff = locate_end(buf, comment_line);
    let mut boc = 0usize;
    let mut bol = 0usize;
    let mut in_old_conflicts_block = false;
    while bol < cutoff {
        let next_line = match buf[bol..].iter().position(|&byte| byte == b'\n') {
            Some(offset) => bol + offset + 1,
            None => len,
        };
        let starts_comment = cutoff >= bol
            && comment_line.len() <= cutoff - bol
            && buf[bol..bol + comment_line.len()] == *comment_line;
        if starts_comment || buf[bol] == b'\n' {
            if boc == 0 {
                boc = bol;
            }
        } else if buf[bol..].starts_with(b"Conflicts:\n") {
            in_old_conflicts_block = true;
            if boc == 0 {
                boc = bol;
            }
        } else if in_old_conflicts_block && buf[bol] == b'\t' {
        } else if boc != 0 {
            boc = 0;
            in_old_conflicts_block = false;
        }
        bol = next_line;
    }
    if boc != 0 { len - boc } else { len - cutoff }
}

/// Upstream `cleanup_message`.
pub fn cleanup_message(text: &mut Vec<u8>, mode: CleanupMode, verbose: usize, comment_line: &[u8]) {
    if verbose > 0 || mode == CleanupMode::Scissors {
        let end = locate_end(text, comment_line);
        text.truncate(end);
    }
    if mode != CleanupMode::None {
        let comment = if mode == CleanupMode::All { Some(comment_line) } else { None };
        *text = stripspace::strip(text, comment);
    }
}

fn rest_is_empty(text: &[u8], start: usize) -> bool {
    let mut at = start;
    while at < text.len() {
        let eol = text[at..].iter().position(|&byte| byte == b'\n').map_or(text.len(), |offset| at + offset);
        let line = &text[at..eol];
        if line.starts_with(SIGN_OFF_HEADER) {
            at = (eol + 1).min(text.len());
            continue;
        }
        if line.iter().any(|&byte| !ctype::is_space(byte)) {
            return false;
        }
        at = (eol + 1).min(text.len());
    }
    true
}

/// Upstream `message_is_empty`.
pub fn message_is_empty(text: &[u8], mode: CleanupMode) -> bool {
    if mode == CleanupMode::None && !text.is_empty() {
        return false;
    }
    rest_is_empty(text, 0)
}

/// Upstream `template_untouched`.
pub fn template_untouched(
    text: &[u8],
    template_file: Option<&[u8]>,
    mode: CleanupMode,
    comment_line: &[u8],
) -> bool {
    if mode == CleanupMode::None && !text.is_empty() {
        return false;
    }
    let Some(template_file) = template_file else { return false };
    let Ok(template) = std::fs::read(std::ffi::OsStr::from_bytes(template_file)) else { return false };
    if template.is_empty() {
        return false;
    }
    let comment = if mode == CleanupMode::All { Some(comment_line) } else { None };
    let stripped = stripspace::strip(&template, comment);
    let start = text.strip_prefix(stripped.as_slice()).map_or(0, |rest| text.len() - rest.len());
    rest_is_empty(text, start)
}

/// Upstream `get_one_line`: the line including its newline.
fn one_line(text: &[u8]) -> usize {
    match text.iter().position(|&byte| byte == b'\n') {
        Some(at) => at + 1,
        None => text.len(),
    }
}

fn trimmed_line_len(line: &[u8]) -> usize {
    let mut len = line.len();
    while len > 0 && ctype::is_space(line[len - 1]) {
        len -= 1;
    }
    len
}

/// Upstream `skip_blank_lines`.
pub fn skip_blank_lines(text: &[u8]) -> &[u8] {
    let mut rest = text;
    loop {
        let len = one_line(rest);
        if len == 0 {
            return rest;
        }
        if trimmed_line_len(&rest[..len]) != 0 {
            return rest;
        }
        rest = &rest[len..];
    }
}

/// The position just after the first paragraph, as `commit_subject_length` returns it.
pub fn commit_subject_length(text: &[u8]) -> usize {
    let mut at = 0usize;
    while at < text.len() {
        let next = skip_blank_lines(&text[at..]);
        if next.len() != text.len() - at {
            break;
        }
        let line = one_line(&text[at..]);
        at += line;
    }
    at
}

/// Upstream `format_subject`: the first paragraph, one line, lines joined by `separator`.
pub fn format_subject(message: &[u8], separator: &[u8]) -> Vec<u8> {
    let mut rest = skip_blank_lines(message);
    let mut out = Vec::new();
    let mut first = true;
    while !rest.is_empty() {
        let len = one_line(rest);
        let trimmed = trimmed_line_len(&rest[..len]);
        if trimmed == 0 {
            break;
        }
        if !first {
            out.extend_from_slice(separator);
        }
        out.extend_from_slice(&rest[..trimmed]);
        first = false;
        rest = &rest[len..];
    }
    out
}

/// Upstream `%b`: the message after the first paragraph and the blank lines after it.
pub fn body(message: &[u8]) -> &[u8] {
    let mut rest = skip_blank_lines(message);
    while !rest.is_empty() {
        let len = one_line(rest);
        if trimmed_line_len(&rest[..len]) == 0 {
            break;
        }
        rest = &rest[len..];
    }
    skip_blank_lines(rest)
}

/// The first line after leading blank lines, as `find_commit_subject` names it.
pub fn first_subject_line(message: &[u8]) -> &[u8] {
    let rest = skip_blank_lines(message);
    let len = one_line(rest);
    &rest[..len.min(rest.len())]
}

/// Upstream `complete_line`.
pub fn complete_line(text: &mut Vec<u8>) {
    if !text.is_empty() && text.last() != Some(&b'\n') {
        text.push(b'\n');
    }
}


/// Upstream `adjust_comment_line_char`: with `core.commentChar=auto`, chooses the first
/// candidate that no line of the message starts with. The trailing ignored part does not
/// count.
pub fn adjust_comment_line_char(text: &[u8], comment_line: &[u8]) -> Result<Vec<u8>> {
    let candidates = b"#;@!$%^&|:";
    let cutoff = text.len() - ignored_log_message_bytes(text, comment_line);
    if !text.contains(&b'#') {
        return Ok(b"#".to_vec());
    }
    let mut used = [false; 10];
    let mark = |used: &mut [bool; 10], byte: u8| {
        if let Some(at) = candidates.iter().position(|&candidate| candidate == byte) {
            used[at] = true;
        }
    };
    if let Some(&first) = text.first() {
        mark(&mut used, first);
    }
    let mut at = 0usize;
    while at + 1 < cutoff {
        if (text[at] == b'\n' || text[at] == b'\r') && text[at + 1] != 0 {
            mark(&mut used, text[at + 1]);
        }
        at += 1;
    }
    for (index, &candidate) in candidates.iter().enumerate() {
        if !used[index] {
            return Ok(vec![candidate]);
        }
    }
    Err(Error::Fatal(
        b"unable to select a comment character that is not used\nin the current commit message".to_vec(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_for_editor_and_message_modes() {
        let mut text = b"\n# c\n a \n\n\nb\n".to_vec();
        cleanup_message(&mut text, CleanupMode::All, 0, b"#");
        assert_eq!(text, b"a\n\nb\n");
        let mut text = b" # c \n\n".to_vec();
        cleanup_message(&mut text, CleanupMode::Space, 0, b"#");
        assert_eq!(text, b" # c\n");
    }

    #[test]
    fn empty_messages_ignore_blank_lines_and_signoffs() {
        assert!(message_is_empty(b" \n\nSigned-off-by: A <a>\n", CleanupMode::All));
        assert!(!message_is_empty(b"", CleanupMode::None));
        assert!(message_is_empty(b"", CleanupMode::All));
        assert!(!message_is_empty(b"x\n", CleanupMode::All));
    }

    #[test]
    fn subject_joins_paragraph_lines_and_body_skips_it() {
        let message = b"one \ntwo\n\nbody\nmore\n";
        assert_eq!(format_subject(message, b" "), b"one two");
        assert_eq!(body(message), b"body\nmore\n");
        assert_eq!(commit_subject_length(b"amend! x\n\nbody\n"), 9);
    }

    #[test]
    fn cut_lines_bound_the_message() {
        let mut text = b"subject\n# ------------------------ >8 ------------------------\nignored\n".to_vec();
        assert_eq!(locate_end(&text, b"#"), 8);
        cleanup_message(&mut text, CleanupMode::Scissors, 0, b"#");
        assert_eq!(text, b"subject\n");
        assert_eq!(ignored_log_message_bytes(b"message\n# tail\n", b"#"), 7);
    }
}
