//! The first pass: find every entry of the pack, and hash what is stored whole.

use std::fs::File;
use std::io::{self, BufReader, Read as _};

use crate::error::errno_text;
use crate::object::ObjectKind;
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::pack::{self, Section};
use crate::{Error, Result, zlib};

use super::finish_hash;
use super::input::Input;

const CHUNK: usize = 16 * 1024;

/// How an entry stores its object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stored {
    Whole,
    OffsetDelta,
    RefDelta,
}

/// One entry of the pack. Upstream `struct object_entry`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Entry {
    /// Null until a delta is resolved.
    pub oid: Oid,
    /// The object's type, once known.
    pub kind: Option<ObjectKind>,
    pub stored: Stored,
    pub offset: u64,
    /// The offset of the compressed data.
    pub data: u64,
    /// Inflated, of the object or of the delta.
    pub size: u64,
    pub crc32: u32,
    /// How many deltas lead to the object, and the entry that the last one applies to.
    pub depth: u32,
    pub base: usize,
}

/// What an entry applies to.
pub(super) enum Base {
    None,
    Offset(u64),
    Ref(Oid),
}

/// The entries of a pack file and the file itself.
pub(super) struct Entries<'a> {
    pub file: &'a File,
    pub list: Vec<Entry>,
    /// Where the last entry ends.
    pub end: u64,
    /// `GIT_ALLOC_LIMIT`: the most one allocation may ask for.
    pub alloc_limit: Option<u64>,
}

impl Entries<'_> {
    pub fn end_of(&self, position: usize) -> u64 {
        self.list.get(position + 1).map_or(self.end, |next| next.offset)
    }

    /// `GIT_ALLOC_LIMIT` as upstream `xmallocz` checks it.
    pub fn check_alloc(&self, size: u64) -> Result<()> {
        crate::pack::check_alloc(self.alloc_limit, size)
    }

    /// Reads the inflated data of an entry. The first pass has confirmed its size.
    pub fn read(&self, position: usize) -> Result<Vec<u8>> {
        let entry = &self.list[position];
        self.check_alloc(entry.size)?;
        let mut data = Vec::with_capacity(clamp(entry.size));
        self.stream(position, |piece| {
            data.extend_from_slice(piece);
            Ok(())
        })?;
        Ok(data)
    }

    /// Like [`Self::read`], a piece at a time.
    pub fn stream(&self, position: usize, mut consume: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let entry = &self.list[position];
        let end = self.end_of(position);
        let section = Section { file: self.file, position: entry.data, end };
        let mut reader = zlib::Reader::new(BufReader::new(section));
        let mut chunk = vec![0u8; CHUNK];
        let mut total = 0;
        loop {
            let count = reader.read(&mut chunk).map_err(|error| match error.kind() {
                io::ErrorKind::InvalidData => inconsistent(),
                io::ErrorKind::UnexpectedEof => {
                    let missing = end.saturating_sub(entry.data + reader.consumed());
                    let plural = if missing == 1 { "" } else { "s" };
                    Error::fatal(format!("premature end of pack file, {missing} byte{plural} missing"))
                }
                _ => Error::fatal(format!("cannot pread pack file: {}", errno_text(&error))),
            })?;
            if count == 0 {
                break;
            }
            total += count as u64;
            if total > entry.size {
                return Err(inconsistent());
            }
            consume(&chunk[..count])?;
        }
        if total == entry.size { Ok(()) } else { Err(inconsistent()) }
    }
}

fn inconsistent() -> Error {
    Error::fatal("serious inflate inconsistency")
}

pub(super) fn bad_object(offset: u64, what: &str) -> Error {
    Error::fatal(format!("pack has bad object at offset {offset}: {what}"))
}

