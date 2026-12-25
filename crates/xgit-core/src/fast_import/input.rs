//! The byte stream fast-import reads: LF-terminated commands, optional LF after data,
//! and exact-length binary payloads.

use std::io::Read;

use crate::error::{errno_text, message};
use crate::{Error, Result};

/// Buffered reader with the one-byte pushback that `skip_optional_lf` needs.
pub(crate) struct Input<'a> {
    source: &'a mut dyn Read,
    buffer: Vec<u8>,
    at: usize,
    pushback: Vec<u8>,
}

impl<'a> Input<'a> {
    pub(crate) fn new(source: &'a mut dyn Read) -> Self {
        Self { source, buffer: Vec::new(), at: 0, pushback: Vec::new() }
    }

    pub(crate) fn byte(&mut self) -> Result<Option<u8>> {
        if let Some(byte) = self.pushback.pop() {
            return Ok(Some(byte));
        }
        if self.at == self.buffer.len() {
            let mut chunk = [0_u8; 16 * 1024];
            let read = self.source.read(&mut chunk).map_err(|error| {
                Error::fatal(message([&"read failure: " as _, &errno_text(&error) as _]))
            })?;
            if read == 0 {
                return Ok(None);
            }
            self.buffer.clear();
            self.buffer.extend_from_slice(&chunk[..read]);
            self.at = 0;
        }
        let byte = self.buffer[self.at];
        self.at += 1;
        Ok(Some(byte))
    }

    pub(crate) fn byte_public(&mut self) -> Result<Option<u8>> {
        self.byte()
    }

    pub(crate) fn unread(&mut self, byte: u8) {
        self.pushback.push(byte);
    }

    /// Reads one LF-terminated line without the terminator. A final line without LF is
    /// returned; only end of input before any byte is `None`. Upstream `strbuf_getline_lf`.
    pub(crate) fn line(&mut self) -> Result<Option<Vec<u8>>> {
        let mut line = Vec::new();
        loop {
            match self.byte()? {
                None if line.is_empty() => return Ok(None),
                None => return Ok(Some(line)),
                Some(b'\n') => return Ok(Some(line)),
                Some(byte) => line.push(byte),
            }
        }
    }

    /// Consumes one LF if that is the next byte; anything else stays for the next read.
    pub(crate) fn skip_optional_lf(&mut self) -> Result<()> {
        if let Some(byte) = self.byte()?
            && byte != b'\n'
        {
            self.unread(byte);
        }
        Ok(())
    }

    /// Reads exactly `len` bytes; `Err(remaining)` reports how many were missing at EOF.
    pub(crate) fn exact(&mut self, mut len: u64) -> Result<std::result::Result<Vec<u8>, u64>> {
        let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        while len > 0 {
            match self.byte()? {
                Some(byte) => {
                    out.push(byte);
                    len -= 1;
                }
                None => return Ok(Err(len)),
            }
        }
        Ok(Ok(out))
    }
}
