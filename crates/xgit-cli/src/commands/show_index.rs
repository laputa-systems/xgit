//! `git show-index`: list the objects of a pack index read from standard input.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::oid::HashKind;
use xgit_core::packidx::{self, ShowIndexEntry};
use xgit_core::{BREAKING_CHANGES, Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    ObjectFormat,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git show-index [--object-format=<hash-algorithm>] < <pack-idx-file>"],
    options: &[Opt::new(
        Id::ObjectFormat,
        "",
        "object-format",
        "specify the hash algorithm to use",
    )
    .takes("hash-algorithm")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut hash_name: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            Id::ObjectFormat => {
                hash_name = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
        }
    }
    let repository = context.repository_if_any()?;
    let hash = match hash_name {
        Some(name) => {
            HashKind::from_name(&name).ok_or_else(|| Error::fatal("Unknown hash algorithm"))?
        }
        None => match &repository {
            Some(repository) => repository.format.hash,
            None => {
                write_stderr(b"warning: assuming SHA-1; use --object-format to override\n");
                if BREAKING_CHANGES { HashKind::Sha256 } else { HashKind::Sha1 }
            }
        },
    };
    let mut input = io::stdin().lock();
    packidx::show_index(&mut input, hash, |entry| context.write(&format_entry(entry)))?;
    Ok(0)
}

fn format_entry(entry: &ShowIndexEntry) -> Vec<u8> {
    let mut line = entry.offset.to_string().into_bytes();
    line.push(b' ');
    line.extend_from_slice(entry.oid.to_string().as_bytes());
    if let Some(crc) = entry.crc32 {
        line.extend_from_slice(format!(" ({crc:08x})").as_bytes());
    }
    line.push(b'\n');
    line
}

fn write_stderr(text: &[u8]) {
    let mut stderr = io::stderr().lock();
    let _ = stderr.write_all(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prints_version_one_and_two_columns() {
        let oid = xgit_core::oid::Oid::from_hex(HashKind::Sha1, b"00112233445566778899aabbccddeeff00112233").unwrap();
        let entry = ShowIndexEntry { offset: 1234, oid, crc32: None };
        assert_eq!(format_entry(&entry), b"1234 00112233445566778899aabbccddeeff00112233\n");
        let entry = ShowIndexEntry { offset: 1 << 40, oid, crc32: Some(0x0a0b0c0d) };
        assert_eq!(
            format_entry(&entry),
            b"1099511627776 00112233445566778899aabbccddeeff00112233 (0a0b0c0d)\n"
        );
    }
}
