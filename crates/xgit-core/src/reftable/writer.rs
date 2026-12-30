//! Writes one table: refs, then the index from object ids to refs, then logs.

use std::collections::BTreeMap;
use std::num::{NonZeroU8, NonZeroU16};
use std::time::Duration;

use super::block::BlockWriter;
use super::codec;
use super::record::{BlockKind, IndexRecord, LogRecord, LogValue, ObjRecord, Record, RefRecord, RefValue};
use super::table::{Header, Offsets, Version};
use super::{Failure, Result};
use crate::durability::Durability;
use crate::oid::{HashKind, Oid};
use crate::permissions::Sharing;

const MAX_BLOCK_SIZE: u32 = 1 << 24;

/// How to write tables, and how a stack takes them in.
#[derive(Clone, Copy, Debug)]
pub struct WriteOptions {
    /// Pad blocks, except log blocks, to `block_size`.
    pub padded: bool,
    /// The most a block may hold before compression, below 16 MiB.
    pub block_size: u32,
    /// How many records may follow each other before one spells out its key.
    pub restart_interval: NonZeroU16,
    /// Write the index from object ids to refs.
    pub index_objects: bool,
    /// Take log messages as they are, instead of as one line with its newline.
    pub exact_log_message: bool,
    pub auto_compact: bool,
    /// Compaction keeps each table at least this many times larger than the next.
    pub geometric_factor: NonZeroU8,
    /// How long to wait for `tables.list.lock`. `None` waits forever.
    pub lock_timeout: Option<Duration>,
    pub sharing: Sharing,
    pub durability: Option<Durability>,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            padded: true,
            block_size: 4096,
            restart_interval: const { NonZeroU16::new(16).unwrap() },
            index_objects: true,
            exact_log_message: false,
            auto_compact: true,
            geometric_factor: const { NonZeroU8::new(2).unwrap() },
            lock_timeout: Some(Duration::ZERO),
            sharing: Sharing::Umask,
            durability: None,
        }
    }
}

/// What was written of one kind of block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockStats {
    pub entries: u64,
    pub restarts: u64,
    pub blocks: u64,
    pub index_blocks: u64,
    pub index_levels: u32,
    pub offset: u64,
    /// The top of the index, or zero without one.
    pub index_offset: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub refs: BlockStats,
    pub objs: BlockStats,
    pub logs: BlockStats,
    pub index: BlockStats,
    /// How many bytes of an object id tell it from all others in the table.
    pub object_id_length: u8,
}

impl Stats {
    fn of(&mut self, kind: BlockKind) -> &mut BlockStats {
        match kind {
            BlockKind::Ref => &mut self.refs,
            BlockKind::Obj => &mut self.objs,
            BlockKind::Log => &mut self.logs,
            BlockKind::Index => &mut self.index,
        }
    }
}

/// A complete table file.
#[derive(Clone, Debug)]
pub struct Written {
    pub data: Vec<u8>,
    pub stats: Stats,
    /// The table has no records. It is valid, but a stack leaves it out.
    pub is_empty: bool,
    pub min_update_index: u64,
    pub max_update_index: u64,
}

#[derive(Debug)]
pub struct Writer {
    options: WriteOptions,
    hash: HashKind,
    min_update_index: u64,
    max_update_index: u64,
    data: Vec<u8>,
    /// Zeros due before the next block, unless that is a log block.
    padding: usize,
    block: Option<BlockWriter>,
    last_key: Vec<u8>,
    /// The blocks of the current section, or of the current level of its index.
    index: Vec<IndexRecord>,
    /// The ref blocks that mention each object id.
    objects: BTreeMap<Oid, Vec<u64>>,
    stats: Stats,
}

impl Writer {
    pub fn new(hash: HashKind, options: WriteOptions) -> Result<Self> {
        if options.block_size == 0 || options.block_size >= MAX_BLOCK_SIZE {
            return Err(Failure::Api);
        }
        let mut writer = Self {
            options,
            hash,
            min_update_index: 0,
            max_update_index: 0,
            data: Vec::new(),
            padding: 0,
            block: None,
            last_key: Vec::new(),
            index: Vec::new(),
            objects: BTreeMap::new(),
            stats: Stats::default(),
        };
        writer.start_block(BlockKind::Ref)?;
        Ok(writer)
    }

