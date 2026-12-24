//! One immutable table: a section of ref blocks, one of object ids, one of log blocks, an
//! index behind each that is long enough, and a footer that says where they start.

use std::marker::PhantomData;
use std::rc::Rc;

use super::block::{Block, BlockIter, Layout};
use super::codec::{self, Input};
use super::record::{BlockKind, IndexRecord, ObjRecord, Record, RefRecord};
use super::{Failure, Result};
use crate::oid::{HashKind, Oid};

const MAGIC: [u8; 4] = *b"REFT";
const OBJECT_ID_LENGTH_BITS: u32 = 5;

/// The format version decides the lengths of the header and the footer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Version {
    /// Always SHA-1.
    One,
    /// Names its hash.
    Two,
}

impl Version {
    pub(super) fn of(hash: HashKind) -> Self {
        match hash {
            HashKind::Sha1 => Self::One,
            HashKind::Sha256 => Self::Two,
        }
    }

    pub(super) const fn header_length(self) -> usize {
        match self {
            Self::One => 24,
            Self::Two => 28,
        }
    }

    pub(super) const fn footer_length(self) -> usize {
        self.header_length() + 44
    }
}

/// What the header says. The footer repeats it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Header {
    pub(super) version: Version,
    pub(super) hash: HashKind,
    pub(super) block_size: u32,
    pub(super) min_update_index: u64,
    pub(super) max_update_index: u64,
}

impl Header {
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.push(match self.version {
            Version::One => 1,
            Version::Two => 2,
        });
        out.extend_from_slice(&codec::to_be24(self.block_size));
        out.extend_from_slice(&self.min_update_index.to_be_bytes());
        out.extend_from_slice(&self.max_update_index.to_be_bytes());
        if self.version == Version::Two {
            out.extend_from_slice(match self.hash {
                HashKind::Sha1 => b"sha1",
                HashKind::Sha256 => b"s256",
            });
        }
        out
    }

    fn decode(input: &mut Input<'_>) -> Result<Self> {
        if input.array()? != MAGIC {
            return Err(Failure::Format);
        }
        let version = match input.array()? {
            [1] => Version::One,
            [2] => Version::Two,
            _ => return Err(Failure::Format),
        };
        let block_size = codec::be24(input.array()?);
        let min_update_index = u64::from_be_bytes(input.array()?);
        let max_update_index = u64::from_be_bytes(input.array()?);
        let hash = match version {
            Version::One => HashKind::Sha1,
            Version::Two => match &input.array()? {
                b"sha1" => HashKind::Sha1,
                b"s256" => HashKind::Sha256,
                _ => return Err(Failure::Format),
            },
        };
        Ok(Self { version, hash, block_size, min_update_index, max_update_index })
    }
}

/// Where the sections start. Zero stands for a section or an index that is not there, except
/// that the first section, of either refs or logs, starts at zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Offsets {
    pub(super) ref_index: u64,
    pub(super) obj: u64,
    pub(super) object_id_length: u8,
    pub(super) obj_index: u64,
    pub(super) log: u64,
    pub(super) log_index: u64,
}

impl Offsets {
    pub(super) const MAX_OBJECT_ID_LENGTH: u8 = (1 << OBJECT_ID_LENGTH_BITS) - 1;

    /// The whole footer.
    pub(super) fn encode(&self, header: &Header) -> Vec<u8> {
        let mut out = header.encode();
        let obj = self.obj << OBJECT_ID_LENGTH_BITS | u64::from(self.object_id_length);
        for offset in [self.ref_index, obj, self.obj_index, self.log, self.log_index] {
            out.extend_from_slice(&offset.to_be_bytes());
        }
        let checksum = codec::crc32(&out);
        out.extend_from_slice(&checksum.to_be_bytes());
        out
    }

    fn decode(input: &mut Input<'_>) -> Result<Self> {
        let mut next = || input.array().map(u64::from_be_bytes);
        let (ref_index, obj, obj_index, log, log_index) = (next()?, next()?, next()?, next()?, next()?);
        let object_id_length = obj.to_le_bytes()[0] & Self::MAX_OBJECT_ID_LENGTH;
        let obj = obj >> OBJECT_ID_LENGTH_BITS;
        if obj > 0 && object_id_length == 0 {
            return Err(Failure::Format);
        }
        Ok(Self { ref_index, obj, object_id_length, obj_index, log, log_index })
    }
}

