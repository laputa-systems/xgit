//! Signed buffers and the metadata a signature's payload carries.
//!
//! Ported from upstream `gpg-interface.c`, `commit.c` and `tag.c`.

use crate::ident;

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
