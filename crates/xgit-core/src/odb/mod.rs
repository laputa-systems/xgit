//! The object database: finding and reading any object, loose or packed, in the repository or
//! its alternates, with replacements applied.
//!
//! Every lookup has three outcomes: `Ok(Some(_))`, `Ok(None)` when no store has the object, and
//! [`ReadError`] when a copy exists but none can be read, or a store cannot be searched.

mod alternates;
mod loose;
mod notices;
mod peel;
mod replace;
mod stores;

use std::fmt;
use std::path::Path;

use crate::environment::Environment;
use crate::error::message;
use crate::object::{self, ObjectKind};
use crate::oid::{HashKind, Oid};
use crate::packidx::{self, OidPrefix};
use crate::refs::Refs;
use crate::repository::Repository;
use crate::Error;

use replace::Replacements;
use stores::{Part, Place, Store};

#[doc(inline)]
pub use notices::{Notice, Notices};
#[doc(inline)]
pub use peel::{Commit, Tag};

/// A whole object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub kind: ObjectKind,
    pub data: Vec<u8>,
}

/// What an object's header says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub kind: ObjectKind,
    pub size: u64,
}

/// How an object is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Storage {
    /// Bytes on disk, compressed, with the entry header of a packed object.
    pub size: u64,
    /// The object that a packed delta applies to.
    pub delta_base: Option<Oid>,
}

/// Why an object that may exist could not be read. Never used for a missing object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// Every copy is damaged. The reason has gone to the notices; the text is upstream's
    /// summary, for a command that gives up.
    Corrupt(Vec<u8>),
    /// Reading stopped for another reason.
    Failed(Error),
}

impl From<Error> for ReadError {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl From<ReadError> for Error {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::Corrupt(summary) => Self::Fatal(summary),
            ReadError::Failed(error) => error,
        }
    }
}

pub type ReadResult<T> = std::result::Result<T, ReadError>;

/// The order of [`Odb::objects`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    ById,
    /// As the objects are stored, which reads packs front to back.
    ByStorage,
}

/// The object database of one repository.
pub struct Odb {
    hash: HashKind,
    stores: Vec<Store>,
    replacements: Replacements,
    notices: Notices,
    /// Missing objects may be fetched from a promisor remote, which xgit cannot do yet.
    promised: bool,
}

impl fmt::Debug for Odb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let directories: Vec<_> = self.stores.iter().map(|store| &store.path).collect();
        f.debug_struct("Odb").field("directories", &directories).finish_non_exhaustive()
    }
}

impl Odb {
    /// Opens the repository's object directory and all its alternates. Honors
    /// `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES` and
    /// `GIT_NO_REPLACE_OBJECTS`. Relative paths in them start at `directory`.
    pub fn open(
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &Refs,
    ) -> crate::Result<Self> {
        let notices = refs.notices().clone();
        let objects = match environment.get("GIT_OBJECT_DIRECTORY") {
            Some(path) => directory.join(path),
            None => repository.common_dir.join("objects"),
        };
        let stores = alternates::directories(&objects, repository, environment, directory, &notices)?
            .into_iter()
            .map(|path| Store::new(path, repository.format.hash, notices.clone()))
            .collect();
        let replacements = Replacements::load(repository, environment, refs)?;
        let promised = repository.format.partial_clone.is_some() || has_promisor_remote(repository)?;
        Ok(Self { hash: repository.format.hash, stores, replacements, notices, promised })
    }

    /// The same database with every object as it is stored.
    pub fn without_replacements(self) -> Self {
        Self { replacements: Replacements::default(), ..self }
    }

    pub fn hash(&self) -> HashKind {
        self.hash
    }

    pub fn notices(&self) -> &Notices {
        &self.notices
    }

    /// Whether objects may be absent on purpose, because a remote promised to send them.
    pub fn has_promisor_remote(&self) -> bool {
        self.promised
    }

    /// Whether some store has the object. Neither replacements nor the content matter.
    pub fn exists(&self, oid: &Oid) -> ReadResult<bool> {
        if self.is_built_in(oid) {
            return Ok(true);
        }
        Ok(self.search(oid, |store| store.contains(oid))?.is_some())
    }

    /// The object's type and size, without reading its content.
    pub fn info(&self, oid: &Oid) -> ReadResult<Option<Info>> {
        let oid = &self.replacement(oid)?;
        if self.is_built_in(oid) {
            return Ok(Some(Info { kind: ObjectKind::Tree, size: 0 }));
        }
        let found = self.search(oid, |store| store.info(oid, &|base| self.read_stored(base)))?;
        self.or_promised(oid, found)
    }

    pub fn storage(&self, oid: &Oid) -> ReadResult<Option<Storage>> {
        let oid = &self.replacement(oid)?;
        if self.is_built_in(oid) {
            return Ok(Some(Storage { size: 0, delta_base: None }));
        }
        let found = self.search(oid, |store| store.storage(oid))?;
        self.or_promised(oid, found)
    }

