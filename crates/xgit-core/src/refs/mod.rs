//! Reading and changing refs: one name, by the short-name rules, or all below a prefix. Names are full names
//! such as `refs/heads/main` or `HEAD` unless a function says otherwise.
//!
//! [`Refs`] hides the storage behind the `Backend` trait.

mod files;
mod name;
mod packed;
mod reftable;
mod transaction;

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::Path;

use crate::error::message;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;
use crate::reflog::{Reflog, ReflogEntry};
use crate::repo::{create_directory, create_parents};
use crate::repository::{RefFormat, Repository};
use crate::{Error, Result};

#[doc(inline)]
pub use name::candidates;
pub(crate) use name::is_valid;
#[doc(inline)]
pub use transaction::{
    AddFailure, LogPolicy, NewValue, OldValue, RefUpdate, Refusal, Rejected, SymbolicPolicy, Transaction,
    UpdateContext,
};
pub(crate) use transaction::ReflogWrite;
use transaction::{Change, PreparedTransaction, TransactionFailure};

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
    pub(crate) name: Vec<u8>,
    pub(crate) target: Target,
    pub(crate) peeled: Peeled,
}

/// One way to store refs. Names passed in are valid full names.
pub(crate) trait Backend {
    fn read(&self, name: &[u8]) -> Result<Option<Target>>;
    /// Every ref below `refs/` whose name starts with `prefix`, sorted by name.
    fn list(&self, prefix: &[u8]) -> Result<Vec<Stored>>;
    /// Every root ref such as `HEAD` or `ORIG_HEAD`, sorted by name.
    fn list_root(&self) -> Result<Vec<Stored>>;
    fn read_log(&self, name: &[u8]) -> Result<Option<Reflog>>;

    /// Appends one entry between `old` and `new` to `name`'s reflog, creating the reflog when
    /// it is missing. Upstream `ref_transaction_update_reflog` with `REF_LOG_ONLY` and
    /// `REF_LOG_USE_PROVIDED_OIDS`.
    fn append_log(
        &self,
        name: &[u8],
        old: Oid,
        new: Oid,
        message: &[u8],
        context: &UpdateContext<'_>,
    ) -> Result<()>;

    /// Every name with a reflog, in the order of upstream.
    fn log_names(&self) -> Result<Vec<Vec<u8>>>;

    /// Checks and locks all `changes`, or on an error before the first is stored none. Each has
    /// its own name, and `names` holds them all. Rejectable failures are recorded in the
    /// returned list when `allow_failure` is set; the rest of the transaction goes on. The
    /// returned changes are those that the reference-transaction hook sees once prepared: what
    /// was split off symbolic refs, without updates that only write a reflog.
    fn prepare<'a>(
        &'a self,
        changes: Vec<Change>,
        reflogs: Vec<ReflogWrite>,
        names: BTreeSet<Vec<u8>>,
        context: &'a UpdateContext<'a>,
        allow_failure: bool,
    ) -> std::result::Result<(Box<dyn PreparedTransaction + 'a>, Vec<Rejected>, Vec<Change>), TransactionFailure>;
    /// Creates the refs of a new repository, packing ordinary refs into `packed-refs` as
    /// upstream's initial ref transaction does. Returns the updates that must be loose.
    fn create_initial(
        &self,
        updates: Vec<RefUpdate>,
        _context: &UpdateContext<'_>,
    ) -> Result<Vec<RefUpdate>> {
        Ok(updates)
    }
    fn duplicate(&self, change: Duplication<'_>, context: &UpdateContext<'_>) -> Result<()>;
    fn create_log(&self, name: &[u8], context: &UpdateContext<'_>) -> Result<()>;
    fn delete_log(&self, name: &[u8], context: &UpdateContext<'_>) -> Result<()>;
    fn expire_log(&self, name: &[u8], expiry: ReflogExpiry<'_>, context: &UpdateContext<'_>) -> Result<()>;
    fn optimize(&self, options: &OptimizeOptions<'_>, context: &UpdateContext<'_>) -> Result<()>;
    fn needs_optimizing(&self, options: &OptimizeOptions<'_>, context: &UpdateContext<'_>) -> Result<bool>;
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

/// What `Refs::optimize` packs. Upstream `refs_optimize_opts`.
#[derive(Clone, Copy, Debug)]
pub struct OptimizeOptions<'a> {
    pub effort: Effort,
    /// Remove the loose refs that were packed.
    pub prune: bool,
    /// Glob patterns a ref must match to be packed.
    pub includes: &'a [&'a [u8]],
    /// Glob patterns that keep a ref from being packed, taking precedence over `includes`.
    pub excludes: &'a [&'a [u8]],
}

