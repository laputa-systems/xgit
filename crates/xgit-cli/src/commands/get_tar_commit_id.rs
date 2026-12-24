//! `git get-tar-commit-id`: extract the commit id a `git archive` tar stream stores in its
//! pax global header comment.

use std::ffi::OsString;
use std::io::{self, ErrorKind, Read as _};

use xgit_core::error::errno_text;
use xgit_core::oid::HashKind;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Rules, Syntax};

/// One tar block: a 512-byte header followed by the first block of its content.
const RECORD_SIZE: usize = 512;
const HEADER_SIZE: usize = 2 * RECORD_SIZE;
const TYPEFLAG_OFFSET: usize = 156;
const TYPEFLAG_GLOBAL_HEADER: u8 = b'g';
const COMMENT_PREFIX: &[u8] = b" comment=";
const CONTENT_OFFSET: usize = RECORD_SIZE;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git get-tar-commit-id"],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let help = arguments.len() == 1
        && (arguments[0] == "-h" || arguments[0] == "--help" || arguments[0] == "--help-all");
    if help {
        return match SYNTAX.parse(&context.environment, arguments) {
            Err(Error::Usage { text, .. }) => {
                context.write(&without_option_separator(text))?;
                Ok(0)
            }
            Ok(_) => Err(usage_error()),
            Err(error) => Err(error),
        };
    }
    if !arguments.is_empty() {
        return Err(usage_error());
    }
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut buffer = [0u8; HEADER_SIZE];
    let mut filled = 0;
    while filled < buffer.len() {
        match input.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(Error::fatal(format!(
                    "git get-tar-commit-id: read error: {}",
                    errno_text(&error)
                )));
            }
        }
    }
    if filled != HEADER_SIZE {
        let error = io::Error::from_raw_os_error(0);
        return Err(Error::fatal(format!(
            "git get-tar-commit-id: EOF before reading tar header: {}",
            errno_text(&error)
        )));
    }
    match comment_from_header(&buffer) {
        Some(comment) => {
            context.write(comment)?;
            Ok(0)
        }
        None => Ok(1),
    }
}

/// Reads the pax `comment` record from the first header block and its content block.
fn comment_from_header(buffer: &[u8; HEADER_SIZE]) -> Option<&[u8]> {
    if buffer[TYPEFLAG_OFFSET] != TYPEFLAG_GLOBAL_HEADER {
        return None;
    }
    let content = &buffer[CONTENT_OFFSET..];
    let (length, end) = decimal_prefix(content)?;
    if length < 0 {
        return None;
    }
    let rest = content.get(end..)?;
    if !rest.starts_with(COMMENT_PREFIX) {
        return None;
    }
    let start = end + COMMENT_PREFIX.len();
    let length = length - i64::try_from(start).ok()?;
    if length < 1 || length % 2 == 0 {
        return None;
    }
    let hash_len = usize::try_from((length - 1) / 2).ok()?;
    if ![HashKind::Sha1, HashKind::Sha256].iter().any(|kind| kind.raw_len() == hash_len) {
        return None;
    }
    let length = usize::try_from(length).ok()?;
    content.get(start..start.checked_add(length)?)
}

/// The leading base-10 number and the index where it stops, as `strtol` parses it.
fn decimal_prefix(content: &[u8]) -> Option<(i64, usize)> {
    let mut index = 0;
    while content.get(index).is_some_and(|byte| is_space(*byte)) {
        index += 1;
    }
    let negative = match content.get(index) {
        Some(b'+') => {
            index += 1;
            false
        }
        Some(b'-') => {
            index += 1;
            true
        }
        _ => false,
    };
    let digits = index;
    let mut magnitude: u64 = 0;
    while let Some(&byte) = content.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        magnitude = magnitude.checked_mul(10)?.checked_add(u64::from(byte - b'0'))?;
        index += 1;
    }
    if index == digits {
        return None;
    }
    let signed = if negative { -(magnitude as i128) } else { magnitude as i128 };
    let value = i64::try_from(signed).ok()?;
    Some((value, index))
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r')
}

fn usage_error() -> Error {
    match SYNTAX.misuse(None) {
        Error::Usage { text, requested } => Error::Usage {
            text: without_option_separator(text),
            requested,
        },
        error => error,
    }
}

/// With no options, the usage formatter's trailing separator is absent upstream.
fn without_option_separator(mut text: Vec<u8>) -> Vec<u8> {
    if text.ends_with(b"\n\n") {
        text.pop();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pax(content: &[u8]) -> [u8; HEADER_SIZE] {
        let mut buffer = [0u8; HEADER_SIZE];
        buffer[TYPEFLAG_OFFSET] = TYPEFLAG_GLOBAL_HEADER;
        buffer[CONTENT_OFFSET..CONTENT_OFFSET + content.len()].copy_from_slice(content);
        buffer
    }

    #[test]
    fn extracts_sha1_and_sha256_comments_with_their_newline() {
        let sha1 = format!("52 comment={}\n", "a".repeat(40));
        let header = pax(sha1.as_bytes());
        assert_eq!(comment_from_header(&header), Some(format!("{}\n", "a".repeat(40)).as_bytes()));
        let sha256 = format!("76 comment={}\n", "b".repeat(64));
        let header = pax(sha256.as_bytes());
        assert_eq!(comment_from_header(&header), Some(format!("{}\n", "b".repeat(64)).as_bytes()));
    }

    #[test]
    fn refuses_other_typeflags_and_malformed_records() {
        let mut header = pax(format!("52 comment={}\n", "a".repeat(40)).as_bytes());
        header[TYPEFLAG_OFFSET] = b'0';
        assert_eq!(comment_from_header(&header), None);
        for record in [
            "51 comment=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
            "52  comment=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
            "-1 comment=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
            "53 comment=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
            "99999999999999999999999999 comment=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        ] {
            assert_eq!(comment_from_header(&pax(record.as_bytes())), None, "{record:?}");
        }
    }

    #[test]
    fn accepts_leading_space_and_sign_like_strtol() {
        for record in [
            format!(" 53 comment={}\n", "a".repeat(40)),
            format!("+53 comment={}\n", "a".repeat(40)),
        ] {
            let header = pax(record.as_bytes());
            assert_eq!(
                comment_from_header(&header),
                Some(format!("{}\n", "a".repeat(40)).as_bytes())
            );
        }
        let header = pax(format!(" +54 comment={}\n", "a".repeat(40)).as_bytes());
        assert_eq!(
            comment_from_header(&header),
            Some(format!("{}\n", "a".repeat(40)).as_bytes())
        );
    }
}
