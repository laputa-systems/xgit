//! Reading rfc2822 headers, RFC 2047 encoded words and the Content-* fields of a message.
//!
//! Ported from upstream Git `mailinfo.c` and `utf8.c`.

use super::input::Input;
use super::{
    is_space, c_str, find_ignore_case, find_subslice, MailInfo, TransferEncoding, HEADERS,
    MAX_BOUNDARIES,
};

/// The value of a header line whose name is `hdr`, case-insensitively, after the colon and
/// following spaces. Upstream `skip_header`.
pub(super) fn skip_header<'a>(line: &'a [u8], hdr: &[u8]) -> Option<&'a [u8]> {
    if line.len() < hdr.len() || !line[..hdr.len()].eq_ignore_ascii_case(hdr) {
        return None;
    }
    let rest = &line[hdr.len()..];
    if rest.first() != Some(&b':') {
        return None;
    }
    let mut value = &rest[1..];
    while let Some((&byte, tail)) = value.split_first() {
        if !is_space(byte) {
            break;
        }
        value = tail;
    }
    Some(value)
}

/// Upstream `is_rfc2822_header`.
fn is_rfc2822_header(line: &[u8]) -> bool {
    if line.starts_with(b"From ") || line.starts_with(b">From ") {
        return true;
    }
    for &byte in line {
        if byte == b':' {
            return true;
        }
        if (33..=57).contains(&byte) || (59..=126).contains(&byte) {
            continue;
        }
        break;
    }
    false
}

/// Upstream `read_one_header_line`: a header line with its folded continuation lines joined,
/// or `false` with the line left as the first body line and a newline added.
pub(super) fn read_one_header_line(line: &mut Vec<u8>, input: &mut Input<'_>) -> bool {
    let Some(mut first) = input.getline_lf() else { return false };
    rtrim(&mut first);
    *line = first;
    if line.is_empty() || !is_rfc2822_header(line) {
        line.push(b'\n');
        return false;
    }
    while let Some(peek) = input.getc() {
        input.ungetc(peek);
        if peek != b' ' && peek != b'\t' {
            break;
        }
        let Some(mut continuation) = input.getline_lf() else { break };
        if let Some(head) = continuation.first_mut() {
            *head = b' ';
        }
        rtrim(&mut continuation);
        line.extend_from_slice(&continuation);
    }
    true
}

/// Upstream `strbuf_rtrim`.
fn rtrim(line: &mut Vec<u8>) {
    let keep = line.iter().rposition(|&byte| !is_space(byte)).map_or(0, |at| at + 1);
    line.truncate(keep);
}

/// Upstream `decode_q_segment`. With `rfc2047`, an underscore is a space.
pub(super) fn decode_q_segment(out: &mut Vec<u8>, segment: &[u8], rfc2047: bool) {
    out.reserve(segment.len());
    let mut at = 0;
    while at < segment.len() {
        let byte = segment[at];
        if byte == 0 {
            break;
        }
        at += 1;
        let mut c = byte;
        if c == b'=' {
            let next = segment.get(at).copied().unwrap_or(0);
            if next == b'\n' || next == 0 {
                break;
            }
            if let Some(decoded) = hex2chr(segment, at) {
                out.push(decoded);
                at += 2;
                continue;
            }
        }
        if rfc2047 && c == b'_' {
            c = b' ';
        }
        out.push(c);
    }
}

