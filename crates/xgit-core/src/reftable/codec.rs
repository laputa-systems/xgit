//! Integers and strings as the reftable format stores them, and the checksum of its footer.

use super::{Failure, Result};

/// The unread rest of a buffer. Every read checks the length first.
#[derive(Clone, Copy, Debug)]
pub(super) struct Input<'a>(pub(super) &'a [u8]);

impl<'a> Input<'a> {
    pub(super) fn take(&mut self, length: usize) -> Result<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(length).ok_or(Failure::Format)?;
        self.0 = rest;
        Ok(taken)
    }

    pub(super) fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let (taken, rest) = self.0.split_first_chunk().ok_or(Failure::Format)?;
        self.0 = rest;
        Ok(*taken)
    }

    /// The offset encoding of packs: each continuation adds one, so no value has two forms.
    pub(super) fn varint(&mut self) -> Result<u64> {
        let [mut byte] = self.array()?;
        let mut value = u64::from(byte & 0x7f);
        while byte & 0x80 != 0 {
            value = value.checked_add(1).filter(|value| value >> 57 == 0).ok_or(Failure::Format)?;
            [byte] = self.array()?;
            value = (value << 7) + u64::from(byte & 0x7f);
        }
        Ok(value)
    }

    pub(super) fn string(&mut self) -> Result<&'a [u8]> {
        let length = self.varint()?;
        self.take(usize::try_from(length).map_err(|_| Failure::Format)?)
    }
}

pub(super) fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    let mut bytes = [0; 10];
    let mut start = bytes.len() - 1;
    bytes[start] = low_bits(value);
    while value >> 7 != 0 {
        value = (value >> 7) - 1;
        start -= 1;
        bytes[start] = 0x80 | low_bits(value);
    }
    out.extend_from_slice(&bytes[start..]);
}

fn low_bits(value: u64) -> u8 {
    value.to_le_bytes()[0] & 0x7f
}

pub(super) fn put_string(out: &mut Vec<u8>, string: &[u8]) {
    put_varint(out, string.len() as u64);
    out.extend_from_slice(string);
}

pub(super) fn be24(bytes: [u8; 3]) -> u32 {
    u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])
}

pub(super) fn to_be24(value: u32) -> [u8; 3] {
    let [_, high, middle, low] = value.to_be_bytes();
    [high, middle, low]
}

pub(super) fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).take_while(|(a, b)| a == b).count()
}

pub(super) fn crc32(bytes: &[u8]) -> u32 {
    zlib_rs::crc32::crc32(0, bytes)
}

/// Splits `tables.list`. Empty lines are dropped, a missing final newline is an error.
pub(super) fn parse_names(text: &[u8]) -> Result<Vec<Vec<u8>>> {
    let Some(lines) = text.strip_suffix(b"\n") else {
        return if text.is_empty() { Ok(Vec::new()) } else { Err(Failure::Format) };
    };
    Ok(lines.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()).map(<[u8]>::to_vec).collect())
}
