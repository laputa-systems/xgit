//! Loose object checks: reading every file of the fan-out trees, reporting damaged ones
//! with upstream's messages and handing readable objects to the object checker.

use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::object::{self, ObjectKind};
use crate::oid::{HashKind, Oid};
use crate::zlib;
use crate::{Error, Result};

use super::{Run, ERROR_OBJECT};

const MAX_HEADER: usize = 32;

pub(super) fn object_directories(run: &Run) -> Vec<(PathBuf, PathBuf)> {
    let (actual, display) = run.odb.directory();
    let mut directories = vec![(actual.to_path_buf(), display.to_path_buf())];
    for alternate in run.odb.alternates() {
        directories.push((alternate.clone(), alternate));
    }
    directories
}

pub(super) struct LooseEntry {
    pub oid: Option<Oid>,
    pub path: PathBuf,
    pub display: PathBuf,
}

pub(super) fn loose_entries(
    run: &Run,
    directory: &Path,
    display: &Path,
    visit: &mut dyn FnMut(LooseEntry),
) {
    let hash = run.odb.hash();
    let hex_len = hash.hex_len();
    for shard in 0..=255_u8 {
        let shard_name = format!("{shard:02x}");
        let path = directory.join(&shard_name);
        let display_dir = display.join(&shard_name);
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound || error.kind() == io::ErrorKind::NotADirectory => {
                continue;
            }
            Err(error) => {
                let line = message([
                    &"unable to open " as _,
                    &display_dir.as_path() as _,
                    &format!(": {}", errno_text(&error)) as _,
                ]);
                run.error(line);
                break;
            }
        };
        let mut names: Vec<_> = entries.flatten().map(|entry| entry.file_name()).collect();
        names.sort();
        for name in names {
            let bytes = std::os::unix::ffi::OsStrExt::as_bytes(name.as_os_str());
            let oid = if bytes.len() + 2 == hex_len {
                let mut hex = Vec::with_capacity(hex_len);
                hex.extend_from_slice(shard_name.as_bytes());
                hex.extend_from_slice(bytes);
                Oid::from_hex(hash, &hex)
            } else {
                None
            };
            let actual = path.join(&name);
            let shown = display_dir.join(&name);
            visit(LooseEntry { oid, path: actual, display: shown });
        }
    }
}

pub(super) fn scan_loose(run: &mut Run, full: bool) -> Result<bool> {
    if run.flags.verbose {
        run.plain("Checking object directory");
    }
    let directories = object_directories(run);
    let mut errors = false;
    for (index, (actual, display)) in directories.into_iter().enumerate() {
        if index > 0 && !full {
            break;
        }
        let mut entries = Vec::new();
        loose_entries(run, &actual, &display, &mut |entry| entries.push(entry));
        for entry in entries {
            let Some(oid) = entry.oid else {
                let name = entry.display.file_name().map_or_else(Vec::new, |name| {
                    std::os::unix::ffi::OsStrExt::as_bytes(name).to_vec()
                });
                if !name.starts_with(b"tmp_obj_") {
                    let mut line = b"bad sha1 file: ".to_vec();
                    line.extend_from_slice(entry.display.as_os_str().as_encoded_bytes());
                    run.plain(line);
                }
                continue;
            };
            match read_loose(run, &entry.path, &entry.display, &oid)? {
                LooseRead::Object { kind, size, data } => {
                    let failed = handle_object(run, &oid, kind, size, data.as_deref())?;
                    if failed {
                        errors = true;
                    }
                }
                LooseRead::HashMismatch { real_oid } => {
                    let line = message([
                        &real_oid.to_string() as _,
                        &": hash-path mismatch, found at: " as _,
                        &entry.display.as_path() as _,
                    ]);
                    run.error(line);
                    errors = true;
                }
                LooseRead::Corrupt => {
                    let line = message([
                        &oid.to_string() as _,
                        &": object corrupt or missing: " as _,
                        &entry.display.as_path() as _,
                    ]);
                    run.error(line);
                    errors = true;
                }
            }
        }
    }
    Ok(errors)
}

