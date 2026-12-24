//! Reading refs: one name, by the short-name rules, or all below a prefix. Names are full names
//! such as `refs/heads/main` or `HEAD` unless a function says otherwise.
//!
//! [`Refs`] hides the storage behind the `Backend` trait, where reftable and transactions will go.

mod files;
mod name;
mod packed;

use std::fmt;

use crate::object::ObjectKind;
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::reflog::Reflog;
use crate::repository::{RefFormat, Repository};
use crate::{Error, Result};

#[doc(inline)]
pub use name::candidates;
pub(crate) use name::is_valid;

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
    /// The text of a reflog in the files format.
    fn read_log(&self, name: &[u8]) -> Result<Option<Vec<u8>>>;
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
        let backend = match repository.format.refs {
            RefFormat::Files => {
                files::Files::new(repository.git_dir.clone(), repository.common_dir.clone(), hash)
            }
            RefFormat::Reftable => return Err(Error::unsupported("reading refs from a reftable")),
        };
        Ok(Self { backend: Box::new(backend), hash, notices: Notices::default() })
    }

    /// Where reading refs, objects and names records its warnings.
    pub fn notices(&self) -> &Notices {
        &self.notices
    }

    /// Reads one ref without following it. `None` also for a name that cannot be a ref.
    pub fn read(&self, name: &[u8]) -> Result<Option<Target>> {
        if name::is_valid(name) { self.backend.read(name) } else { Ok(None) }
    }

    /// Follows a ref to its object id.
    pub fn resolve(&self, name: &[u8]) -> Result<Resolution> {
        let first = self.read(name)?;
        self.follow(name, first)
    }

    fn follow(&self, name: &[u8], first: Option<Target>) -> Result<Resolution> {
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
            target = self.read(&name)?;
        }
        Ok(Resolution::TooDeep)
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
            let reference = match self.follow(&name, Some(target))? {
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
        Ok(self.backend.read_log(name)?.map(|text| Reflog::parse(&text, self.hash)))
    }
}

#[cfg(test)]
mod tests;
