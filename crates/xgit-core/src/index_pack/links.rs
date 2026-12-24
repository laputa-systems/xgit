//! Which objects the received ones refer to.

use std::collections::HashMap;

use crate::object::{self, ObjectKind};
use crate::odb::{Commit, Notices, Odb, Tag};
use crate::oid::{HashKind, Oid};
use crate::packidx::PackIndex;
use crate::fsck_object::RawEntries;
use crate::{Error, Result};

use super::grafts::Grafts;

struct Node {
    oid: Oid,
    kind: ObjectKind,
    linked: bool,
    checked: bool,
}

/// Every object that was received or referred to, each with the one type it may have.
pub(super) struct Graph {
    grafts: Grafts,
    positions: HashMap<Oid, usize>,
    nodes: Vec<Node>,
}

impl Graph {
    pub fn new(grafts: Grafts) -> Self {
        Self { grafts, positions: HashMap::new(), nodes: Vec::new() }
    }

    /// None, after a message, when the id is known with another type.
    fn node(&mut self, oid: &Oid, kind: ObjectKind, notices: &Notices) -> Option<&mut Node> {
        let position = *self.positions.entry(*oid).or_insert_with(|| {
            self.nodes.push(Node { oid: *oid, kind, linked: false, checked: false });
            self.nodes.len() - 1
        });
        let node = &mut self.nodes[position];
        if node.kind != kind {
            notices.error(format!("object {oid} is a {}, not a {}", node.kind.name(), kind.name()));
            return None;
        }
        Some(node)
    }

    /// Registers a received object. Its headers must be readable and may not contradict the
    /// types of known objects. Upstream `parse_object_buffer`.
    pub fn receive(&mut self, oid: &Oid, kind: ObjectKind, data: &[u8], notices: &Notices) -> Result<()> {
        let invalid = || match kind {
            ObjectKind::Blob => Error::fatal(format!("invalid blob object {oid}")),
            _ => Error::fatal(format!("invalid {}", kind.name())),
        };
        let report = |error| match error {
            Error::Fatal(message) | Error::Failed { message, .. } => {
                notices.error(message);
                invalid()
            }
            other => other,
        };
        let refuse = |text: String| {
            notices.error(text);
            Err(invalid())
        };
        self.node(oid, kind, notices).ok_or_else(invalid)?;
        match kind {
            ObjectKind::Blob | ObjectKind::Tree => {}
            ObjectKind::Commit => {
                let mut commit = Commit::parse(oid, data).map_err(report)?;
                self.grafts.apply(oid, &mut commit)?;
                if self.node(&commit.tree, ObjectKind::Tree, notices).is_none() {
                    return refuse(format!("bad tree pointer {} in commit {oid}", commit.tree));
                }
                for parent in &commit.parents {
                    if self.node(parent, ObjectKind::Commit, notices).is_none() {
                        return refuse(format!("bad parent {parent} in commit {oid}"));
                    }
                }
            }
            ObjectKind::Tag => {
                let silent = !names_unknown_type(oid.kind(), data);
                let tag = Tag::parse(oid, data).map_err(|error| if silent { invalid() } else { report(error) })?;
                if self.node(&tag.target, tag.kind, notices).is_none() {
                    return refuse(format!("bad tag pointer to {} in {oid}", tag.target));
                }
            }
        }
        Ok(())
    }

    /// Notes that the object's own content was checked.
    pub fn set_checked(&mut self, oid: &Oid) {
        if let Some(&position) = self.positions.get(oid) {
            self.nodes[position].checked = true;
        }
    }

