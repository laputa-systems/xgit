//! Annotated tag creation, parsing and the tag command's message helpers.
//!
//! Behavior follows upstream `tag.c` and `builtin/tag.c`.

mod create;
mod editor;
mod message;
mod sort;
mod trailer;

use std::os::unix::ffi::OsStrExt as _;

use crate::commit_object::Commit;
use crate::date;
use crate::environment::Environment;
use crate::object_name::ObjectNames;
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::refname::{self, RefNameOptions};
use crate::repository::Repository;
use crate::{Error, Result};

pub use create::{create_tag, CreateOptions, CreateRequest};
pub use sort::VersionSort;

/// How a tag message is cleaned up before it is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupMode {
    None,
    Space,
    All,
}

/// The full ref name of a tag.
pub fn ref_name(tag: &[u8]) -> Vec<u8> {
    [b"refs/tags/".as_slice(), tag].concat()
}

/// Whether `tag` is an acceptable tag name. Upstream `check_tag_ref`.
pub fn check_tag_ref(tag: &[u8]) -> bool {
    if tag.first() == Some(&b'-') || tag == b"HEAD" {
        return false;
    }
    refname::check_refname_format(&ref_name(tag), RefNameOptions::default())
}

fn commit_subject(data: &[u8]) -> &[u8] {
    let body_start = data
        .windows(2)
        .position(|window| window == b"\n\n")
        .map_or(data.len(), |at| at + 2);
    let mut body = &data[body_start..];
    while body.first() == Some(&b'\n') {
        body = &body[1..];
    }
    let end = body.iter().position(|&byte| byte == b'\n').unwrap_or(body.len());
    &body[..end]
}

fn read_object(odb: &Odb, oid: &Oid) -> Result<Option<crate::odb::Object>> {
    match odb.read(oid) {
        Ok(object) => Ok(object),
        Err(ReadError::Failed(error)) => Err(error),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
    }
}

/// The message for the reflog entry of a new tag. Upstream `create_reflog_msg`.
pub fn create_reflog_message(
    environment: &Environment,
    repository: &Repository,
    odb: &Odb,
    names: &ObjectNames<'_>,
    object: &Oid,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    if let Some(action) = environment.get("GIT_REFLOG_ACTION") {
        out.extend_from_slice(action.as_bytes());
    } else {
        out.extend_from_slice(b"tag: tagging ");
        out.extend_from_slice(&names.abbreviate(object, None)?);
    }
    out.extend_from_slice(b" (");
    let kind = match odb.info(object) {
        Ok(Some(info)) => Some(info.kind),
        Ok(None) => None,
        Err(ReadError::Failed(error)) => return Err(error),
        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
    };
    match kind {
        Some(ObjectKind::Commit) => {
            if let Some(obj) = read_object(odb, object)? {
                out.extend_from_slice(commit_subject(&obj.data));
                if let Ok(commit) = Commit::parse(&obj.data, repository.format.hash) {
                    out.extend_from_slice(b", ");
                    out.extend_from_slice(date::show_short(commit.committer_date(), 0).as_bytes());
                }
            } else {
                out.extend_from_slice(b"commit object");
            }
        }
        Some(ObjectKind::Tree) => out.extend_from_slice(b"tree object"),
        Some(ObjectKind::Blob) => out.extend_from_slice(b"blob object"),
        Some(ObjectKind::Tag) => out.extend_from_slice(b"other tag object"),
        None => out.extend_from_slice(b"object of unknown type"),
    }
    out.push(b')');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_ref_names_reject_reserved_and_malformed_names() {
        assert_eq!(ref_name(b"v1.0"), b"refs/tags/v1.0");
        assert!(check_tag_ref(b"v1.0"));
        assert!(check_tag_ref(b"nested/name"));
        assert!(!check_tag_ref(b"HEAD"));
        assert!(!check_tag_ref(b"-bad"));
        assert!(!check_tag_ref(b""));
        assert!(!check_tag_ref(b"bad~tag"));
        assert!(!check_tag_ref(b"bad tag"));
    }

    #[test]
    fn commit_subjects_skip_headers_and_leading_blank_lines() {
        let data = b"tree 0\n\n\n\nfirst line\nsecond\n";
        assert_eq!(commit_subject(data), b"first line");
    }
}