/// Creates the empty ref storage of a new repository, without `HEAD`.
pub fn create_storage(repository: &Repository, notices: &Notices) -> Result<()> {
    let sharing = Sharing::from_config(&repository.config)?;
    let (directory, shared) = repository.ref_directories()?;
    // Whatever is wrong shows up when the directory itself is made.
    let _ = create_parents(&directory.join("refs"), Sharing::Umask);
    let format = repository.format.refs;
    match format {
        RefFormat::Files => files::create(&directory, &shared, sharing, notices)?,
        RefFormat::Reftable => create_directory(&directory.join("reftable"), sharing, notices)?,
    }
    if repository.format.ref_location.is_some() {
        return create_stubs(&repository.git_dir, "repository uses alternate refs storage", sharing, notices);
    }
    match format {
        RefFormat::Files => Ok(()),
        RefFormat::Reftable => create_stubs(&directory, "this repository uses the reftable format", sharing, notices),
    }
}

/// Creates the files without which older versions of Git do not take the directory for a
/// repository. Upstream `refs_create_refdir_stubs`.
fn create_stubs(git_dir: &Path, notice: &str, sharing: Sharing, notices: &Notices) -> Result<()> {
    let write = |name: &str, text: &str| {
        let path = git_dir.join(name);
        let written = fs::write(&path, format!("{text}\n")).and_then(|()| sharing.apply(&path));
        written.map_err(|error| Error::io("could not write to", &path, &error))
    };
    write("HEAD", "ref: refs/heads/.invalid")?;
    create_directory(&git_dir.join("refs"), sharing, notices)?;
    write("refs/heads", notice)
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
        let (git_dir, common_dir) = repository.ref_directories()?;
        let backend: Box<dyn Backend> = match repository.format.refs {
            RefFormat::Files => {
                let shown = (repository.format.ref_location.is_none())
                    .then(|| (repository.setup.git_dir.clone(), repository.setup.common_dir.clone()));
                Box::new(files::Files::new(git_dir, common_dir, hash, shown))
            }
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

    /// Reads one ref without following it, also when its name is badly formed but safe.
    /// Upstream `refs_resolve_ref_unsafe` with `RESOLVE_REF_READING | RESOLVE_REF_NO_RECURSE |
    /// RESOLVE_REF_ALLOW_BAD_NAME`: a badly named ref that is symbolic keeps its target, any
    /// other content is [`Target::Broken`].
    pub(crate) fn read_allow_bad_name(&self, name: &[u8]) -> Result<Option<Target>> {
        if name::is_valid(name) {
            return self.backend.read(name);
        }
        if !name::is_safe(name) {
            return Ok(None);
        }
        Ok(match self.backend.read(name)? {
            Some(target @ Target::Symbolic(_)) => Some(target),
            Some(_) => Some(Target::Broken),
            None => None,
        })
    }

    /// Follows a ref to its object id.
    pub fn resolve(&self, name: &[u8]) -> Result<Resolution> {
        let first = self.read(name)?;
        follow(&*self.backend, name, first)
    }

    /// The error for a default revision that does not resolve, upstream `diagnose_missing_default`:
    /// a symbolic ref leading to a missing ref names the branch that has no commits yet, while a
    /// broken ref, a badly named target or a non-symbolic miss appears to be broken.
    pub fn missing_default_error(&self, name: &[u8]) -> Error {
        let broken = || Error::fatal("your current branch appears to be broken");
        if !name::is_valid(name) {
            return broken();
        }
        let mut current = name.to_vec();
        let mut symbolic = false;
        for _ in 0..MAX_SYMBOLIC_DEPTH {
            let target = match self.read(&current) {
                Ok(target) => target,
                Err(_) => return broken(),
            };
            match target {
                Some(Target::Symbolic(next)) => {
                    if !name::is_valid(&next) {
                        return broken();
                    }
                    symbolic = true;
                    current = next;
                }
                Some(Target::Oid(_)) | None => {
                    if !symbolic {
                        return broken();
                    }
                    let branch = current.strip_prefix(b"refs/heads/").unwrap_or(&current);
                    return Error::fatal(message([
                        &"your current branch '" as _,
                        &branch as _,
                        &"' does not have any commits yet" as _,
                    ]));
                }
                Some(Target::Broken) => return broken(),
            }
        }
        broken()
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

    /// Lists refs below `prefix` as the server's advertisement and revision walks iterate
    /// them, sorted by name.
    ///
    /// Broken direct refs appear with the null id when `ref_paranoia` is on
    /// (`GIT_REF_PARANOIA`, the default); dangling symbolic refs are left out.
    ///
    /// # Errors
    ///
    /// Fails when the ref store cannot be read.
    pub(crate) fn list_advertised(&self, prefix: &[u8], ref_paranoia: bool) -> Result<Vec<Reference>> {
        let mut found = Vec::new();
        for Stored { name, target, peeled } in self.backend.list(prefix)? {
            let is_symbolic = matches!(target, Target::Symbolic(_));
            let reference = match follow(&*self.backend, &name, Some(target))? {
                Resolution::Found { oid, .. } if !oid.is_null() => Reference { name, oid, is_symbolic, peeled },
                _ => {
                    if !ref_paranoia || is_symbolic {
                        continue;
                    }
                    Reference {
                        name,
                        oid: Oid::null(self.hash),
                        is_symbolic: false,
                        peeled: Peeled::Unknown,
                    }
                }
            };
            found.push(reference);
        }
        Ok(found)
    }

    /// Every root ref such as `HEAD` or `ORIG_HEAD`, sorted by name.
    pub(crate) fn list_root(&self) -> Result<Vec<Stored>> {
        self.backend.list_root()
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

    /// Every name with a reflog. In the files format the logs below a directory come before those
    /// next to it, so `a/b` is before `a-b`.
    pub fn reflog_names(&self) -> Result<Vec<Vec<u8>>> {
        self.backend.log_names()
    }

    /// Appends one entry from `old` to `new` to `name`'s reflog, as `git reflog write` does.
    /// The message is normalized into one line. Upstream `ref_transaction_update_reflog`.
    pub fn append_reflog(
        &self,
        name: &[u8],
        old: Oid,
        new: Oid,
        message: &[u8],
        context: &UpdateContext<'_>,
    ) -> Result<()> {
        if name::is_pseudo(name) {
            let start = "refusing to update reflog for pseudoref '";
            return Err(Error::Fatal(crate::error::message([&start as _, &name as _, &"'" as _])));
        }
        let allowed = if new.is_null() { name::is_safe(name) } else { name::is_valid(name) };
        if !allowed {
            let start = "refusing to update reflog with bad name '";
            return Err(Error::Fatal(crate::error::message([&start as _, &name as _, &"'" as _])));
        }
        self.backend.append_log(name, old, new, &transaction::normalize(message), context)
    }

    /// Begins a transaction whose updates the caller adds one at a time.
    pub fn transaction<'a>(&'a self, context: &'a UpdateContext<'a>) -> Transaction<'a> {
        Transaction::new(self, context, false)
    }

    /// Begins a transaction that reports the updates it can reject and goes on with the rest.
    pub fn batch_transaction<'a>(&'a self, context: &'a UpdateContext<'a>) -> Transaction<'a> {
        Transaction::new(self, context, true)
    }

    /// Creates refs in a new repository. Upstream's initial ref transaction packs ordinary
    /// refs into `packed-refs` and writes only root and symbolic refs loosely.
    pub fn update_initial(&self, updates: Vec<RefUpdate>, context: &UpdateContext<'_>) -> Result<()> {
        let loose = self.backend.create_initial(updates, context)?;
        if loose.is_empty() { Ok(()) } else { self.update(loose, context) }
    }

    /// Checks all updates before it makes any. Those that belong to different worktrees are not
    /// made at one time: an error can leave some done. Upstream `ref_transaction_commit`.
    pub fn update(&self, updates: Vec<RefUpdate>, context: &UpdateContext<'_>) -> Result<()> {
        let mut transaction = self.transaction(context);
        for update in updates {
            if let Err(failure) = transaction.add(update) {
                return match failure {
                    AddFailure::Error(error) => Err(error),
                    AddFailure::Rejected(rejected) => Err(Error::Fatal(rejected.details)),
                };
            }
        }
        transaction.commit()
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
    pub fn optimize(&self, options: &OptimizeOptions<'_>, context: &UpdateContext<'_>) -> Result<()> {
        self.backend.optimize(options, context)
    }

    pub fn needs_optimizing(&self, options: &OptimizeOptions<'_>, context: &UpdateContext<'_>) -> Result<bool> {
        self.backend.needs_optimizing(options, context)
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

#[cfg(test)]
pub(crate) mod oracle_tests;
#[cfg(test)]
mod tests;
