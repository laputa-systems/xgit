//! A repository with `extensions.compatObjectFormat`: every object has a second id, made with the
//! other hash. This module converts an object's content between the two hashes, and keeps the
//! map from one id to the other.

mod map;
mod signature;

use std::borrow::Cow;

use crate::error::message;
use crate::fsck_object::RawEntries;
use crate::object::ObjectKind;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

pub(crate) use map::{Mapping, Publishing};

/// Adds `signature` as the last header of `data` for the hash `hash`.
pub(crate) fn add_header_signature(data: &mut Vec<u8>, signature: &[u8], hash: HashKind) {
    signature::add_header(data, signature, hash);
}

/// Finds the id that an object has in the other hash, when it is known.
pub type Known<'a> = dyn Fn(&Oid) -> Option<Oid> + 'a;

/// The content that an object has in a repository that uses the hash `to`. An object that refers
/// to an id which `known` does not have is an error. Upstream `convert_object_file`.
pub fn convert<'d>(
    kind: ObjectKind,
    data: &'d [u8],
    from: HashKind,
    to: HashKind,
    known: &Known<'_>,
) -> Result<Cow<'d, [u8]>> {
    let conversion = Conversion { from, to, known };
    match kind {
        _ if from == to => Ok(data.into()),
        ObjectKind::Blob => Ok(data.into()),
        ObjectKind::Tree => conversion.tree(data).map(Cow::from),
        ObjectKind::Commit => conversion.commit(data).map(Cow::from),
        ObjectKind::Tag => conversion.tag(data).map(Cow::from),
    }
}

/// What upstream says last when it gives up after `convert` has failed.
pub(crate) fn failure(from: HashKind, to: HashKind) -> Vec<u8> {
    format!("Failed to convert object from {} to {}", from.name(), to.name()).into_bytes()
}

struct Conversion<'a> {
    from: HashKind,
    to: HashKind,
    known: &'a Known<'a>,
}

impl Conversion<'_> {
    fn tree(&self, data: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(data.len());
        let mut rest = data;
        for entry in RawEntries::new(data, self.from) {
            let entry = entry.map_err(|_| Error::failed("failed to decode tree entry"))?;
            let id = &entry.oid;
            let mapped = (self.known)(id)
                .ok_or_else(|| Error::failed(format!("failed to map tree entry for {id}")))?;
            let mode = rest.iter().take_while(|&&byte| byte != b' ').count();
            let (named, after) = rest.split_at(mode + 1 + entry.name.len() + 1);
            out.extend_from_slice(named);
            out.extend_from_slice(mapped.as_raw());
            rest = &after[self.from.raw_len()..];
        }
        Ok(out)
    }

    /// A tag is signed at its end with the repository's own hash, and in a header with the
    /// other one. The two change places.
    fn tag(&self, data: &[u8]) -> Result<Vec<u8>> {
        const KEY: &[u8] = b"object ";
        let bogus = || Error::failed("bogus tag object");
        let end = KEY.len() + self.from.hex_len();
        let (line, body) = data.split_at_checked(end + 1).ok_or_else(bogus)?;
        let id = line.strip_prefix(KEY).and_then(|line| line.strip_suffix(b"\n")).ok_or_else(bogus)?;
        let id = Oid::from_hex(self.from, id).ok_or_else(|| Error::failed("bad tag object ID"))?;
        let mapped = (self.known)(&id)
            .ok_or_else(|| Error::failed(format!("unable to map tree {id} in tag object")))?;

        let (signed, ours) = body.split_at(signature::start(body));
        let (payload, theirs) = signature::take_header(signed, self.to);
        let mut out = format!("object {mapped}\n").into_bytes();
        out.extend(payload);
        signature::add_header(&mut out, ours, self.from);
        out.extend(theirs);
        Ok(out)
    }

    /// The signatures of a commit are both in headers that name their hash, so they stay.
    fn commit(&self, data: &[u8]) -> Result<Vec<u8>> {
        const COPIED: [&[u8]; 4] = [b"author ", b"committer ", b"encoding ", b"gpgsig"];
        let bad = |what: &str| Error::failed(format!("bad {what} in commit"));
        let mut out = Vec::with_capacity(data.len());
        let mut rest = data;
        while !rest.is_empty() && !rest.starts_with(b"\n") {
            let (line, after) = split_line(rest).ok_or_else(|| bad("line"))?;
            rest = after;
            if let Some(hex) = line.strip_prefix(b"tree ") {
                out.extend(self.commit_id("tree", hex)?);
            } else if let Some(hex) = line.strip_prefix(b"parent ") {
                out.extend(self.commit_id("parent", hex)?);
            } else if let Some(first) = line.strip_prefix(b"mergetag ") {
                let mut tag = first.to_vec();
                while rest.starts_with(b" ") {
                    let (line, after) = split_line(rest).ok_or_else(|| bad("mergetag continuation"))?;
                    tag.extend_from_slice(&line[1..]);
                    rest = after;
                }
                out.extend_from_slice(b"mergetag");
                for line in self.tag(&tag)?.split_inclusive(|&byte| byte == b'\n') {
                    out.push(b' ');
                    out.extend_from_slice(line);
                }
                if out.last() != Some(&b'\n') {
                    out.push(b'\n');
                }
            } else if COPIED.iter().any(|key| line.starts_with(key)) {
                out.extend_from_slice(line);
            } else {
                let name = line.split(|byte| matches!(byte, b' ' | b'\n')).next().unwrap_or_default();
                return Err(Error::failed(message([
                    &"unknown header '" as _,
                    &name as _,
                    &"' in commit may hold an object ID" as _,
                ])));
            }
            while rest.starts_with(b" ") {
                let (line, after) = split_line(rest).ok_or_else(|| bad("continuation"))?;
                out.extend_from_slice(line);
                rest = after;
            }
        }
        out.extend_from_slice(rest);
        Ok(out)
    }

    fn commit_id(&self, key: &str, hex: &[u8]) -> Result<Vec<u8>> {
        let id = hex.strip_suffix(b"\n").and_then(|hex| Oid::from_hex(self.from, hex));
        let id = id.ok_or_else(|| Error::failed(format!("bad {key} in commit")))?;
        let mapped = (self.known)(&id)
            .ok_or_else(|| Error::failed(format!("unable to map {key} {id} in commit object")))?;
        Ok(format!("{key} {mapped}\n").into_bytes())
    }
}

/// The first line with its line feed, and the rest.
fn split_line(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = data.iter().position(|&byte| byte == b'\n')?;
    Some(data.split_at(end + 1))
}

#[cfg(test)]
mod tests;
