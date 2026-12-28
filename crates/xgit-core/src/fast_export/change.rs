//! Blobs and `show_filemodify` of `git fast-export`, ported from upstream
//! `builtin/fast-export.c`.

use std::collections::BTreeSet;

use crate::diff::{FilePair, STATUS_ADDED, STATUS_COPIED, STATUS_DELETED, STATUS_MODIFIED, STATUS_RENAMED, STATUS_TYPE_CHANGED};
use crate::object::ObjectKind;
use crate::odb::ReadError;
use crate::oid::Oid;
use crate::quote;
use crate::{Error, Result};

use super::{Engine, GITLINK_MASK, GITLINK_MODE};

/// Upstream `print_path_1`: C-style quoting when needed, plain double quotes around a path
/// that has a space, and raw bytes otherwise.
pub(super) fn path_bytes(path: &[u8], quote_path: bool) -> Vec<u8> {
    let mut quoted = Vec::new();
    quote::quote_c_style(path, quote_path, &mut quoted);
    if quoted.first() == Some(&b'"') {
        return quoted;
    }
    if path.contains(&b' ') {
        let mut out = Vec::with_capacity(quoted.len() + 2);
        out.push(b'"');
        out.extend_from_slice(&quoted);
        out.push(b'"');
        out
    } else {
        quoted
    }
}

fn depth_first(a: &FilePair, b: &FilePair) -> std::cmp::Ordering {
    let name_a: &[u8] = if a.one.is_valid() { &a.one.path } else { &a.two.path };
    let name_b: &[u8] = if b.one.is_valid() { &b.one.path } else { &b.two.path };
    let len = name_a.len().min(name_b.len());
    match name_a[..len].cmp(&name_b[..len]) {
        std::cmp::Ordering::Equal => {}
        other => return other,
    }
    match name_b.len().cmp(&name_a.len()) {
        std::cmp::Ordering::Equal => {}
        other => return other,
    }
    (a.status == STATUS_RENAMED).cmp(&(b.status == STATUS_RENAMED))
}

