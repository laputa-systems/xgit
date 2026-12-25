//! The `REUC` extension: the stages of conflicts that were resolved, so that they can be
//! brought back.

use std::collections::BTreeMap;

use super::{AddOptions, Entry, Index, Settings, Stage, entry_mode, verify_path};
use crate::error::message;
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

pub(super) type Records = BTreeMap<Vec<u8>, Record>;

/// What stages 1 to 3 held when a conflict was resolved. The mode bits are kept as stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Record {
    stages: [Option<(u32, Oid)>; 3],
}

impl Record {
    /// The mode bits and id that `stage` held, or `None` when it had no entry.
    pub fn stage(&self, stage: Stage) -> Option<(u32, Oid)> {
        let at = match stage {
            Stage::Base => 0,
            Stage::Ours => 1,
            Stage::Theirs => 2,
            Stage::Merged => return None,
        };
        self.stages[at]
    }
}

/// Upstream `resolve_undo_read`. `None` for malformed content.
pub(super) fn parse(data: &[u8], hash: HashKind) -> Option<Records> {
    let mut records = Records::new();
    let mut rest = data;
    while !rest.is_empty() {
        let path;
        (path, rest) = field(rest)?;
        let mut modes = [0_u32; 3];
        for mode in &mut modes {
            let text;
            (text, rest) = field(rest)?;
            *mode = octal(text)?;
        }
        let mut record = Record::default();
        for (stage, mode) in record.stages.iter_mut().zip(modes) {
            if mode != 0 {
                let (raw, tail) = rest.split_at_checked(hash.raw_len())?;
                *stage = Some((mode, Oid::from_raw(hash, raw)?));
                rest = tail;
            }
        }
        records.insert(path.to_vec(), record);
    }
    Some(records)
}

/// A field that ends in NUL and is not the last thing in the extension.
fn field(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = data.iter().position(|&byte| byte == 0)?;
    let rest = &data[end + 1..];
    (!rest.is_empty()).then_some((&data[..end], rest))
}

fn octal(text: &[u8]) -> Option<u32> {
    let is_octal = !text.is_empty() && text.iter().all(|digit| matches!(digit, b'0'..=b'7'));
    u32::from_str_radix(std::str::from_utf8(text).ok().filter(|_| is_octal)?, 8).ok()
}

/// Upstream `resolve_undo_write`.
pub(super) fn encode(records: &Records) -> Vec<u8> {
    let mut out = Vec::new();
    for (path, record) in records {
        out.extend_from_slice(path);
        out.push(0);
        for stage in record.stages {
            out.extend_from_slice(format!("{:o}\0", stage.map_or(0, |(mode, _)| mode)).as_bytes());
        }
        for (_, oid) in record.stages.iter().flatten() {
            out.extend_from_slice(oid.as_raw());
        }
    }
    out
}

impl Index {
    /// Remembers an entry of a conflict that is going away. Upstream `record_resolve_undo`.
    pub(super) fn record_resolved(&mut self, entry: &Entry) {
        let Some(at) = Stage::UNMERGED.iter().position(|&stage| stage == entry.stage) else { return };
        let records = self.resolve_undo.get_or_insert_default();
        let record = records.entry(entry.path.clone()).or_default();
        record.stages[at] = Some((entry.mode.bits().into(), entry.oid));
    }

    /// Forgets every resolved conflict.
    pub fn clear_resolve_undo(&mut self) {
        self.changed |= self.resolve_undo.take().is_some();
    }

    /// Brings back the conflict that was resolved at `path`; without a record, does nothing.
    /// Upstream `unmerge_index_entry`.
    pub fn unmerge(&mut self, path: &[u8], settings: &Settings, notices: &Notices) -> Result<()> {
        let Some(record) = self.resolve_undo.as_mut().and_then(|records| records.remove(path)) else {
            return Ok(());
        };
        match self.position(path, Stage::Merged) {
            Ok(at) => self.remove_at(at),
            Err(at) if self.entries.get(at).is_some_and(|entry| entry.path == path) => return Ok(()),
            Err(_) => {}
        }
        for (stage, held) in Stage::UNMERGED.into_iter().zip(record.stages) {
            let Some((bits, oid)) = held else { continue };
            if !verify_path(path, bits, settings) {
                return Err(Error::failed(message([&"invalid path '" as _, &path as _, &"'" as _])));
            }
            let entry = Entry::new(path.to_vec(), stage, entry_mode(bits), oid);
            match self.add(entry, AddOptions { add: true, replace: false }, settings) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error @ Error::Failed { .. }) => notices.report(error),
                Err(error) => return Err(error),
            }
            return Err(Error::failed(message([&"cannot unmerge '" as _, &path as _, &"'" as _])));
        }
        Ok(())
    }
}
