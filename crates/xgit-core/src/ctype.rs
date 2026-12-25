//! Character classes as upstream `ctype.c` defines them, which is not what C's locale or Rust says.

/// Upstream `isspace`. Vertical tab and form feed are not spaces to Git; where upstream calls the
/// C library instead, use [`crate::number::is_blank`].
pub fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

pub fn trim_start(text: &[u8]) -> &[u8] {
    &text[text.iter().take_while(|&&byte| is_space(byte)).count()..]
}

pub fn trim_end(text: &[u8]) -> &[u8] {
    &text[..text.len() - text.iter().rev().take_while(|&&byte| is_space(byte)).count()]
}

/// Upstream `strbuf_trim`.
pub fn trim(text: &[u8]) -> &[u8] {
    trim_end(trim_start(text))
}

/// `text` as upstream `vreportf` prints a message: control characters other than tab and newline
/// become question marks, so that a message cannot drive the terminal.
pub fn without_controls(text: &[u8]) -> Vec<u8> {
    let show = |&byte: &u8| if byte.is_ascii_control() && !matches!(byte, b'\t' | b'\n') { b'?' } else { byte };
    text.iter().map(show).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertical_tabs_and_form_feeds_are_text() {
        assert_eq!(trim(b" \r\n\x0c a\x0b \t"), b"\x0c a\x0b");
        assert_eq!(trim(b" \t"), b"");
    }

    #[test]
    fn messages_keep_only_harmless_controls() {
        assert_eq!(without_controls(b"a\x1b[31m\x7f\tb\n\r\xff"), b"a?[31m?\tb\n?\xff");
    }
}
