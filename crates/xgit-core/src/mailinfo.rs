//! `git mailinfo`: parse one e-mail message into the commit message, the patch and the author
//! information of a patch e-mail.
//!
//! Ported from upstream Git `mailinfo.c` and `utf8.c`.

mod body;
mod charset;
mod from;
mod header;
mod input;

use crate::ctype::{is_space, without_controls};

use charset::{reencode, same_encoding};
use input::Input;

const FROM: &[u8] = b"From";
const SUBJECT: &[u8] = b"Subject";
const DATE: &[u8] = b"Date";

/// The headers kept for the commit, in the order upstream lists them.
pub(super) const HEADERS: [&[u8]; 3] = [FROM, SUBJECT, DATE];

/// Upstream `MAX_BOUNDARIES` counts an unused slot zero, so four boundaries can be nested.
pub(super) const MAX_BOUNDARIES: usize = 4;

/// What `--quoted-cr` and `mailinfo.quotedCr` do with a CR before a line feed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotedCr {
    Nowarn,
    Warn,
    Strip,
}

impl QuotedCr {
    /// Upstream `mailinfo_parse_quoted_cr_action`.
    pub fn parse(action: &[u8]) -> Option<Self> {
        match action {
            b"nowarn" => Some(Self::Nowarn),
            b"warn" => Some(Self::Warn),
            b"strip" => Some(Self::Strip),
            _ => None,
        }
    }
}

/// What one invocation asks of `mailinfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    pub keep_subject: bool,
    pub keep_non_patch_brackets_in_subject: bool,
    pub add_message_id: bool,
    pub use_scissors: bool,
    pub use_inbody_headers: bool,
    pub quoted_cr: QuotedCr,
    /// The encoding metadata is re-coded to; `None` leaves it as it is.
    pub metainfo_charset: Option<Vec<u8>>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            keep_subject: false,
            keep_non_patch_brackets_in_subject: false,
            add_message_id: false,
            use_scissors: false,
            use_inbody_headers: true,
            quoted_cr: QuotedCr::Warn,
            metainfo_charset: None,
        }
    }
}

/// What one message produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    /// The commit message, written to the `<msg>` file.
    pub log_message: Vec<u8>,
    /// The patch, written to the `<patch>` file.
    pub patch: Vec<u8>,
    /// The `Author:`, `Email:`, `Subject:` and `Date:` lines, written to standard output.
    pub info: Vec<u8>,
    /// Lines upstream would print on standard error, in order.
    pub diagnostics: Vec<u8>,
    /// 0 when no input error was recorded, 1 otherwise.
    pub status: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransferEncoding {
    DontCare,
    QuotedPrintable,
    Base64,
}

pub(super) struct MailInfo {
    pub(super) options: Options,
    patch_name: Vec<u8>,
    pub(super) name: Vec<u8>,
    pub(super) email: Vec<u8>,
    pub(super) content: Vec<Vec<u8>>,
    pub(super) charset: Vec<u8>,
    format_flowed: bool,
    delsp: bool,
    pub(super) have_quoted_cr: bool,
    message_id: Option<Vec<u8>>,
    pub(super) transfer_encoding: TransferEncoding,
    pub(super) patch_lines: usize,
    filter_stage: u8,
    header_stage: bool,
    inbody_header_accum: Vec<u8>,
    pub(super) p_hdr_data: [Option<Vec<u8>>; 3],
    pub(super) s_hdr_data: [Option<Vec<u8>>; 3],
    pub(super) log_message: Vec<u8>,
    patch: Vec<u8>,
    info: Vec<u8>,
    diagnostics: Vec<u8>,
    input_error: bool,
}

/// Position of `needle` in `haystack` without regard to ASCII case.
pub(super) fn find_ignore_case(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window.eq_ignore_ascii_case(needle))
}

pub(super) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// The bytes of `text` before its first NUL, as C string functions see them.
pub(super) fn c_str(text: &[u8]) -> &[u8] {
    match text.iter().position(|&byte| byte == 0) {
        Some(end) => &text[..end],
        None => text,
    }
}

impl MailInfo {
    pub(super) fn new(options: &Options, patch_name: &[u8]) -> Self {
        Self {
            options: options.clone(),
            patch_name: patch_name.to_vec(),
            name: Vec::new(),
            email: Vec::new(),
            content: Vec::new(),
            charset: Vec::new(),
            format_flowed: false,
            delsp: false,
            have_quoted_cr: false,
            message_id: None,
            transfer_encoding: TransferEncoding::DontCare,
            patch_lines: 0,
            filter_stage: 0,
            header_stage: true,
            inbody_header_accum: Vec::new(),
            p_hdr_data: [None, None, None],
            s_hdr_data: [None, None, None],
            log_message: Vec::new(),
            patch: Vec::new(),
            info: Vec::new(),
            diagnostics: Vec::new(),
            input_error: false,
        }
    }

