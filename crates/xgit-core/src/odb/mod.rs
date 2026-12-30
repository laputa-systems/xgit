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
mod transaction;

use std::cell::RefCell;
use std::fmt;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::compat_object::{self, Mapping};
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
pub use crate::commit_object::Headers as Commit;
pub use peel::Tag;

/// A whole object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub kind: ObjectKind,
    pub data: Vec<u8>,
}

/// An object's content read in pieces, so a large blob need not be held whole.
/// Upstream `struct odb_stream`.
pub struct ObjectStream {
    kind: ObjectKind,
    size: u64,
    reader: Box<dyn io::Read>,
}

impl ObjectStream {
    pub(crate) fn new(kind: ObjectKind, size: u64, reader: impl io::Read + 'static) -> Self {
        Self { kind, size, reader: Box::new(reader) }
    }

    /// The object's type, from the stream's header.
    pub fn kind(&self) -> ObjectKind {
        self.kind
    }

    /// The object's declared size, which can exceed the bytes the stream yields.
    pub fn size(&self) -> u64 {
        self.size
    }
}

impl fmt::Debug for ObjectStream {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ObjectStream")
            .field("kind", &self.kind)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

impl io::Read for ObjectStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.reader.read(out)
    }
}

/// What an object's header says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub kind: ObjectKind,
    pub size: u64,
}

/// One file in the primary object directory's fan-out tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LooseFile {
    /// The id its name spells; `None` when the name is not a loose object name.
    pub oid: Option<Oid>,
    /// The file's real path.
    pub path: PathBuf,
    /// The path as messages name it, relative to the directory the database was opened in.
    pub display: PathBuf,
}

/// Why an entry in a pack directory is garbage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GarbageKind {
    /// Not a pack file or one of a pack's auxiliary files.
    Garbage,
    /// A pack-related file whose directory has neither its `.pack` nor its `.idx`.
    NoPackOrIndex,
    /// A pack-related file whose directory has its `.pack` but not its `.idx`.
    NoIndex,
    /// A pack-related file whose directory has its `.idx` but not its `.pack`.
    NoPack,
}

/// One pack directory entry that upstream reports as garbage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackGarbage {
    pub kind: GarbageKind,
    /// The entry's real path.
    pub path: PathBuf,
    /// The path as messages name it.
    pub display: PathBuf,
}

/// A pack file and index that can be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackFile {
    pub path: PathBuf,
    pub display: PathBuf,
    /// Objects the index lists.
    pub objects: u32,
    /// Bytes the `.pack` file takes.
    pub pack_size: u64,
    /// Bytes the `.idx` file takes.
    pub index_size: u64,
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
    /// Set when every object also has an id in another hash.
    mapping: Option<Mapping>,
    stores: RefCell<Vec<Rc<Store>>>,
    primary_path: PathBuf,
    primary_display: PathBuf,
    alternates: RefCell<alternates::Reload>,
    replacements: Replacements,
    notices: Notices,
    /// A remote promised to supply objects that are absent on purpose.
    promised: bool,
    /// Whether a missing object triggers a fetch from a promisor remote. Upstream
    /// `fetch_if_missing`.
    lazy_fetch: bool,
    multi_pack_index: bool,
    midx_flags: crate::midx::ReadFlags,
    /// What a lazy fetch needs, when a promisor remote is configured.
    promisor: Option<crate::promisor::Promisor>,
    transaction: RefCell<Option<transaction::Transaction>>,
    /// The `.keep` files that protect packs a committed transaction has yet to finalize.
    pack_lockfiles: RefCell<Vec<PathBuf>>,
}

impl fmt::Debug for Odb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stores = self.stores.borrow();
        let directories: Vec<_> = stores.iter().map(|store| &store.path).collect();
        f.debug_struct("Odb").field("directories", &directories).finish_non_exhaustive()
    }
}

