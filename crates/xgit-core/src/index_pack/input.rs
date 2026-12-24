use std::fs::File;
use std::io::{self, BufRead, Read, Seek as _, Write as _};

use crate::error::errno_text;
use crate::oid::{HashKind, Hasher, Oid};
use crate::progress::humanise_bytes;
use crate::{Error, Result, pack};

const BUFFER: usize = 128 * 1024;

/// The pack as it arrives: hashed, copied to the temporary pack and counted as it is used.
pub(super) struct Input<'a> {
    source: &'a File,
    copy: Option<&'a File>,
    buffer: Vec<u8>,
    /// What `buffer` holds: used bytes, then `start..end` still to use.
    start: usize,
    end: usize,
    hash: HashKind,
    hasher: Hasher,
    crc32: u32,
    consumed: u64,
    limit: Option<u64>,
    /// A failure inside `consume`, which cannot return one.
    failure: Option<Error>,
    refilled: bool,
}

impl<'a> Input<'a> {
    /// `start` holds bytes of the pack that the caller has read already.
    pub fn new(source: &'a File, copy: Option<&'a File>, start: &[u8], hash: HashKind, limit: Option<u64>) -> Self {
        let mut buffer = start.to_vec();
        buffer.resize(BUFFER, 0);
        Self {
            source,
            copy,
            buffer,
            start: 0,
            end: start.len(),
            hash,
            hasher: hash.hasher(),
            crc32: 0,
            consumed: 0,
            limit,
            failure: None,
            refilled: false,
        }
    }

    /// How many bytes have been used.
    pub fn position(&self) -> u64 {
        self.consumed
    }

    /// The bytes received so far, if more arrived since the last call.
    pub fn received(&mut self) -> Option<u64> {
        std::mem::take(&mut self.refilled).then(|| self.consumed + (self.end - self.start) as u64)
    }

    /// Starts the checksum of the next entry.
    pub fn start_entry(&mut self) {
        self.crc32 = 0;
    }

    pub fn entry_crc32(&self) -> u32 {
        self.crc32
    }

    pub fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        bytes.copy_from_slice(&self.fill(N)?[..N]);
        self.advance(N)?;
        Ok(bytes)
    }

    pub fn take_oid(&mut self) -> Result<Oid> {
        let (hash, length) = (self.hash, self.hash.raw_len());
        let oid = Oid::from_raw(hash, &self.fill(length)?[..length]);
        self.advance(length)?;
        oid.ok_or_else(|| Error::fatal("early EOF"))
    }

    /// Ends the hashed part and compares its hash with the one that follows, which is used but
    /// not copied yet.
    pub fn take_trailer(&mut self) -> Result<Oid> {
        self.flush()?;
        let hasher = std::mem::replace(&mut self.hasher, self.hash.hasher());
        let computed = super::finish_hash(hasher)?;
        if self.take_oid()? != computed {
            return Err(Error::fatal("pack is corrupted (SHA1 mismatch)"));
        }
        Ok(computed)
    }

    /// Whether a regular file goes on after the pack.
    pub fn has_junk(&mut self) -> Result<bool> {
        let failed = |error: &io::Error| Error::fatal(format!("cannot fstat packfile: {}", errno_text(error)));
        let metadata = self.source.metadata().map_err(|error| failed(&error))?;
        if !metadata.is_file() {
            return Ok(false);
        }
        let position = self.source.stream_position().map_err(|error| failed(&error))?;
        Ok(position.checked_sub((self.end - self.start) as u64) != Some(metadata.len()))
    }

    /// Received bytes that do not belong to the pack.
    pub fn rest(&self) -> &[u8] {
        &self.buffer[self.start..self.end]
    }

    /// Hashes and copies everything used so far.
    pub fn flush(&mut self) -> Result<()> {
        let used = &self.buffer[..self.start];
        if let Some(mut copy) = self.copy {
            copy.write_all(used).map_err(|error| write_error(&error))?;
        }
        self.hasher.update(used);
        self.buffer.copy_within(self.start..self.end, 0);
        self.end -= self.start;
        self.start = 0;
        Ok(())
    }

    /// The failure behind an error that came through [`Read`], if it was not the reader's own.
    pub fn take_failure(&mut self) -> Option<Error> {
        self.failure.take()
    }

    fn fill(&mut self, least: usize) -> Result<&[u8]> {
        if self.end - self.start < least {
            self.flush()?;
            while self.end < least {
                match self.source.read(&mut self.buffer[self.end..]) {
                    Ok(0) => return Err(Error::fatal("early EOF")),
                    Ok(count) => self.end += count,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        return Err(Error::fatal(format!("read error on input: {}", errno_text(&error))));
                    }
                }
                self.refilled = true;
            }
        }
        Ok(&self.buffer[self.start..self.end])
    }

    fn advance(&mut self, count: usize) -> Result<()> {
        self.crc32 = pack::crc32(self.crc32, &self.buffer[self.start..self.start + count]);
        self.start += count;
        self.consumed += count as u64;
        match self.limit {
            Some(limit) if self.consumed > limit => {
                Err(Error::fatal(format!("pack exceeds maximum allowed size ({})", humanise_bytes(limit))))
            }
            _ => Ok(()),
        }
    }
}

impl Read for Input<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let count = self.fill_buf()?.read(out)?;
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for Input<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.failure.is_none()
            && let Err(error) = self.fill(1).map(|_| ())
        {
            self.failure = Some(error);
        }
        if self.failure.is_some() {
            return Err(io::Error::other("the pack ended early"));
        }
        Ok(&self.buffer[self.start..self.end])
    }

    fn consume(&mut self, count: usize) {
        if let Err(error) = self.advance(count) {
            self.failure.get_or_insert(error);
        }
    }
}

fn write_error(error: &io::Error) -> Error {
    Error::fatal(format!("write error: {}", errno_text(error)))
}