    fn diagnose(&mut self, prefix: &[u8], text: &[u8]) {
        self.diagnostics.extend_from_slice(prefix);
        self.diagnostics.extend_from_slice(&without_controls(text));
        self.diagnostics.push(b'\n');
    }

    pub(super) fn error(&mut self, text: &[u8]) {
        self.diagnose(b"error: ", text);
        self.input_error = true;
    }

    pub(super) fn warning(&mut self, text: &[u8]) {
        self.diagnose(b"warning: ", text);
    }

    pub(super) fn convert_to_utf8(&mut self, line: &mut Vec<u8>, charset: &[u8]) -> bool {
        let Some(metainfo) = self.options.metainfo_charset.clone() else { return true };
        if charset.is_empty() {
            return true;
        }
        if same_encoding(&metainfo, charset) {
            return true;
        }
        let Some(converted) = reencode(line, &metainfo, charset) else {
            let mut text = b"cannot convert from ".to_vec();
            text.extend_from_slice(charset);
            text.extend_from_slice(b" to ");
            text.extend_from_slice(&metainfo);
            self.error(&text);
            return false;
        };
        *line = converted;
        true
    }

    fn output_header_lines(&mut self, hdr: &[u8], data: &[u8]) {
        let mut rest = c_str(data);
        loop {
            let (piece, next) = match rest.iter().position(|&byte| byte == b'\n') {
                Some(at) => (&rest[..at], Some(&rest[at + 1..])),
                None => (rest, None),
            };
            self.info.extend_from_slice(hdr);
            self.info.extend_from_slice(b": ");
            self.info.extend_from_slice(piece);
            self.info.push(b'\n');
            match next {
                Some(tail) => rest = tail,
                None => break,
            }
        }
    }

    fn handle_info(&mut self) {
        for index in 0..HEADERS.len() {
            let chosen = if self.patch_lines > 0 && self.s_hdr_data[index].is_some() {
                self.s_hdr_data[index].clone()
            } else {
                self.p_hdr_data[index].clone()
            };
            let Some(mut hdr) = chosen else { continue };
            if hdr.contains(&0) {
                let mut text = b"a NUL byte in '".to_vec();
                text.extend_from_slice(HEADERS[index]);
                text.extend_from_slice(b"' is not allowed.");
                self.error(&text);
            }
            if HEADERS[index] == SUBJECT {
                if !self.options.keep_subject {
                    self.cleanup_subject(&mut hdr);
                    from::cleanup_space(&mut hdr);
                }
                self.output_header_lines(SUBJECT, &hdr);
            } else if HEADERS[index] == FROM {
                from::cleanup_space(&mut hdr);
                self.handle_from(&hdr);
                self.info.extend_from_slice(b"Author: ");
                self.info.extend_from_slice(c_str(&self.name));
                self.info.push(b'\n');
                self.info.extend_from_slice(b"Email: ");
                self.info.extend_from_slice(c_str(&self.email));
                self.info.push(b'\n');
            } else {
                from::cleanup_space(&mut hdr);
                self.info.extend_from_slice(DATE);
                self.info.extend_from_slice(b": ");
                self.info.extend_from_slice(c_str(&hdr));
                self.info.push(b'\n');
            }
        }
        self.info.push(b'\n');
    }

    fn parse(&mut self, input: &[u8]) {
        let mut source = Input::new(input);
        let mut line = Vec::new();
        loop {
            match source.getc() {
                None => {
                    let mut text = b"empty patch: '".to_vec();
                    text.extend_from_slice(&self.patch_name);
                    text.push(b'\'');
                    self.error(&text);
                    return;
                }
                Some(byte) if !is_space(byte) => {
                    source.ungetc(byte);
                    break;
                }
                Some(_) => {}
            }
        }
        while header::read_one_header_line(&mut line, &mut source) {
            self.check_header(&line, false, true);
        }
        self.handle_body(&mut line, &mut source);
        self.handle_info();
    }

    fn into_outcome(self) -> Outcome {
        Outcome {
            log_message: self.log_message,
            patch: self.patch,
            info: self.info,
            diagnostics: self.diagnostics,
            status: u8::from(self.input_error),
        }
    }
}

