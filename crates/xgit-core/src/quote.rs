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

#[cfg(test)]
mod tests {
    use super::*;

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
