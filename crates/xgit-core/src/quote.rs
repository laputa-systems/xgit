/// Appends `text` as one POSIX shell word. Upstream `sq_quote_buf`.
pub fn shell(text: &[u8], out: &mut Vec<u8>) {
    out.push(b'\'');
    for &byte in text {
        if byte == b'\'' || byte == b'!' {
            out.extend_from_slice(&[b'\'', b'\\', byte, b'\'']);
        } else {
            out.push(byte);
        }
    }
    out.push(b'\'');
}

/// Reads one word written by [`shell`] and returns it with the text after it.
pub fn shell_unquote(text: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut rest = text.strip_prefix(b"'")?;
    let mut word = Vec::new();
    loop {
        let end = rest.iter().position(|&byte| byte == b'\'')?;
        word.extend_from_slice(&rest[..end]);
        rest = &rest[end + 1..];
        match rest {
            [b'\\', escaped @ (b'\'' | b'!'), b'\'', tail @ ..] => {
                word.push(*escaped);
                rest = tail;
            }
            _ => return Some((word, rest)),
        }
    }
}

/// Reads a C-style quoted string at the start of `input`, returning the content and bytes
/// consumed. Upstream `unquote_c_style`.
pub fn unquote_c_style(input: &[u8]) -> Option<(Vec<u8>, usize)> {
    if input.first() != Some(&b'"') {
        return None;
    }
    let mut out = Vec::new();
    let mut at = 1;
    loop {
        let byte = *input.get(at)?;
        at += 1;
        match byte {
            b'"' => return Some((out, at)),
            b'\\' => {
                let escape = *input.get(at)?;
                at += 1;
                let decoded = match escape {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0x0b,
                    b'\\' | b'"' => escape,
                    b'0'..=b'3' => {
                        let d1 = *input.get(at)?;
                        let d2 = *input.get(at + 1)?;
                        if !(b'0'..=b'7').contains(&d1) || !(b'0'..=b'7').contains(&d2) {
                            return None;
                        }
                        at += 2;
                        ((escape - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0')
                    }
                    _ => return None,
                };
                out.push(decoded);
            }
            _ => out.push(byte),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_style_strings_unquote_or_are_rejected() {
        assert_eq!(unquote_c_style(b"\"a\\tb\\001\\\"\" rest"), Some((b"a\tb\x01\"".to_vec(), 12)));
        for bad in [&b"\"open"[..], b"bare", b"\"\\400\"", b"\"\\q\"", b"\"\\01\""] {
            assert_eq!(unquote_c_style(bad), None);
        }
    }

    #[test]
    fn shell_words_round_trip() {
        for text in [&b"plain"[..], b"", b"it's", b"!bang", b"\xff\n'"] {
            let mut quoted = Vec::new();
            shell(text, &mut quoted);
            quoted.extend_from_slice(b" next");
            assert_eq!(shell_unquote(&quoted), Some((text.to_vec(), &b" next"[..])));
        }
        assert_eq!(shell_unquote(b"'open"), None);
        assert_eq!(shell_unquote(b"bare"), None);
    }
}
