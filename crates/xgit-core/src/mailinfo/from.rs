//! The author name and address of a message, and cleanup of the subject line.
//!
//! Ported from upstream Git `mailinfo.c`.

use super::{MailInfo, c_str, find_subslice, is_space};

/// Upstream `cleanup_space`: every run of whitespace becomes one space.
pub(super) fn cleanup_space(bytes: &mut Vec<u8>) {
    let mut at = 0;
    while at < bytes.len() {
        if is_space(bytes[at]) {
            bytes[at] = b' ';
            let mut count = 0;
            while is_space(bytes.get(at + count + 1).copied().unwrap_or(0)) {
                count += 1;
            }
            bytes.drain(at + 1..at + 1 + count);
        }
        at += 1;
    }
}

fn unquote_comment(out: &mut Vec<u8>, input: &[u8], mut at: usize) -> usize {
    out.push(b'(');
    let mut literal = false;
    let mut depth = 1;
    while at < input.len() {
        let byte = input[at];
        at += 1;
        if literal {
            literal = false;
        } else {
            match byte {
                b'\\' => {
                    literal = true;
                    continue;
                }
                b'(' => {
                    out.push(b'(');
                    depth += 1;
                    continue;
                }
                b')' => {
                    out.push(b')');
                    depth -= 1;
                    if depth == 0 {
                        return at;
                    }
                    continue;
                }
                _ => {}
            }
        }
        out.push(byte);
    }
    at
}

fn unquote_quoted_string(out: &mut Vec<u8>, input: &[u8], mut at: usize) -> usize {
    let mut literal = false;
    while at < input.len() {
        let byte = input[at];
        at += 1;
        if literal {
            literal = false;
        } else {
            match byte {
                b'\\' => {
                    literal = true;
                    continue;
                }
                b'"' => return at,
                _ => {}
            }
        }
        out.push(byte);
    }
    at
}

/// Upstream `unquote_quoted_pair`.
fn unquote_quoted_pair(line: &mut Vec<u8>) {
    let input = std::mem::take(line);
    let mut out = Vec::with_capacity(input.len());
    let mut at = 0;
    while at < input.len() {
        let byte = input[at];
        at += 1;
        match byte {
            b'"' => at = unquote_quoted_string(&mut out, &input, at),
            b'(' => at = unquote_comment(&mut out, &input, at),
            _ => out.push(byte),
        }
    }
    *line = out;
}

/// Whether `name` is worth showing as a name: short and free of `@`, `<` and `>`.
fn sane_name(name: &[u8]) -> bool {
    !name.is_empty() && name.len() <= 60 && !name.iter().any(|&byte| matches!(byte, b'@' | b'<' | b'>'))
}

impl MailInfo {
    fn parse_bogus_from(&mut self, line: &[u8]) {
        let line = c_str(line);
        if !self.email.is_empty() {
            return;
        }
        let Some(bra) = line.iter().position(|&byte| byte == b'<') else { return };
        let Some(ket_offset) = line[bra..].iter().position(|&byte| byte == b'>') else { return };
        let ket = bra + ket_offset;
        self.email = line[bra + 1..ket].to_vec();
        let name = crate::ctype::trim(&line[..bra]).to_vec();
        self.name = if sane_name(&name) { name } else { self.email.clone() };
    }

    /// Upstream `handle_from`.
    pub(super) fn handle_from(&mut self, from: &[u8]) {
        let from = c_str(from);
        let mut f = from.to_vec();
        unquote_quoted_pair(&mut f);
        let Some(mut at) = f.iter().position(|&byte| byte == b'@') else {
            self.parse_bogus_from(from);
            return;
        };
        if !self.email.is_empty() && f[at + 1..].contains(&b'@') {
            return;
        }
        while at > 0 {
            let byte = f[at - 1];
            if is_space(byte) {
                break;
            }
            if byte == b'<' {
                f[at - 1] = b' ';
                break;
            }
            at -= 1;
        }
        let end = f[at..]
            .iter()
            .position(|&byte| matches!(byte, b' ' | b'\n' | b'\t' | b'\r' | 0x0b | 0x0c | b'>'))
            .map_or(f.len(), |offset| at + offset);
        self.email.clear();
        self.email.extend_from_slice(&f[at..end]);
        let remove = end - at + usize::from(end < f.len());
        f.drain(at..at + remove);
        cleanup_space(&mut f);
        let mut trimmed = crate::ctype::trim(&f).to_vec();
        if trimmed.first() == Some(&b'(') && trimmed.len() > 1 && trimmed.last() == Some(&b')') {
            trimmed.remove(0);
            trimmed.pop();
        }
        self.name = if sane_name(&trimmed) { trimmed } else { self.email.clone() };
    }

