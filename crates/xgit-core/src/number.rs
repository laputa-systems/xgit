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
}
