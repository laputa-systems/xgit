use crate::oid::HashKind;

/// The first lines of a signature that ends a signed text.
const BEGINNINGS: [&[u8]; 4] = [
    b"-----BEGIN PGP SIGNATURE-----",
    b"-----BEGIN PGP MESSAGE-----",
    b"-----BEGIN SIGNED MESSAGE-----",
    b"-----BEGIN SSH SIGNATURE-----",
];

/// The header with a signature that covers an object's content in this hash.
fn header(hash: HashKind) -> &'static [u8] {
    match hash {
        HashKind::Sha1 => b"gpgsig",
        HashKind::Sha256 => b"gpgsig-sha256",
    }
}

/// Where the signature at the end of `data` starts, or its length without one. Upstream
/// `parse_signed_buffer`.
pub(super) fn start(data: &[u8]) -> usize {
    let (mut at, mut found) = (0, data.len());
    for line in data.split_inclusive(|&byte| byte == b'\n') {
        if BEGINNINGS.iter().any(|beginning| line.starts_with(beginning)) {
            found = at;
        }
        at += line.len();
    }
    found
}

/// Splits the header signature for `hash` off. The first result has no signature header at all.
/// Upstream `parse_buffer_signed_by_header`.
pub(super) fn take_header(data: &[u8], hash: HashKind) -> (Vec<u8>, Vec<u8>) {
    let (mut payload, mut signature) = (Vec::new(), Vec::new());
    let (mut in_signature, mut in_other) = (false, false);
    let mut rest = data;
    while !rest.is_empty() {
        let end = rest.iter().position(|&byte| byte == b'\n').map_or(rest.len(), |end| end + 1);
        let (line, after) = rest.split_at(end);
        let first = line.strip_prefix(header(hash)).and_then(|line| line.strip_prefix(b" "));
        if let Some(text) = line.strip_prefix(b" ").filter(|_| in_signature).or(first) {
            signature.extend_from_slice(text);
            (in_signature, in_other) = (true, false);
            rest = after;
            continue;
        }
        in_signature = false;
        in_other = line.starts_with(b"gpgsig") || in_other && line.starts_with(b" ");
        if line == b"\n" {
            payload.extend_from_slice(rest);
            break;
        }
        if !in_other {
            payload.extend_from_slice(line);
        }
        rest = after;
    }
    (payload, signature)
}

/// Adds `signature` as the last header of `data`. Upstream `add_header_signature`, which works on
/// C strings: a NUL ends the signature, and the headers.
pub(super) fn add_header(data: &mut Vec<u8>, signature: &[u8], hash: HashKind) {
    let text = until_nul(data);
    let end = text.windows(2).position(|pair| pair == b"\n\n").map_or(data.len(), |end| end + 1);
    let mut lines = Vec::new();
    for line in until_nul(signature).split_inclusive(|&byte| byte == b'\n') {
        if lines.is_empty() {
            lines.extend_from_slice(header(hash));
        }
        lines.push(b' ');
        lines.extend_from_slice(line);
    }
    data.splice(end..end, lines);
}

fn until_nul(text: &[u8]) -> &[u8] {
    text.split(|&byte| byte == 0).next().unwrap_or_default()
}
