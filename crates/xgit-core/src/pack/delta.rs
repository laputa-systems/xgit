use crate::{Error, Result};

/// The shortest delta: two sizes of one byte and an instruction with one operand.
const SHORTEST: usize = 4;

/// Why a delta does not apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeltaError {
    /// The delta is no delta, or is for a base of another size.
    Mismatch,
    /// It reads past the base or the delta, or does not build an object of the declared size.
    Wild,
    /// The reserved instruction.
    OpcodeZero,
}

impl DeltaError {
    /// What upstream reports before the caller's own message.
    pub fn detail(self) -> Option<&'static str> {
        match self {
            Self::Mismatch => None,
            Self::Wild => Some("delta replay has gone wild"),
            Self::OpcodeZero => Some("unexpected delta opcode 0"),
        }
    }
}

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

/// [`patch`] for callers that report one line.
pub fn apply_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    patch(base, delta).map_err(|error| {
        let detail = error.detail().unwrap_or("the base has another size");
        Error::failed(format!("failed to apply delta: {detail}"))
    })
}

/// Rebuilds an object from its delta base. Upstream `patch_delta`.
pub fn patch(base: &[u8], delta: &[u8]) -> Result<Vec<u8>, DeltaError> {
    if delta.len() < SHORTEST {
        return Err(DeltaError::Mismatch);
    }
    let (base_size, rest) = size(delta).ok_or(DeltaError::Mismatch)?;
    let (result_size, instructions) = size(rest).ok_or(DeltaError::Wild)?;
    if base_size != base.len() as u64 {
        return Err(DeltaError::Mismatch);
    }
    // No allocation follows a declared size before the instructions have confirmed it.
    let mut total = 0;
    replay(base, instructions, |piece| {
        total += piece.len() as u64;
        if total > result_size { Err(DeltaError::Wild) } else { Ok(()) }
    })?;
    if total != result_size {
        return Err(DeltaError::Wild);
    }
    let mut out = Vec::with_capacity(usize::try_from(total).map_err(|_| DeltaError::Wild)?);
    replay(base, instructions, |piece| {
        out.extend_from_slice(piece);
        Ok(())
    })?;
    Ok(out)
}

/// Gives `place` the pieces of the result in order.
fn replay(
    base: &[u8],
    mut rest: &[u8],
    mut place: impl FnMut(&[u8]) -> Result<(), DeltaError>,
) -> Result<(), DeltaError> {
    let wild = || DeltaError::Wild;
    while let Some((&command, tail)) = rest.split_first() {
        rest = tail;
        let piece = if command & 0x80 != 0 {
            let mut field = |bits: std::ops::Range<u8>| -> Result<usize, DeltaError> {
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
            return Err(DeltaError::OpcodeZero);
        };
        place(piece)?;
    }
    Ok(())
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
        assert_eq!(patch(b"abc", &[4, 1, 1, b'x']), Err(DeltaError::Mismatch));
        assert_eq!(patch(b"abc", &[3, 4, 0x91, 1, 4]), Err(DeltaError::Wild));
        assert_eq!(patch(b"abc", &[3, 1, 0, 0]), Err(DeltaError::OpcodeZero));
    }
}
