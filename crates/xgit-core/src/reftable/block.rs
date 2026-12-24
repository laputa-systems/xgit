//! Blocks: records with prefix-compressed keys, followed by the offsets of the records that
//! spell their key out. Log blocks are deflated behind their header.

use std::io::{Read as _, Write as _};
use std::num::NonZeroU16;
use std::rc::Rc;

use super::codec::{Input, be24, to_be24};
use super::record::{
    BlockKind, IndexRecord, LogRecord, ObjRecord, Record, RefRecord, Value, put_key, read_key, split_key,
};
use super::{Failure, Result};
use crate::oid::HashKind;
use crate::zlib;

/// The type byte and the 24-bit length.
const BLOCK_HEADER: usize = 4;
const RESTART: usize = 3;
const RESTART_COUNT: usize = 2;
const LOG_LEVEL: i32 = 9;

#[derive(Debug)]
pub(super) struct BlockWriter {
    kind: BlockKind,
    /// Starts with `header` bytes left free for the file header.
    data: Vec<u8>,
    header: usize,
    size: usize,
    restart_interval: NonZeroU16,
    restarts: Vec<[u8; RESTART]>,
    entries: u64,
    last_key: Vec<u8>,
}

/// A finished block, not yet padded.
pub(super) struct FinishedBlock {
    pub(super) kind: BlockKind,
    pub(super) data: Vec<u8>,
    pub(super) last_key: Vec<u8>,
    pub(super) entries: u64,
    pub(super) restarts: u64,
}

impl BlockWriter {
    pub(super) fn new(kind: BlockKind, header: usize, size: u32, restart_interval: NonZeroU16) -> Result<Self> {
        let mut data = vec![0; header];
        data.extend_from_slice(&[kind.byte(), 0, 0, 0]);
        let size = usize::try_from(size).map_err(|_| Failure::Api)?;
        Ok(Self {
            kind,
            data,
            header,
            size,
            restart_interval,
            restarts: Vec::new(),
            entries: 0,
            last_key: Vec::new(),
        })
    }

    pub(super) fn kind(&self) -> BlockKind {
        self.kind
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries == 0
    }

    /// Leaves the block as it was when the record does not fit.
    pub(super) fn add<T: Record>(&mut self, record: &T) -> Result<()> {
        if T::KIND != self.kind {
            return Err(Failure::Api);
        }
        let key = record.key();
        if key.is_empty() {
            return Err(Failure::Api);
        }
        let start = self.data.len();
        let previous: &[u8] =
            if self.entries.is_multiple_of(u64::from(self.restart_interval.get())) { &[] } else { &self.last_key };
        let shared = put_key(&mut self.data, previous, &key, record.extra());
        record.encode(&mut self.data);

        let is_restart = shared == 0 && self.restarts.len() < usize::from(u16::MAX);
        let restarts = self.restarts.len() + usize::from(is_restart);
        let offset = u32::try_from(start).ok().filter(|_| {
            self.data.len().saturating_add(RESTART_COUNT + RESTART * restarts) <= self.size
        });
        let Some(offset) = offset else {
            self.data.truncate(start);
            return Err(Failure::EntryTooBig);
        };
        if is_restart {
            self.restarts.push(to_be24(offset));
        }
        self.last_key = key;
        self.entries += 1;
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<FinishedBlock> {
        for restart in &self.restarts {
            self.data.extend_from_slice(restart);
        }
        let count = u16::try_from(self.restarts.len()).map_err(|_| Failure::Api)?;
        self.data.extend_from_slice(&count.to_be_bytes());
        let length = u32::try_from(self.data.len()).map_err(|_| Failure::Api)?;
        self.data[self.header + 1..self.header + BLOCK_HEADER].copy_from_slice(&to_be24(length));
        if self.kind == BlockKind::Log {
            let content = self.data.split_off(self.header + BLOCK_HEADER);
            let mut writer = zlib::Writer::new(self.data, LOG_LEVEL);
            writer.write_all(&content).map_err(|_| Failure::Zlib)?;
            self.data = writer.finish().map_err(|_| Failure::Zlib)?;
        }
        Ok(FinishedBlock {
            kind: self.kind,
            data: self.data,
            last_key: self.last_key,
            entries: self.entries,
            restarts: u64::from(count),
        })
    }
}

/// What a block takes over from its table.
#[derive(Clone, Copy, Debug)]
pub(super) struct Layout {
    /// The length of the file header in front of the first block, else zero.
    pub(super) header: usize,
    /// Zero when blocks are not aligned.
    pub(super) block_size: u32,
    pub(super) hash: HashKind,
    pub(super) min_update_index: u64,
}

/// One block, inflated, with a restart table that is known to lie inside it.
#[derive(Debug)]
pub struct Block {
    pub(super) data: Vec<u8>,
    kind: BlockKind,
    layout: Layout,
    pub(super) restarts_at: usize,
    restarts: usize,
    /// How far the next block starts behind this one.
    pub(super) extent: u64,
}

impl Block {
    /// Reads the block at the start of `source`, which reaches to the end of the last block.
    /// `None` means a block of another kind than `want` starts here, or none at all.
    pub(super) fn read(source: &[u8], layout: Layout, want: Option<BlockKind>) -> Result<Option<Self>> {
        if source.is_empty() {
            return Ok(None);
        }
        let start = layout.header + BLOCK_HEADER;
        let mut fields = Input(source.get(layout.header..start).ok_or(Failure::Format)?);
        let [kind] = fields.array()?;
        let kind = BlockKind::from_byte(kind).ok_or(Failure::Format)?;
        if want.is_some_and(|want| want != kind) {
            return Ok(None);
        }
        let length = be24(fields.array()?);
        let size = usize::try_from(length).map_err(|_| Failure::Format)?;
        let content = size.checked_sub(start).filter(|&content| content >= RESTART_COUNT).ok_or(Failure::Format)?;

        let (data, extent) = if kind == BlockKind::Log {
            let (data, compressed) = inflate(&source[..start], &source[start..], content)?;
            (data, start as u64 + compressed)
        } else {
            let data = source.get(..size).ok_or(Failure::Format)?.to_vec();
            let padded = length < layout.block_size && source.get(size).is_none_or(|&next| next == 0);
            (data, u64::from(if padded { layout.block_size } else { length }))
        };

        let table = &data[start..];
        let (table, count) = table.split_last_chunk().ok_or(Failure::Format)?;
        let restarts = usize::from(u16::from_be_bytes(*count));
        let records = table.len().checked_sub(RESTART * restarts).ok_or(Failure::Format)?;
        Ok(Some(Self { kind, layout, restarts_at: start + records, restarts, extent, data }))
    }

