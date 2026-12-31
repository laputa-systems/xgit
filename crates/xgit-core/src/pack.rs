//! Pack files: reading entries, following delta chains and applying deltas.
//!
//! Sizes and offsets in a pack are untrusted. Nothing is allocated from a declared size,
//! and a delta chain may visit each entry once.

mod delta;
mod hash_file;
pub mod unpack;

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fmt;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::number::{Radix, strtoul};
use crate::object::ObjectKind;
use crate::odb::{Info, Notices, Object, ReadError, Storage};
use crate::oid::{HashKind, Oid};
use crate::packidx::PackIndex;
use crate::zlib;
use crate::{Error, Result};

#[doc(inline)]
pub use delta::{DeltaError, apply_delta, delta_sizes, patch};
#[doc(inline)]
pub use hash_file::{HashFile, Trailer};

const HEADER: usize = 12;

/// `GIT_ALLOC_LIMIT`: the most one allocation may ask for. Zero or unset means no limit.
pub fn alloc_limit(environment: &Environment) -> Result<Option<u64>> {
    let Some(text) = environment.get("GIT_ALLOC_LIMIT") else { return Ok(None) };
    let value = crate::config::parse_integer(text.as_encoded_bytes())
        .filter(|value| *value >= 0)
        .ok_or_else(|| Error::fatal("failed to parse GIT_ALLOC_LIMIT"))?;
    Ok((value != 0).then_some(value as u64))
}

/// Upstream `xmallocz` under `GIT_ALLOC_LIMIT`, checking the allocation itself rather
/// than asking the allocator for a declared size.
pub(crate) fn check_alloc(limit: Option<u64>, size: u64) -> Result<()> {
    let amount = size
        .checked_add(1)
        .ok_or_else(|| Error::fatal("Data too large to fit into virtual memory space."))?;
    if let Some(limit) = limit
        && amount > limit
    {
        return Err(Error::fatal(format!(
            "attempting to allocate {amount} over limit {limit}"
        )));
    }
    Ok(())
}

/// What an entry's header says its data is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Object(ObjectKind),
    /// A delta against the entry that starts at this offset, always an earlier one.
    OffsetDelta { base: u64 },
    /// A delta against an object of the same pack.
    RefDelta { base: Oid },
}

/// One entry's header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: EntryKind,
    /// The inflated size: of the object, or of the delta itself.
    pub size: u64,
    /// The offset of the compressed data in the pack.
    pub data: u64,
}

/// The first bytes of a pack from the `<version>,<objects>` that `--pack_header=` gives.
/// Upstream `parse_pack_header_option`.
pub fn header_from_option(value: &[u8]) -> Option<Vec<u8>> {
    let (version, rest) = strtoul(value, Radix::Decimal);
    let (objects, rest) = strtoul(rest.strip_prefix(b",")?, Radix::Decimal);
    let numbers = [version as u32, objects as u32].map(u32::to_be_bytes).concat();
    rest.is_empty().then(|| [&b"PACK"[..], &numbers].concat())
}

/// Decodes the entry header in `bytes`, which starts at `offset` in the pack.
pub fn parse_entry(bytes: &[u8], offset: u64, hash: HashKind) -> Result<Entry> {
    let bad = || Error::failed("bad object header");
    let mut rest = bytes.iter();
    let first = *rest.next().ok_or_else(bad)?;
    let mut size = u64::from(first & 15);
    let (mut byte, mut shift) = (first, 4);
    while byte & 0x80 != 0 {
        if shift > u64::BITS - 7 {
            return Err(bad());
        }
        byte = *rest.next().ok_or_else(bad)?;
        size = size.checked_add(u64::from(byte & 0x7f) << shift).ok_or_else(bad)?;
        shift += 7;
    }
    let mut used = bytes.len() - rest.len();
    let kind = match (first >> 4) & 7 {
        1 => EntryKind::Object(ObjectKind::Commit),
        2 => EntryKind::Object(ObjectKind::Tree),
        3 => EntryKind::Object(ObjectKind::Blob),
        4 => EntryKind::Object(ObjectKind::Tag),
        6 => {
            let mut byte = *rest.next().ok_or_else(bad)?;
            let mut distance = u64::from(byte & 127);
            while byte & 128 != 0 {
                byte = *rest.next().ok_or_else(bad)?;
                let next = distance.checked_add(1).and_then(|n| n.checked_mul(128));
                distance = next.ok_or_else(bad)? + u64::from(byte & 127);
            }
            used = bytes.len() - rest.len();
            match offset.checked_sub(distance) {
                Some(base) if base > 0 && base < offset => EntryKind::OffsetDelta { base },
                _ => return Err(Error::failed("delta base offset is out of bound")),
            }
        }
        7 => {
            let raw = bytes.get(used..used + hash.raw_len()).ok_or_else(bad)?;
            used += hash.raw_len();
            EntryKind::RefDelta { base: Oid::from_raw(hash, raw).ok_or_else(bad)? }
        }
        other => return Err(Error::failed(format!("unknown object type {other} at offset {offset}"))),
    };
    Ok(Entry { kind, size, data: offset + used as u64 })
}

