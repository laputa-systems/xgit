//! Reftables: refs and reflogs in a stack of sorted, immutable tables.
//!
//! The format is upstream `Documentation/technical/reftable.adoc`, in version 1 (SHA-1) and
//! version 2 (either hash). A [`Stack`] is a directory of tables and the list of those in
//! use. An update adds a [`Table`] on top, and compaction merges neighbours again.
//!
//! Adapted from the `reftable` library in Git, which is under the BSD license in the file
//! `LICENSE` next to this one.
//!
//! Tables may come from anywhere, so a damaged one is a [`Failure`], never a panic, and
//! no length in it is trusted before the bytes behind it are known to exist.

mod block;
mod codec;
mod merged;
mod record;
mod stack;
mod table;
mod writer;

#[cfg(test)]
mod tests;

use std::fmt;

#[doc(inline)]
pub use block::{Block, BlockIter};
#[doc(inline)]
pub use merged::{Merged, MergedIter};
#[doc(inline)]
pub use record::{
    BlockKind, IndexRecord, LogRecord, LogUpdate, LogValue, ObjRecord, Record, RefRecord, RefValue, Value, log_key,
};
#[doc(inline)]
pub use stack::{Addition, CompactionStats, LogExpiry, Segment, Stack, suggest_compaction};
#[doc(inline)]
pub use table::{Blocks, Table, TableIter};
#[doc(inline)]
pub use writer::{BlockStats, Stats, WriteOptions, Writer, Written};

/// Why an operation on reftables did not work. The text is upstream `reftable_error_str`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Io,
    /// Not a table, or a damaged one.
    Format,
    /// `tables.list` names a table that is not there.
    NotExist,
    /// Another process holds the lock.
    Locked,
    /// The caller broke a rule, such as the order of records.
    Api,
    Zlib,
    /// A record does not fit into a block.
    EntryTooBig,
    /// The stack changed since it was read.
    Outdated,
}

pub type Result<T, E = Failure> = std::result::Result<T, E>;

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Io => "I/O error",
            Self::Format => "corrupt reftable file",
            Self::NotExist => "file does not exist",
            Self::Locked => "data is locked",
            Self::Api => "misuse of the reftable API",
            Self::Zlib => "zlib failure",
            Self::EntryTooBig => "entry too large",
            Self::Outdated => "data concurrently modified",
        })
    }
}

impl std::error::Error for Failure {}
