//! Appending command-line trailers to a tag message.

use crate::ctype;
use crate::{Error, Result};

fn separator(line: &[u8]) -> Option<usize> {
    let separators = b"=:";
    let mut whitespace = false;
    for (at, &byte) in line.iter().enumerate() {
        if separators.contains(&byte) {
            if !whitespace && line[at..].starts_with(b"://") {
                return None;
            }
            return Some(at);
        }
        if !whitespace && (byte.is_ascii_alphanumeric() || byte == b'-') {
            continue;
        }
        if at != 0 && (byte == b' ' || byte == b'\t') {
            whitespace = true;
            continue;
        }
        break;
    }
    None
}

fn parse_arg(arg: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    if arg.is_empty() {
        return Err(Error::Failed { message: b"empty --trailer argument".to_vec(), status: 1 });
    }
    let Some(at) = separator(arg) else {
        return Ok((ctype::trim(arg).to_vec(), Vec::new()));
    };
    if at == 0 {
        let mut text = b"invalid trailer '".to_vec();
        text.extend_from_slice(arg);
        text.extend_from_slice(b"': missing key before separator");
        return Err(Error::Failed { message: text, status: 1 });
    }
    Ok((ctype::trim(&arg[..at]).to_vec(), ctype::trim(&arg[at + 1..]).to_vec()))
}

fn format_trailers(args: &[Vec<u8>]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for arg in args {
        let (token, value) = parse_arg(arg)?;
        out.extend_from_slice(&token);
        let last = token.iter().rev().find(|byte| !ctype::is_space(**byte)).copied();
        if last.is_some_and(|byte| byte != b':') {
            out.extend_from_slice(b": ");
        }
        out.extend_from_slice(&value);
        out.push(b'\n');
    }
    Ok(out)
}

fn line_is_trailer(line: &[u8]) -> bool {
    separator(line).is_some_and(|at| at >= 1) && !line.first().is_some_and(|byte| ctype::is_space(*byte))
}

fn trailer_block_start(text: &[u8]) -> usize {
    let mut start = text.len();
    let mut at = 0usize;
    let mut block = text.len();
    let mut saw_blank = false;
    while at < text.len() {
        let end = text[at..].iter().position(|&byte| byte == b'\n').map_or(text.len(), |offset| at + offset);
        let line = &text[at..end];
        if line.is_empty() {
            saw_blank = true;
            block = end + usize::from(end < text.len());
        } else if saw_blank {
            let tail = &text[block..];
            let all = tail.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()).all(line_is_trailer);
            if all {
                start = block;
                break;
            }
            saw_blank = false;
        }
        at = if end < text.len() { end + 1 } else { end };
    }
    let _ = at;
    start
}

pub(super) fn amend(message: &mut Vec<u8>, args: &[Vec<u8>]) -> Result<()> {
    let added = format_trailers(args)?;
    let start = trailer_block_start(message);
    let has_block = start < message.len();
    if has_block {
        if !message.ends_with(b"\n") {
            message.push(b'\n');
        }
        message.extend_from_slice(&added);
        return Ok(());
    }
    if let Some(&last) = message.last()
        && last != b'\n'
    {
        message.push(b'\n');
    }
    if !message.ends_with(b"\n\n") && !message.is_empty() {
        message.push(b'\n');
    }
    message.extend_from_slice(&added);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailers_are_appended_after_a_blank_line() {
        let mut message = b"create tag with trailers\n".to_vec();
        assert!(amend(&mut message, &[b"my-trailer=here".to_vec(), b"alt-trailer: there".to_vec()]).is_ok());
        assert_eq!(message, b"create tag with trailers\n\nmy-trailer: here\nalt-trailer: there\n");
    }
}