fn hex2chr(bytes: &[u8], at: usize) -> Option<u8> {
    fn digit(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let high = digit(*bytes.get(at)?)?;
    let low = digit(*bytes.get(at + 1)?)?;
    Some((high << 4) | low)
}

/// Upstream `decode_b_segment`.
pub(super) fn decode_b_segment(out: &mut Vec<u8>, segment: &[u8]) {
    out.reserve(segment.len());
    let mut position = 0;
    let mut accumulator: u32 = 0;
    for &byte in segment {
        let value: u32 = match byte {
            0 => break,
            b'+' => 62,
            b'/' => 63,
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            _ => continue,
        };
        match position {
            0 => {
                accumulator = value << 2;
                position = 1;
            }
            1 => {
                out.push((accumulator | (value >> 4)) as u8);
                accumulator = (value & 15) << 4;
                position = 2;
            }
            2 => {
                out.push((accumulator | (value >> 2)) as u8);
                accumulator = (value & 3) << 6;
                position = 3;
            }
            _ => {
                out.push((accumulator | value) as u8);
                accumulator = 0;
                position = 0;
            }
        }
    }
}

fn slurp_attr(line: &[u8], name: &[u8], attr: &mut Vec<u8>) -> bool {
    attr.clear();
    let Some(at) = find_ignore_case(line, name) else { return false };
    let mut value = &line[at + name.len()..];
    let end = if value.first() == Some(&b'"') {
        value = &value[1..];
        value.iter().position(|&byte| byte == b'"').unwrap_or(value.len())
    } else {
        value
            .iter()
            .position(|&byte| byte == b';' || byte == b' ' || byte == b'\t')
            .unwrap_or(value.len())
    };
    attr.extend_from_slice(&value[..end]);
    true
}

fn has_attr_value(line: &[u8], name: &[u8], value: &[u8]) -> bool {
    let mut attr = Vec::new();
    slurp_attr(line, name, &mut attr) && attr.eq_ignore_ascii_case(value)
}

impl MailInfo {
    pub(super) fn set_header(&mut self, secondary: bool, index: usize, value: &[u8]) {
        let slot = if secondary { &mut self.s_hdr_data[index] } else { &mut self.p_hdr_data[index] };
        match slot {
            Some(existing) => {
                existing.clear();
                existing.extend_from_slice(value);
            }
            None => *slot = Some(value.to_vec()),
        }
    }

    fn parse_header(&mut self, line: &[u8], hdr: &[u8], value: &mut Vec<u8>) -> bool {
        let Some(raw) = skip_header(line, hdr) else { return false };
        value.extend_from_slice(c_str(raw));
        self.decode_header(value);
        true
    }

    /// Upstream `check_header`.
    pub(super) fn check_header(&mut self, line: &[u8], secondary: bool, overwrite: bool) -> bool {
        let present = if secondary { self.s_hdr_data.clone() } else { self.p_hdr_data.clone() };
        for index in 0..HEADERS.len() {
            if present[index].is_none() || overwrite {
                let mut value = Vec::new();
                if self.parse_header(line, HEADERS[index], &mut value) {
                    self.set_header(secondary, index, &value);
                    return true;
                }
            }
        }
        let mut value = Vec::new();
        if self.parse_header(line, b"Content-Type", &mut value) {
            self.handle_content_type(&value);
            return true;
        }
        let mut value = Vec::new();
        if self.parse_header(line, b"Content-Transfer-Encoding", &mut value) {
            self.handle_content_transfer_encoding(&value);
            return true;
        }
        let mut value = Vec::new();
        if self.parse_header(line, b"Message-ID", &mut value) {
            if self.options.add_message_id {
                self.message_id = Some(value);
            }
            return true;
        }
        false
    }

    fn handle_content_type(&mut self, line: &[u8]) {
        let text = c_str(line);
        self.format_flowed = has_attr_value(text, b"format=", b"flowed");
        self.delsp = has_attr_value(text, b"delsp=", b"yes");
        let mut boundary = Vec::new();
        if slurp_attr(text, b"boundary=", &mut boundary) {
            if self.content.len() >= MAX_BOUNDARIES {
                self.error(b"Too many boundaries to handle");
                return;
            }
            let mut delimiter = vec![b'-', b'-'];
            delimiter.extend_from_slice(&boundary);
            self.content.push(delimiter);
        }
        slurp_attr(text, b"charset=", &mut self.charset);
    }

    fn handle_content_transfer_encoding(&mut self, line: &[u8]) {
        let text = c_str(line);
        self.transfer_encoding = if find_ignore_case(text, b"base64").is_some() {
            TransferEncoding::Base64
        } else if find_ignore_case(text, b"quoted-printable").is_some() {
            TransferEncoding::QuotedPrintable
        } else {
            TransferEncoding::DontCare
        };
    }

    fn decode_header(&mut self, it: &mut Vec<u8>) {
        let original = it.clone();
        let decoded = (|| {
            let mut outbuf: Vec<u8> = Vec::new();
            let mut at = 0usize;
            loop {
                if at > original.len() {
                    break;
                }
                let Some(found) = find_subslice(&original[at..], b"=?") else { break };
                let start = at + found;
                if at != start {
                    let has_text = original[at..start].iter().any(|&byte| !is_space(byte));
                    if has_text || at == 0 {
                        outbuf.extend_from_slice(&original[at..start]);
                    }
                }
                let mut ep = start + 2;
                if ep >= original.len() {
                    return None;
                }
                let cp = ep + original[ep..].iter().position(|&byte| byte == b'?')?;
                if cp + 3 > original.len() {
                    return None;
                }
                let charset = original[ep..cp].to_vec();
                let encoding = original[cp + 1];
                if encoding == 0 || original[cp + 2] != b'?' {
                    return None;
                }
                ep = cp + 3 + find_subslice(&original[cp + 3..], b"?=")?;
                let piece = &original[cp + 3..ep];
                let mut dec = Vec::new();
                match encoding.to_ascii_lowercase() {
                    b'b' => decode_b_segment(&mut dec, piece),
                    b'q' => decode_q_segment(&mut dec, piece, true),
                    _ => return None,
                }
                if !self.convert_to_utf8(&mut dec, &charset) {
                    return None;
                }
                outbuf.extend_from_slice(&dec);
                at = ep + 2;
            }
            outbuf.extend_from_slice(&original[at.min(original.len())..]);
            Some(outbuf)
        })();
        match decoded {
            Some(value) => *it = value,
            None => self.input_error = true,
        }
    }
}
