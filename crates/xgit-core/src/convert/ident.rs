//! The `$Id$` keyword, which files show with the id of their blob.

use crate::Result;
use crate::object::{self, ObjectKind};
use crate::oid::HashKind;

/// Whether the text has a keyword, expanded or not. Upstream `count_ident`.
fn has_keyword(data: &[u8]) -> bool {
    let mut rest = data;
    while let Some(at) = position(rest, b'$') {
        rest = &rest[at + 1..];
        match rest {
            [b'I', b'd', b'$', ..] => return true,
            [b'I', b'd', b':', tail @ ..] => {
                let end = tail.iter().position(|byte| matches!(byte, b'$' | b'\n'));
                match end {
                    Some(end) if tail[end] == b'$' => return true,
                    Some(end) => rest = &tail[end + 1..],
                    None => return false,
                }
            }
            _ => {}
        }
    }
    false
}

/// Replaces expanded keywords by `$Id$`. Upstream `ident_to_git`.
pub fn to_git(data: Vec<u8>) -> Vec<u8> {
    if !has_keyword(&data) {
        return data;
    }
    let mut output = Vec::with_capacity(data.len());
    let mut rest = data.as_slice();
    while let Some(at) = position(rest, b'$') {
        output.extend_from_slice(&rest[..=at]);
        rest = &rest[at + 1..];
        let Some(text) = rest.strip_prefix(b"Id:") else { continue };
        let Some(end) = position(text, b'$') else { break };
        if !text[..end].contains(&b'\n') {
            output.extend_from_slice(b"Id$");
            rest = &text[end + 1..];
        }
    }
    output.extend_from_slice(rest);
    output
}

/// Expands keywords to the id of the blob `data`. Upstream `ident_to_worktree`.
pub fn to_worktree(data: Vec<u8>, hash: HashKind) -> Result<Vec<u8>> {
    if !has_keyword(&data) {
        return Ok(data);
    }
    let expanded = format!("Id: {} $", object::hash_object(hash, ObjectKind::Blob, &data)?);
    let mut output = Vec::with_capacity(data.len() + expanded.len());
    let mut rest = data.as_slice();
    while let Some(at) = position(rest, b'$') {
        output.extend_from_slice(&rest[..=at]);
        rest = &rest[at + 1..];
        if let Some(tail) = rest.strip_prefix(b"Id$") {
            rest = tail;
        } else if let Some(text) = rest.strip_prefix(b"Id:") {
            let Some(end) = position(text, b'$') else { break };
            if text[..end].contains(&b'\n') || is_foreign(&text[..end]) {
                continue;
            }
            rest = &text[end + 1..];
        } else {
            continue;
        }
        output.extend_from_slice(expanded.as_bytes());
    }
    output.extend_from_slice(rest);
    Ok(output)
}

/// Whether a space inside the text shows that another version control system expanded it.
fn is_foreign(text: &[u8]) -> bool {
    text.get(1..text.len().saturating_sub(1)).is_some_and(|inner| inner.contains(&b' '))
}

fn position(data: &[u8], wanted: u8) -> Option<usize> {
    data.iter().position(|&byte| byte == wanted)
}
