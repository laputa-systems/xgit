//! Marks files of `git fast-export`: the reader and writer of `--import-marks`,
//! `--import-marks-if-exists` and `--export-marks`. Ported from upstream
//! `builtin/fast-export.c`.

use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::lockfile::{Lock, LockOptions};
use crate::odb::{Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::{Error, Result};

/// Reads a marks file. Every line is `:<mark> <oid>` and ends in a newline. Only commits
/// keep their mark; other entries still reserve their number. Upstream `import_marks`.
pub fn read(path: &Path, check_exists: bool, hash: HashKind, odb: &Odb) -> Result<(u32, Vec<(u32, Oid)>)> {
    if check_exists && fs::metadata(path).is_err() {
        return Ok((0, Vec::new()));
    }
    let mut file = File::open(path).map_err(|error| {
        Error::fatal(message([
            &"cannot read '" as _,
            &path.as_os_str().as_bytes() as _,
            &"': " as _,
            &errno_text(&error) as _,
        ]))
    })?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|error| Error::io("cannot read", path, &error))?;
    let mut entries = Vec::new();
    let mut max_mark = 0u32;
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        let Some(text) = line.strip_suffix(b"\n") else {
            return Err(corrupt(line));
        };
        let corrupt_line = || corrupt(text);
        let rest = text.strip_prefix(b":").ok_or_else(corrupt_line)?;
        let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
        if digits == 0 || rest.get(digits) != Some(&b' ') {
            return Err(corrupt_line());
        }
        let mark: u32 = std::str::from_utf8(&rest[..digits])
            .ok()
            .and_then(|text| text.parse().ok())
            .filter(|&mark| mark != 0)
            .ok_or_else(corrupt_line)?;
        let Some(oid) = Oid::from_hex(hash, &rest[digits + 1..]) else {
            return Err(corrupt_line());
        };
        if mark > max_mark {
            max_mark = mark;
        }
        match odb.info(&oid) {
            Ok(Some(info)) if info.kind == crate::object::ObjectKind::Commit => {
                entries.push((mark, oid));
            }
            Ok(Some(_)) => {}
            Ok(None) => return Err(Error::fatal(format!("object not found: {oid}"))),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        }
    }
    Ok((max_mark, entries))
}

fn corrupt(line: &[u8]) -> Error {
    Error::fatal(message([&"corrupt mark line: " as _, &line as _]))
}

/// Writes the commit marks, each as `:<mark> <oid>`. Upstream `export_marks`.
pub fn write(path: &PathBuf, commit_marks: &[(u32, Oid)]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| Error::io("unable to create marks directory", parent, &error))?;
    }
    let mut lock = Lock::try_acquire(
        path,
        LockOptions { timeout: Some(std::time::Duration::ZERO), ..LockOptions::default() },
    )
    .map_err(|error| {
        Error::fatal(format!(
            "unable to open marks file {} for writing.: {}",
            String::from_utf8_lossy(path.as_os_str().as_bytes()),
            errno_text(&error)
        ))
    })?;
    for (mark, oid) in commit_marks {
        writeln!(lock, ":{mark} {oid}")
            .map_err(|error| Error::io("unable to write marks file", path, &error))?;
    }
    lock.commit().map_err(|error| Error::io("unable to write marks file", path, &error))?;
    Ok(())
}