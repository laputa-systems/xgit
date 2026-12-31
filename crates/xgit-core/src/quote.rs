use crate::ctype;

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

/// Appends `text` as one shell word, quoted only if it needs to be. Upstream
/// `sq_quote_buf_pretty`.
pub fn shell_if_needed(text: &[u8], out: &mut Vec<u8>) {
    let is_plain = |byte: &u8| byte.is_ascii_alphanumeric() || b"+,-./:=@_^".contains(byte);
    if !text.is_empty() && text.iter().all(is_plain) {
        out.extend_from_slice(text);
    } else {
        shell(text, out);
    }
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

/// Appends `text` as it is, or in double quotes with C escapes when it holds a quote, a
/// backslash or a control byte. With `quote_path`, the value of `core.quotePath`, bytes from
/// 0x80 also count. Upstream `quote_c_style`.
pub fn quote_c_style(text: &[u8], quote_path: bool, out: &mut Vec<u8>) {
    let is_plain = |byte: u8| match byte {
        b'"' | b'\\' => false,
        b' '..=b'~' => true,
        0x80.. => !quote_path,
        _ => false,
    };
    if text.iter().all(|&byte| is_plain(byte)) {
        out.extend_from_slice(text);
        return;
    }
    out.push(b'"');
    for &byte in text {
        if is_plain(byte) {
            out.push(byte);
            continue;
        }
        out.push(b'\\');
        match byte {
            0x07 => out.push(b'a'),
            0x08 => out.push(b'b'),
            b'\t' => out.push(b't'),
            b'\n' => out.push(b'n'),
            0x0b => out.push(b'v'),
            0x0c => out.push(b'f'),
            b'\r' => out.push(b'r'),
            b'"' | b'\\' => out.push(byte),
            _ => out.extend([byte >> 6, (byte >> 3) & 7, byte & 7].map(|digit| b'0' + digit)),
        }
    }
    out.push(b'"');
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
    fn c_style_quotes_only_what_needs_it() {
        let quoted = |text: &[u8], quote_path| {
            let mut out = Vec::new();
            quote_c_style(text, quote_path, &mut out);
            out
        };
        assert_eq!(quoted(b"a b~", true), b"a b~");
        assert_eq!(quoted(b"\xc3\xa9", false), b"\xc3\xa9");
        assert_eq!(quoted(b"\xc3\xa9", true), b"\"\\303\\251\"");
        let odd = b"\x01\x07\x08\t\n\x0b\x0c\r\x7f\"\\z";
        assert_eq!(quoted(odd, false), b"\"\\001\\a\\b\\t\\n\\v\\f\\r\\177\\\"\\\\z\"");
        assert_eq!(unquote_c_style(&quoted(odd, true)), Some((odd.to_vec(), 29)));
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

/// Splits a command line the way upstream `split_cmdline` does.
pub fn split_cmdline(line: &[u8]) -> std::result::Result<Vec<Vec<u8>>, &'static str> {
    let mut buffer = line.to_vec();
    buffer.push(0);
    let mut starts = vec![0usize];
    let mut quoted: Option<u8> = None;
    let (mut src, mut dst) = (0usize, 0usize);
    while buffer[src] != 0 {
        let c = buffer[src];
        if quoted.is_none() && ctype::is_space(c) {
            buffer[dst] = 0;
            dst += 1;
            src += 1;
            while buffer[src] != 0 && ctype::is_space(buffer[src]) {
                src += 1;
            }
            starts.push(dst);
        } else if quoted.is_none() && (c == b'\'' || c == b'"') {
            quoted = Some(c);
            src += 1;
        } else if Some(c) == quoted {
            quoted = None;
            src += 1;
        } else {
            let mut byte = c;
            if byte == b'\\' && quoted != Some(b'\'') {
                src += 1;
                byte = buffer[src];
                if byte == 0 {
                    return Err("cmdline ends with \\");
                }
            }
            buffer[dst] = byte;
            dst += 1;
            src += 1;
        }
    }
    buffer[dst] = 0;
    if quoted.is_some() {
        return Err("unclosed quote");
    }
    if starts.len() >= i32::MAX as usize {
        return Err("too many arguments");
    }
    let words = starts
        .into_iter()
        .map(|start| {
            let end = buffer[start..].iter().position(|&byte| byte == 0).unwrap_or(0);
            buffer[start..start + end].to_vec()
        })
        .collect();
    Ok(words)
}

#[cfg(test)]
mod split_tests {
    use super::*;

    #[test]
    fn words_keep_quotes_escapes_and_empty_arguments() {
        assert_eq!(split_cmdline(b""), Ok(vec![b"".to_vec()]));
        assert_eq!(split_cmdline(b"a  b"), Ok(vec![b"a".to_vec(), b"b".to_vec()]));
        assert_eq!(
            split_cmdline(b"echoargs   'x y'  "),
            Ok(vec![b"echoargs".to_vec(), b"x y".to_vec(), b"".to_vec()])
        );
        assert_eq!(
            split_cmdline(b"a\"b c\"d e"),
            Ok(vec![b"ab cd".to_vec(), b"e".to_vec()])
        );
        assert_eq!(split_cmdline(b"a\\ b"), Ok(vec![b"a b".to_vec()]));
        assert_eq!(
            split_cmdline(b"a '' b"),
            Ok(vec![b"a".to_vec(), b"".to_vec(), b"b".to_vec()])
        );
        assert_eq!(split_cmdline(b"a 'b\\c'"), Ok(vec![b"a".to_vec(), b"b\\c".to_vec()]));
    }

    #[test]
    fn malformed_lines_are_rejected() {
        assert_eq!(split_cmdline(b"echoargs 'a"), Err("unclosed quote"));
        assert_eq!(split_cmdline(b"a \"open"), Err("unclosed quote"));
        assert_eq!(split_cmdline(b"echoargs a\\"), Err("cmdline ends with \\"));
    }
}
