use crate::ctype;
use crate::config::Config;
use crate::error::message;
use crate::{Error, Result};

/// Drops trailing whitespace, leading and trailing blank lines, and repeated blank lines.
/// With `comment`, lines that start with it go too. Upstream `strbuf_stripspace`.
pub fn strip(text: &[u8], comment: Option<&[u8]>) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 1);
    let mut blank_pending = false;
    for line in lines(text) {
        if comment.is_some_and(|comment| line.starts_with(comment)) {
            continue;
        }
        let kept = ctype::trim_end(line);
        if kept.is_empty() {
            blank_pending = !out.is_empty();
            continue;
        }
        if std::mem::take(&mut blank_pending) {
            out.push(b'\n');
        }
        out.extend_from_slice(kept);
        out.push(b'\n');
    }
    out
}

/// `core.commentChar` and its alias `core.commentString`; the later setting wins.
pub fn comment_marker(config: &Config) -> Result<Vec<u8>> {
    let names = [&b"core.commentchar"[..], b"core.commentstring"];
    let mut marker = b"#".to_vec();
    for entry in config.entries().iter().filter(|entry| names.contains(&entry.key.as_slice())) {
        let value = entry.string()?;
        let refuse = |problem: &str| Err(Error::Fatal(message([&entry.key as _, &problem as _])));
        if value.is_empty() {
            return refuse(" must have at least one character");
        }
        if value.contains(&b'\n') {
            return refuse(" cannot contain newline");
        }
        // "auto" is only meaningful to commands that inspect the message being edited.
        marker = if value.eq_ignore_ascii_case(b"auto") { b"#".to_vec() } else { value.to_vec() };
    }
    Ok(marker)
}

/// Prefixes every line with `comment`, plus a space unless the line is empty or starts
/// with a tab. Upstream `strbuf_add_commented_lines`.
pub fn comment(text: &[u8], comment: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2);
    for line in lines(text) {
        out.extend_from_slice(comment);
        if !line.is_empty() && line[0] != b'\t' {
            out.push(b' ');
        }
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out
}

fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    let ended = text.strip_suffix(b"\n").unwrap_or(text);
    ended.split(|&byte| byte == b'\n').take(if text.is_empty() { 0 } else { usize::MAX })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_runs_collapse_and_edges_disappear() {
        assert_eq!(strip(b"\n\n a \t\n\n \n\nb", None), b" a\n\nb\n");
        assert_eq!(strip(b" \n\t\n", None), b"");
        assert_eq!(strip(b"", None), b"");
    }

    #[test]
    fn comment_lines_do_not_leave_blank_lines_behind() {
        assert_eq!(strip(b"# x\n\na\n#y\nb\n", Some(b"#")), b"a\nb\n");
    }

    #[test]
    fn commenting_keeps_tabs_and_empty_lines_unpadded() {
        assert_eq!(comment(b"\tone\n\ntwo\n", b"//"), b"//\tone\n//\n// two\n");
    }
}