impl Odb {
    /// Opens the repository's object directory and all its alternates. Honors
    /// `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES` and
    /// `GIT_NO_REPLACE_OBJECTS`. Relative paths in them start at [`Repository::start_directory`].
    pub fn open(
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        refs: &Refs,
    ) -> crate::Result<Self> {
        let notices = refs.notices().clone();
        let start = repository.start_directory(directory);
        let base = display(&repository.common_dir, directory);
        let (objects, primary_display) = match environment.get("GIT_OBJECT_DIRECTORY") {
            Some(path) => (start.join(path), PathBuf::from(path)),
            None => match &repository.format.object_location {
                Some(location) if location.is_absolute() => (location.clone(), location.clone()),
                Some(location) => (repository.common_dir.join(location), base.join(location)),
                None => (repository.common_dir.join("objects"), base.join("objects")),
            },
        };
        let multi_pack_index =
            repository.config.flag("core.multipackindex")?.unwrap_or(true);
        let midx_flags = crate::midx::ReadFlags {
            revindex: environment.flag("GIT_TEST_MIDX_READ_RIDX", true)?,
            bitmapped_packs: environment.flag("GIT_TEST_MIDX_READ_BTMP", true)?,
        };
        let stores: Vec<Store> = alternates::directories(&objects, repository, environment, start, &notices)?
            .into_iter()
            .enumerate()
            .map(|(index, path)| {
                let shown = if index == 0 { primary_display.clone() } else { path.clone() };
                Store::new(path, shown, repository.format.hash, notices.clone(), multi_pack_index, midx_flags)
            })
            .collect();
        let directories = stores.iter().map(|store| (store.path.as_path(), store.display.as_path()));
        let mapping = match repository.format.compat {
            Some(compat) => Some(Mapping::new(repository.format.hash, compat, directories, notices.clone())?),
            None => None,
        };
        let primary = &stores[0];
        let (primary_path, primary_display) = (primary.path.clone(), primary.display.clone());
        let ignore_case = repository.config.flag("core.ignorecase")?.unwrap_or(false);
        let alternates = RefCell::new(alternates::Reload::new(primary_path.clone(), ignore_case));
        let replacements = Replacements::load(repository, environment, refs)?;
        let promised = crate::promisor::has_remote(repository)?;
        let promisor = promised.then(|| crate::promisor::Promisor::new(repository, environment));
        let transaction = RefCell::new(None);
        let pack_lockfiles = RefCell::new(Vec::new());
        Ok(Self {
            hash: repository.format.hash,
            mapping,
            stores: RefCell::new(stores.into_iter().map(Rc::new).collect()),
            primary_path,
            primary_display,
            alternates,
            replacements,
            notices,
            promised,
            lazy_fetch: promised,
            multi_pack_index,
            midx_flags,
            promisor,
            transaction,
            pack_lockfiles,
        })
    }

    /// The same database with every object as it is stored.
    pub fn without_replacements(self) -> Self {
        Self { replacements: Replacements::default(), ..self }
    }

    /// The same database without asking a promisor remote for missing objects. Upstream
    /// `fetch_if_missing = 0`, which rev-list sets whenever --missing is given.
    pub fn without_lazy_fetch(mut self) -> Self {
        self.lazy_fetch = false;
        self
    }

    /// Make reads check each packed entry's stored CRC-32. Upstream
    /// `do_check_packed_object_crc`, which pack-objects sets for local output.
    pub fn check_packed_crc(&self) {
        for store in self.stores.borrow().iter() {
            store.check_packed_crc();
        }
    }

    /// Fetches `oids` from the promisor remotes, as `git backfill` does. Fails as upstream
    /// `promisor_remote_get_direct` when a promised object cannot be fetched.
    pub fn fetch_promised(&self, oids: &[Oid]) -> crate::Result<()> {
        match &self.promisor {
            Some(promisor) => crate::promisor::fetch_direct(promisor, self, oids),
            None => Ok(()),
        }
    }

