//! Tag message templates, cleanup and saved bodies.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use crate::config::Config;
use crate::error::errno_text;
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::{Error, Result, stripspace};

pub(super) fn complete_newline(text: &mut Vec<u8>) {
    if !text.is_empty() && text.last() != Some(&b'\n') {
        text.push(b'\n');
    }
}

pub(super) fn template(tag: &[u8], comment: &[u8], cleanup_none: bool) -> Vec<u8> {
    let tail: &[u8] = if cleanup_none {
        b"kept; you may remove them yourself if you want to.\n"
    } else {
        b"ignored.\n"
    };
    let mut formatted = b"\nWrite a message for tag:\n  ".to_vec();
    formatted.extend_from_slice(tag);
    formatted.extend_from_slice(b"\nLines starting with '");
    formatted.extend_from_slice(comment);
    formatted.extend_from_slice(b"' will be ");
    formatted.extend_from_slice(tail);
    let mut out = vec![b'\n'];
    out.extend_from_slice(&stripspace::comment(&formatted, comment));
    out
}

pub(super) fn write_initial(path: &Path, data: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| Error::io("could not open", path, &error))?;
    file.write_all(data).map_err(|error| Error::io("could not write to", path, &error))
}

const SIGNATURE_HEADS: [&[u8]; 4] = [
    b"-----BEGIN PGP SIGNATURE-----",
    b"-----BEGIN SSH SIGNATURE-----",
    b"-----BEGIN PGP MESSAGE-----",
    b"-----BEGIN SIGNED MESSAGE-----",
];

fn strip_signature(data: &[u8]) -> &[u8] {
    let mut at = 0usize;
    while at < data.len() {
        let end = data[at..].iter().position(|&byte| byte == b'\n').map_or(data.len(), |offset| at + offset);
        let line = &data[at..end];
        if SIGNATURE_HEADS.iter().any(|head| line.starts_with(head)) {
            return &data[..at];
        }
        if end >= data.len() {
            break;
        }
        at = end + 1;
    }
    data
}

pub(super) fn write_body(odb: &Odb, oid: &Oid) -> Result<Vec<u8>> {
    let object = match odb.read(oid) {
        Ok(Some(object)) => object,
        Ok(None) => return Ok(Vec::new()),
        Err(ReadError::Failed(error)) => return Err(error),
        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
    };
    if object.kind != ObjectKind::Tag {
        return Ok(Vec::new());
    }
    let data = strip_signature(&object.data);
    let Some(header_end) = data.windows(2).position(|window| window == b"\n\n") else {
        return Ok(Vec::new());
    };
    Ok(data[header_end + 2..].to_vec())
}

pub(super) fn cleanup(config: &Config, text: &mut Vec<u8>, cleanup: CleanupMode) -> Result<()> {
    match cleanup {
        CleanupMode::None => {}
        CleanupMode::Space => {
            *text = stripspace::strip(text, None);
        }
        CleanupMode::All => {
            let marker = stripspace::comment_marker(config)?;
            *text = stripspace::strip(text, Some(&marker));
        }
    }
    Ok(())
}

pub(super) fn read_file(path: &Path) -> Result<Vec<u8>> {
    std::fs::read(path).map_err(|error| Error::Fatal(message_read(path, &error)))
}

fn message_read(path: &Path, error: &std::io::Error) -> Vec<u8> {
    let mut text = b"failed to read '".to_vec();
    text.extend_from_slice(path.as_os_str().as_encoded_bytes());
    text.extend_from_slice(b"': ");
    text.extend_from_slice(errno_text(error).as_bytes());
    text
}

use crate::tag::CleanupMode;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_has_blank_first_line_and_only_comments_after_it() {
        let text = template(b"tag-name", b"#", false);
        assert_eq!(text[0], b'\n');
        let rest = &text[1..];
        assert!(rest.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()).all(|line| line[0] == b'#'));
        assert!(rest.windows(8).any(|window| window == b"tag-name"));
    }

    #[test]
    fn signatures_are_cut_before_the_armor() {
        let data = b"object x\ntype commit\n\nbody\n-----BEGIN PGP SIGNATURE-----\nx\n";
        assert_eq!(strip_signature(data), b"object x\ntype commit\n\nbody\n");
    }
}
