//! Signing a commit object and inserting its signature header.
//!
//! Ported from upstream `commit.c` (`commit_tree_extended`, `add_header_signature`).

use crate::compat_object;
use crate::environment::Environment;
use crate::gpg::{self, SigningKey};
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::Result;

fn header_name(hash: HashKind) -> &'static [u8] {
    match hash {
        HashKind::Sha1 => b"gpgsig",
        HashKind::Sha256 => b"gpgsig-sha256",
    }
}

fn signing_key(key: &[u8]) -> SigningKey<'_> {
    if key.is_empty() { SigningKey::Default } else { SigningKey::Explicit(key) }
}

/// Adds `signature` as the last header of `data`. Upstream `add_header_signature`.
fn add_header_signature(data: &mut Vec<u8>, signature: &[u8], hash: HashKind) {
    let header = header_name(hash);
    let inspos = data.windows(2).position(|pair| pair == b"\n\n").map_or(data.len(), |at| at + 1);
    let signature = match signature.iter().position(|&byte| byte == 0) {
        Some(end) => &signature[..end],
        None => signature,
    };
    let mut block = Vec::new();
    let mut copypos = 0usize;
    while copypos < signature.len() {
        let rest = &signature[copypos..];
        let end = rest.iter().position(|&byte| byte == b'\n');
        let len = end.map_or(rest.len(), |end| end + 1);
        if copypos == 0 {
            block.extend_from_slice(header);
        }
        block.push(b' ');
        block.extend_from_slice(&rest[..len]);
        copypos += len;
    }
    let mut result = Vec::with_capacity(data.len() + block.len());
    result.extend_from_slice(&data[..inspos]);
    result.extend_from_slice(&block);
    result.extend_from_slice(&data[inspos..]);
    *data = result;
}

/// Serializes `data` in the other hash, mapping ids and `mergetag` headers.
/// Upstream `convert_commit_extra_headers` and the compat buffer of `commit_tree_extended`.
fn map_commit_data(data: &[u8], odb: &Odb, compat: HashKind) -> Option<Vec<u8>> {
    let from = odb.hash();
    let known = |oid: &Oid| odb.translate(oid, compat);
    let mut out = Vec::with_capacity(data.len());
    let mut rest = data;
    while !rest.is_empty() {
        let end = rest.iter().position(|&byte| byte == b'\n').map_or(rest.len(), |end| end + 1);
        let (line, after) = rest.split_at(end);
        if line == b"\n" || line.is_empty() {
            out.extend_from_slice(rest);
            return Some(out);
        }
        if let Some(hex) = line.strip_prefix(b"tree ").and_then(|line| line.strip_suffix(b"\n")) {
            let oid = Oid::from_hex(from, hex)?;
            let mapped = odb.translate(&oid, compat)?;
            out.extend_from_slice(b"tree ");
            out.extend_from_slice(mapped.to_string().as_bytes());
            out.push(b'\n');
            rest = after;
        } else if let Some(hex) = line.strip_prefix(b"parent ").and_then(|line| line.strip_suffix(b"\n")) {
            let oid = Oid::from_hex(from, hex)?;
            let mapped = odb.translate(&oid, compat)?;
            out.extend_from_slice(b"parent ");
            out.extend_from_slice(mapped.to_string().as_bytes());
            out.push(b'\n');
            rest = after;
        } else if let Some(first) = line.strip_prefix(b"mergetag ") {
            let mut value = first.to_vec();
            let mut consumed = after;
            while consumed.starts_with(b" ") {
                let line_end =
                    consumed.iter().position(|&byte| byte == b'\n').map_or(consumed.len(), |end| end + 1);
                value.extend_from_slice(&consumed[1..line_end]);
                consumed = &consumed[line_end..];
            }
            let converted = compat_object::convert(ObjectKind::Tag, &value, from, compat, &known).ok()?;
            out.extend_from_slice(b"mergetag");
            for line in converted.split_inclusive(|&byte| byte == b'\n') {
                out.push(b' ');
                out.extend_from_slice(line);
            }
            if out.last() != Some(&b'\n') {
                out.push(b'\n');
            }
            rest = consumed;
        } else {
            out.extend_from_slice(line);
            rest = after;
        }
    }
    Some(out)
}

/// Signs `data` with `key` and inserts its signature header, as upstream `commit_tree_extended`
/// does. An empty `key` selects the configured default. When the repository also has a compat
/// hash, both objects' signatures are added. Returns `false` when signing failed.
pub fn sign_commit(
    data: &mut Vec<u8>,
    key: &[u8],
    repository: &Repository,
    odb: &Odb,
    environment: &Environment,
    notices: &Notices,
) -> Result<bool> {
    let settings = gpg::Settings::from_config(&repository.config, environment)?;
    let mut signature = Vec::new();
    let signed = gpg::sign_buffer(
        data,
        &mut signature,
        signing_key(key),
        &settings,
        environment,
        &repository.config,
        notices,
    )?;
    if !signed {
        return Ok(false);
    }
    let hash = odb.hash();
    let Some(compat) = odb.compat() else {
        add_header_signature(data, &signature, hash);
        return Ok(true);
    };
    let Some(compat_data) = map_commit_data(data, odb, compat) else {
        return Ok(false);
    };
    let mut compat_signature = Vec::new();
    let signed = gpg::sign_buffer(
        &compat_data,
        &mut compat_signature,
        signing_key(key),
        &settings,
        environment,
        &repository.config,
        notices,
    )?;
    if !signed {
        return Ok(false);
    }
    let mut headers = [(hash, signature), (compat, compat_signature)];
    if matches!((hash, compat), (HashKind::Sha256, HashKind::Sha1)) {
        headers.swap(0, 1);
    }
    for (kind, signature) in &headers {
        add_header_signature(data, signature, *kind);
    }
    Ok(true)
}
