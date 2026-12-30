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

use std::cell::{OnceCell, RefCell};
use std::path::{Path, PathBuf};

use crate::commit_graph;
use crate::environment::Environment;
use crate::mailmap::Mailmap;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::HashKind;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

#[doc(inline)]
pub use atom::{Format, QuoteStyle, VerifyError as FormatVerifyError};
#[doc(inline)]
pub use atom::{QUOTE_NONE, QUOTE_PERL, QUOTE_PYTHON, QUOTE_SHELL, QUOTE_TCL};
#[doc(inline)]
pub use filter::{filter_and_format_refs, Filter};
#[doc(inline)]
pub use sort::{set_sort_icase, sorting_options, Sorting};

/// Refs under `refs/tags/`.
pub const FILTER_REFS_TAGS: u32 = 0x0002;
/// Refs under `refs/heads/`.
pub const FILTER_REFS_BRANCHES: u32 = 0x0004;
/// Refs under `refs/remotes/`.
pub const FILTER_REFS_REMOTES: u32 = 0x0008;
/// Refs elsewhere under `refs/`.
pub const FILTER_REFS_OTHERS: u32 = 0x0010;
/// All refs under `refs/`.
pub const FILTER_REFS_REGULAR: u32 =
    FILTER_REFS_TAGS | FILTER_REFS_BRANCHES | FILTER_REFS_REMOTES | FILTER_REFS_OTHERS;
/// `HEAD` on its own.
pub const FILTER_REFS_DETACHED_HEAD: u32 = 0x0020;
/// Pseudorefs such as `MERGE_HEAD`.
pub const FILTER_REFS_PSEUDOREFS: u32 = 0x0040;
/// Root refs such as `HEAD` and `ORIG_HEAD`.
pub const FILTER_REFS_ROOT_REFS: u32 = 0x0080;
/// Every ref kind bit.
pub const FILTER_REFS_KIND_MASK: u32 =
    FILTER_REFS_REGULAR | FILTER_REFS_DETACHED_HEAD | FILTER_REFS_PSEUDOREFS | FILTER_REFS_ROOT_REFS;

/// The reference is symbolic.
pub const REF_ISSYMREF: u32 = 0x1;
/// The reference comes from the packed store.
pub const REF_ISPACKED: u32 = 0x2;

/// One formatted atom value for a ref.
#[derive(Clone, Debug, Default)]
pub struct AtomValue {
    /// The rendered bytes.
    pub bytes: Vec<u8>,
    /// `None` is upstream's `ATOM_SIZE_UNSPECIFIED`; `Some(len)` keeps binary lengths.
    /// An explicit binary length, or `None` for a NUL-terminated string.
    pub size: Option<usize>,
    /// The numeric value used when sorting.
    pub value: u64,
}

/// Commits ahead of and behind a base.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AheadBehind {
    /// Commits only in the tip.
    pub ahead: u32,
    /// Commits only in the base.
    pub behind: u32,
}

/// One reference and its lazily filled atom values.
#[derive(Clone, Debug)]
pub struct RefItem {
    /// The full ref name.
    pub refname: Vec<u8>,
    /// The object the ref points at.
    pub objectname: crate::oid::Oid,
    /// The peeled target when the backend stores one.
    pub peeled_oid: crate::oid::Oid,
    /// The symbolic target of a symbolic ref.
    pub symref: Option<Vec<u8>>,
    /// Reference flags.
    pub flag: u32,
    /// The ref kind, one of `FILTER_REFS_*`.
    pub kind: u32,
    /// The commit the ref points to, when a commit filter needed it.
    pub commit: Option<crate::oid::Oid>,
    /// The remainder the `rest` atom of other commands reads.
    pub rest: Option<Vec<u8>>,
    /// Filled atom values, indexed like the format's atoms.
    pub values: Option<Vec<AtomValue>>,
    /// Ahead-behind counts for each `%(ahead-behind)` atom.
    pub counts: Option<Vec<AheadBehind>>,
    /// Base names for each `%(is-base)` atom.
    pub is_base: Option<Vec<Option<Vec<u8>>>>,
}