    /// Every object held by a pack with a `.promisor` file, in pack order, each once.
    /// Upstream `odb_for_each_object` with `ODB_FOR_EACH_OBJECT_PROMISOR_ONLY`.
    pub fn promisor_pack_objects(&self) -> ReadResult<Vec<Oid>> {
        let mut found = Vec::new();
        let transaction = self.transaction.borrow();
        if let Some(store) = transaction.as_ref().map(transaction::Transaction::store) {
            store.promisor_objects(&mut found)?;
        }
        for store in self.stores.borrow().iter() {
            store.promisor_objects(&mut found)?;
        }
        let mut seen = std::collections::HashSet::new();
        found.retain(|oid| seen.insert(*oid));
        Ok(found)
    }

    pub fn hash(&self) -> HashKind {
        self.hash
    }

    /// The other hash in which every object also has an id. Lookups and reads accept such an id;
    /// what they return about the object is then in that hash too.
    pub fn compat(&self) -> Option<HashKind> {
        self.mapping.as_ref().map(Mapping::compat)
    }

    /// The id in the hash `to` of the object that `oid` names. `None` when it is not known.
    pub fn translate(&self, oid: &Oid, to: HashKind) -> Option<Oid> {
        match &self.mapping {
            Some(mapping) => mapping.translate(oid, to),
            None => (oid.kind() == to).then_some(*oid),
        }
    }

    pub(crate) fn mapping(&self) -> Option<&Mapping> {
        self.mapping.as_ref()
    }

    pub fn notices(&self) -> &Notices {
        &self.notices
    }

    /// Which optional chunks the multi-pack-index loader reads, from the test environment.
    pub fn midx_read_flags(&self) -> crate::midx::ReadFlags {
        self.midx_flags
    }

    /// The reverse-index state of the first loaded multi-pack-index, if any.
    pub fn midx_revindex_state(&self) -> Option<crate::midx::RevindexState> {
        self.stores.borrow().iter().find_map(|store| store.midx_revindex_state())
    }

    /// Whether objects may be absent on purpose, because a remote promised to send them.
    pub fn has_promisor_remote(&self) -> bool {
        self.promised
    }

    /// Whether some store has the object. Neither replacements nor the content matter.
    pub fn exists(&self, oid: &Oid) -> ReadResult<bool> {
        let Some(oid) = &self.stored_id(oid) else { return Ok(false) };
        if self.is_built_in(oid) {
            return Ok(true);
        }
        Ok(self.search(oid, |store| store.contains(oid))?.is_some())
    }

    /// The object's type and size. The content is read only when its size depends on the hash
    /// of the id.
    pub fn info(&self, oid: &Oid) -> ReadResult<Option<Info>> {
        let Some(stored) = self.stored_id(oid) else { return Ok(None) };
        let stored = &self.replacements.resolve(&stored)?;
        if self.is_built_in(stored) {
            return Ok(Some(Info { kind: ObjectKind::Tree, size: 0 }));
        }
        let found = self.search(stored, |store| store.info(stored, &|base| self.read_stored(base)))?;
        let found = self.or_promised(stored, found, || {
            self.search(stored, |store| store.info(stored, &|base| self.read_stored(base)))
        })?;
        if oid.kind() != self.hash && found.is_some_and(|info| info.kind != ObjectKind::Blob) {
            let converted = self.read(oid)?;
            return Ok(converted.map(|object| Info { kind: object.kind, size: object.data.len() as u64 }));
        }
        Ok(found)
    }

