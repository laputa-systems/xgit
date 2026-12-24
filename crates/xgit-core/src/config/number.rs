//! Numbers and truth values as settings spell them. Ported from upstream `parse.c`.

use super::parse::is_space;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NumberError {
    InvalidUnit,
    OutOfRange,
}

impl NumberError {
    pub(super) fn text(self) -> &'static str {
        match self {
            Self::InvalidUnit => "invalid unit",
            Self::OutOfRange => "out of range",
        }
    }
}

/// C `strtoimax` with base 0: the value and where it stops. Digits past the range of `i64`
/// are consumed before the error is reported.
fn integer_prefix(text: &[u8]) -> Result<(i64, usize), NumberError> {
    let mut at = text.iter().take_while(|&&byte| is_space(byte)).count();
    let negative = text.get(at) == Some(&b'-');
    if matches!(text.get(at), Some(b'-' | b'+')) {
        at += 1;
    }
    let digit = |at: usize, radix: u32| text.get(at).and_then(|&byte| char::from(byte).to_digit(radix));
    let radix = match (text.get(at), text.get(at + 1)) {
        (Some(b'0'), Some(b'x' | b'X')) if digit(at + 2, 16).is_some() => {
            at += 2;
            16
        }
        (Some(b'0'), _) => 8,
        _ => 10,
    };
    let start = at;
    let mut magnitude = Some(0_i64);
    while let Some(digit) = digit(at, radix) {
        let digit = if negative { -i64::from(digit) } else { i64::from(digit) };
        magnitude = magnitude.and_then(|value| value.checked_mul(i64::from(radix))?.checked_add(digit));
        at += 1;
    }
    if at == start {
        return Err(NumberError::InvalidUnit);
    }
    Ok((magnitude.ok_or(NumberError::OutOfRange)?, at))
}

/// Upstream `git_parse_signed`: from `-max - 1` to `max`.
pub(super) fn parse_signed(value: &[u8], max: i64) -> Result<i64, NumberError> {
    let (number, end) = integer_prefix(value)?;
    let factor = match &value[end..] {
        b"" => 1,
        b"k" | b"K" => 1 << 10,
        b"m" | b"M" => 1 << 20,
        b"g" | b"G" => 1 << 30,
        _ => return Err(NumberError::InvalidUnit),
    };
    if number > max / factor || number < (-max - 1) / factor {
        return Err(NumberError::OutOfRange);
    }
    Ok(number * factor)
}

/// Upstream `git_parse_ulong` where `unsigned long` has 64 bits. Values from 2^63 on are refused.
pub(super) fn parse_unsigned(value: &[u8]) -> Result<u64, NumberError> {
    if value.contains(&b'-') {
        return Err(NumberError::InvalidUnit);
    }
    Ok(parse_signed(value, i64::MAX)?.cast_unsigned())
}

/// Upstream `git_parse_int`.
pub(super) fn parse_int(value: &[u8]) -> Result<i64, NumberError> {
    parse_signed(value, i64::from(i32::MAX))
}

/// A decimal, hexadecimal or octal integer with an optional `k`, `m` or `g` suffix.
pub fn parse_integer(value: &[u8]) -> Option<i64> {
    parse_signed(value, i64::MAX).ok()
}

/// Upstream `git_parse_maybe_bool_text`: the words, not numbers.
pub(super) fn parse_bool_word(value: &[u8]) -> Option<bool> {
    let is = |word: &str| value.eq_ignore_ascii_case(word.as_bytes());
    if is("true") || is("yes") || is("on") {
        Some(true)
    } else if value.is_empty() || is("false") || is("no") || is("off") {
        Some(false)
    } else {
        None
    }
}

/// Upstream `git_parse_maybe_bool`, including integers.
pub fn parse_bool(value: &[u8]) -> Option<bool> {
    parse_bool_word(value).or_else(|| parse_int(value).ok().map(|number| number != 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_follow_strtoimax_and_units() {
        assert_eq!(parse_integer(b"1k"), Some(1024));
        assert_eq!(parse_integer(b"-2G"), Some(-(2 << 30)));
        assert_eq!(parse_integer(b"0x10"), Some(16));
        assert_eq!(parse_integer(b"010"), Some(8));
        assert_eq!(parse_integer(b"\x0b +7"), Some(7));
        for bad in ["1x", "", " ", "-", "0x", "08", "1 k", "1kk", "+-1"] {
            assert_eq!(parse_signed(bad.as_bytes(), i64::MAX), Err(NumberError::InvalidUnit), "{bad:?}");
        }
        for far in ["9223372036854775807k", "99999999999999999999x", "-9223372036854775809"] {
            assert_eq!(parse_signed(far.as_bytes(), i64::MAX), Err(NumberError::OutOfRange), "{far:?}");
        }
        assert_eq!(parse_int(b"2g"), Err(NumberError::OutOfRange));
        assert_eq!(parse_int(b"-2147483648"), Ok(-2_147_483_648));
        assert_eq!(parse_int(b"-2097153k"), Err(NumberError::OutOfRange));
    }

    #[test]
    fn sizes_have_no_sign() {
        assert_eq!(parse_unsigned(b"2m"), Ok(2 << 20));
        assert_eq!(parse_unsigned(b"-1"), Err(NumberError::InvalidUnit));
    }

    #[test]
    fn booleans_are_words_or_32_bit_numbers() {
        assert_eq!(parse_bool(b"Yes"), Some(true));
        assert_eq!(parse_bool(b""), Some(false));
        assert_eq!(parse_bool(b"2"), Some(true));
        assert_eq!(parse_bool(b"0x0"), Some(false));
        assert_eq!(parse_bool(b"maybe"), None);
        assert_eq!(parse_bool(b"3000000000"), None);
    }
}
