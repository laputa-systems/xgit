//! Walking the body of a message: MIME boundaries, transfer encodings, flowed text, scissors,
//! in-body headers, and the split between commit message and patch.
//!
//! Ported from upstream Git `mailinfo.c`.

use super::c_str;
use super::header::{decode_b_segment, decode_q_segment, read_one_header_line, skip_header};
use super::input::Input;
use super::{HEADERS, MailInfo, QuotedCr, TransferEncoding, is_space};

impl MailInfo {
    fn is_multipart_boundary(&self, line: &[u8]) -> bool {
        let Some(top) = self.content.last() else { return false };
        top.len() <= line.len() && line[..top.len()] == top[..]
    }

    fn find_boundary(&mut self, line: &mut Vec<u8>, input: &mut Input<'_>) -> bool {
        while let Some(next) = input.getline_lf() {
            *line = next;
            if self.content.last().is_some() && self.is_multipart_boundary(line) {
                return true;
            }
        }
        false
    }

    fn handle_boundary(&mut self, line: &mut Vec<u8>, input: &mut Input<'_>) -> bool {
        let mut newline = vec![b'\n'];
        loop {
            let Some(top_len) = self.content.last().map(Vec::len) else { return false };
            if line.len() >= top_len + 2 && &line[top_len..top_len + 2] == b"--" {
                if self.content.pop().is_none() {
                    self.error(b"Detected mismatched boundaries, can't recover");
                    return false;
                }
                self.handle_filter(&mut newline);
                newline.clear();
                if self.input_error {
                    return false;
                }
                if !self.find_boundary(line, input) {
                    return false;
                }
                continue;
            }
            self.transfer_encoding = TransferEncoding::DontCare;
            self.charset.clear();
            while read_one_header_line(line, input) {
                self.check_header(line, false, false);
            }
            return match input.getline_lf() {
                Some(mut next) => {
                    next.push(b'\n');
                    *line = next;
                    true
                }
                None => false,
            };
        }
    }

    fn decode_transfer_encoding(&mut self, line: &mut Vec<u8>) {
        let mut decoded = Vec::new();
        match self.transfer_encoding {
            TransferEncoding::QuotedPrintable => decode_q_segment(&mut decoded, line, false),
            TransferEncoding::Base64 => decode_b_segment(&mut decoded, line),
            TransferEncoding::DontCare => return,
        }
        *line = decoded;
    }

    fn summarize_quoted_cr(&mut self) {
        if self.have_quoted_cr && self.options.quoted_cr == QuotedCr::Warn {
            self.warning(b"quoted CRLF detected");
        }
    }

    fn handle_filter_flowed(&mut self, line: &mut Vec<u8>, prev: &mut Vec<u8>) {
        let mut len = line.len();
        if !self.format_flowed {
            if len >= 2 && line[len - 2] == b'\r' && line[len - 1] == b'\n' {
                self.have_quoted_cr = true;
                if self.options.quoted_cr == QuotedCr::Strip {
                    line.truncate(len - 2);
                    line.push(b'\n');
                }
            }
            self.handle_filter(line);
            return;
        }
        if len > 0 && line[len - 1] == b'\n' {
            len -= 1;
            if len > 0 && line[len - 1] == b'\r' {
                len -= 1;
            }
        }
        if line.starts_with(b"-- ") && len == 3 {
            if !prev.is_empty() {
                self.handle_filter(prev);
                prev.clear();
            }
            self.handle_filter(line);
            return;
        }
        if len > 0 && line[0] == b' ' {
            line.remove(0);
            len -= 1;
        }
        if len > 0 && line[len - 1] == b' ' {
            let keep = len - usize::from(self.delsp);
            prev.extend_from_slice(&line[..keep]);
            return;
        }
        let mut merged = std::mem::take(prev);
        merged.extend_from_slice(line);
        *line = merged;
        self.handle_filter(line);
    }

