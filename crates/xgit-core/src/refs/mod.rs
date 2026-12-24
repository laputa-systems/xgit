//! Reading refs: one name, by the short-name rules, or all below a prefix. Names are full names
//! such as `refs/heads/main` or `HEAD` unless a function says otherwise.
//!
//! [`Refs`] hides the storage behind the `Backend` trait. Only the reftable backend can change
//! refs so far.

mod files;
mod name;
mod packed;
mod reftable;
mod transaction;

use std::collections::BTreeSet;
use std::fmt;
use std::os::unix::fs::PermissionsExt as _;

use crate::error::message;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;
use crate::reflog::{Reflog, ReflogEntry};
use crate::repository::{RefFormat, Repository};
use crate::{Error, Result};

#[doc(inline)]
pub use name::candidates;
pub(crate) use name::is_valid;
#[doc(inline)]
pub use transaction::{LogPolicy, NewValue, OldValue, RefUpdate, SymbolicPolicy, UpdateContext};
use transaction::Change;

/// How many symbolic refs may follow each other.
const MAX_SYMBOLIC_DEPTH: usize = 5;

/// What a ref holds, before symbolic refs are followed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Oid(Oid),
    /// The full name of another ref, which need not exist or be valid.
    Symbolic(Vec<u8>),
    /// Content that is neither, or a badly formed ref name.
    Broken,
}

/// What a ref leads to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// `name` is the last ref in the chain, the one that holds the id.
    Found { name: Vec<u8>, oid: Oid },
    /// There is no such ref, or the name cannot be one.
    Missing,
    /// A symbolic ref leads to a missing or badly named ref.
    Dangling,
    /// Symbolic refs loop, or the chain is too long.
    TooDeep,
    /// A ref on the way has content that cannot be read.
    Broken,
}

/// What is stored about the object that a tag finally points to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peeled {
    Unknown,
    NotATag,
    To(Oid),
}

/// A ref that resolves to an object id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub name: Vec<u8>,
    pub oid: Oid,
    pub is_symbolic: bool,
    pub peeled: Peeled,
}

/// A listed ref that leads to no object id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unresolved {
    pub name: Vec<u8>,
    /// Any [`Resolution`] but `Found`.
    pub reason: Resolution,
}

/// A ref as a backend stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stored {
    name: Vec<u8>,
    target: Target,
    peeled: Peeled,
}

/// One way to store refs. Names passed in are valid full names.
pub(crate) trait Backend {
    fn read(&self, name: &[u8]) -> Result<Option<Target>>;
    /// Every ref below `refs/` whose name starts with `prefix`, sorted by name.
    fn list(&self, prefix: &[u8]) -> Result<Vec<Stored>>;
    fn read_log(&self, name: &[u8]) -> Result<Option<Reflog>>;

    /// Every name with a reflog, sorted.
    fn log_names(&self) -> Result<Vec<Vec<u8>>> {
        Err(Error::unsupported("listing reflogs in the files format"))
    }

    /// Makes all `changes` or, on an error before the first is stored, none. Each has its own
    /// name, and `names` holds them all.
    fn update(&self, _changes: Vec<Change>, _names: BTreeSet<Vec<u8>>, _context: &UpdateContext<'_>) -> Result<()> {
        Err(files_are_read_only())
    }

    fn duplicate(&self, _change: Duplication<'_>, _context: &UpdateContext<'_>) -> Result<()> {
        Err(files_are_read_only())
    }

    fn create_log(&self, _name: &[u8], _context: &UpdateContext<'_>) -> Result<()> {
        Err(files_are_read_only())
    }

    fn delete_log(&self, _name: &[u8], _context: &UpdateContext<'_>) -> Result<()> {
        Err(files_are_read_only())
    }

    fn expire_log(&self, _name: &[u8], _expiry: ReflogExpiry<'_>, _context: &UpdateContext<'_>) -> Result<()> {
        Err(files_are_read_only())
    }

    fn optimize(&self, _effort: Effort, _context: &UpdateContext<'_>) -> Result<()> {
        Err(files_are_read_only())
    }

    fn needs_optimizing(&self, _effort: Effort, _context: &UpdateContext<'_>) -> Result<bool> {
        Err(files_are_read_only())
    }
}

fn files_are_read_only() -> Error {
    Error::unsupported("changing refs in the files format")
}

/// A ref that gets another name, or one more.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Duplication<'a> {
    from: &'a [u8],
    to: &'a [u8],
    message: &'a [u8],
    original: Original,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Original {
    Keep,
    Delete,
}

/// How to drop entries from one reflog.
pub struct ReflogExpiry<'a> {
    /// Whether to drop an entry. Asked from the oldest to the newest.
    pub drops: &'a mut dyn FnMut(&ReflogEntry) -> bool,
    /// Make each kept entry start where the kept one before it ends.
    pub rewrite: bool,
    /// Set the ref to what the newest kept entry says.
    pub update_ref: bool,
    /// Change nothing.
    pub dry_run: bool,
}

