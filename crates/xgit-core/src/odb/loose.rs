use std::fs::{self, File};
use std::io::{self, BufReader, Read as _};
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::object::ObjectKind;
use crate::oid::{HashKind, Oid};
use crate::pack::inflate_error;
use crate::packidx::OidPrefix;
use crate::zlib;
use crate::{Error, Result};

use super::{corrupt_loose, Info, Notices, Object, ObjectStream, ReadError, ReadResult, Storage};

/// The longest header upstream accepts, with its NUL.
const MAX_HEADER: usize = 32;

pub(super) fn path(directory: &Path, oid: &Oid) -> PathBuf {
    let hex = oid.to_string();
    let (shard, rest) = hex.split_at(2);
    directory.join(shard).join(rest)
}

pub(super) fn storage(directory: &Path, oid: &Oid) -> ReadResult<Option<Storage>> {
    let path = path(directory, oid);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => Ok(Some(Storage { size: metadata.len(), delta_base: None })),
        Err(e) if is_missing(&e) => Ok(None),
        Err(e) => Err(Error::io("cannot stat", &path, &e).into()),
    }
}

pub(super) fn info(directory: &Path, oid: &Oid, notices: &Notices) -> ReadResult<Option<Info>> {
    open(directory, oid, notices, |stream| Ok(stream.info))
}

pub(super) fn read(directory: &Path, oid: &Oid, notices: &Notices) -> ReadResult<Option<Object>> {
    open(directory, oid, notices, |stream| stream.finish(oid))
}

fn is_missing(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
}

struct Stream {
    reader: zlib::Reader<BufReader<File>>,
    info: Info,
    /// Content that came with the header.
    start: Vec<u8>,
}

fn open<T>(
    directory: &Path,
    oid: &Oid,
    notices: &Notices,
    read: impl FnOnce(Stream) -> Result<T>,
) -> ReadResult<Option<T>> {
    let path = path(directory, oid);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if is_missing(&e) => return Ok(None),
        Err(e) => {
            notices.error(format!("unable to open loose object {oid}: {}", errno_text(&e)));
            return Err(corrupt_loose(oid, &path));
        }
    };
    match header(file, &path, oid, notices).and_then(read) {
        Ok(found) => Ok(Some(found)),
        Err(Error::Fatal(text)) => Err(ReadError::Failed(Error::Fatal(text))),
        Err(problem) => {
            notices.report(problem);
            Err(corrupt_loose(oid, &path))
        }
    }
}

/// Reads the header. A `Fatal` error ends the command as it does upstream; any other marks
/// this copy as damaged.
fn header(file: File, path: &Path, oid: &Oid, notices: &Notices) -> Result<Stream> {
    let metadata = file.metadata().map_err(|e| Error::failed(format!("cannot stat {oid}: {}", errno_text(&e))))?;
    if metadata.len() == 0 {
        return Err(Error::failed(message([&"object file " as _, &path as _, &" is empty" as _])));
    }
    let mut reader = zlib::Reader::new(BufReader::new(file));
    let mut start = Vec::new();
    let read = reader.by_ref().take(MAX_HEADER as u64).read_to_end(&mut start);
    if let Err(e) = read && !start.contains(&0) {
        notices.report(inflate_error(&e));
        return Err(Error::failed(format!("unable to unpack {oid} header")));
    }
    let Some(end) = start.iter().position(|&byte| byte == 0) else {
        let text = format!("header for {oid} too long, exceeds {MAX_HEADER} bytes");
        return Err(Error::failed(text));
    };
    let content = start.split_off(end + 1);
    start.pop();
    let (name, size) = parse_header(&start).ok_or_else(|| Error::failed(format!("unable to parse {oid} header")))?;
    let kind = ObjectKind::from_name(name).ok_or_else(|| Error::fatal("invalid object type"))?;
    Ok(Stream { reader, info: Info { kind, size }, start: content })
}

/// Splits `<type> <size>`. The size is decimal without leading zeros.
fn parse_header(header: &[u8]) -> Option<(&[u8], u64)> {
    let space = header.iter().position(|&byte| byte == b' ')?;
    let (name, digits) = (&header[..space], &header[space + 1..]);
    if digits.is_empty() || (digits[0] == b'0' && digits.len() > 1) {
        return None;
    }
    let mut size = 0_u64;
    for digit in digits {
        if !digit.is_ascii_digit() {
            return None;
        }
        size = size.checked_mul(10)?.checked_add(u64::from(digit - b'0'))?;
    }
    Some((name, size))
}

