//! Pack checks: validating each pack file, its index and every object it stores, including
//! the objects a delta rebuilds. Upstream `pack-check.c` and `odb/source-packed.c`.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::error::message;
use crate::object::{self, ObjectKind};
use crate::oid::{HashKind, Oid};
use crate::pack::{self, EntryKind};
use crate::packidx::{PackIndex, Version};
use crate::zlib;

use super::loose::{handle_object, object_directories};
use super::Run;

pub(super) struct PackPaths {
    pub actual: PathBuf,
    pub display: PathBuf,
    pub index_actual: PathBuf,
    pub reverse_actual: PathBuf,
    pub reverse_display: PathBuf,
    pub bitmap_actual: PathBuf,
    pub bitmap_display: PathBuf,
    pub local: bool,
}

fn pack_files_in(actual_dir: &Path, display_dir: &Path, local: bool) -> Vec<PackPaths> {
    let mut found = Vec::new();
    let pack_dir = actual_dir.join("pack");
    let display_pack_dir = display_dir.join("pack");
    let Ok(entries) = fs::read_dir(&pack_dir) else { return found };
    let mut names: Vec<OsString> = entries.flatten().map(|entry| entry.file_name()).collect();
    names.sort();
    for name in names {
        let bytes = name.as_bytes();
        let Some(stem) = bytes.strip_suffix(b".pack") else { continue };
        let index_name = [stem, b".idx"].concat();
        let index_actual = pack_dir.join(OsString::from_vec(index_name));
        if !index_actual.is_file() {
            continue;
        }
        let reverse_actual = pack_dir.join(OsString::from_vec([stem, b".rev"].concat()));
        let reverse_display = display_pack_dir.join(OsString::from_vec([stem, b".rev"].concat()));
        let bitmap_actual = pack_dir.join(OsString::from_vec([stem, b".bitmap"].concat()));
        let bitmap_display = display_pack_dir.join(OsString::from_vec([stem, b".bitmap"].concat()));
        found.push(PackPaths {
            actual: pack_dir.join(&name),
            display: display_pack_dir.join(&name),
            index_actual,
            reverse_actual,
            reverse_display,
            bitmap_actual,
            bitmap_display,
            local,
        });
    }
    found
}

pub(super) fn pack_files(run: &Run) -> Vec<PackPaths> {
    let mut found = Vec::new();
    for (directory_index, (actual_dir, display_dir)) in object_directories(run).into_iter().enumerate() {
        found.extend(pack_files_in(&actual_dir, &display_dir, directory_index == 0));
    }
    found
}

fn verify_bitmap_file(run: &mut Run, actual: &Path, display: &Path) -> bool {
    let Ok(bytes) = fs::read(actual) else { return false };
    if crate::midx::checksum_valid(run.odb.hash(), &bytes) {
        return false;
    }
    let line = message([&"bitmap file '" as _, &display as _, &"' has invalid checksum" as _]);
    run.error(line);
    true
}

fn verify_bitmap_files(run: &mut Run, full: bool) -> crate::Result<bool> {
    let hash = run.odb.hash();
    let use_midx = run.repository.config.flag("core.multipackindex")?.unwrap_or(true);
    let dirs = object_directories(run);
    let mut errors = false;
    for (index, (actual, display)) in dirs.into_iter().enumerate() {
        if index > 0 && !full {
            break;
        }
        if use_midx {
            let notices = crate::odb::Notices::default();
            if let Ok(Some(midx)) =
                crate::midx::load_multi_pack_index_at(&actual, &display, hash, &notices)
                && let Some(tip) = midx.tip()
            {
                let actual = crate::midx::midx_sidecar_path(&actual, &tip.checksum, midx.has_chain, "bitmap");
                let display = crate::midx::midx_sidecar_path(&display, &tip.checksum, midx.has_chain, "bitmap");
                errors |= verify_bitmap_file(run, &actual, &display);
            }
        }
        for paths in pack_files_in(&actual, &display, index == 0) {
            errors |= verify_bitmap_file(run, &paths.bitmap_actual, &paths.bitmap_display);
        }
    }
    Ok(errors)
}

pub(super) fn enumerate_pack_objects(run: &Run, visit: &mut dyn FnMut(Oid)) {
    let hash = run.odb.hash();
    for paths in pack_files(run) {
        let Ok(bytes) = fs::read(&paths.index_actual) else { continue };
        let Ok(index) = PackIndex::parse(&paths.index_actual, bytes, hash) else { continue };
        for position in 0..index.len() {
            if let Some(oid) = index.oid(position) {
                visit(oid);
            }
        }
    }
}

