//! The four kinds of record, and how each turns into a key and a value.

use super::codec::{Input, common_prefix, put_string, put_varint};
use super::{Failure, Result};
use crate::oid::{HashKind, Oid};

/// The type byte of a block. A block holds records of one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
    Ref,
    Log,
    Obj,
    Index,
}

impl BlockKind {
    pub(super) fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            b'r' => Some(Self::Ref),
            b'g' => Some(Self::Log),
            b'o' => Some(Self::Obj),
            b'i' => Some(Self::Index),
            _ => None,
        }
    }

    pub(super) fn byte(self) -> u8 {
        match self {
            Self::Ref => b'r',
            Self::Log => b'g',
            Self::Obj => b'o',
            Self::Index => b'i',
        }
    }
}

/// One entry of a block: a key, three bits beside the key, and a value.
pub trait Record: Clone + Sized {
    const KIND: BlockKind;

    /// What orders records within a table and across tables.
    fn key(&self) -> Vec<u8>;

    fn extra(&self) -> u8 {
        0
    }

    fn encode(&self, out: &mut Vec<u8>);

    /// Whether this hides the records of older tables that have the same key.
    fn is_deletion(&self) -> bool {
        false
    }

    #[doc(hidden)]
    fn decode(key: &[u8], extra: u8, value: &mut Value<'_>) -> Result<Self>;
}

/// The undecoded bytes that follow a key.
#[derive(Debug)]
pub struct Value<'a> {
    pub(super) input: Input<'a>,
    pub(super) hash: HashKind,
    /// What the update indices of ref records are relative to.
    pub(super) min_update_index: u64,
}

