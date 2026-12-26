//! `error:`, `warning:` and `unlink_or_warn` lines that rerere writes to standard error.

use std::io::Write;
use std::path::Path;

use crate::ctype;
use crate::error::errno_text;

fn write_line(err: &mut dyn Write, prefix: &[u8], parts: &[&[u8]], suffix: Option<&str>) {
    let mut text = parts.concat();
    if let Some(suffix) = suffix {
        text.extend_from_slice(suffix.as_bytes());
    }
    let _ = err.write_all(prefix);
    let _ = err.write_all(&ctype::without_controls(&text));
    let _ = err.write_all(b"\n");
}

pub(crate) fn error(err: &mut dyn Write, parts: &[&[u8]]) {
    write_line(err, b"error: ", parts, None);
}

pub(crate) fn error_errno(err: &mut dyn Write, parts: &[&[u8]], error: &std::io::Error) {
    let reason = errno_text(error);
    write_line(err, b"error: ", parts, Some(&format!(": {reason}")));
}

pub(crate) fn warning(err: &mut dyn Write, parts: &[&[u8]]) {
    write_line(err, b"warning: ", parts, None);
}

pub(crate) fn warning_errno(err: &mut dyn Write, parts: &[&[u8]], error: &std::io::Error) {
    let reason = errno_text(error);
    write_line(err, b"warning: ", parts, Some(&format!(": {reason}")));
}

/// Removes a path, warning only when it exists and cannot be removed. Upstream `unlink_or_warn`.
pub(crate) fn unlink_or_warn(path: &Path, display: &[u8], err: &mut dyn Write) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => warning_errno(err, &[b"unable to unlink '", display, b"'"], &error),
    }
}