    /// The object's type and size without asking a promisor remote for it. Upstream
    /// `OBJECT_INFO_SKIP_FETCH_OBJECT`.
    ///
    /// # Errors
    ///
    /// Returns an error when a store reports a corrupt or unreadable object.
    pub fn info_without_lazy_fetch(&self, oid: &Oid) -> ReadResult<Option<Info>> {
        let Some(stored) = self.stored_id(oid) else { return Ok(None) };
        let stored = &self.replacements.resolve(&stored)?;
        if self.is_built_in(stored) {
            return Ok(Some(Info { kind: ObjectKind::Tree, size: 0 }));
        }
        let found = self.search(stored, |store| store.info(stored, &|base| self.read_stored(base)))?;
        if oid.kind() != self.hash && found.is_some_and(|info| info.kind != ObjectKind::Blob) {
            let converted = self.read_without_lazy_fetch(oid)?;
            return Ok(converted.map(|object| Info { kind: object.kind, size: object.data.len() as u64 }));
        }
        Ok(found)
    }

    /// `None` also when the base of a delta has no known id in the hash of `oid`.
    pub fn storage(&self, oid: &Oid) -> ReadResult<Option<Storage>> {
        let Some(stored) = self.stored_id(oid) else { return Ok(None) };
        let stored = &self.replacements.resolve(&stored)?;
        if self.is_built_in(stored) {
            return Ok(Some(Storage { size: 0, delta_base: None }));
        }
        let found = self.search(stored, |store| store.storage(stored))?;
        let found = self.or_promised(stored, found, || self.search(stored, |store| store.storage(stored)))?;
        let Some(Storage { size, delta_base: Some(base) }) = found else { return Ok(found) };
        let base = self.translate(&base, oid.kind());
        Ok(base.map(|base| Storage { size, delta_base: Some(base) }))
    }

    /// Opens a stream of the object's content, as upstream `odb_stream_from_object`. Loose
    /// objects stream from their file; every other source is read whole first.
    ///
    /// # Errors
    ///
    /// Returns an error when a replacement or the object cannot be read.
    pub fn stream(&self, oid: &Oid) -> ReadResult<Option<ObjectStream>> {
        let Some(original) = self.stored_id(oid) else { return Ok(None) };
        let stored = self.replacements.resolve(&original)?;
        // A pack that cannot be searched falls through to `read`, which reports damage in
        // the normal lookup order.
        if oid.kind() == self.hash
            && !self.is_built_in(&stored)
            && !self.packed(&stored).unwrap_or(true)
        {
            let stores = self.stores.borrow().clone();
            for store in &stores {
                if let Some(stream) = store.stream(&stored) {
                    return Ok(Some(stream));
                }
            }
        }
        let Some(object) = self.read(oid)? else { return Ok(None) };
        let size = object.data.len() as u64;
        Ok(Some(ObjectStream::new(object.kind, size, Cursor::new(object.data))))
    }

    /// Reads a whole object. The content is not hashed again; see [`Self::read_verified`].
    pub fn read(&self, oid: &Oid) -> ReadResult<Option<Object>> {
        let Some(original) = self.stored_id(oid) else { return Ok(None) };
        let stored = self.replacements.resolve(&original)?;
        let found = self.read_stored(&stored)?;
        let Some(object) = self.or_promised(&stored, found, || self.read_stored(&stored))? else {
            if stored != original {
                return Err(Error::fatal(format!("replacement {stored} not found for {oid}")).into());
            }
            return Ok(None);
        };
        self.in_hash(oid.kind(), object).map(Some)
    }

    /// Reads an object without asking a promisor remote for it. Upstream
    /// `OBJECT_INFO_SKIP_FETCH_OBJECT`.
    pub fn read_without_lazy_fetch(&self, oid: &Oid) -> ReadResult<Option<Object>> {
        let Some(original) = self.stored_id(oid) else { return Ok(None) };
        let stored = self.replacements.resolve(&original)?;
        let found = self.read_stored(&stored)?;
        let Some(object) = found else {
            if stored != original {
                return Err(Error::fatal(format!("replacement {stored} not found for {oid}")).into());
            }
            return Ok(None);
        };
        self.in_hash(oid.kind(), object).map(Some)
    }

