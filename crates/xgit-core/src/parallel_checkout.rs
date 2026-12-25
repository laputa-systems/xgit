//! Parallel checkout and the checkout--worker protocol.
//!
//! Ported from upstream `parallel-checkout.c`, `parallel-checkout.h` and
//! `builtin/checkout--worker.c`.

mod protocol;

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use crate::attributes::Sources;
use crate::convert::{CheckoutMetadata, Converter};
use crate::error::{errno_text, message};
use crate::object::ObjectKind;
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::pktline;
use crate::repository::Repository;
use crate::trace2;
use crate::{Error, Result};

#[doc(inline)]
pub use protocol::{RESULT_BASE_SIZE, RESULT_SIZE, STAT_SIZE};

/// Upstream `enum convert_crlf_action`: what the parent decided to do with line endings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrlfAction {
    Undefined,
    Binary,
    Text,
    TextInput,
    TextCrlf,
    Auto,
    AutoInput,
    AutoCrlf,
}

impl CrlfAction {
    fn from_wire(value: u32) -> Option<Self> {
        Some(match value {
            0 => Self::Undefined,
            1 => Self::Binary,
            2 => Self::Text,
            3 => Self::TextInput,
            4 => Self::TextCrlf,
            5 => Self::Auto,
            6 => Self::AutoInput,
            7 => Self::AutoCrlf,
            _ => return None,
        })
    }
}

/// Where an item of the parallel checkout queue stands, as the worker reports it. Upstream
/// `enum pc_item_status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum PcItemStatus {
    Pending = 0,
    Written = 1,
    Collided = 2,
    Failed = 3,
}

/// One entry of the queue: what the parent sends and what the worker fills in.
#[derive(Clone, Debug)]
pub struct Item {
    /// Position in the parent's queue.
    pub id: usize,
    /// The blob to write.
    pub oid: Oid,
    /// The index mode, with its type and permission bits.
    pub ce_mode: u32,
    /// What the parent decided about line endings.
    pub crlf_action: CrlfAction,
    /// Whether `$Id$` is expanded.
    pub ident: bool,
    /// `working-tree-encoding`, absent when none is set.
    pub working_tree_encoding: Option<Vec<u8>>,
    /// Path from the worktree root.
    pub name: Vec<u8>,
    /// What the worker did with the item.
    pub status: PcItemStatus,
    /// The written file's `struct stat`, when [`PcItemStatus::Written`].
    pub stat: Option<Vec<u8>>,
}

/// The part of upstream `struct checkout` that writing a worker item reads.
#[derive(Clone, Debug, Default)]
pub struct WorkerState {
    pub base_dir: Vec<u8>,
    pub refresh_cache: bool,
}

/// Runs the worker dialogue on one stream pair: reads items until a flush, writes each one,
/// answers every item as it is done, and ends with a flush. Upstream `worker_loop`.
pub fn worker_loop<I: Read + ?Sized, O: Write + ?Sized>(
    mut input: &mut I,
    mut output: &mut O,
    state: &WorkerState,
    repository: &Repository,
    odb: &Odb,
    converter: &Converter,
) -> Result<()> {
    let mut items: Vec<Item> = Vec::new();
    loop {
        match pktline::read(&mut input) {
            Ok(pktline::Packet::Data(data)) => items.push(protocol::parse_item(&data)?),
            Ok(pktline::Packet::Flush | pktline::Packet::Delim | pktline::Packet::ResponseEnd) => break,
            Err(error) => {
                return Err(Error::fatal(message([
                    &"BUG: checkout worker packet_read() failed: " as _,
                    &error.message() as _,
                ])));
            }
        }
    }
    for item in &mut items {
        write_pc_item(item, state, repository, odb, converter)?;
        let payload = protocol::result_payload(item.id, item.status, item.stat.as_deref())?;
        pktline::write(&mut output, &payload).map_err(|error| Error::fatal(error.message()))?;
        write_flush_now(&mut output)?;
    }
    pktline::write_flush(&mut output).map_err(|error| Error::fatal(format!("write failure on standard output: {}", errno_text(&error))))?;
    write_flush_now(output)
}

fn write_flush_now<O: Write + ?Sized>(output: &mut O) -> Result<()> {
    output
        .flush()
        .map_err(|error| Error::fatal(format!("write failure on standard output: {}", errno_text(&error))))
}