impl Value<'_> {
    fn oid(&mut self) -> Result<Oid> {
        Oid::from_raw(self.hash, self.input.take(self.hash.raw_len())?).ok_or(Failure::Format)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefValue {
    Deletion,
    Oid(Oid),
    /// An annotated tag and the object it finally points at.
    Peeled { value: Oid, target: Oid },
    Symbolic(Vec<u8>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefRecord {
    pub name: Vec<u8>,
    pub update_index: u64,
    pub value: RefValue,
}

impl RefRecord {
    /// The id the ref holds, and the peeled one.
    pub(super) fn oids(&self) -> [Option<Oid>; 2] {
        match self.value {
            RefValue::Oid(value) => [Some(value), None],
            RefValue::Peeled { value, target } => [Some(value), Some(target)],
            RefValue::Deletion | RefValue::Symbolic(_) => [None, None],
        }
    }
}

impl Record for RefRecord {
    const KIND: BlockKind = BlockKind::Ref;

    fn key(&self) -> Vec<u8> {
        self.name.clone()
    }

    fn extra(&self) -> u8 {
        match self.value {
            RefValue::Deletion => 0,
            RefValue::Oid(_) => 1,
            RefValue::Peeled { .. } => 2,
            RefValue::Symbolic(_) => 3,
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        put_varint(out, self.update_index);
        match &self.value {
            RefValue::Deletion => {}
            RefValue::Oid(oid) => out.extend_from_slice(oid.as_raw()),
            RefValue::Peeled { value, target } => {
                out.extend_from_slice(value.as_raw());
                out.extend_from_slice(target.as_raw());
            }
            RefValue::Symbolic(target) => put_string(out, target),
        }
    }

    fn is_deletion(&self) -> bool {
        self.value == RefValue::Deletion
    }

    fn decode(key: &[u8], extra: u8, value: &mut Value<'_>) -> Result<Self> {
        let update_index = value.input.varint()?.checked_add(value.min_update_index).ok_or(Failure::Format)?;
        let value = match extra {
            0 => RefValue::Deletion,
            1 => RefValue::Oid(value.oid()?),
            2 => RefValue::Peeled { value: value.oid()?, target: value.oid()? },
            3 => RefValue::Symbolic(without_nul(value.input.string()?)?.to_vec()),
            _ => return Err(Failure::Format),
        };
        Ok(Self { name: without_nul(key)?.to_vec(), update_index, value })
    }
}

/// Names end at a NUL in C and in log keys, so one that contains a NUL has two readings.
fn without_nul(name: &[u8]) -> Result<&[u8]> {
    if name.contains(&0) { Err(Failure::Format) } else { Ok(name) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogUpdate {
    pub old: Oid,
    pub new: Oid,
    pub name: Vec<u8>,
    pub email: Vec<u8>,
    pub time: u64,
    /// Minutes east of UTC.
    pub offset: i16,
    pub message: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogValue {
    Deletion,
    Update(LogUpdate),
}

/// Records of one ref are ordered from the newest update index to the oldest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    pub name: Vec<u8>,
    pub update_index: u64,
    pub value: LogValue,
}

const LOG_KEY_SUFFIX: usize = 9;

/// The key of the entry of `name` at `update_index`. `u64::MAX` comes before all of them.
pub fn log_key(name: &[u8], update_index: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(name.len() + LOG_KEY_SUFFIX);
    key.extend_from_slice(name);
    key.push(0);
    key.extend_from_slice(&(!update_index).to_be_bytes());
    key
}

impl Record for LogRecord {
    const KIND: BlockKind = BlockKind::Log;

    fn key(&self) -> Vec<u8> {
        log_key(&self.name, self.update_index)
    }

    fn extra(&self) -> u8 {
        u8::from(!self.is_deletion())
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let LogValue::Update(update) = &self.value else { return };
        out.extend_from_slice(update.old.as_raw());
        out.extend_from_slice(update.new.as_raw());
        put_string(out, &update.name);
        put_string(out, &update.email);
        put_varint(out, update.time);
        out.extend_from_slice(&update.offset.to_be_bytes());
        put_string(out, &update.message);
    }

    fn is_deletion(&self) -> bool {
        self.value == LogValue::Deletion
    }

    fn decode(key: &[u8], extra: u8, value: &mut Value<'_>) -> Result<Self> {
        let (rest, inverted) = key.split_last_chunk().ok_or(Failure::Format)?;
        let name = rest.strip_suffix(&[0]).filter(|name| !name.is_empty()).ok_or(Failure::Format)?;
        let value = match extra {
            0 => LogValue::Deletion,
            1 => LogValue::Update(LogUpdate {
                old: value.oid()?,
                new: value.oid()?,
                name: value.input.string()?.to_vec(),
                email: value.input.string()?.to_vec(),
                time: value.input.varint()?,
                offset: i16::from_be_bytes(value.input.array()?),
                message: value.input.string()?.to_vec(),
            }),
            _ => return Err(Failure::Format),
        };
        Ok(Self { name: without_nul(name)?.to_vec(), update_index: !u64::from_be_bytes(*inverted), value })
    }
}

/// Which ref blocks mention the ids that start with `prefix`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjRecord {
    pub prefix: Vec<u8>,
    /// Empty when the list did not fit into a block: then any ref block may.
    pub offsets: Vec<u64>,
}

impl Record for ObjRecord {
    const KIND: BlockKind = BlockKind::Obj;

    fn key(&self) -> Vec<u8> {
        self.prefix.clone()
    }

    fn extra(&self) -> u8 {
        u8::try_from(self.offsets.len()).ok().filter(|&count| count < 8).unwrap_or(0)
    }

    fn encode(&self, out: &mut Vec<u8>) {
        if self.extra() == 0 {
            put_varint(out, self.offsets.len() as u64);
        }
        let mut last = 0;
        for &offset in &self.offsets {
            put_varint(out, offset - last);
            last = offset;
        }
    }

    fn decode(key: &[u8], extra: u8, value: &mut Value<'_>) -> Result<Self> {
        let count = if extra == 0 { value.input.varint()? } else { u64::from(extra) };
        // Each offset takes a byte or more, which bounds the allocation by the block.
        if count > value.input.0.len() as u64 {
            return Err(Failure::Format);
        }
        let mut offsets = Vec::new();
        let mut last = 0u64;
        for _ in 0..count {
            last = last.checked_add(value.input.varint()?).ok_or(Failure::Format)?;
            offsets.push(last);
        }
        Ok(Self { prefix: key.to_vec(), offsets })
    }
}

/// The last key of a block and where that block starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexRecord {
    pub last_key: Vec<u8>,
    pub offset: u64,
}

impl Record for IndexRecord {
    const KIND: BlockKind = BlockKind::Index;

    fn key(&self) -> Vec<u8> {
        self.last_key.clone()
    }

    fn encode(&self, out: &mut Vec<u8>) {
        put_varint(out, self.offset);
    }

    fn decode(key: &[u8], _: u8, value: &mut Value<'_>) -> Result<Self> {
        Ok(Self { last_key: key.to_vec(), offset: value.input.varint()? })
    }
}

/// Appends `key` without the prefix it shares with `previous`. Returns that prefix's length.
pub(super) fn put_key(out: &mut Vec<u8>, previous: &[u8], key: &[u8], extra: u8) -> usize {
    let shared = common_prefix(previous, key);
    put_varint(out, shared as u64);
    put_varint(out, ((key.len() - shared) as u64) << 3 | u64::from(extra));
    out.extend_from_slice(&key[shared..]);
    shared
}

/// The length of the shared prefix, the rest of the key, and the extra bits.
pub(super) fn split_key<'a>(input: &mut Input<'a>) -> Result<(usize, &'a [u8], u8)> {
    let shared = usize::try_from(input.varint()?).map_err(|_| Failure::Format)?;
    let packed = input.varint()?;
    let suffix = input.take(usize::try_from(packed >> 3).map_err(|_| Failure::Format)?)?;
    Ok((shared, suffix, packed.to_le_bytes()[0] & 7))
}

/// Replaces `key`, which holds the previous key, by the next one. Returns the extra bits.
pub(super) fn read_key(input: &mut Input<'_>, key: &mut Vec<u8>) -> Result<u8> {
    let (shared, suffix, extra) = split_key(input)?;
    if shared > key.len() || shared + suffix.len() == 0 {
        return Err(Failure::Format);
    }
    key.truncate(shared);
    key.extend_from_slice(suffix);
    Ok(extra)
}