pub(super) fn scan_packs(run: &mut Run, full: bool) -> crate::Result<bool> {
    let mut errors = false;
    for paths in pack_files(run) {
        if !paths.local && !full {
            continue;
        }
        if full {
            errors |= verify_pack(run, &paths)?;
        }
        errors |= verify_reverse_index(run, &paths)?;
    }
    Ok(errors)
}

fn verify_reverse_index(run: &mut Run, paths: &PackPaths) -> crate::Result<bool> {
    if !paths.reverse_actual.is_file() {
        return Ok(false);
    }
    let hash = run.odb.hash();
    let display = paths.reverse_display.as_os_str().as_bytes().to_vec();
    let bytes = match fs::read(&paths.reverse_actual) {
        Ok(bytes) => bytes,
        Err(error) => {
            let line = message([
                &"failed to read " as _,
                &display as _,
                &format!(": {}", crate::error::errno_text(&error)) as _,
            ]);
            run.error(line);
            return Ok(true);
        }
    };
    let raw = hash.raw_len();
    let minimum = 12 + 2 * raw;
    if bytes.len() < minimum {
        let line = message([&"reverse-index file " as _, &display as _, &" is too small" as _]);
        run.error(line);
        return Ok(true);
    }
    let index_bytes = match fs::read(&paths.index_actual) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(true),
    };
    let index = match PackIndex::parse(&paths.index_actual, index_bytes, hash) {
        Ok(index) => index,
        Err(_) => return Ok(true),
    };
    let count = index.len() as usize;
    if bytes.len() - minimum != 4 * count {
        let line = message([&"reverse-index file " as _, &display as _, &" is corrupt" as _]);
        run.error(line);
        return Ok(true);
    }
    if &bytes[..4] != b"RIDX" {
        let line = message([&"reverse-index file " as _, &display as _, &" has unknown signature" as _]);
        run.error(line);
        return Ok(true);
    }
    let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 1 {
        let line = message([
            &"reverse-index file " as _,
            &display as _,
            &format!(" has unsupported version {version}") as _,
        ]);
        run.error(line);
        return Ok(true);
    }
    let hash_id = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if !matches!(hash_id, 1 | 2) {
        let line = message([
            &"reverse-index file " as _,
            &display as _,
            &format!(" has unsupported hash id {hash_id}") as _,
        ]);
        run.error(line);
        return Ok(true);
    }
    let mut errors = false;
    let split = bytes.len() - raw;
    let mut hasher = hash.hasher();
    hasher.update(&bytes[..split]);
    if hasher.finish().ok() != Oid::from_raw(hash, &bytes[split..]) {
        run.error("invalid checksum");
        errors = true;
    }
    let entries = match index.by_offset() {
        Ok(entries) => entries,
        Err(_) => return Ok(true),
    };
    for (at, entry) in entries.iter().enumerate() {
        let stored = u32::from_be_bytes([
            bytes[12 + at * 4],
            bytes[13 + at * 4],
            bytes[14 + at * 4],
            bytes[15 + at * 4],
        ]);
        let expected = entry.1;
        if stored != expected {
            run.error(format!("invalid rev-index position at {at}: {expected} != {stored}"));
            errors = true;
        }
    }
    Ok(errors)
}

struct PackData<'a> {
    bytes: &'a [u8],
    index: &'a PackIndex,
    hash: HashKind,
}

enum UnpackError {
    UnknownType(u8, u64),
    Other,
}