/// A table held in memory.
#[derive(Debug)]
pub struct Table {
    name: Vec<u8>,
    data: Vec<u8>,
    /// The length without the footer.
    size: usize,
    header: Header,
    first: Option<BlockKind>,
    pub(super) offsets: Offsets,
}

impl Table {
    /// Checks the header and the footer. Blocks are checked when they are read.
    pub fn parse(name: &[u8], data: Vec<u8>) -> Result<Rc<Self>> {
        let header = Header::decode(&mut Input(&data))?;
        let length = header.version.header_length();
        let size = data.len().checked_sub(header.version.footer_length()).filter(|&size| size >= length);
        let size = size.ok_or(Failure::Format)?;
        let (footer, checksum) = data[size..].split_last_chunk().ok_or(Failure::Format)?;
        if codec::crc32(footer) != u32::from_be_bytes(*checksum) || footer[..length] != data[..length] {
            return Err(Failure::Format);
        }
        let offsets = Offsets::decode(&mut Input(&footer[length..]))?;
        let first = data[..size].get(length).and_then(|&byte| BlockKind::from_byte(byte));
        Ok(Rc::new(Self { name: name.to_vec(), size, header, first, offsets, data }))
    }

    /// The file name in `tables.list`.
    pub fn name(&self) -> &[u8] {
        &self.name
    }

    pub fn hash(&self) -> HashKind {
        self.header.hash
    }

    pub fn min_update_index(&self) -> u64 {
        self.header.min_update_index
    }

    pub fn max_update_index(&self) -> u64 {
        self.header.max_update_index
    }

    /// The length in bytes, without the footer.
    pub fn size(&self) -> u64 {
        self.size as u64
    }

    /// Every block, in the order of the file.
    pub fn blocks(&self) -> Blocks<'_> {
        Blocks { table: self, next: Some(0) }
    }

    fn block(&self, offset: u64, want: Option<BlockKind>) -> Result<Option<Block>> {
        let source = usize::try_from(offset).ok().and_then(|offset| self.data[..self.size].get(offset..));
        let Some(source) = source else { return Ok(None) };
        let Header { version, hash, block_size, min_update_index, .. } = self.header;
        let header = if offset == 0 { version.header_length() } else { 0 };
        // A table without records ends behind its header.
        if source.len() == header {
            return Ok(None);
        }
        Block::read(source, Layout { header, block_size, hash, min_update_index }, want)
    }

    /// The start of a section and of its index, if the section exists.
    fn section(&self, kind: BlockKind) -> Option<(u64, u64)> {
        let offsets = &self.offsets;
        match kind {
            BlockKind::Ref => (self.first == Some(kind)).then_some((0, offsets.ref_index)),
            BlockKind::Log => {
                (self.first == Some(kind) || offsets.log > 0).then_some((offsets.log, offsets.log_index))
            }
            BlockKind::Obj => (offsets.obj > 0).then_some((offsets.obj, offsets.obj_index)),
            BlockKind::Index => None,
        }
    }

    /// The refs that hold `oid`, directly or behind a tag.
    pub fn refs_for(self: &Rc<Self>, oid: &Oid) -> Result<Vec<RefRecord>> {
        if oid.kind() != self.hash() {
            return Err(Failure::Api);
        }
        let mut found = Vec::new();
        let mut keep = |record: RefRecord| {
            if record.oids().contains(&Some(*oid)) {
                found.push(record);
            }
        };
        if let Some(offsets) = self.blocks_for(oid)? {
            for offset in offsets {
                let block = self.block(offset, Some(BlockKind::Ref))?.ok_or(Failure::Format)?;
                let mut records = BlockIter::new(Rc::new(block));
                while let Some(record) = records.read_next()? {
                    keep(record);
                }
            }
        } else {
            let mut records = TableIter::<RefRecord>::new(Rc::clone(self));
            records.seek(b"")?;
            while let Some(record) = records.read_next()? {
                keep(record);
            }
        }
        Ok(found)
    }

    /// The ref blocks to look at for `oid`, or `None` when only a scan can tell.
    fn blocks_for(self: &Rc<Self>, oid: &Oid) -> Result<Option<Vec<u64>>> {
        if self.offsets.obj == 0 {
            return Ok(None);
        }
        let length = usize::from(self.offsets.object_id_length);
        let prefix = oid.as_raw().get(..length).ok_or(Failure::Format)?;
        let mut records = TableIter::<ObjRecord>::new(Rc::clone(self));
        records.seek(prefix)?;
        Ok(match records.read_next()? {
            Some(record) if record.prefix == prefix => {
                Some(record.offsets).filter(|offsets| !offsets.is_empty())
            }
            _ => Some(Vec::new()),
        })
    }}