/// Parses one message. `patch_name` is the path reported when the input is empty.
pub fn run(input: &[u8], options: &Options, patch_name: &[u8]) -> Outcome {
    let mut mailinfo = MailInfo::new(options, patch_name);
    mailinfo.parse(input);
    mailinfo.into_outcome()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_default(input: &[u8]) -> Outcome {
        run(input, &Options::default(), b"patch")
    }

    #[test]
    fn parses_headers_message_and_patch() {
        let input = b"From nobody Mon Sep 17 00:00:00 2001\n\
From: A U Thor <a.u.thor@example.com>\n\
Date: Fri, 9 Jun 2006 00:44:16 -0700\n\
Subject: [PATCH] a commit.\n\
\n\
Here is a patch from A U Thor.\n\
\n\
---\n\
patch\n";
        let outcome = run_default(input);
        assert_eq!(outcome.status, 0);
        assert_eq!(outcome.log_message, b"Here is a patch from A U Thor.\n\n");
        assert_eq!(outcome.patch, b"---\npatch\n");
        assert_eq!(
            outcome.info,
            b"Author: A U Thor\nEmail: a.u.thor@example.com\nSubject: a commit.\nDate: Fri, 9 Jun 2006 00:44:16 -0700\n\n"
        );
        assert!(outcome.diagnostics.is_empty());
    }

    #[test]
    fn empty_input_is_reported_with_the_patch_name() {
        let outcome = run(b"  \n\t", &Options::default(), b"dir/patch");
        assert_eq!(outcome.status, 1);
        assert_eq!(outcome.diagnostics, b"error: empty patch: 'dir/patch'\n");
        assert!(outcome.info.is_empty());
    }

    #[test]
    fn rfc2047_words_are_decoded_and_lws_between_them_dropped() {
        let input = b"Subject: (=?UTF-8?Q?a?= =?UTF-8?B?Yg==?=)\n\n";
        let options = Options { metainfo_charset: Some(b"UTF-8".to_vec()), ..Options::default() };
        let outcome = run(input, &options, b"patch");
        assert_eq!(outcome.info, b"Subject: (ab)\n\n");
    }

    #[test]
    fn inbody_headers_replace_the_subject_and_author_only_with_a_patch() {
        let input = b"From: A U Thor <a.u.thor@example.com>\n\
Subject: check bogus body header\n\
\n\
From: bogus\n\
  - stuff\n\
---\n\
patch\n";
        let outcome = run_default(input);
        assert_eq!(outcome.status, 0);
        assert_eq!(
            outcome.info,
            b"Author: \nEmail: \nSubject: check bogus body header\n\n"
        );
        assert_eq!(outcome.patch, b"---\npatch\n");
    }

    #[test]
    fn quoted_cr_warns_or_strips() {
        let input = b"Subject: x\r\nFrom: A <a@example.com>\r\n\r\nbody\r\n---\r\npatch\r\n";
        let warned = run_default(input);
        assert_eq!(warned.diagnostics, b"warning: quoted CRLF detected\n");
        assert_eq!(warned.log_message, b"body\r\n");
        let options = Options { quoted_cr: QuotedCr::Strip, ..Options::default() };
        let stripped = run(input, &options, b"patch");
        assert!(stripped.diagnostics.is_empty());
        assert_eq!(stripped.log_message, b"body\n");
    }

    #[test]
    fn flowed_lines_join_and_delsp_drops_the_space() {
        let input = b"Content-Type: text/plain; format=flowed\n\nhello \nworld\n";
        let outcome = run_default(input);
        assert_eq!(outcome.log_message, b"hello world\n");
        let input = b"Content-Type: text/plain; format=flowed; delsp=yes\n\nhello \nworld\n";
        let outcome = run_default(input);
        assert_eq!(outcome.log_message, b"helloworld\n");
    }

    #[test]
    fn scissors_drop_everything_before_the_mark() {
        let input = b"Subject: old\n\n\
Discussion before the patch.\n\
Subject: [PATCH] real subject\n\
From: Real Author <real@example.com>\n\
\n\
- - >8 - - please remove everything above this line - - >8 - -\n\
Subject: [PATCH] real subject\n\
From: Real Author <real@example.com>\n\
\n\
Message body.\n\
---\n\
patch\n";
        let options = Options { use_scissors: true, ..Options::default() };
        let outcome = run(input, &options, b"patch");
        assert_eq!(
            outcome.info,
            b"Author: Real Author\nEmail: real@example.com\nSubject: real subject\n\n"
        );
        assert_eq!(outcome.log_message, b"Message body.\n");
    }

    #[test]
    fn message_id_is_appended_before_the_patch() {
        let input = b"From: A <a@example.com>\n\
Message-ID: <id@example.com>\n\
Subject: x\n\
\n\
body\n\
---\n\
patch\n";
        let options = Options { add_message_id: true, ..Options::default() };
        let outcome = run(input, &options, b"patch");
        assert_eq!(outcome.log_message, b"body\nMessage-ID: <id@example.com>\n");
    }
}