/// The header of a whole object's entry. Upstream `encode_in_pack_object_header`.
pub fn object_header(kind: ObjectKind, size: u64) -> Vec<u8> {
    let code: u8 = match kind {
        ObjectKind::Commit => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Blob => 3,
        ObjectKind::Tag => 4,
    };
    let mut header = Vec::new();
    let mut byte = code << 4 | (size & 15) as u8;
    let mut rest = size >> 4;
    while rest > 0 {
        header.push(byte | 0x80);
        byte = (rest & 0x7f) as u8;
        rest >>= 7;
    }
    header.push(byte);
    header
}

/// The checksum that a version 2 index keeps of each entry. Starts from 0 and can be
/// continued.
pub fn crc32(start: u32, bytes: &[u8]) -> u32 {
    zlib_rs::crc32::crc32(start, bytes)
}

/// Upstream `xopen` with `O_RDONLY`.
pub(crate) fn open_for_reading(path: &Path) -> Result<File> {
    File::open(path).map_err(|error| {
        let reason = errno_text(&error);
        Error::Fatal(message([&"could not open '" as _, &path as _, &"' for reading: " as _, &reason as _]))
    })
}

/// How a pack asks for another copy of a delta base that it cannot read itself.
pub type Elsewhere<'a> = &'a dyn Fn(&Oid) -> std::result::Result<Option<Object>, ReadError>;

/// A pack file with its index. Entries are named by their position in the index.
pub struct Pack {
    path: PathBuf,
    index: PackIndex,
    notices: Notices,
    checked: Cell<bool>,
    check_crc: Cell<bool>,
    broken: RefCell<HashSet<Oid>>,
}

impl fmt::Debug for Pack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pack").field("path", &self.path).finish_non_exhaustive()
    }
}

impl Pack {
    /// `path` is the `.pack` file. The file itself is opened and checked at the first read.
    pub fn new(path: PathBuf, index: PackIndex, notices: Notices) -> Self {
        Self {
            path,
            index,
            notices,
            checked: Cell::new(false),
            check_crc: Cell::new(false),
            broken: RefCell::default(),
        }
    }