/// See [`Table::blocks`].
#[derive(Debug)]
pub struct Blocks<'a> {
    table: &'a Table,
    next: Option<u64>,
}

impl Iterator for Blocks<'_> {
    type Item = Result<Rc<Block>>;

    fn next(&mut self) -> Option<Self::Item> {
        let offset = self.next.take()?;
        let block = self.table.block(offset, None).transpose()?;
        if let Ok(block) = &block {
            self.next = offset.checked_add(block.extent);
        }
        Some(block.map(Rc::new))
    }
}

#[derive(Clone, Debug)]
struct Position {
    offset: u64,
    records: BlockIter,
}

/// The records of one kind in one table. Seek before the first `next`.
#[derive(Debug)]
pub struct TableIter<T> {
    table: Rc<Table>,
    /// `None` past the last record.
    position: Option<Position>,
    record: PhantomData<T>,
}

impl<T: Record> TableIter<T> {
    pub fn new(table: Rc<Table>) -> Self {
        Self { table, position: None, record: PhantomData }
    }

    pub fn read_next(&mut self) -> Result<Option<T>> {
        while let Some(position) = &mut self.position {
            if let Some(record) = position.records.read_next::<T>()? {
                return Ok(Some(record));
            }
            // On an error the rest of the table is given up.
            let position = self.position.take();
            self.position = position.map_or(Ok(None), |position| self.after(&position))?;
        }
        Ok(None)
    }

    /// Moves before the first record whose key is at least `key`.
    pub fn seek(&mut self, key: &[u8]) -> Result<()> {
        self.position = None;
        let Some((start, index)) = self.table.section(T::KIND) else { return Ok(()) };
        self.position = if index == 0 {
            Some(self.scan(self.load(start, Some(T::KIND))?, key)?)
        } else {
            self.descend(index, key)?
        };
        Ok(())
    }

    fn load(&self, offset: u64, want: Option<BlockKind>) -> Result<Position> {
        let block = self.table.block(offset, want)?.ok_or(Failure::Format)?;
        Ok(Position { offset, records: BlockIter::new(Rc::new(block)) })
    }

    /// The next block of the same kind.
    fn after(&self, position: &Position) -> Result<Option<Position>> {
        let block = &position.records.block;
        let offset = position.offset.checked_add(block.extent).ok_or(Failure::Format)?;
        let next = self.table.block(offset, Some(block.kind()))?;
        Ok(next.map(|block| Position { offset, records: BlockIter::new(Rc::new(block)) }))
    }

    /// Looks for `key` from `position` on: in the last block that starts no later than it.
    fn scan(&self, mut position: Position, key: &[u8]) -> Result<Position> {
        while let Some(next) = self.after(&position)? {
            if next.records.block.first_key()?.as_slice() > key {
                break;
            }
            position = next;
        }
        position.records.seek(key)?;
        Ok(position)
    }

    /// Goes from the top of the index down to the block that may hold `key`. An index lies
    /// behind what it points at, so offsets that do not decrease are corrupt.
    fn descend(&self, index: u64, key: &[u8]) -> Result<Option<Position>> {
        let mut position = self.scan(self.load(index, Some(BlockKind::Index))?, key)?;
        loop {
            let entry = loop {
                if let Some(entry) = position.records.read_next::<IndexRecord>()? {
                    break entry;
                }
                match self.after(&position)? {
                    Some(next) => position = next,
                    None => return Ok(None),
                }
            };
            if entry.offset >= position.offset {
                return Err(Failure::Format);
            }
            position = self.load(entry.offset, None)?;
            position.records.seek(key)?;
            let kind = position.records.block.kind();
            if kind == T::KIND {
                return Ok(Some(position));
            }
            if kind != BlockKind::Index {
                return Err(Failure::Format);
            }
        }
    }
}
