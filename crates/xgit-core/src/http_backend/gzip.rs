//! Gzip request bodies. Upstream `http-backend.c` inflates them with zlib's gzip-only window.

use std::io::Read;

use zlib_rs::{Inflate, InflateFlush, Status};

use crate::{Error, Result};

fn truncated() -> Error {
    Error::fatal("request ended in the middle of the gzip stream")
}

fn zlib_error(error: zlib_rs::InflateError) -> Error {
    let code = match error {
        zlib_rs::InflateError::NeedDict { .. } => 2,
        zlib_rs::InflateError::StreamError => -2,
        zlib_rs::InflateError::DataError => -3,
        zlib_rs::InflateError::MemError => -4,
    };
    Error::fatal(format!("zlib error inflating request, result {code}"))
}

/// Inflates one gzip member held in memory. Trailing bytes after the member are ignored.
pub(super) fn inflate_all(input: &[u8]) -> Result<Vec<u8>> {
    if input.is_empty() {
        return Err(truncated());
    }
    let mut inflate = Inflate::new(true, 31);
    let mut out = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut at = 0usize;
    loop {
        let before_in = inflate.total_in();
        let before_out = inflate.total_out();
        let status = inflate
            .decompress(&input[at..], &mut buffer, InflateFlush::NoFlush)
            .map_err(zlib_error)?;
        at += (inflate.total_in() - before_in) as usize;
        let written = (inflate.total_out() - before_out) as usize;
        out.extend_from_slice(&buffer[..written]);
        if status == Status::StreamEnd {
            return Ok(out);
        }
        if written == 0 && at >= input.len() {
            return Err(truncated());
        }
        if written == 0 && at < input.len() {
            continue;
        }
    }
}

/// Streams one gzip member from `input`, never reading more than `limit` compressed bytes.
/// The member must end before the input does, as upstream's inflate request does.
pub(super) fn inflate_stream(
    input: &mut dyn Read,
    limit: Option<u64>,
    write: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut inflate = Inflate::new(true, 31);
    let mut in_buffer = [0u8; 8192];
    let mut out_buffer = [0u8; 8192];
    let mut remaining = limit;
    let mut filled = 0usize;
    let mut at = 0usize;
    loop {
        if at >= filled {
            match read_chunk(input, &mut in_buffer, &mut remaining) {
                Some(amount) => {
                    filled = amount;
                    at = 0;
                }
                None => return drain_pending(&mut inflate, &mut out_buffer, write),
            }
        }
        let before_in = inflate.total_in();
        let before_out = inflate.total_out();
        let status = inflate
            .decompress(&in_buffer[at..filled], &mut out_buffer, InflateFlush::NoFlush)
            .map_err(zlib_error)?;
        at += (inflate.total_in() - before_in) as usize;
        let written = (inflate.total_out() - before_out) as usize;
        if written > 0 {
            write(&out_buffer[..written])?;
        }
        match status {
            Status::StreamEnd => return Ok(()),
            Status::Ok | Status::BufError => {
                if written == 0 && at >= filled && remaining == Some(0) {
                    return drain_pending(&mut inflate, &mut out_buffer, write);
                }
            }
        }
    }
}

fn read_chunk(input: &mut dyn Read, buffer: &mut [u8], remaining: &mut Option<u64>) -> Option<usize> {
    let want = match remaining {
        Some(0) => return None,
        Some(left) => (*left).min(buffer.len() as u64) as usize,
        None => buffer.len(),
    };
    match input.read(&mut buffer[..want]) {
        Ok(0) | Err(_) => None,
        Ok(amount) => {
            if let Some(left) = remaining.as_mut() {
                *left -= amount as u64;
            }
            Some(amount)
        }
    }
}

fn drain_pending(
    inflate: &mut Inflate,
    out_buffer: &mut [u8; 8192],
    write: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    loop {
        let before_out = inflate.total_out();
        let status = inflate
            .decompress(&[], out_buffer, InflateFlush::NoFlush)
            .map_err(zlib_error)?;
        let written = (inflate.total_out() - before_out) as usize;
        if written > 0 {
            write(&out_buffer[..written])?;
        }
        match status {
            Status::StreamEnd => return Ok(()),
            _ if written == 0 => return Err(truncated()),
            _ => {}
        }
    }
}
