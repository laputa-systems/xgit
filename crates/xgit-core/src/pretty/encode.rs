//! Encoding conversion for commit messages, from upstream `pretty.c`,
//! `utf8.c` and `environment.c`.

use crate::commit_object::{self, Commit};
use crate::config::Config;
use crate::system::Iconv;
use crate::Result;

fn same_utf_encoding(a: &[u8], b: &[u8]) -> bool {
    fn strip(mut text: &[u8]) -> Option<&[u8]> {
        if text.len() < 3 || !text[..3].eq_ignore_ascii_case(b"utf") {
            return None;
        }
        text = &text[3..];
        if text.first() == Some(&b'-') {
            text = &text[1..];
        }
        Some(text)
    }
    match (strip(a), strip(b)) {
        (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
        _ => false,
    }
}

/// Upstream `is_encoding_utf8`, including an unset name meaning UTF-8.
pub fn is_utf8_encoding(name: Option<&[u8]>) -> bool {
    commit_object::is_utf8_encoding(name)
}

/// Upstream `same_encoding`.
pub fn same_encoding(a: &[u8], b: &[u8]) -> bool {
    if same_utf_encoding(a, b) {
        return true;
    }
    a.eq_ignore_ascii_case(b)
}

fn canonical(name: &[u8]) -> Vec<u8> {
    if is_utf8_encoding(Some(name)) {
        return b"UTF-8".to_vec();
    }
    if name.eq_ignore_ascii_case(b"latin-1") {
        return b"ISO-8859-1".to_vec();
    }
    name.to_vec()
}

fn open_iconv(from: &[u8], to: &[u8]) -> Option<Iconv> {
    let (from, to) = (canonical(from), canonical(to));
    if let Some(converter) = Iconv::open(&from, &to) {
        return Some(converter);
    }
    let official = |name: &[u8]| -> Vec<u8> {
        let mut text = String::from_utf8_lossy(name).to_uppercase();
        if text.starts_with("ISO") && !text.starts_with("ISO-") {
            text.insert(3, '-');
        }
        text.into_bytes()
    };
    Iconv::open(&official(&from), &official(&to))
}

/// Converts `data` between encodings, or `None` when the conversion fails.
pub fn reencode_string(data: &[u8], to: &[u8], from: &[u8]) -> Option<Vec<u8>> {
    if same_encoding(from, to) {
        return Some(data.to_vec());
    }
    let mut converter = open_iconv(from, to)?;
    converter.convert(data)
}

fn encoding_header(raw: &[u8]) -> Option<Vec<u8>> {
    let end = crate::pretty::find_header_end(raw).unwrap_or(raw.len());
    for line in raw[..end].split(|&byte| byte == b'\n') {
        if let Some(value) = line.strip_prefix(b"encoding ") {
            return Some(value.to_vec());
        }
    }
    None
}

fn replace_encoding_header(raw: Vec<u8>, output: &[u8]) -> Vec<u8> {
    let Some(end) = crate::pretty::find_header_end(&raw) else { return raw };
    let mut offset = 0usize;
    let mut line_end = 0usize;
    for line in raw[..end].split_inclusive(|&byte| byte == b'\n') {
        line_end = offset + line.len();
        if line.starts_with(b"encoding ") {
            let rest = &raw[line_end..];
            let mut out = raw[..offset].to_vec();
            if !is_utf8_encoding(Some(output)) {
                out.extend_from_slice(b"encoding ");
                out.extend_from_slice(output);
                out.push(b'\n');
            }
            out.extend_from_slice(rest);
            return out;
        }
        offset = line_end;
    }
    let _ = line_end;
    raw
}

/// Upstream `repo_logmsg_reencode`: the commit buffer in `output_encoding`.
/// Returns the message bytes and the original `encoding` header, if any.
pub fn logmsg_reencode(raw: &[u8], output_encoding: Option<&[u8]>) -> (Vec<u8>, Option<Vec<u8>>) {
    let encoding = encoding_header(raw);
    let Some(output) = output_encoding.filter(|value| !value.is_empty()) else {
        return (raw.to_vec(), encoding);
    };
    let use_encoding = encoding.clone().unwrap_or_else(|| b"UTF-8".to_vec());
    let out = if same_encoding(&use_encoding, output) {
        Some(raw.to_vec())
    } else {
        reencode_string(raw, output, &use_encoding)
    };
    match out {
        Some(out) => (replace_encoding_header(out, output), encoding),
        None => (raw.to_vec(), encoding),
    }
}

/// The encoding commit output uses: `i18n.commitEncoding`, or UTF-8.
pub fn commit_output_encoding(config: &Config) -> Result<Vec<u8>> {
    Ok(match config.string("i18n.commitEncoding")? {
        Some(value) => value.to_vec(),
        None => b"UTF-8".to_vec(),
    })
}

/// The encoding log output uses: `--encoding`, `i18n.logOutputEncoding`,
/// `i18n.commitEncoding`, then UTF-8. Upstream `get_log_output_encoding`.
pub fn output_encoding(config: &Config, explicit: Option<&[u8]>) -> Result<Vec<u8>> {
    if let Some(value) = explicit {
        if value == b"none" {
            return Ok(Vec::new());
        }
        return Ok(value.to_vec());
    }
    if let Some(value) = config.string("i18n.logOutputEncoding")? {
        return Ok(value.to_vec());
    }
    commit_output_encoding(config)
}

#[allow(dead_code)]
fn _commit_type_used(_: Commit) {}
