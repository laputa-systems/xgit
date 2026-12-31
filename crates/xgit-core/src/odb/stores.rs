use std::cell::{Cell, OnceCell, RefCell};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

use rustix::fs::{AtFlags, Timespec, Timestamps, UTIME_NOW};

use crate::error::{errno_text, message};
use crate::oid::{HashKind, Oid};
use crate::pack::{Elsewhere, Pack};
use crate::packidx::{OidPrefix, PackIndex};
use crate::Error;

use super::{
    loose, GarbageKind, Info, Notices, Object, ObjectStream, PackFile, PackGarbage, ReadError, ReadResult, Storage,
};

const NOW: Timespec = Timespec { tv_sec: 0, tv_nsec: UTIME_NOW };

/// One object directory: loose files and packs.
pub(super) struct Store {
    pub path: PathBuf,
    /// The path as upstream names it in messages.
    pub display: PathBuf,
    hash: HashKind,
    notices: Notices,
    multi_pack_index: bool,
    midx_flags: crate::midx::ReadFlags,
    midx: OnceCell<Result<Option<crate::midx::MultiPackIndex>, ReadError>>,
    scanned: Cell<bool>,
    check_crc: Cell<bool>,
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
pub(super) struct Slot {
    path: PathBuf,
    /// The pack path as messages name it.
    display: PathBuf,
    modified: SystemTime,
    pack: OnceCell<Result<Pack, ReadError>>,
}

impl Store {
    pub fn new(
        path: PathBuf,
        display: PathBuf,
        hash: HashKind,
        notices: Notices,
        multi_pack_index: bool,
        midx_flags: crate::midx::ReadFlags,
    ) -> Self {
        Self {
            path,
            display,
            hash,
            notices,
            multi_pack_index,
            midx_flags,
            midx: OnceCell::new(),
            scanned: Cell::new(false),
            check_crc: Cell::new(false),
            packs: RefCell::default(),
        }
    }

    pub fn check_packed_crc(&self) {
        self.check_crc.set(true);
        for slot in self.packs.borrow().iter() {
            if let Some(Ok(pack)) = slot.pack.get() {
                pack.check_packed_crc();
            }
        }
    }

    fn prepare_multi_pack_index(&self) -> ReadResult<()> {
        if !self.multi_pack_index {
            return Ok(());
        }
        match self.midx.get_or_init(|| {
            crate::midx::load_multi_pack_index_at_with(&self.path, &self.display, self.hash, &self.notices, self.midx_flags)
                .map_err(ReadError::Failed)
        }) {
            Ok(_) => Ok(()),
            Err(error) => Err(error.clone()),
        }
    }

    pub(super) fn midx_revindex_state(&self) -> Option<crate::midx::RevindexState> {
        let _ = self.prepare_multi_pack_index();
        match self.midx.get()? {
            Ok(Some(midx)) => Some(midx.revindex_state(&self.path)),
            _ => None,
        }
    }

    pub fn part(&self, part: Part) -> Place<'_> {
        Place { store: self, part }
    }

    pub(super) fn stream(&self, oid: &Oid) -> Option<ObjectStream> {
        loose::stream(&self.path, oid)
    }

    pub fn with_prefix(&self, prefix: &OidPrefix, found: &mut Vec<Oid>) -> ReadResult<()> {
        loose::with_prefix(&self.path, prefix, found)?;
        for slot in self.known()? {
            let Some(pack) = self.usable_pack(&slot)? else { continue };
            let index = pack.index();
            found.extend(index.with_prefix(prefix).filter_map(|at| index.oid(at)));
        }
        Ok(())
    }

    /// Appends every id as stored: loose files, then each pack front to back. A pack with a
    /// damaged index is reported and left out.
    pub fn objects(&self, found: &mut Vec<Oid>) -> ReadResult<()> {
        loose::objects(&self.path, self.hash, found)?;
        for slot in self.known()? {
            let Some(pack) = self.usable_pack(&slot)? else { continue };
            let index = pack.index();
            found.extend(index.by_offset()?.iter().filter_map(|&(_, at)| index.oid(at)));
        }
        Ok(())
    }

    /// Appends every id of every pack that carries a `.promisor` file, in pack order.
    pub(super) fn promisor_objects(&self, found: &mut Vec<Oid>) -> ReadResult<()> {
        for slot in self.known()? {
            if !slot.path.with_extension("promisor").is_file() {
                continue;
            }
            let Some(pack) = self.usable_pack(&slot)? else { continue };
            let index = pack.index();
            found.extend(index.by_offset()?.iter().filter_map(|&(_, at)| index.oid(at)));
        }
        Ok(())
    }