    /// Reads an object and checks that its content has the id it is stored under.
    pub fn read_verified(&self, oid: &Oid) -> ReadResult<Option<Object>> {
        let Some(object) = self.read(oid)? else { return Ok(None) };
        if !self.is_intact(oid, &object)? {
            return Err(ReadError::Corrupt(format!("hash mismatch {}", self.replacement(oid)?).into_bytes()));
        }
        Ok(Some(object))
    }

    /// Whether the object that was read for `oid` hashes to its id, with a notice when not.
    pub fn is_intact(&self, oid: &Oid, object: &Object) -> crate::Result<bool> {
        let stored = self.replacement(oid)?;
        let is_intact = object::hash_object(oid.kind(), object.kind, &object.data)? == stored;
        if !is_intact {
            self.notices.error(format!("hash mismatch {stored}"));
        }
        Ok(is_intact)
    }

    /// The object that is read in place of `oid`, usually `oid` itself.
    pub fn replacement(&self, oid: &Oid) -> crate::Result<Oid> {
        let Some(stored) = self.stored_id(oid) else { return Ok(*oid) };
        let replacement = self.replacements.resolve(&stored)?;
        Ok(self.translate(&replacement, oid.kind()).unwrap_or(*oid))
    }

    /// Every stored id that starts with `prefix`, sorted, each once.
    pub fn with_prefix(&self, prefix: &OidPrefix) -> ReadResult<Vec<Oid>> {
        if let Some(mapping) = self.mapping_of(prefix.low()) {
            return Ok(mapping.with_prefix(prefix));
        }
        let mut found = Vec::new();
        let transaction = self.transaction.borrow();
        if let Some(store) = transaction.as_ref().map(transaction::Transaction::store) {
            store.with_prefix(prefix, &mut found)?;
        }
        for store in self.stores.borrow().iter() {
            store.with_prefix(prefix, &mut found)?;
        }
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }

    /// Finds packs that other processes stored since the first look, as upstream does before it
    /// gives up on a name.
    pub fn look_for_new_packs(&self) -> ReadResult<()> {
        for store in self.stores.borrow().iter() {
            store.rescan()?;
        }
        Ok(())
    }