    /// The update indices the table covers. Set them before adding any record.
    pub fn set_limits(&mut self, min: u64, max: u64) -> Result<()> {
        if self.next_offset() > 0 || !self.last_key.is_empty() {
            return Err(Failure::Api);
        }
        self.min_update_index = min;
        self.max_update_index = max;
        Ok(())
    }

    /// Adds a ref. Names must increase, and refs come before logs.
    pub fn add_ref(&mut self, record: &RefRecord) -> Result<()> {
        if !(self.min_update_index..=self.max_update_index).contains(&record.update_index)
            || record.oids().iter().flatten().any(|oid| oid.kind() != self.hash)
            || record.name.contains(&0)
            || matches!(&record.value, RefValue::Symbolic(target) if target.contains(&0))
        {
            return Err(Failure::Api);
        }
        let mut stored = record.clone();
        stored.update_index -= self.min_update_index;
        self.add(&stored)?;
        if self.options.index_objects {
            let offset = self.next_offset();
            for oid in record.oids().into_iter().flatten() {
                let offsets = self.objects.entry(oid).or_default();
                if offsets.last() != Some(&offset) {
                    offsets.push(offset);
                }
            }
        }
        Ok(())
    }

    /// Adds a log entry. Names must increase, and the update indices of one name decrease. An
    /// entry may be older than the table's limits, because that is how one gets replaced.
    pub fn add_log(&mut self, record: &LogRecord) -> Result<()> {
        if record.name.is_empty() || record.name.contains(&0) {
            return Err(Failure::Api);
        }
        let LogValue::Update(update) = &record.value else { return self.add_log_verbatim(record) };
        if record.update_index > self.max_update_index
            || [update.old, update.new].iter().any(|oid| oid.kind() != self.hash)
        {
            return Err(Failure::Api);
        }
        if self.options.exact_log_message {
            return self.add_log_verbatim(record);
        }
        let mut update = update.clone();
        while update.message.last() == Some(&b'\n') {
            update.message.pop();
        }
        if update.message.contains(&b'\n') {
            return Err(Failure::Api);
        }
        update.message.push(b'\n');
        self.add_log_verbatim(&LogRecord { value: LogValue::Update(update), ..record.clone() })
    }

    fn add_log_verbatim(&mut self, record: &LogRecord) -> Result<()> {
        if self.block.as_ref().is_some_and(|block| block.kind() == BlockKind::Ref) {
            self.finish_section()?;
        }
        self.padding = 0;
        self.add(record)
    }

    pub fn finish(mut self) -> Result<Written> {
        self.finish_section()?;
        let is_empty = self.data.is_empty();
        let header = self.header();
        if is_empty {
            self.data = header.encode();
        }
        let stats = self.stats;
        let offsets = Offsets {
            ref_index: stats.refs.index_offset,
            obj: stats.objs.offset,
            object_id_length: stats.object_id_length,
            obj_index: stats.objs.index_offset,
            log: stats.logs.offset,
            log_index: stats.logs.index_offset,
        };
        self.data.extend_from_slice(&offsets.encode(&header));
        Ok(Written {
            data: self.data,
            stats,
            is_empty,
            min_update_index: self.min_update_index,
            max_update_index: self.max_update_index,
        })
    }

    fn header(&self) -> Header {
        Header {
            version: Version::of(self.hash),
            hash: self.hash,
            block_size: self.options.block_size,
            min_update_index: self.min_update_index,
            max_update_index: self.max_update_index,
        }
    }

    /// Where the next block goes, or the current one when it is still open.
    fn next_offset(&self) -> u64 {
        (self.data.len() + self.padding) as u64
    }

    fn start_block(&mut self, kind: BlockKind) -> Result<&mut BlockWriter> {
        let header = if self.next_offset() == 0 { Version::of(self.hash).header_length() } else { 0 };
        let block = BlockWriter::new(kind, header, self.options.block_size, self.options.restart_interval)?;
        Ok(self.block.insert(block))
    }

    fn add<T: Record>(&mut self, record: &T) -> Result<()> {
        let key = record.key();
        if self.last_key >= key {
            return Err(Failure::Api);
        }
        self.last_key = key;
        self.add_to_block(record)
    }