impl Stream {
    fn finish(mut self, oid: &Oid) -> Result<Object> {
        let size = self.info.size;
        let mut data = self.start;
        if data.len() as u64 > size {
            if !self.reader.finished() {
                return Err(Error::failed(format!("corrupt loose object '{oid}'")));
            }
            data.truncate(usize::try_from(size).unwrap_or(usize::MAX));
        } else if !self.reader.finished() {
            let wanted = size - data.len() as u64;
            let rest = self.reader.by_ref().take(wanted.saturating_add(1)).read_to_end(&mut data);
            if rest.is_err() || !self.reader.finished() || data.len() as u64 > size {
                return Err(Error::failed(format!("corrupt loose object '{oid}'")));
            }
        }
        let mut input = self.reader.into_inner();
        let mut extra = [0];
        let leftover = match input.read(&mut extra) {
            Ok(0) => None,
            Ok(_) => Some(Error::failed(format!("garbage at end of loose object '{oid}'"))),
            Err(e) => Some(Error::failed(format!("cannot read loose object '{oid}': {}", errno_text(&e)))),
        };
        if let Some(error) = leftover {
            return Err(error);
        }
        if data.len() as u64 != size {
            let len = usize::try_from(size).map_err(|_| Error::failed(format!("corrupt loose object '{oid}'")))?;
            let mut padded = vec![0u8; len];
            padded[..data.len()].copy_from_slice(&data);
            data = padded;
        }
        Ok(Object { kind: self.info.kind, data })
    }
}

/// Opens a loose object for streaming its content without materialising it.
pub(super) fn stream(directory: &Path, oid: &Oid) -> Option<ObjectStream> {
    let path = path(directory, oid);
    let file = File::open(&path).ok()?;
    let notices = Notices::default();
    let Stream { reader, info, start } = header(file, &path, oid, &notices).ok()?;
    Some(ObjectStream::new(info.kind, info.size, LooseStream { start, at: 0, reader }))
}

struct LooseStream {
    start: Vec<u8>,
    at: usize,
    reader: zlib::Reader<BufReader<File>>,
}

impl io::Read for LooseStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.at < self.start.len() {
            let count = (self.start.len() - self.at).min(out.len());
            out[..count].copy_from_slice(&self.start[self.at..self.at + count]);
            self.at += count;
            return Ok(count);
        }
        self.reader.read(out)
    }
}

/// Visits every entry under the 256 fan-out directories: a name of the right length and
/// hex digits is a loose object name, anything else is cruft.
pub(super) fn files(
    directory: &Path,
    display: &Path,
    hash: HashKind,
    notices: &Notices,
    visit: &mut dyn FnMut(&super::LooseFile),
) {
    let name_len = hash.hex_len() - 2;
    'shards: for shard in 0..=u8::MAX {
        let shard_name = format!("{shard:02x}");
        let path = directory.join(&shard_name);
        let display_dir = display.join(&shard_name);
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                notices.error(message([
                    &"unable to open " as _,
                    &display_dir.as_path() as _,
                    &format!(": {}", errno_text(&e)) as _,
                ]));
                break 'shards;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else { break };
            let name = entry.file_name();
            let bytes = name.as_encoded_bytes();
            let oid = if bytes.len() == name_len {
                let mut hex = Vec::with_capacity(hash.hex_len());
                hex.extend_from_slice(shard_name.as_bytes());
                hex.extend_from_slice(bytes);
                Oid::from_hex(hash, &hex)
            } else {
                None
            };
            let mut actual = path.clone();
            actual.push(&name);
            let mut shown = display_dir.clone();
            shown.push(&name);
            visit(&super::LooseFile { oid, path: actual, display: shown });
        }
    }
}

/// Appends every loose id that starts with `prefix`.
pub(super) fn with_prefix(directory: &Path, prefix: &OidPrefix, found: &mut Vec<Oid>) -> ReadResult<()> {
    let first = prefix.low().as_raw()[0];
    let last = if prefix.digits() == 1 { first | 0x0f } else { first };
    let mut all = Vec::new();
    for shard in first..=last {
        list(directory, prefix.low().kind(), shard, &mut all)?;
    }
    found.extend(all.into_iter().filter(|oid| prefix.matches(oid)));
    Ok(())
}

pub(super) fn objects(directory: &Path, hash: HashKind, found: &mut Vec<Oid>) -> ReadResult<()> {
    (0..=u8::MAX).try_for_each(|shard| list(directory, hash, shard, found))
}

/// Appends the ids in one fan-out directory, sorted. Files with other names are not objects.
pub(super) fn list(directory: &Path, hash: HashKind, shard: u8, found: &mut Vec<Oid>) -> ReadResult<()> {
    let name = format!("{shard:02x}");
    let path = directory.join(&name);
    let entries = match fs::read_dir(&path) {
        Ok(entries) => entries,
        Err(e) if is_missing(&e) => return Ok(()),
        Err(e) => return Err(Error::io("unable to open", &path, &e).into()),
    };
    let start = found.len();
    for entry in entries {
        let entry = entry.map_err(|e| Error::io("unable to read", &path, &e))?;
        let hex = [name.as_bytes(), entry.file_name().as_encoded_bytes()].concat();
        found.extend(Oid::from_hex(hash, &hex));
    }
    found[start..].sort_unstable();
    Ok(())
}