    /// Upstream `cleanup_subject`.
    pub(super) fn cleanup_subject(&self, subject: &mut Vec<u8>) {
        let mut at = 0;
        while at < subject.len() {
            match subject[at] {
                b'r' | b'R' => {
                    if subject.len() <= at + 3 {
                        break;
                    }
                    if matches!(subject[at + 1], b'e' | b'E') && subject[at + 2] == b':' {
                        subject.drain(at..at + 3);
                        continue;
                    }
                    break;
                }
                b' ' | b'\t' | b':' => {
                    subject.remove(at);
                    continue;
                }
                b'[' => {
                    let tail = &subject[at..];
                    let end = tail.iter().position(|&byte| byte == 0).unwrap_or(tail.len());
                    let Some(offset) = tail[..end].iter().position(|&byte| byte == b']') else {
                        break;
                    };
                    let remove = offset + 1;
                    let patch = 7 <= remove && find_subslice(&subject[at..at + remove], b"PATCH").is_some();
                    if !self.options.keep_non_patch_brackets_in_subject || patch {
                        subject.drain(at..at + remove);
                    } else {
                        at += remove;
                        if subject.get(at).copied().is_some_and(is_space) {
                            at += 1;
                        }
                    }
                    continue;
                }
                _ => break,
            }
        }
        let trimmed = crate::ctype::trim(subject).to_vec();
        *subject = trimmed;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mailinfo::{Options, QuotedCr};

    fn handle(line: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let options = Options::default();
        let mut mailinfo = MailInfo::new(&options, b"patch");
        mailinfo.handle_from(line);
        (mailinfo.name, mailinfo.email)
    }

    #[test]
    fn cleanup_space_collapses_runs() {
        let mut bytes = b"  a \t b\n".to_vec();
        cleanup_space(&mut bytes);
        assert_eq!(bytes, b" a b ".to_vec());
    }

    #[test]
    fn cleanup_subject_strips_re_brackets_and_space() {
        let options = Options::default();
        let mailinfo = MailInfo::new(&options, b"patch");
        let mut subject = b"Re: [PATCH] [other] message".to_vec();
        mailinfo.cleanup_subject(&mut subject);
        assert_eq!(subject, b"message");
        let folded = Options { keep_non_patch_brackets_in_subject: true, ..Options::default() };
        let mailinfo = MailInfo::new(&folded, b"patch");
        let mut subject = b"[other] message".to_vec();
        mailinfo.cleanup_subject(&mut subject);
        assert_eq!(subject, b"[other] message");
    }

    #[test]
    fn unquoting_handles_quoted_strings_and_nested_comments() {
        let mut line = b"(this is \\(really\\) a \"comment\" (honestly)) \"A U Thor\"".to_vec();
        unquote_quoted_pair(&mut line);
        assert_eq!(line, b"(this is (really) a \"comment\" (honestly)) A U Thor".to_vec());
        let mut line = b"bob \"unterminated string".to_vec();
        unquote_quoted_pair(&mut line);
        assert_eq!(line, b"bob unterminated string".to_vec());
        let mut line = b"bob (unterminated comment".to_vec();
        unquote_quoted_pair(&mut line);
        assert_eq!(line, b"bob (unterminated comment".to_vec());
    }

    #[test]
    fn from_headers_give_a_name_and_an_address() {
        assert_eq!(
            handle(b"A (zzz) U Thor <a.u.thor@example.com> (Comment)"),
            (b"A (zzz) U Thor (Comment)".to_vec(), b"a.u.thor@example.com".to_vec())
        );
        assert_eq!(
            handle(b"<a.u.thor@example.com> (A U Thor)"),
            (b"A U Thor".to_vec(), b"a.u.thor@example.com".to_vec())
        );
        assert_eq!(
            handle(b"bare@example.com"),
            (b"bare@example.com".to_vec(), b"bare@example.com".to_vec())
        );
        assert_eq!(
            handle(b"\"Author \\\"The Author\\\" Name\" <somebody@example.com>"),
            (b"Author \"The Author\" Name".to_vec(), b"somebody@example.com".to_vec())
        );
        assert_eq!(
            handle(b"bob \"unterminated string smith <bob@example.com>"),
            (b"bob unterminated string smith".to_vec(), b"bob@example.com".to_vec())
        );
        assert_eq!(
            handle(b"bob (unterminated comment smith <bob@example.com>"),
            (b"bob (unterminated comment smith".to_vec(), b"bob@example.com".to_vec())
        );
    }

    #[test]
    fn quoted_cr_parsing() {
        assert_eq!(QuotedCr::parse(b"nowarn"), Some(QuotedCr::Nowarn));
        assert_eq!(QuotedCr::parse(b"warn"), Some(QuotedCr::Warn));
        assert_eq!(QuotedCr::parse(b"strip"), Some(QuotedCr::Strip));
        assert_eq!(QuotedCr::parse(b"count"), None);
    }
}