impl Engine<'_> {
    pub(super) fn write(&mut self, bytes: &[u8]) -> Result<()> {
        match self.out.write_all(bytes) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Err(Error::ClosedOutput),
            Err(error) => Err(Error::io("cannot write to", std::path::Path::new("standard output"), &error)),
        }
    }

    pub(super) fn warn(&mut self, text: &[u8]) -> Result<()> {
        let mut line = b"warning: ".to_vec();
        line.extend_from_slice(text);
        line.push(b'\n');
        self.err
            .write_all(&line)
            .map_err(|error| Error::io("cannot write to", std::path::Path::new("standard error"), &error))
    }

    pub(super) fn show_progress(&mut self) -> Result<()> {
        if self.options.progress == 0 {
            return Ok(());
        }
        self.progress_counter += 1;
        if self.progress_counter % self.options.progress == 0 {
            let line = format!("progress {} objects\n", self.progress_counter);
            self.write(line.as_bytes())?;
        }
        Ok(())
    }

    /// Upstream `mark_next_object`.
    pub(super) fn mark_next_object(&mut self, oid: Oid) -> u32 {
        self.last_idnum += 1;
        let mark = self.last_idnum;
        self.marks.insert(oid, mark);
        mark
    }

    /// Upstream `export_blob`.
    pub(super) fn export_blob(&mut self, oid: &Oid) -> Result<()> {
        if self.options.no_data || oid.is_null() || self.exported_blobs.contains(oid) {
            return Ok(());
        }
        let data = if self.options.anonymize {
            self.anonymizer.blob()
        } else {
            let object = match self.odb.read_verified(oid) {
                Ok(Some(object)) => object,
                Ok(None) => return Err(Error::fatal(format!("could not read blob {oid}"))),
                Err(ReadError::Corrupt(text)) if text.starts_with(b"hash mismatch") => {
                    return Err(Error::fatal(format!("oid mismatch in blob {oid}")));
                }
                Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                Err(ReadError::Failed(error)) => return Err(error),
            };
            if object.kind != ObjectKind::Blob {
                return Err(Error::fatal(format!("could not read blob {oid}")));
            }
            object.data
        };
        self.exported_blobs.insert(*oid);
        let mark = self.mark_next_object(*oid);
        let mut head = Vec::new();
        head.extend_from_slice(b"blob\nmark :");
        head.extend_from_slice(mark.to_string().as_bytes());
        head.push(b'\n');
        if self.options.show_original_ids {
            head.extend_from_slice(b"original-oid ");
            head.extend_from_slice(oid.to_string().as_bytes());
            head.push(b'\n');
        }
        head.extend_from_slice(b"data ");
        head.extend_from_slice(data.len().to_string().as_bytes());
        head.push(b'\n');
        self.write(&head)?;
        self.write(&data)?;
        self.write(b"\n")?;
        self.show_progress()
    }

    fn shown_path(&mut self, path: &[u8]) -> Vec<u8> {
        let quote_path = self.quote_path;
        if self.options.anonymize {
            let shown = self.anonymizer.path(path);
            path_bytes(&shown, quote_path)
        } else {
            path_bytes(path, quote_path)
        }
    }

    /// Upstream `show_filemodify`, called with the pairs of one commit after diffcore.
    pub(super) fn show_filemodify(&mut self, pairs: &mut [FilePair]) -> Result<()> {
        pairs.sort_by(depth_first);
        let mut changed: BTreeSet<Vec<u8>> = BTreeSet::new();
        for index in 0..pairs.len() {
            let status = pairs[index].status;
            let one_path = pairs[index].one.path.clone();
            let one_oid = pairs[index].one.oid;
            let one_mode = pairs[index].one.mode;
            let two_path = pairs[index].two.path.clone();
            let two_oid = pairs[index].two.oid;
            let two_mode = pairs[index].two.mode;
            match status {
                STATUS_DELETED => {
                    let mut line = b"D ".to_vec();
                    let shown = self.shown_path(&two_path);
                    line.extend_from_slice(&shown);
                    line.push(b'\n');
                    self.write(&line)?;
                    changed.insert(two_path);
                }
                STATUS_COPIED | STATUS_RENAMED => {
                    let mut emit_change = true;
                    if !changed.contains(&one_path) {
                        let mut line = Vec::new();
                        line.push(status);
                        line.push(b' ');
                        let shown_one = self.shown_path(&one_path);
                        line.extend_from_slice(&shown_one);
                        line.push(b' ');
                        let shown_two = self.shown_path(&two_path);
                        line.extend_from_slice(&shown_two);
                        line.push(b'\n');
                        self.write(&line)?;
                        changed.insert(two_path.clone());
                        if one_oid == two_oid && one_mode == two_mode {
                            emit_change = false;
                        }
                    }
                    if emit_change {
                        self.write_modified(two_mode, two_oid, &two_path)?;
                        changed.insert(two_path);
                    }
                }
                STATUS_TYPE_CHANGED | STATUS_MODIFIED | STATUS_ADDED => {
                    self.write_modified(two_mode, two_oid, &two_path)?;
                    changed.insert(two_path);
                }
                other => {
                    return Err(Error::fatal(format!(
                        "unexpected comparison status '{}' for {}, {}",
                        other as char,
                        if one_path.is_empty() { "none".to_owned() } else { String::from_utf8_lossy(&one_path).into_owned() },
                        if two_path.is_empty() { "none".to_owned() } else { String::from_utf8_lossy(&two_path).into_owned() },
                    )));
                }
            }
        }
        Ok(())
    }

    fn write_modified(&mut self, mode: u16, oid: Oid, path: &[u8]) -> Result<()> {
        let mut line = Vec::new();
        line.extend_from_slice(b"M ");
        line.extend_from_slice(format!("{:06o}", u32::from(mode)).as_bytes());
        line.push(b' ');
        if self.options.no_data || mode & GITLINK_MASK == GITLINK_MODE {
            if self.options.anonymize {
                let shown = self.anonymizer.oid(&oid);
                line.extend_from_slice(&shown);
            } else {
                line.extend_from_slice(oid.to_string().as_bytes());
            }
        } else {
            let mark = self.marks.get(&oid).copied().unwrap_or(0);
            line.push(b':');
            line.extend_from_slice(mark.to_string().as_bytes());
        }
        line.push(b' ');
        let shown_path = self.shown_path(path);
        line.extend_from_slice(&shown_path);
        line.push(b'\n');
        self.write(&line)
    }
}