impl RefItem {
    /// A ref item with no atom values filled yet.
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

/// One repository opened for ref filtering, with its per-run caches.
#[derive(Debug)]
pub struct Workspace<'a> {
    /// The repository the refs and objects come from.
    pub repository: &'a Repository,
    /// The environment passed to children, such as hooks and `ssh-keygen`.
    pub environment: &'a Environment,
    /// The current directory, where relative paths start.
    pub directory: &'a Path,
    refs: Refs,
    odb: Odb,
    commit_graph: OnceCell<Option<commit_graph::CommitGraph>>,
    mailmap: RefCell<Option<Mailmap>>,
    worktrees: RefCell<Option<WorktreeList>>,
    diagnostics: RefCell<Vec<Vec<u8>>>,
    /// Whether standard output is a terminal, for color and date `auto` modes.
    pub stdout_is_terminal: bool,
}

impl<'a> Workspace<'a> {
    /// Opens refs and objects for `repository`. The error is the one upstream reports when
    /// either store cannot be opened.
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
            commit_graph: OnceCell::new(),
            mailmap: RefCell::new(None),
            worktrees: RefCell::new(None),
            diagnostics: RefCell::new(Vec::new()),
            stdout_is_terminal: std::io::IsTerminal::is_terminal(&std::io::stdout()),
        })
    }

    /// The reference store of the repository.
    pub fn refs(&self) -> &Refs {
        &self.refs
    }

    /// The object database of the repository.
    pub fn odb(&self) -> &Odb {
        &self.odb
    }

    /// Revision lookup over these refs and objects.
    pub fn names(&self) -> ObjectNames<'_> {
        ObjectNames::new(self.repository, self.environment, self.directory, &self.refs, &self.odb)
    }

    /// The object hash of the repository.
    pub fn hash(&self) -> HashKind {
        self.repository.format.hash
    }

    /// The commit graph when this repository has a usable one. Upstream
    /// `prepare_commit_graph`.
    pub(crate) fn commit_graph(&self) -> Option<&commit_graph::CommitGraph> {
        self.commit_graph
            .get_or_init(|| {
                let (primary, _) = self.odb.directory();
                let mut object_dirs = vec![primary.to_owned()];
                object_dirs.extend(self.odb.alternates());
                commit_graph::prepare_commit_graph(
                    self.repository,
                    self.environment,
                    &self.refs,
                    self.odb.notices(),
                    &object_dirs,
                )
                .ok()
                .flatten()
            })
            .as_ref()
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

    /// Takes the error lines collected while rendering atoms.
    pub fn take_diagnostics(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.diagnostics.borrow_mut())
    }

    /// Writes collected diagnostics, ref notices and object notices to `out`.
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

/// Formats one ref item and appends the line and its newline to `out`. Upstream
/// `pretty_print_ref`: `name` is the ref or revision text shown by `%(refname)`, and
/// `peeled_oid` is stored when the caller already knows the peeled target.
pub fn pretty_print_ref(
    workspace: &Workspace<'_>,
    name: &[u8],
    oid: crate::oid::Oid,
    peeled_oid: Option<crate::oid::Oid>,
    format: &Format,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut item = RefItem::new(name.to_vec(), oid);
    if let Some(peeled) = peeled_oid {
        item.peeled_oid = peeled;
    }
    item.kind = filter::ref_kind_from_refname(name);
    format::format_ref_array_item(workspace, format, &mut item, out)?;
    out.push(b'\n');
    Ok(())
}

/// Maps a write failure on standard output to the command error.
pub fn write_error(error: &std::io::Error) -> crate::Error {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        return crate::Error::ClosedOutput;
    }
    crate::Error::fatal(format!(
        "write failure on standard output: {}",
        crate::error::errno_text(error)
    ))
}

/// Writes bytes and maps a closed stdout to [`crate::Error::ClosedOutput`].
pub(crate) fn write_all(out: &mut dyn std::io::Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| write_error(&error))
}