    /// Counts the objects of every pack. `None` when a pack is damaged.
    pub fn packed_objects(&self) -> ReadResult<Option<u64>> {
        let mut count = 0;
        for slot in self.known()? {
            let Some(pack) = self.usable_pack(&slot)? else { return Ok(None) };
            count += u64::from(pack.index().len());
        }
        Ok(Some(count))
    }

    pub fn rescan(&self) -> ReadResult<()> {
        self.scanned.set(true);
        self.scan().map(|_| ())
    }

    pub(super) fn known(&self) -> ReadResult<Vec<Rc<Slot>>> {
        if !self.scanned.get() {
            self.scan()?;
            self.scanned.set(true);
        }
        Ok(self.packs.borrow().clone())
    }

    /// Lists the pack directory and returns the packs that were not known before, newest
    /// first, as upstream searches them.
    fn scan(&self) -> ReadResult<Vec<Rc<Slot>>> {
        self.prepare_multi_pack_index()?;
        let directory = self.path.join("pack");
        let display_dir = self.display.join("pack");
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => {
                self.notices.error(message([
                    &"unable to open object pack directory: " as _,
                    &display_dir.as_path() as _,
                    &format!(": {}", errno_text(&e)) as _,
                ]));
                return Ok(Vec::new());
            }
        };
        let mut appeared = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            if path.extension() != Some(OsStr::new("pack")) {
                continue;
            }
            let has_index = path.with_extension("idx").exists();
            let covered_by_midx = match self.midx.get() {
                Some(Ok(Some(midx))) => midx.contains_pack(entry.file_name().as_bytes()),
                _ => false,
            };
            if self.packs.borrow().iter().any(|slot| slot.path == path)
                || !(has_index || covered_by_midx)
            {
                continue;
            }
            let metadata = match fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => metadata,
                _ => continue,
            };
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let mut display = display_dir.clone();
            display.push(entry.file_name());
            appeared.push(Rc::new(Slot { path, display, modified, pack: OnceCell::new() }));
        }
        appeared.sort_by_key(|slot| std::cmp::Reverse(slot.modified));
        self.packs.borrow_mut().extend(appeared.iter().cloned());
        Ok(appeared)
    }

    fn pack<'a>(&self, slot: &'a Slot) -> Result<&'a Pack, ReadError> {
        let pack = slot.pack.get_or_init(|| {
            let actual = slot.path.with_extension("idx");
            let display = slot.display.with_extension("idx");
            let unusable = || ReadError::Corrupt(message([&"cannot use pack index " as _, &display.as_path() as _]));
            let unavailable = || {
                if slot.path.is_file() {
                    self.notices.error(message([
                        &"packfile " as _,
                        &slot.display.as_path() as _,
                        &" index unavailable" as _,
                    ]));
                }
                unusable()
            };
            let data = match fs::read(&actual) {
                // Another process has repacked: the objects are in a pack that is not known yet.
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(unavailable()),
                data => data.map_err(|e| Error::io("unable to read pack index", &display, &e)),
            };
            let parsed = data.and_then(|data| PackIndex::parse(&display, data, self.hash));
            match parsed {
                Ok(index) => {
                    let pack = Pack::new(slot.path.clone(), index, self.notices.clone());
                    if self.check_crc.get() {
                        pack.check_packed_crc();
                    }
                    Ok(pack)
                }
                Err(problem) => {
                    self.notices.report(problem);
                    Err(unavailable())
                }
            }
        });
        pack.as_ref().map_err(Clone::clone)
    }

    /// `None` when the index is damaged, which is reported once.
    fn usable_pack<'a>(&self, slot: &'a Slot) -> ReadResult<Option<&'a Pack>> {
        match self.pack(slot) {
            Ok(pack) => Ok(Some(pack)),
            Err(ReadError::Corrupt(_)) => Ok(None),
            Err(problem) => Err(problem),
        }
    }

    /// The usable packs of this store, with the sizes upstream counts.
    pub(super) fn local_packs(&self) -> ReadResult<Vec<PackFile>> {
        let mut found = Vec::new();
        for slot in self.known()? {
            let Some(pack) = self.usable_pack(&slot)? else { continue };
            let Ok(pack_meta) = fs::metadata(&slot.path) else { continue };
            if !pack_meta.is_file() {
                continue;
            }
            let index_path = slot.path.with_extension("idx");
            let Ok(index_meta) = fs::metadata(&index_path) else { continue };
            found.push(PackFile {
                path: slot.path.clone(),
                display: slot.display.clone(),
                objects: pack.index().len(),
                pack_size: pack_meta.len(),
                index_size: index_meta.len(),
            });
        }
        Ok(found)
    }

    /// Renews the pack that holds `oid`, unless it is a cruft pack, or its loose file.
    pub(super) fn freshen(&self, oid: &Oid) -> bool {
        let holder = self.holder(oid).unwrap_or_default();
        let packed = holder.filter(|slot| !slot.path.with_extension("mtimes").exists());
        packed.is_some_and(|slot| renew(&slot.path)) || renew(&loose::path(&self.path, oid))
    }

    /// Whether a usable pack of this store holds `oid`.
    pub(super) fn packed(&self, oid: &Oid) -> ReadResult<bool> {
        self.holder(oid).map(|slot| slot.is_some())
    }

    /// The first pack that holds `oid` and is usable. Damaged packs are reported and passed over.
    fn holder(&self, oid: &Oid) -> ReadResult<Option<Rc<Slot>>> {
        for slot in self.known()? {
            match self.pack(&slot).map(|pack| pack.holds(oid)) {
                Ok(Ok(true)) => return Ok(Some(slot)),
                Ok(Err(problem @ Error::Failed { .. })) => self.notices.report(problem),
                Ok(Err(problem)) => return Err(problem.into()),
                Ok(Ok(false)) | Err(ReadError::Corrupt(_)) => {}
                Err(problem) => return Err(problem),
            }
        }
        Ok(None)
    }

    /// Classifies every entry of the pack directory as upstream's pack scanner does.
    pub(super) fn pack_garbage(&self) -> Vec<PackGarbage> {
        let directory = self.path.join("pack");
        let display_dir = self.display.join("pack");
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => return Vec::new(),
        };
        let mut direct = Vec::new();
        let mut grouped: Vec<(Vec<u8>, PathBuf, PathBuf)> = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let name = entry.file_name();
            let bytes = name.as_bytes();
            let is_suffix = |suffix: &[u8]| bytes.ends_with(suffix);
            if bytes == b"multi-pack-index" || bytes == b"multi-pack-index.d" {
                continue;
            }
            if bytes.starts_with(b"multi-pack-index") && (is_suffix(b".bitmap") || is_suffix(b".rev")) {
                continue;
            }
            let mut display = display_dir.clone();
            display.push(&name);
            let path = entry.path();
            if [b".idx" as &[u8], b".rev", b".pack", b".bitmap", b".keep", b".promisor", b".mtimes"]
                .iter()
                .any(|suffix| is_suffix(suffix))
            {
                grouped.push((display.as_os_str().as_bytes().to_vec(), path, display));
            } else {
                direct.push(PackGarbage { kind: GarbageKind::Garbage, path, display });
            }
        }
        grouped.sort_by(|a, b| a.0.cmp(&b.0));
        let mut found = direct;
        let mut baselen: Option<usize> = None;
        let mut first = 0usize;
        let mut seen = 0u8;
        for index in 0..grouped.len() {
            let bytes = &grouped[index].0;
            if let Some(len) = baselen
                && !bytes.starts_with(&grouped[first].0[..len])
            {
                push_garbage(&grouped, seen, first, index, &mut found);
                baselen = None;
                seen = 0;
            }
            if baselen.is_none() {
                match bytes.iter().rposition(|&byte| byte == b'.') {
                    Some(dot) => {
                        baselen = Some(dot + 1);
                        first = index;
                    }
                    None => {
                        let (_, path, display) = &grouped[index];
                        found.push(PackGarbage {
                            kind: GarbageKind::Garbage,
                            path: path.clone(),
                            display: display.clone(),
                        });
                        continue;
                    }
                }
            }
            if let Some(len) = baselen {
                match &bytes[len..] {
                    b"pack" => seen |= 1,
                    b"idx" => seen |= 2,
                    _ => {}
                }
            }
        }
        if baselen.is_some() {
            push_garbage(&grouped, seen, first, grouped.len(), &mut found);
        }
        found
    }
}

fn renew(path: &Path) -> bool {
    let now = Timestamps { last_access: NOW, last_modification: NOW };
    rustix::fs::utimensat(rustix::fs::CWD, path, &now, AtFlags::empty()).is_ok()
}

fn push_garbage(
    grouped: &[(Vec<u8>, PathBuf, PathBuf)],
    seen: u8,
    first: usize,
    last: usize,
    out: &mut Vec<PackGarbage>,
) {
    if seen == 3 {
        return;
    }
    let kind = match seen {
        0 => GarbageKind::NoPackOrIndex,
        1 => GarbageKind::NoIndex,
        2 => GarbageKind::NoPack,
        _ => return,
    };
    for (_, path, display) in &grouped[first..last] {
        out.push(PackGarbage { kind, path: path.clone(), display: display.clone() });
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