/// Writes one checked-out entry the way a worker does. Upstream `write_pc_item`.
pub fn write_pc_item(
    item: &mut Item,
    state: &WorkerState,
    repository: &Repository,
    odb: &Odb,
    converter: &Converter,
) -> Result<()> {
    item.status = PcItemStatus::Pending;
    let mode = if item.ce_mode & 0o100 != 0 { 0o777 } else { 0o666 };
    let mut path = Vec::with_capacity(state.base_dir.len() + item.name.len());
    path.extend_from_slice(&state.base_dir);
    path.extend_from_slice(&item.name);

    if let Some(separator) = path.iter().rposition(|&byte| byte == b'/')
        && !has_dirs_only_path(&path, separator, state.base_dir.len())
    {
        item.status = PcItemStatus::Collided;
        trace2::data("pcheckout", None, "collision/dirname", &path);
        return Ok(());
    }

    let opened = OpenOptions::new().write(true).create_new(true).mode(mode).open(Path::new(os_str(&path)));
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if matches!(error.raw_os_error(), Some(libc::EEXIST) | Some(libc::EISDIR)) => {
            item.status = PcItemStatus::Collided;
            trace2::data("pcheckout", None, "collision/basename", &path);
            return Ok(());
        }
        Err(error) => {
            odb.notices()
                .error(message([&"failed to open file '" as _, &path as _, &"': " as _, &errno_text(&error) as _]));
            item.status = PcItemStatus::Failed;
            return Ok(());
        }
    };

    let Some(blob) = read_blob(item, odb) else {
        drop(file);
        let _ = fs::remove_file(Path::new(os_str(&path)));
        item.status = PcItemStatus::Failed;
        return Ok(());
    };
    let sources = Sources { repository: Some(repository), odb: Some(odb), index: None };
    let data = match converter.convert_to_worktree(sources, &item.name, blob, &CheckoutMetadata::default()) {
        Ok(data) => data,
        Err(error) => {
            let reason = match error {
                Error::Fatal(text) | Error::Failed { message: text, .. } | Error::Unsupported(text) => text,
                other => format!("exit status {}", other.status()).into_bytes(),
            };
            odb.notices().error(message([
                &"unable to convert file '" as _,
                &path as _,
                &"': " as _,
                &reason as _,
            ]));
            drop(file);
            let _ = fs::remove_file(Path::new(os_str(&path)));
            item.status = PcItemStatus::Failed;
            return Ok(());
        }
    };
    if let Err(error) = file.write_all(&data) {
        let _ = error;
        odb.notices().error(message([&"unable to write file '" as _, &path as _, &"'" as _]));
        drop(file);
        let _ = fs::remove_file(Path::new(os_str(&path)));
        item.status = PcItemStatus::Failed;
        return Ok(());
    }
    let fstat = if state.refresh_cache && state.base_dir.is_empty() { file.metadata().ok() } else { None };
    drop(file);

    let meta = match fstat {
        Some(meta) => Some(meta),
        None if state.refresh_cache => match fs::symlink_metadata(Path::new(os_str(&path))) {
            Ok(meta) => Some(meta),
            Err(error) => {
                odb.notices().error(message([
                    &"unable to stat just-written file '" as _,
                    &path as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ]));
                item.status = PcItemStatus::Failed;
                return Ok(());
            }
        },
        None => None,
    };
    item.stat = Some(meta.map_or_else(|| vec![0; STAT_SIZE], |meta| protocol::encode_stat(&meta)));
    item.status = PcItemStatus::Written;
    Ok(())
}

fn read_blob(item: &Item, odb: &Odb) -> Option<Vec<u8>> {
    match odb.read(&item.oid) {
        Ok(Some(object)) if object.kind == ObjectKind::Blob => Some(object.data),
        Ok(_) | Err(ReadError::Corrupt(_)) => {
            report_cannot_read(item, odb);
            None
        }
        Err(ReadError::Failed(_)) => {
            report_cannot_read(item, odb);
            None
        }
    }
}

fn report_cannot_read(item: &Item, odb: &Odb) {
    let hex = item.oid.to_string();
    odb.notices().error(message([
        &"cannot read object " as _,
        &hex.as_str() as _,
        &" '" as _,
        &item.name as _,
        &"'" as _,
    ]));
}

fn os_str(bytes: &[u8]) -> &OsStr {
    OsStr::from_bytes(bytes)
}

/// Whether all components of `name[..len]` exist as directories. The first `prefix_len` bytes
/// are checked with `stat`, the rest with `lstat`. Upstream `has_dirs_only_path`.
fn has_dirs_only_path(name: &[u8], len: usize, prefix_len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let mut match_len = 0_usize;
    while match_len < len {
        loop {
            match_len += 1;
            if !(match_len < len && name[match_len] != b'/') {
                break;
            }
        }
        let component = &name[..match_len];
        let meta = if match_len <= prefix_len {
            fs::metadata(Path::new(os_str(component)))
        } else {
            fs::symlink_metadata(Path::new(os_str(component)))
        };
        match meta {
            Ok(meta) if meta.is_dir() => {
                if match_len >= len {
                    return true;
                }
            }
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directories_check_every_component() {
        assert!(has_dirs_only_path(b"", 0, 0));
        let absent = b"/nonexistent-for-xgit-check";
        assert!(!has_dirs_only_path(absent, absent.len(), 0));
    }

    #[test]
    fn result_base_has_the_fields_before_stat() {
        assert_eq!(RESULT_BASE_SIZE % 8, 0);
        assert_eq!(RESULT_SIZE, RESULT_BASE_SIZE + STAT_SIZE);
    }
}