    /// Every stored id, each once.
    pub fn objects(&self, order: Order) -> ReadResult<Vec<Oid>> {
        let mut found = Vec::new();
        let transaction = self.transaction.borrow();
        if let Some(store) = transaction.as_ref().map(transaction::Transaction::store) {
            store.objects(&mut found)?;
        }
        for store in self.stores.borrow().iter() {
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
    /// at least 7. Loose objects do not count, and no pack does when one is damaged.
    pub fn default_digits(&self) -> ReadResult<usize> {
        let stores = self.stores.borrow();
        let counts = stores.iter().map(|store| store.packed_objects());
        let count: u64 = counts.collect::<ReadResult<Option<Vec<_>>>>()?.map_or(0, |counts| counts.iter().sum());
        let bits = count.checked_ilog2().unwrap_or(0) as usize + 1;
        Ok(bits.div_ceil(2).max(7))
    }

    /// The fewest hex digits, at least `least`, that name `oid` and no other stored object.
    pub fn unique_digits(&self, oid: &Oid, least: usize) -> ReadResult<usize> {
        let full = oid.kind().hex_len();
        if least == 0 || least >= full {
            return Ok(full);
        }
        let near = self.with_prefix(&OidPrefix::of(oid, least))?;
        let shared = near.iter().filter(|other| *other != oid).map(|other| packidx::common_digits(oid, other));
        Ok(shared.map(|digits| digits + 1).max().unwrap_or(0).max(least).min(full))
    }

    /// Visits every entry in the primary object directory's fan-out tree: a valid loose
    /// object name carries its id, anything else is cruft. Problems opening a fan-out
    /// directory go to the notices and stop the walk, as upstream does.
    pub fn loose_files(&self, visit: &mut dyn FnMut(&LooseFile)) {
        let stores = self.stores.borrow();
        let Some(store) = stores.first() else { return };
        loose::files(&store.path, &store.display, self.hash, &self.notices, visit);
    }

    /// Scans every pack directory. Returns the repository's own usable packs, and when
    /// `garbage` is set, every entry upstream's pack directory scanner reports as garbage.
    pub fn packs(&self, garbage: bool) -> ReadResult<(Vec<PackFile>, Vec<PackGarbage>)> {
        let mut packs = Vec::new();
        let mut found = Vec::new();
        for (index, store) in self.stores.borrow().iter().enumerate() {
            store.known()?;
            if garbage {
                found.extend(store.pack_garbage());
            }
            if index == 0 {
                packs.extend(store.local_packs()?);
            }
        }
        Ok((packs, found))
    }

    /// Whether any pack, in the repository or an alternate, holds `oid`.
    pub fn packed(&self, oid: &Oid) -> ReadResult<bool> {
        for store in self.stores.borrow().iter() {
            if store.packed(oid)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Where new objects go, and how messages name that directory.
    pub fn directory(&self) -> (&Path, &Path) {
        (&self.primary_path, &self.primary_display)
    }

    /// Renews the time of a file that holds `oid`, so that a concurrent prune keeps it. False
    /// when no store has the object in a file that can be renewed: the caller then writes it,
    /// and a pack that cannot be searched costs no more than a second copy.
    pub(crate) fn freshen(&self, oid: &Oid) -> bool {
        if let Some(transaction) = self.transaction.borrow().as_ref()
            && transaction.store().freshen(oid)
        {
            return true;
        }
        self.stores.borrow().iter().any(|store| store.freshen(oid))
    }

    /// The alternate object directories in search order, after the primary one.
    pub fn alternates(&self) -> Vec<PathBuf> {
        self.stores.borrow().iter().skip(1).map(|store| store.display.clone()).collect()
    }

    /// The mapping, when `oid` is not in the hash that objects are stored under.
    fn mapping_of(&self, oid: &Oid) -> Option<&Mapping> {
        self.mapping.as_ref().filter(|mapping| mapping.compat() == oid.kind())
    }

    /// The id that the object is stored under. `None` when that is not known.
    fn stored_id(&self, oid: &Oid) -> Option<Oid> {
        match self.mapping_of(oid) {
            Some(mapping) => mapping.translate(oid, self.hash),
            None => Some(*oid),
        }
    }

    /// Gives a stored object the content that it has in the hash `to`.
    fn in_hash(&self, to: HashKind, object: Object) -> ReadResult<Object> {
        if to == self.hash {
            return Ok(object);
        }
        let known = |oid: &Oid| self.translate(oid, to);
        match compat_object::convert(object.kind, &object.data, self.hash, to, &known) {
            Ok(data) => Ok(Object { kind: object.kind, data: data.into_owned() }),
            Err(problem) => {
                self.notices.report(problem);
                Err(ReadError::Corrupt(compat_object::failure(self.hash, to)))
            }
        }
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
        let first = self.search_stores(&read);
        if matches!(first, Ok(Some(_))) {
            return first;
        }
        let added = self.reprepare();
        if added.is_empty() {
            return first;
        }
        match self.search_stores_in(&added, &read) {
            Ok(Some(found)) => Ok(Some(found)),
            Err(error) => Err(error),
            Ok(None) => first,
        }
    }

    fn search_stores<T>(
        &self,
        read: &impl Fn(Place<'_>) -> ReadResult<Option<T>>,
    ) -> ReadResult<Option<T>> {
        let stores = self.stores.borrow().clone();
        let transaction = self.transaction.borrow();
        let extra = transaction.as_ref().map(transaction::Transaction::store);
        let all: Vec<&Store> = extra.into_iter().chain(stores.iter().map(Rc::as_ref)).collect();
        self.search_in(&all, read)
    }

    fn search_stores_in<T>(
        &self,
        stores: &[Rc<Store>],
        read: &impl Fn(Place<'_>) -> ReadResult<Option<T>>,
    ) -> ReadResult<Option<T>> {
        let all: Vec<&Store> = stores.iter().map(Rc::as_ref).collect();
        self.search_in(&all, read)
    }

    fn search_in<T>(
        &self,
        stores: &[&Store],
        read: &impl Fn(Place<'_>) -> ReadResult<Option<T>>,
    ) -> ReadResult<Option<T>> {
        let mut damage = None;
        for part in [Part::Packed, Part::Loose, Part::Appeared] {
            for store in stores {
                match read(store.part(part)) {
                    Ok(Some(found)) => return Ok(Some(found)),
                    Ok(None) => {}
                    Err(error) => {
                        damage.get_or_insert(error);
                    }
                }
            }
        }
        damage.map_or(Ok(None), Err)
    }

    /// Re-reads `info/alternates` after a lookup missed, as upstream does before it retries:
    /// object directories the file now names are added after the ones already known, and a
    /// retry asks only them, so a damaged object already reported is not reported again.
    fn reprepare(&self) -> Vec<Rc<Store>> {
        let known: Vec<PathBuf> = self.stores.borrow().iter().map(|store| store.path.clone()).collect();
        let added = match self.alternates.borrow_mut().added(&known, &self.notices) {
            Ok(added) => added,
            Err(error) => {
                self.notices.report(error);
                return Vec::new();
            }
        };
        if added.is_empty() {
            return Vec::new();
        }
        if let Some(mapping) = &self.mapping {
            for path in &added {
                mapping.add_directory(path, path);
            }
        }
        let mut stores = self.stores.borrow_mut();
        let mut pushed = Vec::with_capacity(added.len());
        for path in added {
            let shown = path.clone();
            let store = Rc::new(Store::new(
                path,
                shown,
                self.hash,
                self.notices.clone(),
                self.multi_pack_index,
                self.midx_flags,
            ));
            stores.push(store.clone());
            pushed.push(store);
        }
        pushed
    }

    fn or_promised<T>(
        &self,
        oid: &Oid,
        found: Option<T>,
        retry: impl FnOnce() -> ReadResult<Option<T>>,
    ) -> ReadResult<Option<T>> {
        if found.is_some() || !self.lazy_fetch || oid.is_null() {
            return Ok(found);
        }
        let Some(promisor) = &self.promisor else { return Ok(found) };
        crate::promisor::fetch_direct(promisor, self, std::slice::from_ref(oid))?;
        retry()
    }
}

/// The path as upstream names it: relative to `directory` when inside it, and `.` for
/// the directory itself.
fn display(path: &Path, directory: &Path) -> PathBuf {
    match path.strip_prefix(directory) {
        Ok(relative) if relative.as_os_str().is_empty() => PathBuf::from("."),
        Ok(relative) => relative.to_owned(),
        Err(_) => path.to_owned(),
    }
}

/// Files under a linked worktree's git directory that belong to a shared repository and
/// are therefore garbage there. Upstream `report_linked_checkout_garbage`.
pub fn linked_checkout_garbage(repository: &Repository) -> Vec<PathBuf> {
    if repository.git_dir == repository.common_dir {
        return Vec::new();
    }
    const SHARED: &[&str] = &[
        "branches",
        "common",
        "hooks",
        "info",
        "info/sparse-checkout",
        "logs/refs/bisect",
        "logs/refs/rewritten",
        "logs/refs/worktree",
        "lost-found",
        "objects",
        "refs",
        "refs/bisect",
        "refs/rewritten",
        "refs/worktree",
        "remotes",
        "worktrees",
        "rr-cache",
        "svn",
        "config",
        "packed-refs",
        "shallow",
    ];
    SHARED
        .iter()
        .map(|name| repository.git_dir.join(name))
        .filter(|path| std::fs::metadata(path).is_ok())
        .collect()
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
