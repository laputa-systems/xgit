//! Format atoms, sorting and filters for `branch`, `tag` and `for-each-ref`.
//!
//! Ported from upstream Git `ref-filter.c`.

mod atom;
mod describe;
mod filter;
mod format;
mod graph;
mod signature;
mod sort;
mod track;
mod trailer;
mod values;
mod worktree;

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::mailmap::Mailmap;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::HashKind;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

pub use atom::{Format, QuoteStyle, VerifyError as FormatVerifyError, QUOTE_NONE, QUOTE_PERL, QUOTE_PYTHON, QUOTE_SHELL, QUOTE_TCL};
pub use filter::{filter_and_format_refs, Filter};
pub use sort::{set_sort_icase, sorting_options, Sorting};

pub const FILTER_REFS_TAGS: u32 = 0x0002;
pub const FILTER_REFS_BRANCHES: u32 = 0x0004;
pub const FILTER_REFS_REMOTES: u32 = 0x0008;
pub const FILTER_REFS_OTHERS: u32 = 0x0010;
pub const FILTER_REFS_REGULAR: u32 =
    FILTER_REFS_TAGS | FILTER_REFS_BRANCHES | FILTER_REFS_REMOTES | FILTER_REFS_OTHERS;
pub const FILTER_REFS_DETACHED_HEAD: u32 = 0x0020;
pub const FILTER_REFS_PSEUDOREFS: u32 = 0x0040;
pub const FILTER_REFS_ROOT_REFS: u32 = 0x0080;
pub const FILTER_REFS_KIND_MASK: u32 =
    FILTER_REFS_REGULAR | FILTER_REFS_DETACHED_HEAD | FILTER_REFS_PSEUDOREFS | FILTER_REFS_ROOT_REFS;

pub const REF_ISSYMREF: u32 = 0x1;
pub const REF_ISPACKED: u32 = 0x2;

#[derive(Clone, Debug, Default)]
pub struct AtomValue {
    pub bytes: Vec<u8>,
    /// `None` is upstream's `ATOM_SIZE_UNSPECIFIED`; `Some(len)` keeps binary lengths.
    pub size: Option<usize>,
    pub value: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AheadBehind {
    pub ahead: u32,
    pub behind: u32,
}

#[derive(Clone, Debug)]
pub struct RefItem {
    pub refname: Vec<u8>,
    pub objectname: crate::oid::Oid,
    pub peeled_oid: crate::oid::Oid,
    pub symref: Option<Vec<u8>>,
    pub flag: u32,
    pub kind: u32,
    pub commit: Option<crate::oid::Oid>,
    pub rest: Option<Vec<u8>>,
    pub values: Option<Vec<AtomValue>>,
    pub counts: Option<Vec<AheadBehind>>,
    pub is_base: Option<Vec<Option<Vec<u8>>>>,
}

impl RefItem {
    pub fn new(refname: Vec<u8>, objectname: crate::oid::Oid) -> Self {
        let peeled_oid = crate::oid::Oid::null(objectname.kind());
        Self {
            refname,
            objectname,
            peeled_oid,
            symref: None,
            flag: 0,
            kind: 0,
            commit: None,
            rest: None,
            values: None,
            counts: None,
            is_base: None,
        }
    }
}

/// One repository opened for ref filtering: refs, objects and the per-run caches.
pub type WorktreeList = Vec<(Vec<u8>, PathBuf)>;

pub struct Workspace<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    refs: Refs,
    odb: Odb,
    mailmap: RefCell<Option<Mailmap>>,
    worktrees: RefCell<Option<WorktreeList>>,
    diagnostics: RefCell<Vec<Vec<u8>>>,
    pub stdout_is_terminal: bool,
}

impl<'a> Workspace<'a> {
    pub fn open(
        repository: &'a Repository,
        environment: &'a Environment,
        directory: &'a Path,
    ) -> Result<Self> {
        let refs = Refs::open(repository)?;
        let odb = Odb::open(repository, environment, directory, &refs)?;
        Ok(Self {
            repository,
            environment,
            directory,
            refs,
            odb,
            mailmap: RefCell::new(None),
            worktrees: RefCell::new(None),
            diagnostics: RefCell::new(Vec::new()),
            stdout_is_terminal: std::io::IsTerminal::is_terminal(&std::io::stdout()),
        })
    }

    pub fn refs(&self) -> &Refs {
        &self.refs
    }

    pub fn odb(&self) -> &Odb {
        &self.odb
    }