    fn add_to_block<T: Record>(&mut self, record: &T) -> Result<()> {
        let block = match &mut self.block {
            Some(block) => block,
            None => self.start_block(T::KIND)?,
        };
        match block.add(record) {
            Err(Failure::EntryTooBig) => {
                self.flush_block()?;
                self.start_block(T::KIND)?.add(record)
            }
            added => added,
        }
    }

    fn flush_block(&mut self) -> Result<()> {
        let Some(block) = self.block.take_if(|block| !block.is_empty()) else { return Ok(()) };
        let mut block = block.finish()?;
        let offset = self.next_offset();
        let stats = self.stats.of(block.kind);
        if stats.blocks == 0 {
            stats.offset = offset;
        }
        stats.blocks += 1;
        stats.entries += block.entries;
        stats.restarts += block.restarts;

        if offset == 0 {
            let header = self.header().encode();
            block.data[..header.len()].copy_from_slice(&header);
        }
        self.data.resize(self.data.len() + self.padding, 0);
        self.data.extend_from_slice(&block.data);
        self.padding = 0;
        if self.options.padded && block.kind != BlockKind::Log {
            let size = usize::try_from(self.options.block_size).map_err(|_| Failure::Api)?;
            self.padding = size.saturating_sub(block.data.len());
        }
        self.index.push(IndexRecord { last_key: block.last_key, offset });
        Ok(())
    }

    /// Ends the refs, with the index of their object ids, or the logs.
    fn finish_section(&mut self) -> Result<()> {
        let Some(block) = &self.block else { return Ok(()) };
        let kind = block.kind();
        self.finish_blocks(kind)?;
        if kind == BlockKind::Ref && self.options.index_objects && self.stats.refs.index_blocks > 0 {
            self.write_objects()?;
        }
        self.objects.clear();
        self.block = None;
        Ok(())
    }

    /// Writes the last block and the index. An index of many blocks gets an index itself, and
    /// the top level comes last.
    fn finish_blocks(&mut self, kind: BlockKind) -> Result<()> {
        let threshold = if self.options.padded { 3 } else { 1 };
        let index_blocks = self.stats.index.blocks;
        let (mut index_offset, mut index_levels) = (0, 0);
        self.flush_block()?;
        while self.index.len() > threshold {
            index_levels += 1;
            index_offset = self.next_offset();
            self.start_block(BlockKind::Index)?;
            self.last_key.clear();
            let below = std::mem::take(&mut self.index);
            let count = below.len();
            for record in below {
                self.add(&record)?;
            }
            self.flush_block()?;
            // Blocks too small for two entries would give every level as many blocks again.
            if self.index.len() >= count {
                return Err(Failure::EntryTooBig);
            }
        }
        self.index.clear();
        self.last_key.clear();
        let index_blocks = self.stats.index.blocks - index_blocks;
        let stats = self.stats.of(kind);
        stats.index_blocks = index_blocks;
        stats.index_offset = index_offset;
        stats.index_levels = index_levels;
        Ok(())
    }

    fn write_objects(&mut self) -> Result<()> {
        let objects = std::mem::take(&mut self.objects);
        let shared = objects.keys().zip(objects.keys().skip(1));
        let shared = shared.map(|(a, b)| codec::common_prefix(a.as_raw(), b.as_raw())).max();
        let length = shared.unwrap_or(0).max(1) + 1;
        // The footer has five bits for the length. The index is optional, so leave it out.
        let Some(stored) = u8::try_from(length).ok().filter(|&length| length <= Offsets::MAX_OBJECT_ID_LENGTH)
        else {
            return Ok(());
        };
        self.stats.object_id_length = stored;
        self.start_block(BlockKind::Obj)?;
        for (oid, offsets) in objects {
            let mut record = ObjRecord { prefix: oid.as_raw()[..length].to_vec(), offsets };
            match self.add_to_block(&record) {
                Err(Failure::EntryTooBig) => {
                    record.offsets.clear();
                    self.add_to_block(&record)?;
                }
                added => added?,
            }
        }
        self.finish_blocks(BlockKind::Obj)
    }
}
