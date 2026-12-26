//! Temporary files and child processes for the signing programs.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::odb::Notices;
use crate::run_command::{ChildProcess, Stream};
use crate::tempfile;

/// A file in `$TMPDIR` that is removed when it is dropped or a signal arrives.
pub(crate) struct TempFile {
    path: PathBuf,
}

impl TempFile {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn argument(&self) -> OsString {
        self.path.as_os_str().to_os_string()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let path = self.path.clone();
        let _ = crate::interrupt::finish_temporary(&path, || std::fs::remove_file(&path));
    }
}

/// Creates a private file in `$TMPDIR`, named after `prefix` with a random suffix.
/// Upstream `mks_tempfile_t`.
pub(crate) fn create_temp(environment: &Environment, prefix: &[u8]) -> std::io::Result<(TempFile, File)> {
    let tmpdir: &[u8] = environment.get("TMPDIR").map_or(b"/tmp".as_slice(), OsStr::as_bytes);
    let mut name = Vec::with_capacity(tmpdir.len() + 1 + prefix.len());
    name.extend_from_slice(tmpdir);
    name.push(b'/');
    name.extend_from_slice(prefix);
    let (bytes, file) = tempfile::create(&name)?;
    let path = PathBuf::from(OsString::from_vec(bytes));
    let _ = crate::interrupt::create_temporary(&path, || Ok(()));
    Ok((TempFile { path }, file))
}

/// Why creating or writing a temporary file failed, worded as upstream `error_errno`.
pub(crate) fn temp_create_failed(notices: &Notices, error: &std::io::Error) {
    notices.error(crate::error::message([
        &"could not create temporary file: " as _,
        &crate::error::errno_text(error) as _,
    ]));
}

pub(crate) fn temp_write_failed(notices: &Notices, what: &str, path: &Path, error: &std::io::Error) {
    notices.error(crate::error::message([
        &what.as_bytes() as _,
        &" '" as _,
        &path as _,
        &"': " as _,
        &crate::error::errno_text(error) as _,
    ]));
}

pub(crate) fn write_temp(
    environment: &Environment,
    prefix: &[u8],
    data: &[u8],
    what: &str,
    notices: &Notices,
) -> Option<TempFile> {
    let (temp, mut file) = match create_temp(environment, prefix) {
        Ok(created) => created,
        Err(error) => {
            temp_create_failed(notices, &error);
            return None;
        }
    };
    if let Err(error) = file.write_all(data) {
        temp_write_failed(notices, what, temp.path(), &error);
        return None;
    }
    drop(file);
    Some(temp)
}

/// What one child wrote, and how it ended.
pub(crate) struct Captured {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Runs a program with its standard streams as pipes, feeds `input` if given, and collects
/// both outputs while it runs so neither pipe can fill. Upstream `pipe_command`.
pub(crate) fn capture(
    environment: &Environment,
    arguments: Vec<OsString>,
    input: Option<&[u8]>,
    notices: &Notices,
) -> Captured {
    let mut child = ChildProcess::new(environment, arguments);
    child.stdin = if input.is_some() { Stream::Pipe } else { Stream::Null };
    child.stdout = Stream::Pipe;
    child.stderr = Stream::Pipe;
    let Ok(mut running) = child.start(notices) else {
        return Captured { status: -1, stdout: Vec::new(), stderr: Vec::new() };
    };
    let stdin = running.stdin.take();
    let stdout = running.stdout.take();
    let stderr = running.stderr.take();
    let input = input.unwrap_or_default();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let (out_ref, err_ref) = (&mut out, &mut err);
    std::thread::scope(|scope| {
        let writer = stdin.map(|mut pipe| {
            scope.spawn(move || {
                let _ = pipe.write_all(input);
            })
        });
        let out_reader = stdout.map(|mut pipe| {
            scope.spawn(move || {
                let _ = pipe.read_to_end(out_ref);
            })
        });
        let err_reader = stderr.map(|mut pipe| {
            scope.spawn(move || {
                let _ = pipe.read_to_end(err_ref);
            })
        });
        if let Some(handle) = writer {
            let _ = handle.join();
        }
        if let Some(handle) = out_reader {
            let _ = handle.join();
        }
        if let Some(handle) = err_reader {
            let _ = handle.join();
        }
    });
    let status = running.finish();
    Captured { status, stdout: out, stderr: err }
}

/// Drops CR before LF from `signature[offset..]`. Upstream `strip_cr_before_lf`.
pub(crate) fn strip_cr_before_lf(signature: &mut Vec<u8>, offset: usize) {
    let mut write = offset;
    let mut read = offset;
    while read < signature.len() {
        if signature[read] == b'\r'
            && read + 1 < signature.len()
            && signature[read + 1] == b'\n'
        {
            read += 1;
            continue;
        }
        signature[write] = signature[read];
        write += 1;
        read += 1;
    }
    signature.truncate(write);
}

/// Whether `subject` occurs after a newline or at the very start of `data`.
pub(crate) fn has_status_line(data: &[u8], needle: &[u8]) -> bool {
    let mut at = 0usize;
    while let Some(found) = find(&data[at..], needle) {
        let position = at + found;
        if position == 0 || data[position - 1] == b'\n' {
            return true;
        }
        at = position + 1;
    }
    false
}

pub(crate) fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

pub(crate) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    find(haystack, needle).is_some()
}
