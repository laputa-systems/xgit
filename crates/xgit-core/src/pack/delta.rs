use crate::{Error, Result};

/// The sizes of the base and of the result that a delta declares. Works on a prefix of the
/// delta as long as it holds both numbers.
pub fn delta_sizes(delta: &[u8]) -> Option<(u64, u64)> {
    let (base, rest) = size(delta)?;
    let (result, _) = size(rest)?;
    Some((base, result))
}

fn size(bytes: &[u8]) -> Option<(u64, &[u8])> {
    let (mut value, mut shift) = (0_u64, 0);
    for (at, byte) in bytes.iter().enumerate() {
        let part = u64::from(byte & 0x7f);
        if shift >= u64::BITS || (part << shift) >> shift != part {
            return None;
        }
        value |= part << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            return Some((value, &bytes[at + 1..]));
        }
    }
    None
}

/// Rebuilds an object from its delta base. Upstream `patch_delta`.
pub fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    let wild = || Error::failed("failed to apply delta: delta replay has gone wild");
    let (base_size, rest) = size(delta).ok_or_else(wild)?;
    let (result_size, mut rest) = size(rest).ok_or_else(wild)?;
    if base_size != base.len() as u64 {
        return Err(Error::failed("failed to apply delta: the base has another size"));
    }
    let mut out = Vec::new();
    while let Some((&command, tail)) = rest.split_first() {
        rest = tail;
        let piece = if command & 0x80 != 0 {
            let mut field = |bits: std::ops::Range<u8>| -> Result<usize> {
                let mut value = 0;
                for (at, bit) in bits.enumerate() {
                    if command & (1 << bit) != 0 {
                        let (&byte, tail) = rest.split_first().ok_or_else(wild)?;
                        rest = tail;
                        value |= usize::from(byte) << (8 * at);
                    }
                }
                Ok(value)
            };
            let offset = field(0..4)?;
            let length = match field(4..7)? {
                0 => 0x10000,
                length => length,
            };
            let end = offset.checked_add(length).ok_or_else(wild)?;
            base.get(offset..end).ok_or_else(wild)?
        } else if command != 0 {
            let (piece, tail) = rest.split_at_checked(usize::from(command)).ok_or_else(wild)?;
            rest = tail;
            piece
        } else {
            return Err(Error::failed("failed to apply delta: unexpected delta opcode 0"));
        };
        if (out.len() + piece.len()) as u64 > result_size {
            return Err(wild());
        }
        out.extend_from_slice(piece);
    }
    if out.len() as u64 == result_size { Ok(out) } else { Err(wild()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_and_inserts_rebuild_the_object() {
        let delta = [&[11, 9, 0x91, 6, 5, 4][..], b"!abc"].concat();
        assert_eq!(apply_delta(b"hello world", &delta).unwrap(), b"world!abc");
        assert_eq!(delta_sizes(&delta), Some((11, 9)));
        let base = vec![7; 0x10001];
        assert_eq!(apply_delta(&base, &[0x81, 0x80, 4, 0x80, 0x80, 4, 0x80]).unwrap(), base[..0x10000]);
    }

    #[test]
    fn hostile_deltas_are_errors() {
        let bad: [&[u8]; 11] = [
            b"",
            &[3],
            &[4, 1, 1, b'x'],
            &[3, 1],
            &[3, 1, 0],
            &[3, 1, 2, b'x'],
            &[3, 1, 2, b'x', b'y'],
            &[3, 4, 0x91, 1],
            &[3, 4, 0x91, 1, 4],
            &[3, 4, 0x9f, 0xff, 0xff, 0xff, 0xff, 4],
            &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1],
        ];
        for delta in bad {
            assert!(apply_delta(b"abc", delta).is_err(), "{delta:?}");
        }
    }
}