    /// Make every read check its stored CRC-32 where the index records one. Upstream
    /// `do_check_packed_object_crc`.
    pub fn check_packed_crc(&self) {
        self.check_crc.set(true);
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn index(&self) -> &PackIndex {
        &self.index
    }

    /// Whether the pack file is there and matches its index.
    pub fn check(&self) -> Result<()> {
        self.open().map(|_| ())
    }

    /// Whether `oid` can be expected from this pack: listed in the index, not found damaged,
    /// and in a pack file that is there and matches its index. An index alone proves nothing
    /// to a caller that will delete or not write another copy.
    pub fn holds(&self, oid: &Oid) -> Result<bool> {
        if self.index.find(oid).is_none() || self.broken.borrow().contains(oid) || !self.path.exists() {
            return Ok(false);
        }
        self.check().map(|()| true)
    }

    /// Reads a whole object. A damaged entry is recorded, reported to the notices and
    /// returned as [`ReadError::Corrupt`]; later reads of it fail at once. An offset past the
    /// end of the pack, a failed read and a refusal are [`ReadError::Failed`].
    pub fn read(&self, position: u32, elsewhere: Elsewhere<'_>) -> std::result::Result<Object, ReadError> {
        self.guarded(position, |file, offset| self.unpack(file, offset, elsewhere))
    }

    /// The type and size of an object, from headers alone.
    pub fn info(&self, position: u32, elsewhere: Elsewhere<'_>) -> std::result::Result<Info, ReadError> {
        self.guarded(position, |file, offset| {
            let entry = self.entry(file, offset)?;
            let size = match entry.kind {
                EntryKind::Object(_) => entry.size,
                _ => {
                    let mut start = Vec::new();
                    let source = self.source(file, entry.data)?;
                    zlib::Reader::new(source).take(20).read_to_end(&mut start).map_err(|e| inflate_error(&e))?;
                    delta_sizes(&start).ok_or_else(|| Error::failed("delta data unpack-initial failed"))?.1
                }
            };
            Ok(Info { kind: self.kind(file, offset, elsewhere)?, size })
        })
    }

    /// How an object is stored: the bytes it takes, and the base of a delta.
    pub fn storage(&self, position: u32) -> std::result::Result<Storage, ReadError> {
        self.guarded(position, |file, offset| {
            let delta_base = match self.entry(file, offset)?.kind {
                EntryKind::Object(_) => None,
                EntryKind::RefDelta { base } => Some(base),
                EntryKind::OffsetDelta { base } => {
                    let position = self.index.position_at(base)?;
                    Some(position.and_then(|at| self.index.oid(at)).ok_or_else(|| self.bad_base(offset))?)
                }
            };
            let end = match self.index.offset_after(offset)? {
                Some(next) => next,
                None => self.end(file)?,
            };
            let size = end.checked_sub(offset).ok_or_else(beyond_end)?;
            Ok(Storage { size, delta_base })
        })
    }

    fn guarded<T>(
        &self,
        position: u32,
        read: impl FnOnce(&File, u64) -> Result<T>,
    ) -> std::result::Result<T, ReadError> {
        let Some(oid) = self.index.oid(position) else {
            return Err(Error::fatal(format!("pack index position {position} is out of range")).into());
        };
        let corrupt = || {
            ReadError::Corrupt(message([
                &format!("packed object {oid} (stored in ") as _,
                &self.path.as_path() as _,
                &") is corrupt" as _,
            ]))
        };
        if self.broken.borrow().contains(&oid) {
            return Err(corrupt());
        }
        let result = self.open().and_then(|file| read(&file, self.index.offset(position)?));
        result.map_err(|problem| match problem {
            Error::Failed { .. } => {
                self.notices.report(problem);
                self.broken.borrow_mut().insert(oid);
                corrupt()
            }
            problem => ReadError::Failed(problem),
        })
    }

    fn open(&self) -> Result<File> {
        let name = &self.path.as_path();
        let fail = |parts: [&str; 2]| Error::failed(message([&parts[0] as _, name as _, &parts[1] as _]));
        let unreadable = |e: &io::Error| fail(["error reading from ", &format!(": {}", errno_text(e))]);
        let file = File::open(&self.path).map_err(|e| unreadable(&e))?;
        if self.checked.get() {
            return Ok(file);
        }
        let metadata = file.metadata().map_err(|e| unreadable(&e))?;
        if !metadata.is_file() {
            return Err(fail(["packfile ", " not a regular file"]));
        }
        let raw = self.index.hash().raw_len();
        if metadata.len() < (HEADER + raw) as u64 {
            return Err(fail(["file ", " is far too short to be a packfile"]));
        }
        let mut header = [0; HEADER];
        file.read_exact_at(&mut header, 0).map_err(|e| unreadable(&e))?;
        let field = |at: usize| u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
        if !header.starts_with(b"PACK") {
            return Err(fail(["file ", " is not a GIT packfile"]));
        }
        if !matches!(field(4), 2 | 3) {
            let version = field(4);
            let text = format!(
                " is version {version} and not supported (try upgrading GIT to a newer version)"
            );
            return Err(fail(["packfile ", &text]));
        }
        if field(8) != self.index.len() {
            let text = format!(
                " claims to have {} objects while index indicates {} objects",
                field(8),
                self.index.len()
            );
            return Err(fail(["packfile ", &text]));
        }
        let mut trailer = vec![0; raw];
        file.read_exact_at(&mut trailer, metadata.len() - raw as u64).map_err(|e| unreadable(&e))?;
        if Oid::from_raw(self.index.hash(), &trailer) != self.index.pack_checksum() {
            return Err(fail(["packfile ", " does not match index"]));
        }
        self.checked.set(true);
        Ok(file)
    }

    /// The offset of the trailing checksum, where the last entry ends.
    fn end(&self, file: &File) -> Result<u64> {
        let metadata = file.metadata().map_err(|e| Error::io("cannot stat", &self.path, &e))?;
        metadata.len().checked_sub(self.index.hash().raw_len() as u64).ok_or_else(beyond_end)
    }

    fn source<'a>(&self, file: &'a File, offset: u64) -> Result<BufReader<Section<'a>>> {
        let end = self.end(file)?;
        if offset < HEADER as u64 {
            return Err(Error::failed("bad object header"));
        }
        if offset >= end {
            return Err(beyond_end());
        }
        Ok(BufReader::new(Section { file, position: offset, end }))
    }

    fn entry(&self, file: &File, offset: u64) -> Result<Entry> {
        const LONGEST: u64 = 64;
        let mut header = Vec::new();
        let source = self.source(file, offset)?;
        source.take(LONGEST).read_to_end(&mut header).map_err(|e| Error::io("cannot read", &self.path, &e))?;
        parse_entry(&header, offset, self.index.hash())
    }

    fn inflate(&self, file: &File, entry: &Entry) -> Result<Vec<u8>> {
        let mut reader = zlib::Reader::new(self.source(file, entry.data)?);
        let mut data = Vec::new();
        reader
            .by_ref()
            .take(entry.size.saturating_add(1))
            .read_to_end(&mut data)
            .map_err(|e| inflate_error(&e))?;
        if data.len() as u64 != entry.size || !reader.finished() {
            return Err(Error::failed(message([
                &format!("entry at offset {} from ", entry.data) as _,
                &self.path.as_path() as _,
                &" does not have its declared size" as _,
            ])));
        }
        Ok(data)
    }

    /// The offset of the entry that a delta at `offset` applies to.
    fn base(&self, offset: u64, kind: EntryKind) -> Result<Option<u64>> {
        match kind {
            EntryKind::Object(_) => Ok(None),
            EntryKind::OffsetDelta { base } => Ok(Some(base)),
            EntryKind::RefDelta { base } => match self.index.find(&base) {
                Some(position) => self.index.offset(position).map(Some),
                None => Err(self.bad_base(offset)),
            },
        }
    }

    fn kind(&self, file: &File, start: u64, elsewhere: Elsewhere<'_>) -> Result<ObjectKind> {
        let mut deltas: Vec<(u64, Entry)> = Vec::new();
        let mut visited = HashSet::new();
        let mut offset = start;
        loop {
            let step = self.entry(file, offset).and_then(|entry| match entry.kind {
                EntryKind::Object(_) => Ok((entry, offset)),
                kind if visited.insert(offset) => Ok((entry, self.base(offset, kind)?.unwrap_or(offset))),
                _ => Err(self.cycle(offset)),
            });
            match step {
                Ok((Entry { kind: EntryKind::Object(kind), .. }, _)) => return Ok(kind),
                Ok((entry, base)) => {
                    deltas.push((offset, entry));
                    offset = base;
                }
                Err(problem) => return Ok(self.recover(&mut deltas, offset, problem, elsewhere)?.kind),
            }
        }
    }

    fn unpack(&self, file: &File, start: u64, elsewhere: Elsewhere<'_>) -> Result<Object> {
        let mut deltas: Vec<(u64, Entry)> = Vec::new();
        let mut visited = HashSet::new();
        let mut offset = start;
        let mut object = loop {
            let step = self.verify_entry_crc(file, offset).and_then(|()| self.entry(file, offset)).and_then(|entry| {
                if !visited.insert(offset) {
                    return Err(self.cycle(offset));
                }
                match entry.kind {
                    EntryKind::Object(kind) => {
                        let data = self.inflate(file, &entry)?;
                        Ok((entry, Some(Object { kind, data }), offset))
                    }
                    kind => Ok((entry, None, self.base(offset, kind)?.unwrap_or(offset))),
                }
            });
            match step {
                Ok((_, Some(object), _)) => break object,
                Ok((entry, None, base)) => {
                    deltas.push((offset, entry));
                    offset = base;
                }
                Err(problem) => break self.recover(&mut deltas, offset, problem, elsewhere)?,
            }
        };
        while let Some((offset, entry)) = deltas.pop() {
            let applied = self
                .inflate(file, &entry)
                .and_then(|delta| apply_delta(&object.data, &delta));
            object = match applied {
                Ok(data) => Object { kind: object.kind, data },
                Err(problem) => self.recover(&mut deltas, offset, problem, elsewhere)?,
            };
        }
        Ok(object)
    }

    /// Checks the stored CRC-32 of the entry at `offset`, when verification is on and the
    /// index records one. Upstream `unpack_entry`'s `do_check_packed_object_crc` check.
    fn verify_entry_crc(&self, file: &File, offset: u64) -> Result<()> {
        if !self.check_crc.get() || self.index.version() != crate::packidx::Version::Two {
            return Ok(());
        }
        let Some(position) = self.index.position_at(offset)? else { return Ok(()) };
        let Some(expected) = self.index.crc32(position) else { return Ok(()) };
        let end = match self.index.offset_after(offset)? {
            Some(next) => next,
            None => self.end(file)?,
        };
        let mut section = Section { file, position: offset, end };
        let mut chunk = vec![0u8; 64 * 1024];
        let mut crc = 0u32;
        loop {
            let count = section
                .read(&mut chunk)
                .map_err(|error| Error::io("cannot read", &self.path, &error))?;
            if count == 0 {
                break;
            }
            crc = crc32(crc, &chunk[..count]);
        }
        if crc == expected {
            return Ok(());
        }
        let oid = self.index.oid(position).unwrap_or_else(|| Oid::null(self.index.hash()));
        Err(Error::failed(format!("bad packed object CRC for {oid}")))
    }

    /// Finds another copy of the object at `offset`, which this pack cannot give, or else of
    /// the nearest object in `deltas` that builds on it. Leaves the deltas still to apply.
    /// The object the caller asked for is at the bottom of the chain and is not replaced.
    fn recover(
        &self,
        deltas: &mut Vec<(u64, Entry)>,
        mut offset: u64,
        mut problem: Error,
        elsewhere: Elsewhere<'_>,
    ) -> Result<Object> {
        while !deltas.is_empty() {
            match self.replace(offset, problem, elsewhere) {
                Err(next @ Error::Failed { .. }) => problem = next,
                done => return done,
            }
            if let Some((above, _)) = deltas.pop() {
                offset = above;
            }
        }
        Err(problem)
    }

    fn replace(&self, offset: u64, problem: Error, elsewhere: Elsewhere<'_>) -> Result<Object> {
        if !matches!(problem, Error::Failed { .. }) {
            return Err(problem);
        }
        let position = self.index.position_at(offset)?;
        let Some(oid) = position.and_then(|at| self.index.oid(at)) else { return Err(problem) };
        self.notices.report(problem);
        self.broken.borrow_mut().insert(oid);
        let failed = Error::failed(message([
            &format!("failed to read delta base object {oid} at offset {offset} from ") as _,
            &self.path.as_path() as _,
        ]));
        match elsewhere(&oid) {
            Ok(Some(object)) => {
                self.notices.report(failed);
                Ok(object)
            }
            Ok(None) | Err(ReadError::Corrupt(_)) => Err(failed),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn bad_base(&self, offset: u64) -> Error {
        Error::failed(message([
            &format!("failed to validate delta base reference at offset {offset} from ") as _,
            &self.path.as_path() as _,
        ]))
    }

    fn cycle(&self, offset: u64) -> Error {
        Error::failed(message([
            &format!("delta chain at offset {offset} loops in ") as _,
            &self.path.as_path() as _,
        ]))
    }
}

fn beyond_end() -> Error {
    Error::fatal("offset beyond end of packfile (truncated pack?)")
}

/// The part of a file before `end`, read by position so that readers can share the file.
pub(crate) struct Section<'a> {
    pub file: &'a File,
    pub position: u64,
    pub end: u64,
}

impl Read for Section<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let left = usize::try_from(self.end - self.position).unwrap_or(usize::MAX);
        let wanted = out.len().min(left);
        let count = self.file.read_at(&mut out[..wanted], self.position)?;
        self.position += count as u64;
        Ok(count)
    }
}

/// Upstream's wording for a zlib failure, with the library's own text in parentheses.
pub(crate) fn inflate_error(error: &io::Error) -> Error {
    let text = error.to_string();
    let problem = match error.kind() {
        io::ErrorKind::UnexpectedEof => return Error::failed("inflate: stream ends too early"),
        io::ErrorKind::InvalidData if text == "need dictionary" => "needs dictionary",
        io::ErrorKind::InvalidData => "data stream error",
        _ => return Error::failed(format!("cannot read compressed data: {}", errno_text(error))),
    };
    Error::failed(format!("inflate: {problem} ({text})"))
}

#[cfg(test)]
pub(crate) mod tests;