impl fmt::Debug for ReflogExpiry<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { drops: _, rewrite, update_ref, dry_run } = self;
        f.debug_struct("ReflogExpiry")
            .field("rewrite", rewrite)
            .field("update_ref", update_ref)
            .field("dry_run", dry_run)
            .finish_non_exhaustive()
    }
}

/// How much `Refs::optimize` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effort {
    /// Everything there is to do.
    Full,
    /// What is worth its cost.
    Auto,
}

/// Creates the empty ref storage of a new repository, without `HEAD`.
pub fn create_storage(repository: &Repository) -> Result<()> {
    match repository.format.refs {
        RefFormat::Files => Err(files_are_read_only()),
        RefFormat::Reftable => reftable::create(&repository.git_dir, Sharing::from_config(&repository.config)?),
    }
}

fn read(backend: &dyn Backend, name: &[u8]) -> Result<Option<Target>> {
    if name::is_valid(name) { backend.read(name) } else { Ok(None) }
}

/// Follows a ref whose own content is `first`.
fn follow(backend: &dyn Backend, name: &[u8], first: Option<Target>) -> Result<Resolution> {
    let mut name = name.to_vec();
    let mut target = first;
    for step in 0..MAX_SYMBOLIC_DEPTH {
        match target {
            Some(Target::Oid(oid)) => return Ok(Resolution::Found { name, oid }),
            Some(Target::Broken) => return Ok(Resolution::Broken),
            None if step == 0 => return Ok(Resolution::Missing),
            None => return Ok(Resolution::Dangling),
            Some(Target::Symbolic(next)) => name = next,
        }
        target = read(backend, &name)?;
    }
    Ok(Resolution::TooDeep)
}

/// The refs of one repository, as its current worktree sees them.
pub struct Refs {
    backend: Box<dyn Backend>,
    hash: HashKind,
    notices: Notices,
}

impl fmt::Debug for Refs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Refs").field("hash", &self.hash).finish_non_exhaustive()
    }
}

impl Refs {
    pub fn open(repository: &Repository) -> Result<Self> {
        let hash = repository.format.hash;
        let (git_dir, common_dir) = (repository.git_dir.clone(), repository.common_dir.clone());
        let backend: Box<dyn Backend> = match repository.format.refs {
            RefFormat::Files => Box::new(files::Files::new(git_dir, common_dir, hash)),
            RefFormat::Reftable => Box::new(reftable::Reftable::new(&git_dir, &common_dir, hash)),
        };
        Ok(Self { backend, hash, notices: Notices::default() })
    }

    /// Where reading refs, objects and names records its warnings.
    pub fn notices(&self) -> &Notices {
        &self.notices
    }

    /// Reads one ref without following it. `None` also for a name that cannot be a ref.
    pub fn read(&self, name: &[u8]) -> Result<Option<Target>> {
        read(&*self.backend, name)
    }

    /// Follows a ref to its object id.
    pub fn resolve(&self, name: &[u8]) -> Result<Resolution> {
        let first = self.read(name)?;
        follow(&*self.backend, name, first)
    }

    /// The refs below `refs/` whose name starts with `prefix`, sorted by name. Refs that do not
    /// resolve are left out; [`Self::list_all`] has them.
    pub fn list(&self, prefix: &[u8]) -> Result<Vec<Reference>> {
        Ok(self.list_all(prefix)?.into_iter().flatten().collect())
    }

    /// Like [`Self::list`], with the reason for each ref that does not resolve.
    pub fn list_all(&self, prefix: &[u8]) -> Result<Vec<std::result::Result<Reference, Unresolved>>> {
        let mut found = Vec::new();
        for Stored { name, target, peeled } in self.backend.list(prefix)? {
            let is_symbolic = matches!(target, Target::Symbolic(_));
            let reference = match follow(&*self.backend, &name, Some(target))? {
                Resolution::Found { oid, .. } if oid.is_null() => Err(Unresolved { name, reason: Resolution::Broken }),
                Resolution::Found { oid, .. } => Ok(Reference { name, oid, is_symbolic, peeled }),
                reason => Err(Unresolved { name, reason }),
            };
            found.push(reference);
        }
        Ok(found)
    }

    /// The object a listed ref leads to once tags are peeled, or `None` if it is not a tag.
    pub fn peel(&self, reference: &Reference, odb: &Odb) -> Result<Option<Oid>> {
        match reference.peeled {
            Peeled::NotATag => Ok(None),
            Peeled::To(oid) => Ok(Some(oid)),
            Peeled::Unknown => {
                let is_tag = odb.info(&reference.oid)?.is_some_and(|info| info.kind == ObjectKind::Tag);
                if !is_tag {
                    return Ok(None);
                }
                Ok(odb.peel_tags(&reference.oid)?.map(|(oid, _)| oid))
            }
        }
    }

    /// The shortest name that still means `full`. With `strict`, no other rule may match at
    /// all; otherwise only rules of higher precedence count. Upstream
    /// `refs_shorten_unambiguous_ref`.
    pub fn shorten(&self, full: &[u8], strict: bool) -> Result<Vec<u8>> {
        for (rule, short) in name::short_forms(full) {
            let mut is_free = true;
            for (at, other) in name::candidates(short).iter().enumerate() {
                let counts = at != rule && (strict || at < rule);
                if counts && matches!(self.resolve(other)?, Resolution::Found { .. }) {
                    is_free = false;
                    break;
                }
            }
            if is_free {
                return Ok(short.to_vec());
            }
        }
        Ok(full.to_vec())
    }

