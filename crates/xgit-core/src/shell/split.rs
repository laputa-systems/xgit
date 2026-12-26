use crate::ctype;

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
mod tests {
    use super::*;

    #[test]
    fn words_keep_quotes_escapes_and_empty_arguments() {
        assert_eq!(split_cmdline(b""), Ok(vec![b"".to_vec()]));
        assert_eq!(
            split_cmdline(b"a  b"),
            Ok(vec![b"a".to_vec(), b"b".to_vec()])
        );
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