    pub(super) fn handle_body(&mut self, line: &mut Vec<u8>, input: &mut Input<'_>) {
        let mut prev: Vec<u8> = Vec::new();
        if self.content.last().is_some() && !self.find_boundary(line, input) {
            return;
        }
        loop {
            if self.content.last().is_some() && self.is_multipart_boundary(line) {
                if !prev.is_empty() {
                    self.handle_filter(&mut prev);
                    prev.clear();
                }
                self.summarize_quoted_cr();
                self.have_quoted_cr = false;
                if !self.handle_boundary(line, input) {
                    return;
                }
            }
            self.decode_transfer_encoding(line);
            match self.transfer_encoding {
                TransferEncoding::Base64 | TransferEncoding::QuotedPrintable => {
                    let mut combined = std::mem::take(&mut prev);
                    combined.extend_from_slice(line);
                    *line = combined;
                    let pieces = split_lines(line);
                    let count = pieces.len();
                    for (index, mut piece) in pieces.into_iter().enumerate() {
                        if index + 1 == count && piece.last().copied() != Some(b'\n') {
                            prev.extend_from_slice(&piece);
                            break;
                        }
                        self.handle_filter_flowed(&mut piece, &mut prev);
                    }
                }
                TransferEncoding::DontCare => self.handle_filter_flowed(line, &mut prev),
            }
            if self.input_error {
                break;
            }
            match input.getwholeline() {
                Some(next) => *line = next,
                None => break,
            }
        }
        if !prev.is_empty() {
            self.handle_filter(&mut prev);
        }
        self.summarize_quoted_cr();
        self.flush_inbody_header_accum();
    }

    fn handle_patch(&mut self, line: &[u8]) {
        self.patch.extend_from_slice(line);
        self.patch_lines += 1;
    }

    fn handle_filter(&mut self, line: &mut Vec<u8>) {
        if self.filter_stage == 0 {
            if !self.handle_commit_msg(line) {
                return;
            }
            self.filter_stage = 1;
        }
        self.handle_patch(line);
    }

    fn handle_commit_msg(&mut self, line: &mut Vec<u8>) -> bool {
        if self.header_stage && (line.is_empty() || (line.len() == 1 && line[0] == b'\n')) {
            if !self.inbody_header_accum.is_empty() {
                self.flush_inbody_header_accum();
                self.header_stage = false;
            }
            return false;
        }
        if self.options.use_inbody_headers && self.header_stage {
            self.header_stage = self.check_inbody_header(line);
            if self.header_stage {
                return false;
            }
        } else {
            self.header_stage = false;
        }
        let charset = self.charset.clone();
        if !self.convert_to_utf8(line, &charset) {
            return false;
        }
        if self.options.use_scissors && is_scissors_line(line) {
            self.log_message.clear();
            self.header_stage = true;
            self.s_hdr_data = [None, None, None];
            return false;
        }
        if patchbreak(line) {
            if let Some(message_id) = &self.message_id {
                self.log_message.extend_from_slice(b"Message-ID: ");
                self.log_message.extend_from_slice(message_id);
                self.log_message.push(b'\n');
            }
            return true;
        }
        self.log_message.extend_from_slice(line);
        false
    }

    fn is_inbody_header(&self, line: &[u8]) -> bool {
        HEADERS
            .iter()
            .enumerate()
            .any(|(index, name)| self.s_hdr_data[index].is_none() && skip_header(line, name).is_some())
    }

    fn flush_inbody_header_accum(&mut self) {
        if self.inbody_header_accum.is_empty() {
            return;
        }
        let accum = std::mem::take(&mut self.inbody_header_accum);
        let recognized = self.check_header(&accum, true, false);
        debug_assert!(recognized, "in-body header accumulator must hold a header");
    }

    fn check_inbody_header(&mut self, line: &[u8]) -> bool {
        let begins_whitespace = line.first().is_some_and(|&byte| byte == b' ' || byte == b'\t');
        if !self.inbody_header_accum.is_empty() && begins_whitespace {
            if self.options.use_scissors && is_scissors_line(line) {
                self.flush_inbody_header_accum();
                return false;
            }
            if self.inbody_header_accum.last() == Some(&b'\n') {
                self.inbody_header_accum.pop();
            }
            self.inbody_header_accum.extend_from_slice(line);
            return true;
        }
        self.flush_inbody_header_accum();
        if line.starts_with(b">From") && line.get(5).copied().is_some_and(is_space) {
            return is_format_patch_separator(&line[1..]);
        }
        if line.starts_with(b"[PATCH]") && line.get(7).copied().is_some_and(is_space) {
            self.set_header(true, 1, line);
            return true;
        }
        if self.is_inbody_header(line) {
            self.inbody_header_accum.extend_from_slice(line);
            return true;
        }
        false
    }
}