    pub fn kind(&self) -> BlockKind {
        self.kind
    }

    /// Where the block starts behind the file header, which only the first block shares.
    pub fn header_length(&self) -> usize {
        self.layout.header
    }

    pub fn restart_count(&self) -> usize {
        self.restarts
    }

    fn records(&self) -> &[u8] {
        &self.data[..self.restarts_at]
    }

    fn first_record(&self) -> usize {
        self.layout.header + BLOCK_HEADER
    }

    pub(super) fn first_key(&self) -> Result<Vec<u8>> {
        let mut key = Vec::new();
        read_key(&mut Input(&self.records()[self.first_record()..]), &mut key)?;
        Ok(key)
    }

    fn restart(&self, index: usize) -> Result<usize> {
        let mut input = Input(&self.data[self.restarts_at + RESTART * index..]);
        let offset = usize::try_from(be24(input.array()?)).map_err(|_| Failure::Format)?;
        if (self.first_record()..self.restarts_at).contains(&offset) { Ok(offset) } else { Err(Failure::Format) }
    }

    /// The first restart point whose key is greater than `key`.
    fn restart_after(&self, key: &[u8]) -> Result<usize> {
        let (mut low, mut high) = (0, self.restarts);
        while low < high {
            let middle = low + (high - low) / 2;
            let (shared, found, _) = split_key(&mut Input(&self.records()[self.restart(middle)?..]))?;
            if shared != 0 {
                return Err(Failure::Format);
            }
            if key < found {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        Ok(low)
    }
}

/// Appends the inflated `compressed` to `header`. Returns the length of the stream as well.
fn inflate(header: &[u8], compressed: &[u8], length: usize) -> Result<(Vec<u8>, u64)> {
    let mut data = header.to_vec();
    let mut reader = zlib::Reader::new(compressed);
    // One byte more than declared: the stream must end by itself, not be cut off.
    let inflated = (&mut reader).take(length as u64 + 1).read_to_end(&mut data).map_err(|_| Failure::Zlib)?;
    if inflated > length || !reader.finished() {
        return Err(Failure::Zlib);
    }
    if inflated < length {
        return Err(Failure::Format);
    }
    Ok((data, reader.consumed()))
}

/// A position between two records of a block.
#[derive(Clone, Debug)]
pub struct BlockIter {
    pub(super) block: Rc<Block>,
    /// The key of the record before the position, or of the one after it: either serves as
    /// the base for the prefix of the next key.
    last_key: Vec<u8>,
    next: usize,
}

impl BlockIter {
    pub fn new(block: Rc<Block>) -> Self {
        let next = block.first_record();
        Self { block, last_key: Vec::new(), next }
    }

    pub fn read_next<T: Record>(&mut self) -> Result<Option<T>> {
        if T::KIND != self.block.kind {
            return Err(Failure::Api);
        }
        let rest = &self.block.records()[self.next..];
        if rest.is_empty() {
            return Ok(None);
        }
        let Layout { hash, min_update_index, .. } = self.block.layout;
        let mut value = Value { input: Input(rest), hash, min_update_index };
        let extra = read_key(&mut value.input, &mut self.last_key)?;
        let record = T::decode(&self.last_key, extra, &mut value)?;
        self.next += rest.len() - value.input.0.len();
        Ok(Some(record))
    }

    /// Moves before the first record whose key is at least `key`.
    pub fn seek(&mut self, key: &[u8]) -> Result<()> {
        match self.block.kind {
            BlockKind::Ref => self.seek_as::<RefRecord>(key),
            BlockKind::Log => self.seek_as::<LogRecord>(key),
            BlockKind::Obj => self.seek_as::<ObjRecord>(key),
            BlockKind::Index => self.seek_as::<IndexRecord>(key),
        }
    }

    fn seek_as<T: Record>(&mut self, key: &[u8]) -> Result<()> {
        self.last_key.clear();
        self.next = match self.block.restart_after(key)?.checked_sub(1) {
            Some(restart) => self.block.restart(restart)?,
            None => self.block.first_record(),
        };
        loop {
            let before = self.next;
            if self.read_next::<T>()?.is_none() {
                return Ok(());
            }
            if self.last_key.as_slice() >= key {
                self.next = before;
                return Ok(());
            }
        }
    }
}
