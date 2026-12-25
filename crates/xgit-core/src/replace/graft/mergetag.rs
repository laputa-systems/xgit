//! Reading a commit's extra headers for merged tags, and removing signatures from a buffer.
//! Upstream `commit.c`: `read_commit_extra_header_lines`, `remove_signature`.

use crate::error::message;
use crate::object::{self, ObjectKind};
use crate::odb::Tag;
use crate::Result;

use super::super::{error_text, fail, Replace};

pub(super) fn remove_signature(buffer: &mut Vec<u8>) -> bool {
    const SIGNATURE_HEADERS: [&[u8]; 2] = [b"gpgsig", b"gpgsig-sha256"];
    let mut signature_found = false;
    let mut in_signature = false;
    let mut final_buffer = Vec::with_capacity(buffer.len());
    let mut position = 0usize;
    while position < buffer.len() {
        let start = position;
        let end = buffer[start..].iter().position(|&byte| byte == b'\n').map_or(buffer.len(), |offset| start + offset + 1);
        let line = &buffer[start..end];
        position = end;
        if in_signature && line.first() == Some(&b' ') {
            continue;
        }
        if line.starts_with(b"gpgsig") {
            for header in SIGNATURE_HEADERS {
                if let Some(rest) = line.strip_prefix(header)
                    && rest.first() == Some(&b' ')
                {
                    signature_found = true;
                    in_signature = true;
                }
            }
        } else {
            in_signature = false;
            if line.first() == Some(&b'\n') {
                final_buffer.extend_from_slice(&buffer[start..]);
                break;
            }
            final_buffer.extend_from_slice(line);
        }
    }
    *buffer = final_buffer;
    signature_found
}

fn extra_headers(data: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
    const STANDARD: [&[u8]; 5] = [b"tree", b"parent", b"author", b"committer", b"encoding"];
    let mut headers = Vec::new();
    let mut current: Option<(Vec<u8>, Vec<u8>)> = None;
    let mut position = 0usize;
    while position < data.len() && data[position] != b'\n' {
        let start = position;
        let end = data[start..].iter().position(|&byte| byte == b'\n').map_or(data.len(), |offset| start + offset + 1);
        let line = &data[start..end];
        position = end;
        if line.first() == Some(&b' ') {
            if let Some((_, value)) = current.as_mut() {
                value.extend_from_slice(&line[1..]);
            }
            continue;
        }
        if let Some(header) = current.take() {
            headers.push(header);
        }
        let space = line.iter().position(|&byte| byte == b' ').unwrap_or(line.len());
        let key = &line[..space];
        if STANDARD.contains(&key) {
            continue;
        }
        let mut value = Vec::new();
        if space + 1 < line.len() {
            value.extend_from_slice(&line[space + 1..]);
        }
        current = Some((key.to_vec(), value));
    }
    if let Some(header) = current.take() {
        headers.push(header);
    }
    headers
}

impl Replace<'_> {
    pub(super) fn check_mergetags(&self, old_ref: &[u8], data: &[u8], arguments: &[&[u8]]) -> Result<()> {
        for (key, value) in extra_headers(data) {
            if key != b"mergetag" {
                continue;
            }
            let tag_oid = object::hash_object(self.repository.format.hash, ObjectKind::Tag, &value)?;
            let target = match Tag::parse(&tag_oid, &value) {
                Ok(Some(tag)) => tag.target,
                Ok(None) => return Err(malformed(old_ref)),
                Err(error) => {
                    self.odb.notices().error(error_text(error));
                    return Err(malformed(old_ref));
                }
            };
            let mut matched = false;
            for parent in &arguments[1..] {
                let Some(oid) = self.resolve(parent)? else {
                    return Err(fail(message([&"not a valid object name: '" as _, parent as _, &"'" as _])));
                };
                if oid == target {
                    matched = true;
                    break;
                }
            }
            if !matched {
                let hex = tag_oid.to_string();
                return Err(fail(message([
                    &"original commit '" as _,
                    &old_ref as _,
                    &"' contains mergetag '" as _,
                    &hex as _,
                    &"' that is discarded; use --edit instead of --graft" as _,
                ])));
            }
        }
        Ok(())
    }
}

fn malformed(old_ref: &[u8]) -> crate::Error {
    fail(message([&"malformed mergetag in commit '" as _, &old_ref as _, &"'" as _]))
}