pub(super) fn handle_object(
    run: &mut Run,
    oid: &Oid,
    kind: ObjectKind,
    size: u64,
    data: Option<&[u8]>,
) -> Result<bool> {
    let failed = run.fsck_object_buffer(oid, kind, size, data)?;
    if failed {
        run.errors |= ERROR_OBJECT;
    }
    Ok(failed)
}

enum LooseRead {
    Object { kind: ObjectKind, size: u64, data: Option<Vec<u8>> },
    HashMismatch { real_oid: Oid },
    Corrupt,
}

fn inflate_message(error: &io::Error) -> Vec<u8> {
    let text = error.to_string();
    let problem = match error.kind() {
        io::ErrorKind::UnexpectedEof => return b"inflate: stream ends too early".to_vec(),
        io::ErrorKind::InvalidData if text == "need dictionary" => "needs dictionary",
        io::ErrorKind::InvalidData => "data stream error",
        _ => return format!("cannot read compressed data: {}", errno_text(error)).into_bytes(),
    };
    let shown = if text == "data error" { "incorrect header check" } else { text.as_str() };
    format!("inflate: {problem} ({shown})").into_bytes()
}

fn parse_header(hdr: &[u8]) -> Option<(&[u8], u64)> {
    let space = hdr.iter().position(|&b| b == b' ')?;
    let (name, rest) = hdr.split_at(space);
    let digits = &rest[1..];
    if digits.is_empty() {
        return None;
    }
    if digits[0] == b'0' {
        return (digits.len() == 1).then_some((name, 0));
    }
    if !digits[0].is_ascii_digit() {
        return None;
    }
    let mut size = 0_u64;
    for &digit in digits {
        if !digit.is_ascii_digit() {
            return None;
        }
        size = size.checked_mul(10)?.checked_add(u64::from(digit - b'0'))?;
    }
    Some((name, size))
}

fn corrupt_content(run: &Run, expected: &Oid, display: &Path) -> LooseRead {
    run.error(format!("corrupt loose object '{expected}'"));
    run.error(message([&"unable to unpack contents of " as _, &display as _]));
    LooseRead::Corrupt
}

fn garbage_content(run: &Run, expected: &Oid, display: &Path) -> LooseRead {
    run.error(format!("garbage at end of loose object '{expected}'"));
    run.error(message([&"unable to unpack contents of " as _, &display as _]));
    LooseRead::Corrupt
}

fn corrupt_stream(run: &Run, expected: &Oid) -> LooseRead {
    run.error(format!("corrupt loose object '{expected}'"));
    LooseRead::Corrupt
}

fn garbage_stream(run: &Run, expected: &Oid) -> LooseRead {
    run.error(format!("garbage at end of loose object '{expected}'"));
    LooseRead::Corrupt
}