fn verify_pack(run: &mut Run, paths: &PackPaths) -> crate::Result<bool> {
    let hash = run.odb.hash();
    let display = paths.display.as_os_str().as_bytes().to_vec();
    let index_bytes = match fs::read(&paths.index_actual) {
        Ok(bytes) => bytes,
        Err(error) => {
            let text = format!(
                "cannot access '{}': {}",
                paths.index_actual.display(),
                crate::error::errno_text(&error)
            );
            run.error(text);
            return Ok(true);
        }
    };
    let mut errors = false;
    let version = if index_bytes.starts_with(&[0xff, b't', b'O', b'c']) {
        Version::Two
    } else {
        Version::One
    };
    if version == Version::Two {
        let raw = hash.raw_len();
        if index_bytes.len() >= raw {
            let split = index_bytes.len() - raw;
            let mut hasher = hash.hasher();
            hasher.update(&index_bytes[..split]);
            let expected = Oid::from_raw(hash, &index_bytes[split..]);
            if let Ok(computed) = hasher.finish()
                && expected != Some(computed)
            {
                let mut line = b"Packfile index for ".to_vec();
                line.extend_from_slice(&display);
                line.extend_from_slice(b" hash mismatch");
                run.error(line);
                errors = true;
            }
        }
    }
    let index = match PackIndex::parse(&paths.index_actual, index_bytes, hash) {
        Ok(index) => index,
        Err(error) => {
            run.error(error_text(&error));
            return Ok(true);
        }
    };
    let bytes = match fs::read(&paths.actual) {
        Ok(bytes) => bytes,
        Err(error) => {
            let mut line = b"packfile ".to_vec();
            line.extend_from_slice(&display);
            line.extend_from_slice(format!(" cannot be accessed: {}", crate::error::errno_text(&error)).as_bytes());
            run.error(line);
            return Ok(true);
        }
    };
    let raw = hash.raw_len();
    if bytes.len() < raw {
        let mut line = b"packfile ".to_vec();
        line.extend_from_slice(&display);
        line.extend_from_slice(b" is far too short to be a packfile");
        run.error(line);
        return Ok(true);
    }
    let pack_sig_ofs = bytes.len() - raw;
    let mut hasher = hash.hasher();
    hasher.update(&bytes[..pack_sig_ofs]);
    let trailer = Oid::from_raw(hash, &bytes[pack_sig_ofs..]);
    let computed = hasher.finish().ok();
    if computed != trailer {
        let mut line = display.clone();
        line.extend_from_slice(b" pack checksum mismatch");
        run.error(line);
        errors = true;
    }
    if index.pack_checksum() != trailer {
        let mut line = display.clone();
        line.extend_from_slice(b" pack checksum does not match its index");
        run.error(line);
        errors = true;
    }
    let entries = match index.by_offset() {
        Ok(entries) => entries,
        Err(error) => {
            run.error(error_text(&error));
            return Ok(true);
        }
    };
    let data = PackData { bytes: &bytes, index: &index, hash };
    for (at, &(offset, position)) in entries.iter().enumerate() {
        let next = entries.get(at + 1).map_or(pack_sig_ofs as u64, |entry| entry.0);
        let oid = match index.oid(position) {
            Some(oid) => oid,
            None => continue,
        };
        if version == Version::Two
            && let Some(stored) = index.crc32(position)
        {
            let end = usize::try_from(next).unwrap_or(bytes.len()).min(bytes.len());
            let start = usize::try_from(offset).unwrap_or(bytes.len()).min(end);
            if pack::crc32(0, &bytes[start..end]) != stored {
                let line = message([
                    &"index CRC mismatch for object " as _,
                    &oid.to_string() as _,
                    &" from " as _,
                    &display as _,
                    &format!(" at offset {offset}") as _,
                ]);
                run.error(line);
                errors = true;
            }
        }
        match unpack_at(&data, offset) {
            Ok((kind, object_data)) => {
                let actual = object::hash_object(hash, kind, &object_data)?;
                if actual != oid {
                    let line = message([
                        &"packed " as _,
                        &oid.to_string() as _,
                        &" from " as _,
                        &display as _,
                        &" is corrupt" as _,
                    ]);
                    run.error(line);
                    errors = true;
                    continue;
                }
                let size = object_data.len() as u64;
                let streamed = kind == ObjectKind::Blob && size > run.big_file;
                let supplied = if streamed { None } else { Some(object_data.as_slice()) };
                if handle_object(run, &oid, kind, size, supplied)? {
                    errors = true;
                }
            }
            Err(UnpackError::UnknownType(raw_type, at)) => {
                let line = message([
                    &format!("unknown object type {raw_type} at offset {at} in ") as _,
                    &display as _,
                ]);
                run.error(line);
                errors = true;
            }
            Err(UnpackError::Other) => {
                let line = message([
                    &"cannot unpack " as _,
                    &oid.to_string() as _,
                    &" from " as _,
                    &display as _,
                    &format!(" at offset {offset}") as _,
                ]);
                run.error(line);
                errors = true;
            }
        }
    }
    Ok(errors)
}

fn error_text(error: &crate::Error) -> Vec<u8> {
    match error {
        crate::Error::Fatal(text) | crate::Error::Failed { message: text, .. } => text.clone(),
        other => format!("{other:?}").into_bytes(),
    }
}

