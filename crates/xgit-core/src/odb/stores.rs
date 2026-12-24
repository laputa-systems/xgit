use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::SystemTime;

use crate::error::{errno_text, message};
use crate::oid::{HashKind, Oid};
use crate::pack::{Elsewhere, Pack};
use crate::packidx::{OidPrefix, PackIndex};
use crate::Error;

use super::{loose, Info, Notices, Object, ReadError, ReadResult, Storage};

/// One object directory: loose files and packs.
pub(super) struct Store {
    pub path: PathBuf,
    hash: HashKind,
    notices: Notices,
    scanned: Cell<bool>,
    packs: RefCell<Vec<Rc<Slot>>>,
}

/// Where in a store a lookup asks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
    Packed,
    Loose,
    /// Packs that were not there when the store was first scanned: a concurrent repack may
    /// have moved an object into one.
    Appeared,
}

pub(super) struct Place<'a> {
    store: &'a Store,
    part: Part,
}

/// A pack whose index is read when a lookup first reaches it.
struct Slot {
    path: PathBuf,
    modified: SystemTime,
    pack: OnceCell<Result<Pack, ReadError>>,
}

impl Store {
    pub fn new(path: PathBuf, hash: HashKind, notices: Notices) -> Self {
        Self { path, hash, notices, scanned: Cell::new(false), packs: RefCell::default() }
    }

    pub fn part(&self, part: Part) -> Place<'_> {
        Place { store: self, part }
    }

    pub fn with_prefix(&self, prefix: &OidPrefix, found: &mut Vec<Oid>) -> ReadResult<()> {
        loose::with_prefix(&self.path, prefix, found)?;
        for slot in self.known()? {
            let index = self.pack(&slot)?.index();
            found.extend(index.with_prefix(prefix).filter_map(|at| index.oid(at)));
        }
        Ok(())
    }

    /// Appends every id as stored: loose files, then each pack front to back.
    pub fn objects(&self, found: &mut Vec<Oid>) -> ReadResult<()> {
        loose::objects(&self.path, self.hash, found)?;
        for slot in self.known()? {
            let index = self.pack(&slot)?.index();
            found.extend(index.by_offset()?.iter().filter_map(|&(_, at)| index.oid(at)));
        }
        Ok(())
    }

    /// Counts packed objects, and loose ones as if every directory were as full as one.
    pub fn estimate(&self) -> ReadResult<u64> {
        const SAMPLE: u8 = 0x17;
        let mut loose = Vec::new();
        loose::list(&self.path, self.hash, SAMPLE, &mut loose)?;
        let mut count = loose.len() as u64 * 256;
        for slot in self.known()? {
            count += u64::from(self.pack(&slot)?.index().len());
        }
        Ok(count)
    }

    fn known(&self) -> ReadResult<Vec<Rc<Slot>>> {
        if !self.scanned.get() {
            self.scan()?;
            self.scanned.set(true);
        }
        Ok(self.packs.borrow().clone())
    }

    /// Lists the pack directory and returns the packs that were not known before, newest
    /// first, as upstream searches them.
    fn scan(&self) -> ReadResult<Vec<Rc<Slot>>> {
        let directory = self.path.join("pack");
        let fail = |e: &io::Error| {
            let text = format!(": {}", errno_text(e));
            let name = directory.as_path();
            Error::Fatal(message([&"unable to open object pack directory: " as _, &name as _, &text as _]))
        };
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(fail(&e).into()),
        };
        let has_multi_index = directory.join("multi-pack-index").exists();
        let mut appeared = Vec::new();
        for entry in entries {
            let path = entry.map_err(|e| fail(&e))?.path();
            if path.extension() != Some(OsStr::new("pack")) {
                continue;
            }
            let has_index = path.with_extension("idx").exists();
            if self.packs.borrow().iter().any(|slot| slot.path == path) || !(has_index || has_multi_index) {
                continue;
            }
            let modified = match fs::metadata(&path).and_then(|metadata| metadata.modified()) {
                Ok(modified) => modified,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io("cannot stat", &path, &e).into()),
            };
            let pack = OnceCell::new();
            if !has_index {
                let text = "a pack that only a multi-pack-index covers";
                let _ = pack.set(Err(Error::unsupported(text).into()));
            }
            appeared.push(Rc::new(Slot { path, modified, pack }));
        }
        appeared.sort_by_key(|slot| std::cmp::Reverse(slot.modified));
        self.packs.borrow_mut().extend(appeared.iter().cloned());
        Ok(appeared)
    }

    fn pack<'a>(&self, slot: &'a Slot) -> Result<&'a Pack, ReadError> {
        let pack = slot.pack.get_or_init(|| {
            let path = slot.path.with_extension("idx");
            match PackIndex::open(&path, self.hash) {
                Ok(index) => Ok(Pack::new(slot.path.clone(), index, self.notices.clone())),
                Err(problem) => {
                    self.notices.report(problem);
                    let name = path.as_path();
                    Err(ReadError::Corrupt(message([&"cannot use pack index " as _, &name as _])))
                }
            }
        });
        pack.as_ref().map_err(Clone::clone)
    }
}

impl Place<'_> {
    pub fn contains(&self, oid: &Oid) -> ReadResult<Option<()>> {
        match self.part {
            Part::Loose => Ok(loose::storage(&self.store.path, oid)?.map(|_| ())),
            _ => self.packed(oid, |pack, _| {
                pack.check().map_err(|problem| {
                    self.store.notices.report(problem);
                    ReadError::Corrupt(message([&"cannot use pack " as _, &pack.path() as _]))
                })
            }),
        }
    }

    pub fn info(&self, oid: &Oid, elsewhere: Elsewhere<'_>) -> ReadResult<Option<Info>> {
        match self.part {
            Part::Loose => loose::info(&self.store.path, oid, &self.store.notices),
            _ => self.packed(oid, |pack, at| pack.info(at, elsewhere)),
        }
    }

    pub fn storage(&self, oid: &Oid) -> ReadResult<Option<Storage>> {
        match self.part {
            Part::Loose => loose::storage(&self.store.path, oid),
            _ => self.packed(oid, |pack, at| pack.storage(at)),
        }
    }

    pub fn read(&self, oid: &Oid, elsewhere: Elsewhere<'_>) -> ReadResult<Option<Object>> {
        match self.part {
            Part::Loose => loose::read(&self.store.path, oid, &self.store.notices),
            _ => self.packed(oid, |pack, at| pack.read(at, elsewhere)),
        }
    }

    fn packed<T>(&self, oid: &Oid, read: impl Fn(&Pack, u32) -> ReadResult<T>) -> ReadResult<Option<T>> {
        let slots = match self.part {
            Part::Appeared => self.store.scan()?,
            _ => self.store.known()?,
        };
        let mut damage = None;
        for slot in slots {
            let result = match self.store.pack(&slot) {
                Ok(pack) => match pack.index().find(oid) {
                    Some(position) if pack.path().exists() => read(pack, position),
                    _ => continue,
                },
                Err(problem) => Err(problem),
            };
            match result {
                Ok(found) => return Ok(Some(found)),
                Err(problem) => {
                    damage.get_or_insert(problem);
                }
            }
        }
        damage.map_or(Ok(None), Err)
    }
}