fn read_loose(run: &Run, path: &Path, display: &Path, expected: &Oid) -> Result<LooseRead> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            let line = message([
                &"unable to mmap " as _,
                &display as _,
                &format!(": {}", errno_text(&error)) as _,
            ]);
            run.error(line);
            return Ok(LooseRead::Corrupt);
        }
    };
    if bytes.is_empty() {
        let line = message([&"object file " as _, &display as _, &" is empty" as _]);
        run.error(line);
        return Ok(LooseRead::Corrupt);
    }
    let hash: HashKind = run.odb.hash();
    let mut reader = zlib::Reader::new(&bytes[..]);
    let mut header = Vec::new();
    {
        let mut limited = (&mut reader).take(MAX_HEADER as u64);
        if let Err(error) = limited.read_to_end(&mut header) {
            run.error(inflate_message(&error));
            run.error(message([&"unable to unpack header of " as _, &display as _]));
            return Ok(LooseRead::Corrupt);
        }
    }
    let Some(nul) = header.iter().position(|&byte| byte == 0) else {
        run.error(message([&"unable to unpack header of " as _, &display as _]));
        return Ok(LooseRead::Corrupt);
    };
    let text = &header[..nul];
    let Some((type_name, size)) = parse_header(text) else {
        run.error(message([&"unable to parse header of " as _, &display as _]));
        return Ok(LooseRead::Corrupt);
    };
    let Some(kind) = ObjectKind::from_name(type_name) else {
        let line = message([
            &"unable to parse type from header '" as _,
            &text as _,
            &"' of " as _,
            &display as _,
        ]);
        run.error(line);
        return Ok(LooseRead::Corrupt);
    };
    let initial = &header[nul + 1..];
    if initial.len() as u64 > size {
        return Ok(corrupt_content(run, expected, display));
    }
    if kind == ObjectKind::Blob && size > run.big_file {
        let mut hasher = hash.hasher();
        hasher.update(&header);
        let mut remaining = size - initial.len() as u64;
        let mut buffer = [0_u8; 64 * 1024];
        while remaining > 0 {
            let want = usize::try_from(remaining.min(buffer.len() as u64)).unwrap_or(buffer.len());
            match reader.read(&mut buffer[..want]) {
                Ok(0) => return Ok(corrupt_stream(run, expected)),
                Ok(read) => {
                    hasher.update(&buffer[..read]);
                    remaining -= read as u64;
                }
                Err(_) => return Ok(corrupt_stream(run, expected)),
            }
        }
        let mut extra = [0_u8; 1];
        match reader.read(&mut extra) {
            Ok(0) => {}
            Ok(_) | Err(_) => return Ok(corrupt_stream(run, expected)),
        }
        if !reader.finished() {
            return Ok(corrupt_stream(run, expected));
        }
        if !reader.into_inner().is_empty() {
            return Ok(garbage_stream(run, expected));
        }
        let real = hasher
            .finish()
            .map_err(|_| Error::fatal("SHA-1 appears to be part of a collision attack"))?;
        if real != *expected {
            let line = message([
                &"hash mismatch for " as _,
                &display as _,
                &" (expected " as _,
                &expected.to_string() as _,
                &")" as _,
            ]);
            run.error(line);
            return Ok(LooseRead::Corrupt);
        }
        return Ok(LooseRead::Object { kind, size, data: None });
    }
    let mut data = initial.to_vec();
    let remaining = size - data.len() as u64;
    if remaining > 0 {
        let mut limited = (&mut reader).take(remaining);
        if limited.read_to_end(&mut data).is_err() || data.len() as u64 != size {
            return Ok(corrupt_content(run, expected, display));
        }
    }
    let mut extra = [0_u8; 1];
    match reader.read(&mut extra) {
        Ok(0) => {}
        Ok(_) | Err(_) => return Ok(corrupt_content(run, expected, display)),
    }
    if !reader.finished() {
        return Ok(corrupt_content(run, expected, display));
    }
    if !reader.into_inner().is_empty() {
        return Ok(garbage_content(run, expected, display));
    }
    let real = object::hash_object(hash, kind, &data)?;
    if real != *expected {
        return Ok(LooseRead::HashMismatch { real_oid: real });
    }
    Ok(LooseRead::Object { kind, size, data: Some(data) })
}

impl Run<'_> {
    pub(super) fn scan_loose(&mut self, full: bool) -> Result<bool> {
        scan_loose(self, full)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loose_headers_have_canonical_sizes() {
        assert_eq!(parse_header(b"blob 0"), Some((&b"blob"[..], 0)));
        assert_eq!(parse_header(b"tree 123"), Some((&b"tree"[..], 123)));
        assert_eq!(parse_header(b"blob 010"), None);
        assert_eq!(parse_header(b"blob "), None);
        assert_eq!(parse_header(b"blob 1x"), None);
        assert_eq!(parse_header(b"blob"), None);
    }
}
