//! Dumb transport files for `git update-server-info`: `info/refs` and `objects/info/packs`.
//!
//! Ported from upstream Git `server-info.c`.

mod file;
mod packs;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use crate::commit_object::Headers as CommitHeaders;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb, ReadError, Tag};
use crate::oid::Oid;
use crate::permissions::Sharing;
use crate::refs::{Reference, Refs, Resolution};
use crate::repository::Repository;
use crate::{Error, Result};

use file::update_info_file;
use packs::update_info_packs;

/// The refs and objects that the dumb transport files describe.
pub struct ServerInfo<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    refs: Refs,
    odb: Odb,
    sharing: Sharing,
}

struct ParsedObject {
    kind: ObjectKind,
    tag_target: Option<Oid>,
}

impl<'a> ServerInfo<'a> {
    pub fn open(repository: &'a Repository, environment: &'a Environment, directory: &Path) -> Result<Self> {
        let sharing = Sharing::from_config(&repository.config)?;
        let refs = Refs::open(repository)?;
        let odb = Odb::open(repository, environment, directory, &refs)?;
        Ok(Self { repository, environment, refs, odb, sharing })
    }

    pub fn notices(&self) -> &Notices {
        self.odb.notices()
    }

    pub(super) fn sharing(&self) -> Sharing {
        self.sharing
    }

    /// Writes `info/refs` and `objects/info/packs`, or leaves them alone when unchanged.
    /// `Err(Error::Status(1))` means a message went to the notices. Upstream
    /// `update_server_info`.
    pub fn update(&self, force: bool) -> Result<()> {
        let (pack_files, _) = self.odb.packs(false)?;
        let mut failed = false;
        if !self.update_info_refs(force)? {
            failed = true;
        }
        if !update_info_packs(self, force, &pack_files)? {
            failed = true;
        }
        let path = self.repository.common_dir.join("info/rev-cache");
        let display = self.repository.setup.common_dir.join("info/rev-cache");
        remove_leftover(&path, &display, self.notices());
        if failed { Err(Error::Status(1)) } else { Ok(()) }
    }

    fn update_info_refs(&self, force: bool) -> Result<bool> {
        let path = self.repository.common_dir.join("info/refs");
        let display = self.repository.setup.common_dir.join("info/refs");
        update_info_file(&path, &display, self.sharing, force, self.notices(), |out| {
            self.generate_info_refs(out)
        })
    }

    fn generate_info_refs(&self, out: &mut Vec<u8>) -> Result<bool> {
        let paranoia = self.environment.flag("GIT_REF_PARANOIA", true)?;
        for listed in self.refs.list_all(b"")? {
            let reference = match listed {
                Ok(reference) => reference,
                Err(unresolved) => {
                    if !paranoia {
                        continue;
                    }
                    match unresolved.reason {
                        Resolution::Dangling => continue,
                        Resolution::Missing
                        | Resolution::Broken
                        | Resolution::TooDeep
                        | Resolution::Found { .. } => return Ok(false),
                    }
                }
            };
            if !paranoia && !self.points_at_object(&reference)? {
                self.notices().error(message([
                    &reference.name as _,
                    &" does not point to a valid object!" as _,
                ]));
                continue;
            }
            if !self.add_info_ref(&reference, out)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn points_at_object(&self, reference: &Reference) -> Result<bool> {
        Ok(self.odb.exists(&reference.oid)?)
    }

    fn add_info_ref(&self, reference: &Reference, out: &mut Vec<u8>) -> Result<bool> {
        let Some(object) = self.parse_object(&reference.oid)? else { return Ok(false) };
        out.extend_from_slice(reference.oid.to_string().as_bytes());
        out.push(b'\t');
        out.extend_from_slice(&reference.name);
        out.push(b'\n');
        if object.kind == ObjectKind::Tag
            && let Some(peeled) = self.deref_tag(object, &reference.name)?
        {
            out.extend_from_slice(peeled.to_string().as_bytes());
            out.push(b'\t');
            out.extend_from_slice(&reference.name);
            out.extend_from_slice(b"^{}\n");
        }
        Ok(true)
    }

    /// Upstream `parse_object`: reads and parses the object, reporting malformed content to
    /// the notices. `None` is upstream's NULL.
    fn parse_object(&self, oid: &Oid) -> Result<Option<ParsedObject>> {
        let object = match self.odb.read_verified(oid) {
            Ok(Some(object)) => object,
            Ok(None) | Err(ReadError::Corrupt(_)) => return Ok(None),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        match object.kind {
            ObjectKind::Commit => match CommitHeaders::parse(oid, &object.data) {
                Ok(_) => Ok(Some(ParsedObject { kind: object.kind, tag_target: None })),
                Err(Error::Fatal(text)) => {
                    self.notices().error(text);
                    Ok(None)
                }
                Err(error) => Err(error),
            },
            ObjectKind::Tag => match Tag::parse(oid, &object.data) {
                Ok(Some(tag)) => {
                    Ok(Some(ParsedObject { kind: object.kind, tag_target: Some(tag.target) }))
                }
                Ok(None) => Ok(None),
                Err(Error::Fatal(text)) => {
                    self.notices().error(text);
                    Ok(None)
                }
                Err(error) => Err(error),
            },
            ObjectKind::Blob | ObjectKind::Tree => {
                Ok(Some(ParsedObject { kind: object.kind, tag_target: None }))
            }
        }
    }

    /// Upstream `deref_tag` with a warning name: `None` means no `^{}` line is written.
    fn deref_tag(&self, start: ParsedObject, name: &[u8]) -> Result<Option<Oid>> {
        let mut current = start;
        let mut seen = HashSet::new();
        loop {
            let Some(target) = current.tag_target else { return Ok(None) };
            if !seen.insert(target) {
                return Err(Error::fatal(format!("object {target} leads back to itself")));
            }
            match self.parse_object(&target)? {
                Some(parsed) if parsed.kind == ObjectKind::Tag => current = parsed,
                Some(_) => return Ok(Some(target)),
                None => {
                    if !self.odb.has_promisor_remote() {
                        self.notices().error(message([
                            &"missing object referenced by '" as _,
                            &name as _,
                            &"'" as _,
                        ]));
                    }
                    return Ok(None);
                }
            }
        }
    }
}

fn remove_leftover(path: &Path, display: &Path, notices: &Notices) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
        Err(error) => notices.warning(message([
            &"unable to unlink '" as _,
            &display as _,
            &"': " as _,
            &errno_text(&error) as _,
        ])),
    }
}

#[cfg(test)]
mod tests;
