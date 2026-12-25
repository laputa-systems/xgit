//! Choosing the objects a pack must carry and writing them as full entries.
//!
//! The selection follows upstream `pack-objects.c` with `--revs`: everything reachable from
//! the wants, except what is reachable from the haves, cut at shallow grafts, after the
//! object filter.

use std::collections::HashSet;
use std::io::Write as _;

use crate::commit_object::Headers;
use crate::object::ObjectKind;
use crate::odb::{Odb, Tag};
use crate::oid::{HashKind, Oid};
use crate::pack;
use crate::tree;
use crate::zlib;
use crate::{Error, Result};

use super::Filter;

struct Walker<'a> {
    odb: &'a Odb,
    hash: HashKind,
    shallow: &'a HashSet<Oid>,
}

impl<'a> Walker<'a> {
    fn commit(&self, oid: &Oid, data: &[u8]) -> Result<(Oid, Vec<Oid>)> {
        let headers = Headers::parse(oid, data)?;
        let parents = if self.shallow.contains(oid) { Vec::new() } else { headers.parents };
        Ok((headers.tree, parents))
    }

    fn tag_target(&self, oid: &Oid, data: &[u8]) -> Result<Option<Oid>> {
        Ok(Tag::parse(oid, data)?.map(|tag| tag.target))
    }
}

fn reachable_from(walker: &Walker<'_>, roots: &[Oid]) -> Result<HashSet<Oid>> {
    let mut seen = HashSet::new();
    let mut stack: Vec<Oid> = roots.to_vec();
    while let Some(oid) = stack.pop() {
        if !seen.insert(oid) {
            continue;
        }
        let object = match walker.odb.read(&oid)? {
            Some(object) => object,
            None => continue,
        };
        match object.kind {
            ObjectKind::Commit => {
                let (tree_oid, parents) = walker.commit(&oid, &object.data)?;
                stack.push(tree_oid);
                stack.extend(parents);
            }
            ObjectKind::Tree => {
                for entry in tree::entries(&object.data, walker.hash) {
                    let entry = entry?;
                    if !entry.mode.is_directory() && entry.mode != tree::Mode::GITLINK {
                        stack.push(entry.oid);
                    }
                }
            }
            ObjectKind::Tag => {
                if let Some(target) = walker.tag_target(&oid, &object.data)? {
                    stack.push(target);
                }
            }
            ObjectKind::Blob => {}
        }
    }
    Ok(seen)
}

fn collect_wanted(
    walker: &Walker<'_>,
    wants: &[Oid],
    excluded: &HashSet<Oid>,
    filter: &Filter,
) -> Result<Vec<Oid>> {
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut included = Vec::new();
    let mut stack: Vec<Oid> = wants.to_vec();
    while let Some(oid) = stack.pop() {
        if excluded.contains(&oid) || !seen.insert(oid) {
            continue;
        }
        let Some(object) = walker.odb.read(&oid)? else { continue };
        match object.kind {
            ObjectKind::Commit => {
                included.push(oid);
                let (tree_oid, parents) = walker.commit(&oid, &object.data)?;
                stack.push(tree_oid);
                stack.extend(parents);
            }
            ObjectKind::Tree => {
                included.push(oid);
                for entry in tree::entries(&object.data, walker.hash) {
                    let entry = entry?;
                    if !entry.mode.is_directory() && entry.mode != tree::Mode::GITLINK {
                        stack.push(entry.oid);
                    }
                }
            }
            ObjectKind::Tag => {
                included.push(oid);
                if let Some(target) = walker.tag_target(&oid, &object.data)? {
                    stack.push(target);
                }
            }
            ObjectKind::Blob => {
                if filter.omits_blob(object.data.len() as u64) {
                    continue;
                }
                included.push(oid);
            }
        }
    }
    Ok(included)
}

fn deflate(data: &[u8]) -> Result<Vec<u8>> {
    let mut writer = zlib::Writer::new(Vec::new(), -1);
    writer
        .write_all(data)
        .map_err(|error| Error::fatal(format!("deflate failed: {error}")))?;
    writer
        .finish()
        .map_err(|error| Error::fatal(format!("deflate failed: {error}")))
}

/// Builds a pack stream holding the objects selected for the wants. `tags` are the advertised
/// annotated tags to consider when `include_tag` is set.
#[allow(clippy::too_many_arguments)]
pub fn build_pack(
    odb: &Odb,
    hash: HashKind,
    wants: &[Oid],
    haves: &[Oid],
    shallow: &HashSet<Oid>,
    filter: &Filter,
    include_tag: bool,
    tags: &[(Oid, Oid)],
) -> Result<Vec<u8>> {
    let walker = Walker { odb, hash, shallow };
    let excluded = reachable_from(&walker, haves)?;
    let mut included = collect_wanted(&walker, wants, &excluded, filter)?;
    if include_tag && !tags.is_empty() {
        let mut present: HashSet<Oid> = included.iter().copied().collect();
        let mut extra = Vec::new();
        for (tag, target) in tags {
            if present.contains(tag) || !present.contains(target) {
                continue;
            }
            if odb.exists(tag).map_err(Error::from)? {
                present.insert(*tag);
                extra.push(*tag);
            }
        }
        included.extend(extra);
    }
    included.sort_by(|a, b| a.as_raw().cmp(b.as_raw()));
    included.dedup();

    let mut entries: Vec<(ObjectKind, Vec<u8>)> = Vec::with_capacity(included.len());
    for oid in &included {
        let Some(object) = odb.read(oid)? else {
            return Err(Error::fatal(format!("bad object {oid}")));
        };
        let header = pack::object_header(object.kind, object.data.len() as u64);
        let compressed = deflate(&object.data)?;
        entries.push((object.kind, [header, compressed].concat()));
    }

    let mut out = Vec::new();
    out.extend_from_slice(b"PACK");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (_, bytes) in &entries {
        out.extend_from_slice(bytes);
    }
    let mut hasher = hash.hasher();
    hasher.update(&out);
    let checksum = hasher.finish().map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
    out.extend_from_slice(checksum.as_raw());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_limits_follow_upstream() {
        assert!(!Filter::None.omits_blob(0));
        assert!(Filter::BlobNone.omits_blob(0));
        assert!(Filter::BlobLimit(0).omits_blob(0));
        assert!(!Filter::BlobLimit(5).omits_blob(4));
        assert!(Filter::BlobLimit(5).omits_blob(5));
    }
}