    /// Reads a whole object. The content is not hashed again; see [`Self::read_verified`].
    pub fn read(&self, oid: &Oid) -> ReadResult<Option<Object>> {
        let stored = self.replacement(oid)?;
        let found = self.read_stored(&stored)?;
        if found.is_none() && stored != *oid {
            return Err(Error::fatal(format!("replacement {stored} not found for {oid}")).into());
        }
        self.or_promised(&stored, found)
    }

    /// Reads an object and checks that its content has the id it is stored under.
    pub fn read_verified(&self, oid: &Oid) -> ReadResult<Option<Object>> {
        let Some(object) = self.read(oid)? else { return Ok(None) };
        let stored = self.replacement(oid)?;
        if object::hash_object(self.hash, object.kind, &object.data)? != stored {
            return Err(self.damaged(Error::fatal(format!("hash mismatch {stored}"))));
        }
        Ok(Some(object))
    }

    /// The object that is read in place of `oid`, usually `oid` itself.
    pub fn replacement(&self, oid: &Oid) -> crate::Result<Oid> {
        self.replacements.resolve(oid)
    }

    /// Every stored id that starts with `prefix`, sorted, each once.
    pub fn with_prefix(&self, prefix: &OidPrefix) -> ReadResult<Vec<Oid>> {
        let mut found = Vec::new();
        for store in &self.stores {
            store.with_prefix(prefix, &mut found)?;
        }
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }

    /// Every stored id, each once.
    pub fn objects(&self, order: Order) -> ReadResult<Vec<Oid>> {
        let mut found = Vec::new();
        for store in &self.stores {
            store.objects(&mut found)?;
        }
        match order {
            Order::ById => {
                found.sort_unstable();
                found.dedup();
            }
            Order::ByStorage => {
                let mut seen = std::collections::HashSet::new();
                found.retain(|oid| seen.insert(*oid));
            }
        }
        Ok(found)
    }

    /// How many digits upstream shows for an id by default: more in larger repositories, and
    /// at least 7. The object count is an estimate from one loose directory and the packs.
    pub fn default_digits(&self) -> ReadResult<usize> {
        let mut count = 0_u64;
        for store in &self.stores {
            count += store.estimate()?;
        }
        let bits = count.checked_ilog2().unwrap_or(0) as usize + 1;
        Ok(bits.div_ceil(2).max(7))
    }

    /// The fewest hex digits, at least `least`, that name `oid` and no other stored object.
    pub fn unique_digits(&self, oid: &Oid, least: usize) -> ReadResult<usize> {
        if least == 0 || least >= self.hash.hex_len() {
            return Ok(self.hash.hex_len());
        }
        let near = self.with_prefix(&OidPrefix::of(oid, least))?;
        let shared = near.iter().filter(|other| *other != oid).map(|other| packidx::common_digits(oid, other));
        Ok(shared.map(|digits| digits + 1).max().unwrap_or(0).max(least).min(self.hash.hex_len()))
    }

    fn read_stored(&self, oid: &Oid) -> ReadResult<Option<Object>> {
        if self.is_built_in(oid) {
            return Ok(Some(Object { kind: ObjectKind::Tree, data: Vec::new() }));
        }
        self.search(oid, |store| store.read(oid, &|base| self.read_stored(base)))
    }

    /// Upstream knows the empty tree without storing it.
    fn is_built_in(&self, oid: &Oid) -> bool {
        object::hash_object(self.hash, ObjectKind::Tree, b"").as_ref() == Ok(oid)
    }

    /// Asks the packs of every store, then loose files, then packs that appeared since. The
    /// first readable copy wins, and damage counts only when there is none.
    fn search<T>(
        &self,
        oid: &Oid,
        read: impl Fn(Place<'_>) -> ReadResult<Option<T>>,
    ) -> ReadResult<Option<T>> {
        if oid.kind() != self.hash {
            let text = format!("object id {oid} does not have the repository's hash {}", self.hash.name());
            return Err(Error::fatal(text).into());
        }
        if oid.is_null() {
            return Ok(None);
        }
        let mut damage = None;
        let parts = [Part::Packed, Part::Loose, Part::Appeared];
        for place in parts.iter().flat_map(|part| self.stores.iter().map(|store| store.part(*part))) {
            match read(place) {
                Ok(Some(found)) => return Ok(Some(found)),
                Ok(None) => {}
                Err(error) => {
                    damage.get_or_insert(error);
                }
            }
        }
        damage.map_or(Ok(None), Err)
    }

    fn or_promised<T>(&self, oid: &Oid, found: Option<T>) -> ReadResult<Option<T>> {
        if found.is_none() && self.promised && !oid.is_null() {
            let text = format!("fetching the missing object {oid} from a promisor remote");
            return Err(Error::unsupported(text).into());
        }
        Ok(found)
    }
}

fn has_promisor_remote(repository: &Repository) -> crate::Result<bool> {
    for entry in repository.config.entries() {
        let key = &entry.key;
        if key.starts_with(b"remote.") && key.ends_with(b".promisor") && entry.flag()? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn corrupt_loose(oid: &Oid, path: &Path) -> ReadError {
    ReadError::Corrupt(message([
        &format!("loose object {oid} (stored in ") as _,
        &path as _,
        &") is corrupt" as _,
    ]))
}

#[cfg(test)]
pub(crate) mod tests;