fn unpack_at(data: &PackData<'_>, start: u64) -> std::result::Result<(ObjectKind, Vec<u8>), UnpackError> {
    let mut deltas: Vec<(u64, u64)> = Vec::new();
    let mut visited = HashSet::new();
    let mut offset = start;
    let (kind, mut base) = loop {
        if !visited.insert(offset) {
            return Err(UnpackError::Other);
        }
        let entry = parse_entry(data, offset)?;
        match entry.kind {
            EntryKind::Object(kind) => {
                let bytes = inflate_entry(data, &entry).map_err(|_| UnpackError::Other)?;
                break (kind, bytes);
            }
            EntryKind::OffsetDelta { base } => {
                deltas.push((offset, entry.data));
                offset = base;
            }
            EntryKind::RefDelta { base } => {
                let position = data.index.find(&base).ok_or(UnpackError::Other)?;
                let base_offset = data.index.offset(position).map_err(|_| UnpackError::Other)?;
                deltas.push((offset, entry.data));
                offset = base_offset;
            }
        }
    };
    while let Some((offset, delta_data)) = deltas.pop() {
        let entry = parse_entry(data, offset)?;
        let delta = inflate_at(data, delta_data, entry.size).map_err(|_| UnpackError::Other)?;
        base = pack::apply_delta(&base, &delta).map_err(|_| UnpackError::Other)?;
    }
    Ok((kind, base))
}

fn parse_entry(data: &PackData<'_>, offset: u64) -> std::result::Result<pack::Entry, UnpackError> {
    let at = usize::try_from(offset).map_err(|_| UnpackError::Other)?;
    let slice = data.bytes.get(at..).ok_or(UnpackError::Other)?;
    pack::parse_entry(slice, offset, data.hash).map_err(|_| {
        let raw_type = slice.first().map_or(0, |byte| (byte >> 4) & 7);
        if !matches!(raw_type, 1..=4 | 6 | 7) {
            UnpackError::UnknownType(raw_type, offset)
        } else {
            UnpackError::Other
        }
    })
}

fn inflate_entry(data: &PackData<'_>, entry: &pack::Entry) -> crate::Result<Vec<u8>> {
    inflate_at(data, entry.data, entry.size)
}

fn inflate_at(data: &PackData<'_>, start: u64, size: u64) -> crate::Result<Vec<u8>> {
    let at = usize::try_from(start).map_err(|_| crate::Error::failed("bad object header"))?;
    let slice = data.bytes.get(at..).ok_or_else(|| crate::Error::failed("bad object header"))?;
    let mut reader = zlib::Reader::new(slice);
    let mut bytes = Vec::new();
    let mut limited = (&mut reader).take(size);
    limited.read_to_end(&mut bytes).map_err(|error| pack_inflate_error(&error))?;
    if bytes.len() as u64 != size {
        return Err(crate::Error::failed("pack object does not have its declared size"));
    }
    let mut extra = [0_u8; 1];
    match reader.read(&mut extra) {
        Ok(0) => {}
        Ok(_) | Err(_) => return Err(crate::Error::failed("pack object does not have its declared size")),
    }
    if !reader.finished() {
        return Err(crate::Error::failed("pack object does not have its declared size"));
    }
    Ok(bytes)
}

fn pack_inflate_error(error: &std::io::Error) -> crate::Error {
    let text = error.to_string();
    let problem = match error.kind() {
        std::io::ErrorKind::UnexpectedEof => return crate::Error::failed("inflate: stream ends too early"),
        std::io::ErrorKind::InvalidData if text == "need dictionary" => "needs dictionary",
        std::io::ErrorKind::InvalidData => "data stream error",
        _ => return crate::Error::failed(format!("cannot read compressed data: {}", crate::error::errno_text(error))),
    };
    crate::Error::failed(format!("inflate: {problem} ({text})"))
}

impl Run<'_> {
    pub(super) fn scan_packs(&mut self, full: bool) -> crate::Result<bool> {
        scan_packs(self, full)
    }

    pub(super) fn verify_bitmap_files(&mut self, full: bool) -> crate::Result<bool> {
        verify_bitmap_files(self, full)
    }

    pub(super) fn verify_midx(&mut self, full: bool) -> crate::Result<bool> {
        if !self.repository.config.flag("core.multipackindex")?.unwrap_or(true) {
            return Ok(false);
        }
        let progress = self
            .flags
            .show_progress
            .unwrap_or_else(|| std::io::IsTerminal::is_terminal(&std::io::stderr()));
        let directories = object_directories(self);
        let hash = self.odb.hash();
        let mut errors = false;
        for (index, (actual, display)) in directories.into_iter().enumerate() {
            if index > 0 && !full {
                break;
            }
            let context = crate::midx::Context {
                repository: self.repository,
                environment: self.environment,
                directory: self.directory,
                hash,
                objects_dir: actual,
                notices: &self.notices,
            };
            if crate::midx::verify_at(&context, &display, progress, &mut self.stderr)? != 0 {
                errors = true;
            }
        }
        Ok(errors)
    }
}
