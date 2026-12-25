//! Numbers at the start of a text, read as C's `strtol` does.

/// C `isspace` in the C locale, which the number readers of the C library skip.
pub fn is_blank(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `text` without the blanks that the C library skips before a number.
pub fn skip_blanks(text: &[u8]) -> &[u8] {
    &text[text.iter().take_while(|&&byte| is_blank(byte)).count()..]
}

/// A decimal number after optional blanks and sign, held to the range of `i64`, and the
/// index where it stops. `None` when there are no digits.
pub fn leading_decimal(text: &[u8]) -> Option<(i64, usize)> {
    let mut at = text.len() - skip_blanks(text).len();
    let negative = text.get(at) == Some(&b'-');
    if matches!(text.get(at), Some(b'-' | b'+')) {
        at += 1;
    }
    let digits = text[at..].iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let value = text[at..at + digits].iter().fold(0_i64, |value, byte| {
        let digit = i64::from(byte - b'0');
        let value = value.saturating_mul(10);
        if negative { value.saturating_sub(digit) } else { value.saturating_add(digit) }
    });
    Some((value, at + digits))
}

/// How [`strtoul`] chooses the base.
#[derive(Clone, Copy)]
pub enum Radix {
    Octal,
    Decimal,
    /// By a prefix: `0x` or `0`.
    Detect,
}

/// C `strtoul`: the number and what follows it, or 0 and the whole text without a number.
pub fn strtoul(text: &[u8], radix: Radix) -> (u64, &[u8]) {
    let (negative, unsigned) = match skip_blanks(text) {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        rest => (false, rest),
    };
    let (radix, digits) = match (radix, unsigned) {
        (Radix::Detect, [b'0', b'x' | b'X', digit, ..]) if digit.is_ascii_hexdigit() => (16, &unsigned[2..]),
        (Radix::Detect, [b'0', ..]) | (Radix::Octal, _) => (8, unsigned),
        _ => (10, unsigned),
    };
    let digit = |byte: &u8| char::from(*byte).to_digit(radix);
    let length = digits.iter().position(|byte| digit(byte).is_none()).unwrap_or(digits.len());
    if length == 0 {
        return (0, text);
    }
    let (digits, rest) = digits.split_at(length);
    let value = digits.iter().filter_map(digit).try_fold(0_u64, |value, digit| {
        value.checked_mul(radix.into())?.checked_add(digit.into())
    });
    let value = value.map_or(u64::MAX, |value| if negative { value.wrapping_neg() } else { value });
    (value, rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_decimals_stop_where_strtol_does() {
        assert_eq!(leading_decimal(b" \t+12x"), Some((12, 5)));
        assert_eq!(leading_decimal(b"-7"), Some((-7, 2)));
        assert_eq!(leading_decimal(b"-9223372036854775808"), Some((i64::MIN, 20)));
        assert_eq!(leading_decimal(b"99999999999999999999"), Some((i64::MAX, 20)));
        assert_eq!(leading_decimal(b"- 1"), None);
        assert_eq!(leading_decimal(b""), None);
    }

    #[test]
    fn strtoul_reads_like_c() {
        let auto = |text: &'static str| strtoul(text.as_bytes(), Radix::Detect);
        assert_eq!(auto("12"), (12, &b""[..]));
        assert_eq!(auto(" +0x1Fg"), (31, &b"g"[..]));
        assert_eq!(auto("0x"), (0, &b"x"[..]));
        assert_eq!(auto("017"), (15, &b""[..]));
        assert_eq!(auto("-1"), (u64::MAX, &b""[..]));
        assert_eq!(auto("99999999999999999999"), (u64::MAX, &b""[..]));
        assert_eq!(auto("x"), (0, &b"x"[..]));
        assert_eq!(strtoul(b"100648 a", Radix::Octal), (0o10064, &b"8 a"[..]));
        assert_eq!(strtoul(b"0x10", Radix::Decimal), (0, &b"x10"[..]));
    }
}
