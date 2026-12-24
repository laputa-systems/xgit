//! Files that end with a hash of their own content. The same code that writes one can
//! instead compare what it would write with a file that exists.

use std::fmt;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::oid::{HashKind, Hasher, Oid};
use crate::{Error, Result, pack};

/// Upstream compares in units of its buffer, which decides whether a short file with a wrong
/// byte near its end counts as truncated or as different.
const BUFFER: usize = 128 * 1024;

enum Target {
    Write(File),
    Check(File),
}

/// Whether the hash of the content follows the content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trailer {
    Append,
    Omit,
}

/// A file that is hashed while it is written or checked. Upstream `struct hashfile`.
pub struct HashFile {
    target: Target,
    name: PathBuf,
    hasher: Hasher,
    buffer: Vec<u8>,
    crc32: u32,
}

impl fmt::Debug for HashFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HashFile").field("name", &self.name).finish_non_exhaustive()
    }
}

impl HashFile {
    /// Writes to `file` from its current position. Messages call it `name`.
    pub fn write(file: File, name: &Path, hash: HashKind) -> Self {
        Self::new(Target::Write(file), name, hash)
    }

    /// Compares with the file at `path` and writes nothing.
    pub fn check(path: &Path, hash: HashKind) -> Result<Self> {
        let file = pack::open_for_reading(path)?;
        Ok(Self::new(Target::Check(file), path, hash))
    }

    fn new(target: Target, name: &Path, hash: HashKind) -> Self {
        Self { target, name: name.to_owned(), hasher: hash.hasher(), buffer: Vec::new(), crc32: 0 }
    }

    pub fn update(&mut self, mut bytes: &[u8]) -> Result<()> {
        self.crc32 = pack::crc32(self.crc32, bytes);
        while !bytes.is_empty() {
            let (now, later) = bytes.split_at(bytes.len().min(BUFFER - self.buffer.len()));
            self.buffer.extend_from_slice(now);
            bytes = later;
            if self.buffer.len() == BUFFER {
                self.flush()?;
            }
        }
        Ok(())
    }

    /// The CRC-32 of everything since the last call.
    pub fn take_crc32(&mut self) -> u32 {
        std::mem::take(&mut self.crc32)
    }

    /// Ends the file. Returns the hash of its content, and the file when it was written.
    pub fn finish(mut self, trailer: Trailer) -> Result<(Oid, Option<File>)> {
        self.flush()?;
        let collision = |_| Error::fatal("SHA-1 appears to be part of a collision attack");
        let checksum = self.hasher.finish().map_err(collision)?;
        if trailer == Trailer::Append {
            put(&mut self.target, &self.name, checksum.as_raw())?;
        }
        match self.target {
            Target::Write(file) => Ok((checksum, Some(file))),
            Target::Check(mut file) => match file.read(&mut [0]) {
                Ok(0) => Ok((checksum, None)),
                Ok(_) => Err(fail(["", ": sha1 file has trailing garbage"], &self.name)),
                Err(error) => {
                    let text = format!(": error when reading the tail of sha1 file: {}", errno_text(&error));
                    Err(fail(["", &text], &self.name))
                }
            },
        }
    }

    /// Hands everything so far to the file.
    pub fn flush(&mut self) -> Result<()> {
        self.hasher.update(&self.buffer);
        put(&mut self.target, &self.name, &self.buffer)?;
        self.buffer.clear();
        Ok(())
    }
}

fn put(target: &mut Target, name: &Path, bytes: &[u8]) -> Result<()> {
    match target {
        Target::Write(file) => file.write_all(bytes).map_err(|error| match error.kind() {
            io::ErrorKind::StorageFull => fail(["sha1 file '", "' write error. Out of diskspace"], name),
            _ => fail(["sha1 file '", &format!("' write error: {}", errno_text(&error))], name),
        }),
        Target::Check(file) => {
            let mut found = Vec::new();
            file.take(bytes.len() as u64)
                .read_to_end(&mut found)
                .map_err(|error| fail(["", &format!(": sha1 file read error: {}", errno_text(&error))], name))?;
            if found.len() != bytes.len() {
                return Err(fail(["", ": sha1 file truncated"], name));
            }
            if found != bytes {
                return Err(fail(["sha1 file '", "' validation error"], name));
            }
            Ok(())
        }
    }
}

fn fail(around: [&str; 2], name: &Path) -> Error {
    Error::Fatal(message([&around[0] as _, &name as _, &around[1] as _]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::odb::tests::Scratch;

    fn text(result: Result<()>) -> String {
        match result {
            Err(Error::Fatal(text)) => String::from_utf8(text).unwrap(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_written_file_passes_its_own_check_and_damage_does_not() {
        let scratch = Scratch::new("hash-file");
        let path = scratch.path().join("f");
        let content = vec![7; BUFFER + 10];
        for hash in [HashKind::Sha1, HashKind::Sha256] {
            let mut file = HashFile::write(File::create(&path).unwrap(), Path::new("f"), hash);
            file.update(&content).unwrap();
            assert_eq!(file.take_crc32(), pack::crc32(0, &content));
            let (checksum, written) = file.finish(Trailer::Append).unwrap();
            assert!(written.is_some());
            let good = std::fs::read(&path).unwrap();
            assert!(good.ends_with(checksum.as_raw()) && good.len() == content.len() + hash.raw_len());

            let check = |data: &[u8]| {
                std::fs::write(&path, data).unwrap();
                let mut file = HashFile::check(&path, hash).unwrap();
                file.update(&content).and_then(|()| file.finish(Trailer::Append).map(|_| ()))
            };
            assert_eq!(check(&good), Ok(()));
            assert!(text(check(&good[..good.len() - 1])).ends_with("f: sha1 file truncated"));
            assert!(text(check(&[&good[..], b"x"].concat())).ends_with("f: sha1 file has trailing garbage"));
            let mut bad = good;
            bad[3] ^= 1;
            assert!(text(check(&bad)).ends_with("f' validation error"));
        }
    }
}