fn split_lines(line: &[u8]) -> Vec<Vec<u8>> {
    let mut pieces = Vec::new();
    let mut rest = line;
    while !rest.is_empty() {
        let len = rest.iter().position(|&byte| byte == b'\n').map_or(rest.len(), |at| at + 1);
        pieces.push(rest[..len].to_vec());
        rest = &rest[len..];
    }
    pieces
}

/// Upstream `is_format_patch_separator`.
fn is_format_patch_separator(line: &[u8]) -> bool {
    const SAMPLE: &[u8] = b"From e6807f3efca28b30decfecb1732a56c7db1137ee Mon Sep 17 00:00:00 2001\n";
    if line.len() != SAMPLE.len() || !line.starts_with(b"From ") {
        return false;
    }
    if !line[5..45].iter().all(|&byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')) {
        return false;
    }
    line[45..] == SAMPLE[45..]
}

/// Upstream `patchbreak`.
pub(super) fn patchbreak(line: &[u8]) -> bool {
    if line.starts_with(b"diff -") || line.starts_with(b"Index: ") {
        return true;
    }
    if line.len() < 4 || !line.starts_with(b"---") {
        return false;
    }
    let next = line.get(4).copied().unwrap_or(0);
    if line[3] == b' ' && !is_space(next) {
        return true;
    }
    for &byte in &line[3..] {
        if byte == b'\n' {
            return true;
        }
        if !is_space(byte) {
            break;
        }
    }
    false
}

/// Upstream `is_scissors_line`.
pub(super) fn is_scissors_line(line: &[u8]) -> bool {
    let line = c_str(line);
    let mut scissors = 0i64;
    let mut gap = 0i64;
    let mut first_nonblank = None;
    let mut last_nonblank = 0usize;
    let mut perforation = 0i64;
    let mut in_perforation = false;
    let mut at = 0;
    while at < line.len() {
        let byte = line[at];
        if is_space(byte) {
            if in_perforation {
                perforation += 1;
                gap += 1;
            }
            at += 1;
            continue;
        }
        last_nonblank = at;
        if first_nonblank.is_none() {
            first_nonblank = Some(at);
        }
        if byte == b'-' {
            in_perforation = true;
            perforation += 1;
            at += 1;
            continue;
        }
        let pair = &line[at..];
        if pair.starts_with(b">8") || pair.starts_with(b"8<") || pair.starts_with(b">%") || pair.starts_with(b"%<") {
            in_perforation = true;
            perforation += 2;
            scissors += 2;
            at += 2;
            continue;
        }
        in_perforation = false;
        at += 1;
    }
    let visible = match first_nonblank {
        Some(first) => (last_nonblank - first + 1) as i64,
        None => 0,
    };
    scissors != 0 && 8 <= visible && visible < perforation * 3 && gap * 2 < perforation
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scissors_lines_need_enough_perforation() {
        assert!(is_scissors_line(b"-- >8 --\n"));
        assert!(is_scissors_line(b"- - >8 - - please remove everything above this line - - >8 - -\n"));
        assert!(!is_scissors_line(b" This line is not a scissors mark -- >8 -- but talks about it.\n"));
        assert!(!is_scissors_line(b"plain text\n"));
    }

    #[test]
    fn patch_breaks_recognize_diff_and_cvs_headers() {
        assert!(patchbreak(b"diff --git a/x b/x\n"));
        assert!(patchbreak(b"Index: x\n"));
        assert!(patchbreak(b"--- a/x\n"));
        assert!(patchbreak(b"---\n"));
        assert!(patchbreak(b"--- \n"));
        assert!(!patchbreak(b"---x\n"));
        assert!(patchbreak(b"--- foo\n"));
        assert!(!patchbreak(b"text\n"));
    }

    #[test]
    fn format_patch_separator_matches_only_the_sample() {
        assert!(is_format_patch_separator(
            b"From e6807f3efca28b30decfecb1732a56c7db1137ee Mon Sep 17 00:00:00 2001\n"
        ));
        assert!(!is_format_patch_separator(
            b"From e6807f3efca28b30decfecb1732a56c7db1137eZ Mon Sep 17 00:00:00 2001\n"
        ));
    }
}