    /// The ref's own log, not that of a ref it points to. `None` when it has none.
    pub fn reflog(&self, name: &[u8]) -> Result<Option<Reflog>> {
        if !name::is_valid(name) {
            return Ok(None);
        }
        self.backend.read_log(name)
    }

    /// Every name with a reflog, sorted.
    pub fn reflog_names(&self) -> Result<Vec<Vec<u8>>> {
        self.backend.log_names()
    }

    /// Checks all updates before it makes any. Those that belong to different worktrees are not
    /// made at one time: an error can leave some done. Upstream `ref_transaction_commit`.
    pub fn update(&self, updates: Vec<RefUpdate>, context: &UpdateContext<'_>) -> Result<()> {
        if context.environment.get("GIT_QUARANTINE_PATH").is_some() {
            return Err(Error::fatal("ref updates forbidden inside quarantine environment"));
        }
        refuse_hook(context)?;
        let changes = updates.into_iter().map(|update| transaction::check(update, context));
        let changes: Vec<Change> = changes.collect::<Result<_>>()?;
        let names = transaction::distinct_names(&changes)?;
        self.backend.update(changes, names, context)
    }

    /// Renames a ref that is not symbolic, with its reflog. An existing `to` is replaced.
    pub fn rename(&self, from: &[u8], to: &[u8], message: &[u8], context: &UpdateContext<'_>) -> Result<()> {
        self.duplicate(from, to, message, Original::Delete, context)
    }

    /// Copies a ref that is not symbolic, with its reflog. An existing `to` is replaced.
    pub fn copy(&self, from: &[u8], to: &[u8], message: &[u8], context: &UpdateContext<'_>) -> Result<()> {
        self.duplicate(from, to, message, Original::Keep, context)
    }

    fn duplicate(
        &self,
        from: &[u8],
        to: &[u8],
        message: &[u8],
        original: Original,
        context: &UpdateContext<'_>,
    ) -> Result<()> {
        existing(from)?;
        writable(to)?;
        let message = &transaction::normalize(message);
        self.backend.duplicate(Duplication { from, to, message, original }, context)
    }

    /// Makes a reflog exist without entries. One that exists stays as it is.
    pub fn create_reflog(&self, name: &[u8], context: &UpdateContext<'_>) -> Result<()> {
        writable(name)?;
        self.backend.create_log(name, context)
    }

    pub fn delete_reflog(&self, name: &[u8], context: &UpdateContext<'_>) -> Result<()> {
        existing(name)?;
        self.backend.delete_log(name, context)
    }

    /// Drops entries. The reflog goes on to exist when none is left.
    pub fn expire_reflog(&self, name: &[u8], expiry: ReflogExpiry<'_>, context: &UpdateContext<'_>) -> Result<()> {
        writable(name)?;
        self.backend.expire_log(name, expiry, context)
    }

    /// Stores the refs of this worktree more compactly. Upstream `refs_optimize`.
    pub fn optimize(&self, effort: Effort, context: &UpdateContext<'_>) -> Result<()> {
        self.backend.optimize(effort, context)
    }

    pub fn needs_optimizing(&self, effort: Effort, context: &UpdateContext<'_>) -> Result<bool> {
        self.backend.needs_optimizing(effort, context)
    }
}

fn writable(name: &[u8]) -> Result<()> {
    if name::is_valid(name) && !name::is_pseudo(name) { Ok(()) } else { Err(bad_name(name)) }
}

/// Names that only older versions of Git allowed can still be removed.
fn existing(name: &[u8]) -> Result<()> {
    if name::is_valid(name) || name::is_safe(name) { Ok(()) } else { Err(bad_name(name)) }
}

fn bad_name(name: &[u8]) -> Error {
    Error::Fatal(message([&"refusing to update ref with bad name '" as _, &name as _, &"'" as _]))
}

/// The hook could forbid the update, and xgit cannot run it.
fn refuse_hook(context: &UpdateContext<'_>) -> Result<()> {
    const HOOK: &str = "reference-transaction";
    let UpdateContext { repository, environment, .. } = context;
    let directory = match repository.config.get("core.hookspath") {
        Some(entry) => {
            let start = repository.work_tree.as_ref().unwrap_or(&repository.git_dir);
            start.join(entry.path(environment)?)
        }
        None => repository.common_dir.join("hooks"),
    };
    let is_program = |metadata: std::fs::Metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0;
    let is_configured = repository.config.entries().iter().any(|entry| {
        let is_event = entry.key.starts_with(b"hook.") && entry.key.ends_with(b".event");
        is_event && entry.value.as_deref() == Some(HOOK.as_bytes())
    });
    if is_configured || std::fs::metadata(directory.join(HOOK)).is_ok_and(is_program) {
        return Err(Error::unsupported("the reference-transaction hook"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
