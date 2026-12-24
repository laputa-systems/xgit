//! What is checked about each received object once its content is known.

use std::collections::HashSet;

use crate::fsck_object::{self, Checker, MsgId, MsgType, Problem};
use crate::object::ObjectKind;
use crate::odb::{Notices, Object, Odb, ReadError};
use crate::oid::Oid;
use crate::{Error, Result};

use super::entries::Entries;
use super::links::Graph;

/// An object whose type, size and id are known.
#[derive(Clone, Copy, Debug)]
pub(super) struct Received {
    pub oid: Oid,
    pub kind: ObjectKind,
    pub size: u64,
}

/// Runs the checks on received objects and keeps what the checks at the end need.
pub(super) struct Examiner<'a> {
    /// None outside of a repository, and for a pack of another hash function.
    pub odb: Option<&'a Odb>,
    pub in_repository: bool,
    pub notices: Notices,
    /// Records the objects that others refer to.
    pub connectivity: bool,
    pub content: Option<Checker>,
    /// Trees and commits that received objects refer to, for a promisor pack.
    pub outgoing: Option<HashSet<Oid>>,
    pub graph: Graph,
    /// Special files that no one has. Upstream lists them for the caller to fetch.
    pub missing_modules: Vec<Oid>,
}

impl Examiner<'_> {
    /// Upstream `sha1_object`.
    pub fn examine(&mut self, received: Received, data: &[u8]) -> Result<()> {
        if let Some(stored) = self.stored_copy(received)?
            && stored.data != data
        {
            return Err(collision(&received.oid));
        }
        self.check(received, Some(data))
    }

    /// The same for a blob that is too large to hold in memory.
    pub fn examine_large(&mut self, received: Received, entries: &Entries<'_>, position: usize) -> Result<()> {
        if let Some(stored) = self.stored_copy(received)? {
            let mut rest = &stored.data[..];
            entries.stream(position, |piece| {
                rest = rest.strip_prefix(piece).ok_or_else(|| collision(&received.oid))?;
                Ok(())
            })?;
        }
        self.check(received, None)
    }

    /// The object that already exists under the id, which must have the same type and size.
    /// Holds all of it in memory: the object database cannot stream.
    fn stored_copy(&self, received: Received) -> Result<Option<Object>> {
        let Some(odb) = self.odb else { return Ok(None) };
        let oid = &received.oid;
        if !odb.exists(oid)? {
            return Ok(None);
        }
        let unreadable = |what: &str| Error::fatal(format!("cannot read existing object {what}{oid}"));
        let explain = |what: &str, error| match error {
            ReadError::Corrupt(_) => unreadable(what),
            ReadError::Failed(error) => error,
        };
        let info = odb.info(oid).map_err(|error| explain("info ", error))?;
        let info = info.ok_or_else(|| unreadable("info "))?;
        if info.kind != received.kind || info.size != received.size {
            return Err(collision(oid));
        }
        let object = odb.read(oid).map_err(|error| explain("", error))?;
        let object = object.ok_or_else(|| unreadable(""))?;
        if object.kind != received.kind || object.data.len() as u64 != received.size {
            return Err(collision(oid));
        }
        Ok(Some(object))
    }

    fn check(&mut self, received: Received, data: Option<&[u8]>) -> Result<()> {
        if !self.connectivity && self.content.is_none() && self.outgoing.is_none() {
            return Ok(());
        }
        let Received { oid, kind, .. } = received;
        let content = data.unwrap_or_default();
        self.graph.receive(&oid, kind, content, &self.notices)?;
        if let Some(checker) = &mut self.content {
            let failed =
                checker.check(&oid, kind, data, &mut |problem| fsck_object::record(&self.notices, problem))?;
            if failed {
                return Err(Error::fatal("fsck error in packed object"));
            }
        }
        if self.connectivity {
            self.graph.link(&oid, kind, content, &self.notices)?;
        }
        if let Some(outgoing) = &mut self.outgoing
            && let Some(found) = self.graph.children(&oid, kind, content, &self.notices)?
        {
            // Upstream leaves out blobs, which are rarely the only thing two histories share.
            let kept = found.into_iter().filter(|(_, child)| kind != ObjectKind::Tree || *child == ObjectKind::Tree);
            outgoing.extend(kept.map(|(child, _)| child));
        }
        self.graph.set_checked(&oid);
        Ok(())
    }

    /// Checks the special files that no received tree could check at once. `read` gives an
    /// object of the pack.
    pub fn finish_content(&mut self, mut read: impl FnMut(&Oid) -> Result<Option<Object>>) -> Result<()> {
        let Some(checker) = &mut self.content else { return Ok(()) };
        if !checker.has_queued() {
            return Ok(());
        }
        if !self.in_repository {
            return Err(Error::fatal("cannot perform queued object checks outside of a repository"));
        }
        let mut find = |oid: &Oid| {
            if let Some(object) = read(oid)? {
                return Ok(Some(object));
            }
            let Some(odb) = self.odb else { return Ok(None) };
            if odb.exists(oid)? {
                return match odb.read(oid) {
                    Ok(object) => Ok(object),
                    Err(ReadError::Corrupt(_)) => Ok(None),
                    Err(ReadError::Failed(error)) => Err(error),
                };
            }
            if odb.has_promisor_remote() {
                let text = format!("deciding whether the missing object {oid} is promised by a remote");
                return Err(Error::unsupported(text));
            }
            Ok(None)
        };
        let (notices, missing) = (&self.notices, &mut self.missing_modules);
        let mut report = |problem: &Problem<'_>| report_missing(notices, missing, problem);
        if checker.finish(&mut find, &mut report)? {
            return Err(Error::fatal("fsck error in pack objects"));
        }
        Ok(())
    }
}

/// Upstream `fsck_objects_error_cb_print_missing_gitmodules`.
fn report_missing(notices: &Notices, missing: &mut Vec<Oid>, problem: &Problem<'_>) -> bool {
    if problem.id == MsgId::GitmodulesMissing
        && let Some(oid) = problem.oid
    {
        missing.push(*oid);
        return false;
    }
    fsck_object::record(notices, problem) && problem.msg_type == MsgType::Error
}

fn collision(oid: &Oid) -> Error {
    Error::fatal(format!("SHA1 COLLISION FOUND WITH {oid} !"))
}