/// Reads the next entry. The content of a whole object goes to `content`, except for a blob
/// larger than `big`, for which the last result is None. Upstream `unpack_raw_entry`.
pub(super) fn read_entry(
    input: &mut Input<'_>,
    hash: HashKind,
    big: u64,
    notices: &Notices,
    alloc_limit: Option<u64>,
) -> Result<(Entry, Base, Option<Vec<u8>>)> {
    let offset = input.position();
    input.start_entry();
    let [first] = input.take()?;
    let mut size = u64::from(first & 15);
    let (mut byte, mut shift) = (first, 4);
    while byte & 0x80 != 0 {
        if shift > u64::BITS - 7 {
            return Err(Error::fatal("object size too large for this platform"));
        }
        [byte] = input.take()?;
        size += u64::from(byte & 0x7f) << shift;
        shift += 7;
    }
    let (kind, base) = match (first >> 4) & 7 {
        1 => (Some(ObjectKind::Commit), Base::None),
        2 => (Some(ObjectKind::Tree), Base::None),
        3 => (Some(ObjectKind::Blob), Base::None),
        4 => (Some(ObjectKind::Tag), Base::None),
        6 => (None, Base::Offset(read_base_offset(input, offset)?)),
        7 => (None, Base::Ref(input.take_oid()?)),
        other => return Err(bad_object(offset, &format!("unknown object type {other}"))),
    };
    let data = input.position();
    let mut hasher = kind.map(|kind| super::object_hasher(hash, kind, size));
    let streamed = kind == Some(ObjectKind::Blob) && size > big;
    if !streamed {
        crate::pack::check_alloc(alloc_limit, size)?;
    }
    let mut content = Vec::new();
    inflate(input, offset, size, streamed, notices, |piece| {
        if let Some(hasher) = &mut hasher {
            hasher.update(piece);
            if !streamed {
                if content.capacity() - content.len() < piece.len() {
                    // Doubles, but never beyond the declared size.
                    let missing = clamp(size) - content.len();
                    content.reserve_exact(missing.min(content.len().max(piece.len())));
                }
                content.extend_from_slice(piece);
            }
        }
    })?;
    let entry = Entry {
        oid: hasher.map(finish_hash).transpose()?.unwrap_or(Oid::null(hash)),
        kind,
        stored: match base {
            Base::None => Stored::Whole,
            Base::Offset(_) => Stored::OffsetDelta,
            Base::Ref(_) => Stored::RefDelta,
        },
        offset,
        data,
        size,
        crc32: input.entry_crc32(),
        depth: 0,
        base: 0,
    };
    Ok((entry, base, (kind.is_some() && !streamed).then_some(content)))
}

fn clamp(size: u64) -> usize {
    usize::try_from(size).unwrap_or(usize::MAX)
}

fn read_base_offset(input: &mut Input<'_>, offset: u64) -> Result<u64> {
    let [mut byte] = input.take()?;
    let mut distance = u64::from(byte & 127);
    while byte & 128 != 0 {
        // Upstream computes with a signed 64-bit offset and stops before its top bits fill.
        distance += 1;
        if distance >> (u64::BITS - 7) != 0 {
            return Err(bad_object(offset, "offset value overflow for delta base object"));
        }
        [byte] = input.take()?;
        distance = (distance << 7) + u64::from(byte & 127);
    }
    offset
        .checked_sub(distance)
        .filter(|base| *base > 0 && *base < offset)
        .ok_or_else(|| bad_object(offset, "delta base offset is out of bound"))
}

/// Inflates one stream of a declared size. The failures carry the codes of zlib, which
/// upstream prints.
fn inflate(
    input: &mut Input<'_>,
    offset: u64,
    size: u64,
    to_the_end: bool,
    notices: &Notices,
    mut consume: impl FnMut(&[u8]),
) -> Result<()> {
    const STREAM_END: i32 = 1;
    const DATA_ERROR: i32 = -3;
    const BUFFER_ERROR: i32 = -5;
    let failed = |code: i32| bad_object(offset, &format!("inflate returned {code}"));
    let mut reader = zlib::Reader::new(&mut *input);
    let mut chunk = vec![0u8; CHUNK];
    let mut total = 0;
    let failure = loop {
        // Upstream has room for the declared size, and notices more output before later damage.
        let room = if to_the_end { CHUNK } else { clamp(size - total).min(CHUNK) };
        let before = reader.consumed();
        match reader.read(&mut chunk[..room]) {
            Ok(0) if room == 0 && !reader.finished() => {
                if reader.consumed() == before {
                    return Err(failed(BUFFER_ERROR));
                }
            }
            Ok(0) => break None,
            Ok(count) => {
                total += count as u64;
                consume(&chunk[..count]);
            }
            Err(error) => break Some(error),
        }
    };
    drop(reader);
    if let Some(failure) = input.take_failure() {
        return Err(failure);
    }
    if let Some(error) = failure {
        notices.report(pack::inflate_error(&error));
        return Err(failed(DATA_ERROR));
    }
    if total == size { Ok(()) } else { Err(failed(STREAM_END)) }
}
