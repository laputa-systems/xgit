//! Signed buffers and the metadata a signature's payload carries.
//!
//! Ported from upstream `gpg-interface.c`, `commit.c` and `tag.c`.

use crate::ident;
use crate::oid::HashKind;

use super::{Format, TrustLevel};

/// What kind of object a signature's payload came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PayloadType {
    #[default]
    Undefined,
    Commit,
    Tag,
    PushCert,
}

/// What checking one signature found.
#[derive(Clone, Debug, Default)]
pub struct SignatureCheck {
    /// The signed bytes, without the signature itself.
    pub payload: Option<Vec<u8>>,
    pub payload_type: PayloadType,
    /// The timestamp in the payload's signature identity line, or zero.
    pub payload_timestamp: i64,
    /// The verifier's human-readable output.
    pub output: Option<Vec<u8>>,
    /// The verifier's status output, printed under `--raw`.
    pub gpg_status: Option<Vec<u8>>,
    /// `N` for no result yet, `G` good, `Y` good with expired key, `B` bad, `E` error.
    pub result: u8,
    pub signer: Option<Vec<u8>>,
    pub key: Option<Vec<u8>>,
    pub fingerprint: Option<Vec<u8>>,
    pub primary_key_fingerprint: Option<Vec<u8>>,
    pub trust_level: TrustLevel,
    /// Whether verification succeeded and its trust reaches the configured minimum.
    /// Upstream `check_signature`'s return value.
    pub verified: bool,
}

impl SignatureCheck {
    /// The signed bytes, when a signature was found.
    pub fn payload(&self) -> Option<&[u8]> {
        self.payload.as_deref()
    }

    pub fn payload_len(&self) -> usize {
        self.payload.as_ref().map_or(0, Vec::len)
    }

    /// Clears everything parsed or produced from the last signature.
    pub fn clear(&mut self) {
        self.verified = false;
        self.payload = None;
        self.output = None;
        self.gpg_status = None;
        self.signer = None;
        self.key = None;
        self.fingerprint = None;
        self.primary_key_fingerprint = None;
    }
}

/// Where the embedded detached signature of `buf` starts, or its end if there is none.
/// Upstream `parse_signed_buffer`.
pub fn parse_signed_buffer(buf: &[u8]) -> usize {
    let mut at = 0usize;
    let mut matched = buf.len();
    while at < buf.len() {
        if Format::from_signature(&buf[at..]).is_some() {
            matched = at;
        }
        at += match buf[at..].iter().position(|&byte| byte == b'\n') {
            Some(end) => end + 1,
            None => buf.len(),
        };
    }
    matched
}

/// Removes `gpgsig` and `gpgsig-sha256` headers from `buf`; returns whether one was found.
/// Upstream `remove_signature`.
pub fn remove_signature(buf: &mut Vec<u8>) -> bool {
    let tail = buf.len();
    let mut line = 0usize;
    let mut final_buf = Vec::with_capacity(tail);
    let mut signature_found = false;
    let mut in_signature = false;
    while line < tail {
        let mut next = match buf[line..].iter().position(|&byte| byte == b'\n') {
            Some(end) => line + end + 1,
            None => tail,
        };
        let starts = buf[line];
        if in_signature && starts == b' ' {
            // Still inside a signature; ignore the continuation line.
        } else if buf[line..next].starts_with(b"gpgsig") {
            for header in [b"gpgsig".as_slice(), b"gpgsig-sha256"] {
                if let Some(rest) = buf[line..next].strip_prefix(header)
                    && rest.first() == Some(&b' ')
                {
                    signature_found = true;
                    in_signature = true;
                }
            }
        } else {
            if starts == b'\n' {
                next = tail;
            }
            in_signature = false;
            final_buf.extend_from_slice(&buf[line..next]);
        }
        line = next;
    }
    *buf = final_buf;
    signature_found
}

/// Splits a signed commit into the payload that was signed and its `gpgsig` header value,
/// for `hash`. Upstream `parse_buffer_signed_by_header`; `None` when there is no signature
/// header for that hash.
pub fn parse_buffer_signed_by_header(buffer: &[u8], hash: HashKind) -> Option<(Vec<u8>, Vec<u8>)> {
    let header: &[u8] = if hash == HashKind::Sha1 { b"gpgsig" } else { b"gpgsig-sha256" };
    let mut payload = Vec::new();
    let mut signature = Vec::new();
    let mut in_signature = false;
    let mut other_signature = false;
    let mut saw_signature = false;
    let mut line_start = 0usize;
    while line_start < buffer.len() {
        let line_end = buffer[line_start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(buffer.len(), |offset| line_start + offset + 1);
        let line = &buffer[line_start..line_end];
        let mut sig: Option<usize> = None;
        if in_signature && line.first() == Some(&b' ') {
            sig = Some(1);
        } else if let Some(rest) = line.strip_prefix(header)
            && rest.first() == Some(&b' ')
        {
            sig = Some(header.len() + 1);
            other_signature = false;
        } else if line.starts_with(b"gpgsig") {
            other_signature = true;
        } else if other_signature && line.first() != Some(&b' ') {
            other_signature = false;
        }
        if let Some(start) = sig {
            signature.extend_from_slice(&line[start..]);
            saw_signature = true;
            in_signature = true;
        } else {
            if line.first() == Some(&b'\n') {
                payload.extend_from_slice(&buffer[line_start..]);
                line_start = buffer.len();
                in_signature = false;
                continue;
            }
            if !other_signature {
                payload.extend_from_slice(line);
            }
            in_signature = false;
        }
        line_start = line_end;
    }
    saw_signature.then_some((payload, signature))
}

/// Splits a signed tag (or signed message) into the signed payload and detached signature.
/// Upstream `parse_signature`. The payload has its signature headers removed.
pub fn parse_signature(buf: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let matched = parse_signed_buffer(buf);
    if matched == buf.len() {
        return None;
    }
    let mut payload = buf[..matched].to_vec();
    remove_signature(&mut payload);
    Some((payload, buf[matched..].to_vec()))
}

fn find_commit_header<'a>(msg: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut line = 0usize;
    while line < msg.len() {
        let eol = msg[line..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(msg.len(), |end| line + end);
        if eol == line {
            return None;
        }
        if eol - line > key.len()
            && &msg[line..line + key.len()] == key
            && msg[line + key.len()] == b' '
        {
            return Some(&msg[line + key.len() + 1..eol]);
        }
        if eol >= msg.len() {
            return None;
        }
        line = eol + 1;
    }
    None
}

/// Reads the payload's timestamp from its `tagger` or `committer` line. Upstream
/// `parse_payload_metadata`; true when the identity line is missing or malformed.
pub(crate) fn parse_payload_metadata(sigc: &mut SignatureCheck) -> bool {
    let signer_header: &[u8] = match sigc.payload_type {
        PayloadType::Commit => b"committer",
        PayloadType::Tag => b"tagger",
        PayloadType::Undefined | PayloadType::PushCert => return false,
    };
    let Some(payload) = sigc.payload.as_deref() else { return true };
    let Some(ident_line) = find_commit_header(payload, signer_header) else { return true };
    if ident_line.is_empty() {
        return true;
    }
    let Some(split) = ident::split_ident_line(ident_line) else { return true };
    if sigc.payload_timestamp == 0
        && let Some(date) = split.date
        && let Ok(text) = std::str::from_utf8(date)
        && let Ok(timestamp) = text.parse::<i64>()
    {
        sigc.payload_timestamp = timestamp;
    }
    false
}
