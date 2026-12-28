//! Choosing the objects a pack must carry and writing them as full entries.
//!
//! The selection follows upstream `pack-objects.c` with `--revs`: everything reachable from
//! the wants, except what is reachable from the haves, cut at shallow grafts, after the
//! object filter.

use std::collections::{HashMap, HashSet};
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
                    if entry.mode != tree::Mode::GITLINK {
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
    if let Filter::TreeDepth(limit) = filter {
        return collect_wanted_depth(walker, wants, excluded, *limit);
    }
    let direct: HashSet<Oid> = wants.iter().copied().collect();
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
                    if entry.mode != tree::Mode::GITLINK {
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
                if !direct.contains(&oid) && filter.omits_blob(object.data.len() as u64) {
                    continue;
                }
                included.push(oid);
            }
        }
    }
    Ok(included)
}

enum DepthTask {
    Object(Oid, bool),
    Tree(Oid, u64),
    Blob(Oid, u64),
}

fn collect_wanted_depth(
    walker: &Walker<'_>,
    wants: &[Oid],
    excluded: &HashSet<Oid>,
    limit: u64,
) -> Result<Vec<Oid>> {
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut tree_min: HashMap<Oid, u64> = HashMap::new();
    let mut blobs: HashSet<Oid> = HashSet::new();
    let mut included = Vec::new();
    let mut stack: Vec<DepthTask> = wants.iter().rev().map(|oid| DepthTask::Object(*oid, true)).collect();
    while let Some(task) = stack.pop() {
        match task {
            DepthTask::Object(oid, direct) => {
                if excluded.contains(&oid) {
                    continue;
                }
                let Some(object) = walker.odb.read(&oid)? else { continue };
                match object.kind {
                    ObjectKind::Commit => {
                        if !seen.insert(oid) {
                            continue;
                        }
                        included.push(oid);
                        let (tree_oid, parents) = walker.commit(&oid, &object.data)?;
                        stack.push(DepthTask::Tree(tree_oid, 0));
                        for parent in parents {
                            stack.push(DepthTask::Object(parent, false));
                        }
                    }
                    ObjectKind::Tag => {
                        if !seen.insert(oid) {
                            continue;
                        }
                        included.push(oid);
                        if let Some(target) = walker.tag_target(&oid, &object.data)? {
                            stack.push(DepthTask::Object(target, false));
                        }
                    }
                    ObjectKind::Tree => {
                        if direct {
                            included.push(oid);
                        }
                        stack.push(DepthTask::Tree(oid, 0));
                    }
                    ObjectKind::Blob => {
                        if direct {
                            included.push(oid);
                        } else {
                            stack.push(DepthTask::Blob(oid, 0));
                        }
                    }
                }
            }
            DepthTask::Tree(oid, depth) => {
                if excluded.contains(&oid) {
                    continue;
                }
                if tree_min.get(&oid).is_some_and(|seen| depth >= *seen) {
                    continue;
                }
                tree_min.insert(oid, depth);
                if depth >= limit {
                    continue;
                }
                included.push(oid);
                let Some(object) = walker.odb.read(&oid)? else { continue };
                if object.kind != ObjectKind::Tree {
                    continue;
                }
                for entry in tree::entries(&object.data, walker.hash) {
                    let entry = entry?;
                    if entry.mode == tree::Mode::GITLINK {
                        continue;
                    }
                    if entry.mode == tree::Mode::DIRECTORY {
                        stack.push(DepthTask::Tree(entry.oid, depth + 1));
                    } else {
                        stack.push(DepthTask::Blob(entry.oid, depth + 1));
                    }
                }
            }
            DepthTask::Blob(oid, depth) => {
                if excluded.contains(&oid) || depth >= limit {
                    continue;
                }
                if blobs.insert(oid) {
                    included.push(oid);
                }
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
        assert!(!Filter::TreeDepth(0).omits_blob(0));
    }

    #[test]
    fn tree_depth_filter_parses_and_prints() {
        assert_eq!(Filter::parse(b"tree:0").unwrap(), Filter::TreeDepth(0));
        assert_eq!(Filter::parse(b"tree:1").unwrap(), Filter::TreeDepth(1));
        assert_eq!(Filter::TreeDepth(2).spec().as_deref(), Some(b"tree:2".as_slice()));
        assert_eq!(Filter::TreeDepth(2).config_name(), Some("tree"));
        assert_eq!(
            Filter::parse(b"tree:x").unwrap_err(),
            Error::Fatal(b"expected 'tree:<depth>'".to_vec())
        );
    }
}