    /// Notes everything that a received object refers to. Upstream `fsck_walk` with
    /// `mark_link`.
    pub fn link(&mut self, oid: &Oid, kind: ObjectKind, data: &[u8], notices: &Notices) -> Result<()> {
        let unreachable = || Error::fatal(format!("Not all child objects of {oid} are reachable"));
        for (child, kind) in self.children(oid, kind, data, notices)?.ok_or_else(unreachable)? {
            self.node(&child, kind, notices).ok_or_else(unreachable)?.linked = true;
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Requires every object that was referred to but not received to exist already, and
    /// counts them. Upstream `check_objects`.
    pub fn count_foreign(&self, odb: Option<&Odb>, mut progress: impl FnMut(u64)) -> Result<u64> {
        let mut foreign = 0;
        for (done, node) in (1..).zip(&self.nodes) {
            if node.linked && !node.checked {
                let info = match odb {
                    Some(odb) if odb.exists(&node.oid)? => odb.info(&node.oid)?,
                    _ => None,
                };
                let missing = || Error::fatal(format!("did not receive expected object {}", node.oid));
                let found = info.ok_or_else(missing)?.kind;
                if found != node.kind {
                    let (expected, found) = (node.kind.name(), found.name());
                    let text = format!("object {}: expected type {expected}, found {found}", node.oid);
                    return Err(Error::fatal(text));
                }
                foreign += 1;
            }
            progress(done);
        }
        Ok(foreign)
    }

    /// The objects an object refers to, submodule commits excepted. None, after a message, for a
    /// tree that cannot be read at all.
    pub fn children(
        &self,
        oid: &Oid,
        kind: ObjectKind,
        data: &[u8],
        notices: &Notices,
    ) -> Result<Option<Vec<(Oid, ObjectKind)>>> {
        Ok(Some(match kind {
            ObjectKind::Blob => Vec::new(),
            ObjectKind::Commit => {
                let mut commit = Commit::parse(oid, data)?;
                self.grafts.apply(oid, &mut commit)?;
                let parents = commit.parents.into_iter().map(|parent| (parent, ObjectKind::Commit));
                std::iter::once((commit.tree, ObjectKind::Tree)).chain(parents).collect()
            }
            ObjectKind::Tag => {
                let tag = Tag::parse(oid, data)?;
                vec![(tag.target, tag.kind)]
            }
            ObjectKind::Tree => {
                let mut found = Vec::new();
                let mut entries = RawEntries::new(data, oid.kind()).peekable();
                if let Some(Err(text)) = entries.peek() {
                    notices.error(*text);
                    return Ok(None);
                }
                while let Some(Ok(entry)) = entries.next() {
                    if let Some(Err(text)) = entries.peek() {
                        // Upstream loses the entry before a damaged one.
                        notices.error(*text);
                        break;
                    }
                    if entry.is_directory() {
                        found.push((entry.oid, ObjectKind::Tree));
                    } else if entry.is_file() {
                        found.push((entry.oid, ObjectKind::Blob));
                    }
                }
                found
            }
        }))
    }
}

/// The one problem of a tag's headers that upstream describes. Upstream `parse_tag_buffer`.
fn names_unknown_type(hash: HashKind, tag: &[u8]) -> bool {
    const LIMIT: usize = 20;
    let line = tag.get(b"object \n".len() + hash.hex_len()..).and_then(|rest| rest.strip_prefix(b"type "));
    let name = line.and_then(|line| line.split_inclusive(|byte| *byte == b'\n').next()?.strip_suffix(b"\n"));
    name.is_some_and(|name| name.len() < LIMIT && ObjectKind::from_name(name).is_none())
}

/// Upstream packs local objects that a promisor pack refers to into a promisor pack of their
/// own, with `pack-objects`. Refuses when that would be necessary.
pub(super) fn refuse_local_links(odb: &Odb, links: &[Oid], received: &PackIndex) -> Result<()> {
    let mut promised = Vec::new();
    for file in odb.packs(false)?.0 {
        if file.path.with_extension("promisor").exists() {
            promised.push(PackIndex::open(&file.path.with_extension("idx"), odb.hash())?);
        }
    }
    let empty_tree = object::hash_object(odb.hash(), ObjectKind::Tree, b"")?;
    for oid in links {
        let known = *oid == empty_tree || received.find(oid).is_some();
        if !known && odb.exists(oid)? && promised.iter().all(|index| index.find(oid).is_none()) {
            let text = format!("moving the local object {oid} to a promisor pack, which needs pack-objects");
            return Err(Error::unsupported(text));
        }
    }
    Ok(())
}