    pub fn names(&self) -> ObjectNames<'_> {
        ObjectNames::new(self.repository, self.environment, self.directory, &self.refs, &self.odb)
    }

    pub fn hash(&self) -> HashKind {
        self.repository.format.hash
    }

    fn apply_mailmap(&self, data: &[u8], keys: &[&[u8]]) -> Vec<u8> {
        self.load_mailmap();
        let borrow = self.mailmap.borrow();
        match borrow.as_ref() {
            Some(map) => map.rewrite_headers(data, keys),
            None => data.to_vec(),
        }
    }

    fn load_mailmap(&self) {
        if self.mailmap.borrow().is_some() {
            return;
        }
        let names = self.names();
        let map = Mailmap::load(self.repository, self.environment, self.directory, &self.odb, &names)
            .unwrap_or_default();
        *self.mailmap.borrow_mut() = Some(map);
    }

    fn worktree_entries(&self) -> WorktreeList {
        if let Some(entries) = self.worktrees.borrow().as_ref() {
            return entries.clone();
        }
        let entries = worktree::read_worktrees(self);
        *self.worktrees.borrow_mut() = Some(entries.clone());
        entries
    }

    pub(crate) fn diagnostic(&self, line: Vec<u8>) {
        self.diagnostics.borrow_mut().push(line);
    }

    pub fn take_diagnostics(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.diagnostics.borrow_mut())
    }

    pub fn write_messages(&self, out: &mut dyn std::io::Write) -> Result<()> {
        for line in self.take_diagnostics() {
            let _ = out.write_all(&line);
            let _ = out.write_all(b"\n");
        }
        let _ = self.refs.notices().write_to(out);
        let _ = self.odb.notices().write_to(out);
        let _ = out.flush();
        Ok(())
    }

    /// Resolves a revision name the way `repo_get_oid` does.
    pub fn resolve_oid(&self, name: &[u8]) -> Result<Option<crate::oid::Oid>> {
        let names = self.names().without_id_warnings();
        let options = crate::object_name::Options {
            hint: crate::object_name::Hint::Any,
            quiet: true,
            ..crate::object_name::Options::default()
        };
        match names.resolve(name, &options) {
            Ok(crate::object_name::Answer::Found(found)) => Ok(Some(found.oid)),
            Ok(_) => Ok(None),
            Err(error @ Error::Unsupported(_)) => Err(error),
            Err(_) => Ok(None),
        }
    }

    /// Peels a committish to a commit, reporting a wrong type unless `quiet`.
    pub fn peel_to_commit(&self, oid: crate::oid::Oid, quiet: bool) -> Result<Option<crate::oid::Oid>> {
        match self.peel_tags(oid)? {
            Peeled::Object(oid, crate::object::ObjectKind::Commit) => Ok(Some(oid)),
            Peeled::Mismatch { target, actual, declared, .. } => {
                if !quiet {
                    let line = format!(
                        "error: object {target} is a {}, not a {}",
                        actual.name(),
                        declared.name()
                    );
                    self.diagnostic(line.into_bytes());
                    self.diagnostic(format!("error: bad tag pointer to {target}").into_bytes());
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Peels tags to the first object that is not one, checking declared types.
    pub(crate) fn peel_tags(&self, start: crate::oid::Oid) -> Result<Peeled> {
        let mut current = start;
        let mut expected: Option<(crate::object::ObjectKind, crate::oid::Oid)> = None;
        loop {
            let info = match self.odb.info(&current) {
                Ok(Some(info)) => info,
                Ok(None) => return Ok(Peeled::Missing),
                Err(crate::odb::ReadError::Failed(error)) => return Err(error),
                Err(crate::odb::ReadError::Corrupt(_)) => return Ok(Peeled::Missing),
            };
            if let Some((declared, tag_oid)) = expected
                && declared != info.kind
            {
                return Ok(Peeled::Mismatch {
                    tag: tag_oid,
                    target: current,
                    actual: info.kind,
                    declared,
                });
            }
            if info.kind != crate::object::ObjectKind::Tag {
                return Ok(Peeled::Object(current, info.kind));
            }
            let data = match self.odb.read(&current) {
                Ok(Some(object)) => object.data,
                Ok(None) => return Ok(Peeled::Missing),
                Err(crate::odb::ReadError::Failed(error)) => return Err(error),
                Err(crate::odb::ReadError::Corrupt(_)) => return Ok(Peeled::Missing),
            };
            let tag = match crate::odb::Tag::parse(&current, &data) {
                Ok(Some(tag)) => tag,
                Ok(None) => return Ok(Peeled::Malformed),
                Err(error) => return Err(error),
            };
            expected = Some((tag.kind, current));
            current = tag.target;
        }
    }
}

pub(crate) enum Peeled {
    Object(crate::oid::Oid, crate::object::ObjectKind),
    Missing,
    Mismatch {
        tag: crate::oid::Oid,
        target: crate::oid::Oid,
        actual: crate::object::ObjectKind,
        declared: crate::object::ObjectKind,
    },
    Malformed,
}

pub fn write_error(error: &std::io::Error) -> crate::Error {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        return crate::Error::ClosedOutput;
    }
    crate::Error::fatal(format!(
        "write failure on standard output: {}",
        crate::error::errno_text(error)
    ))
}

pub(crate) fn write_all(out: &mut dyn std::io::Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| write_error(&error))
}
