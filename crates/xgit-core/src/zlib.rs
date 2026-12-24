//! DEFLATE streams in the zlib container, as loose objects and packs store them.

use std::io::{self, BufRead, Read, Write};

use zlib_rs::{Deflate, DeflateFlush, Inflate, InflateFlush, Status};

const WINDOW_BITS: u8 = 15;
const CHUNK: usize = 16 * 1024;

/// Inflates one stream from `input` and stops exactly at its end, so whatever follows (the
/// next pack entry, or trailing garbage) is still unread.
pub struct Reader<R> {
    input: R,
    inflate: Inflate,
    finished: bool,
}

impl<R: BufRead> Reader<R> {
    pub fn new(input: R) -> Self {
        Self { input, inflate: Inflate::new(true, WINDOW_BITS), finished: false }
    }

    /// Whether the stream ended with a valid checksum.
    pub fn finished(&self) -> bool {
        self.finished
    }

    /// Compressed bytes consumed so far.
    pub fn consumed(&self) -> u64 {
        self.inflate.total_in()
    }

    pub fn into_inner(self) -> R {
        self.input
    }
}

impl<R: BufRead> Read for Reader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while !self.finished {
            let input = self.input.fill_buf()?;
            let ended = input.is_empty();
            let (before_in, before_out) = (self.inflate.total_in(), self.inflate.total_out());
            let status = self.inflate.decompress(input, out, InflateFlush::NoFlush);
            let status = status.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.as_str()))?;
            self.input.consume(count(self.inflate.total_in() - before_in));
            self.finished = status == Status::StreamEnd;
            let written = count(self.inflate.total_out() - before_out);
            if written > 0 || (out.is_empty() && !ended) {
                return Ok(written);
            }
            if ended && !self.finished {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(0)
    }
}

/// Deflates everything written to it. `finish` ends the stream; dropping it does not.
pub struct Writer<W> {
    output: W,
    deflate: Deflate,
}

impl<W: Write> Writer<W> {
    /// `level` is `core.compression`: -1 for the library default, or 0 to 9.
    pub fn new(output: W, level: i32) -> Self {
        Self { output, deflate: Deflate::new(level, true, WINDOW_BITS) }
    }

    pub fn finish(mut self) -> io::Result<W> {
        while self.step(&[], DeflateFlush::Finish)?.1 != Status::StreamEnd {}
        Ok(self.output)
    }

    fn step(&mut self, input: &[u8], flush: DeflateFlush) -> io::Result<(usize, Status)> {
        let mut chunk = [0; CHUNK];
        let (before_in, before_out) = (self.deflate.total_in(), self.deflate.total_out());
        let status = self.deflate.compress(input, &mut chunk, flush);
        let status = status.map_err(|e| io::Error::other(e.as_str()))?;
        self.output.write_all(&chunk[..count(self.deflate.total_out() - before_out)])?;
        Ok((count(self.deflate.total_in() - before_in), status))
    }
}

impl<W: Write> Write for Writer<W> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        if input.is_empty() {
            return Ok(0);
        }
        loop {
            let (consumed, _) = self.step(input, DeflateFlush::NoFlush)?;
            if consumed > 0 {
                return Ok(consumed);
            }
        }
    }

    /// Compressed data stays buffered until `finish`: a flush point would change the bytes.
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

/// One call moves at most one buffer, so the difference of two totals fits.
fn count(delta: u64) -> usize {
    usize::try_from(delta).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deflated(data: &[u8]) -> Vec<u8> {
        let mut writer = Writer::new(Vec::new(), -1);
        writer.write_all(data).unwrap();
        writer.finish().unwrap()
    }

    #[test]
    fn a_stream_round_trips_and_leaves_what_follows_unread() {
        let data: Vec<u8> = (0..200_000_u32).flat_map(|n| (n % 7919).to_le_bytes()).collect();
        let mut stored = deflated(&data);
        let length = stored.len();
        stored.extend_from_slice(b"next");
        let mut reader = Reader::new(&stored[..]);
        let mut back = Vec::new();
        reader.read_to_end(&mut back).unwrap();
        assert!(back == data);
        assert_eq!((reader.finished(), reader.consumed()), (true, length as u64));
        assert_eq!(reader.into_inner(), b"next");
    }

    #[test]
    fn truncated_and_corrupt_streams_are_errors() {
        let stored = deflated(b"some object content");
        let mut back = Vec::new();
        let cut = Reader::new(&stored[..stored.len() - 1]).read_to_end(&mut back).unwrap_err();
        assert_eq!(cut.kind(), io::ErrorKind::UnexpectedEof);
        let mut bad = stored;
        *bad.last_mut().unwrap() ^= 1;
        let bad = Reader::new(&bad[..]).read_to_end(&mut back).unwrap_err();
        assert_eq!(bad.kind(), io::ErrorKind::InvalidData);
    }
}
