//! The `.git/rebase-apply` state directory of `git am`. Ported from upstream `builtin/am.c`
//! and `sequencer.c`.

use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::ctype::{is_space, trim};
use crate::error::errno_text;
use crate::quote;
use crate::{Error, Result};

pub fn directory(repository: &crate::repository::Repository) -> PathBuf {
    repository.git_dir.join("rebase-apply")
}

pub fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

pub fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub fn is_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

pub fn is_regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

pub fn is_empty_or_missing(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) => meta.len() == 0,
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

pub fn in_progress(dir: &Path) -> bool {
    is_dir(dir) && is_regular(&path(dir, "last")) && is_regular(&path(dir, "next"))
}

pub fn remove_directory(dir: &Path) {
    if let Err(error) = fs::remove_dir_all(dir)
        && error.kind() != io::ErrorKind::NotFound
    {
        let _ = error;
    }
}

pub fn unlink(path: &Path) {
    let _ = fs::remove_file(path);
}

pub fn write_text(dir: &Path, name: &str, text: &[u8]) -> Result<()> {
    let target = path(dir, name);
    match crate::sequencer::write_atomic(&target, text) {
        Ok(()) => Ok(()),
        Err(crate::sequencer::Failure::Fatal(error)) => Err(error),
        Err(crate::sequencer::Failure::Printed) => {
            Err(Error::Fatal(b"could not write state file".to_vec()))
        }
    }
}

/// Writes a line-terminated state value, as upstream `write_file` does.
pub fn write_state_text(dir: &Path, name: &str, text: &[u8]) -> Result<()> {
    if text.last().is_some_and(|&byte| byte != b'\n') {
        let mut line = text.to_vec();
        line.push(b'\n');
        return write_text(dir, name, &line);
    }
    write_text(dir, name, text)
}

pub fn write_bool(dir: &Path, name: &str, value: bool) -> Result<()> {
    write_state_text(dir, name, if value { b"t" } else { b"f" })
}

pub fn write_count(dir: &Path, name: &str, value: i32) -> Result<()> {
    write_state_text(dir, name, value.to_string().as_bytes())
}

/// Reads a state file, trimming whitespace; `None` when it does not exist.
pub fn read_trimmed(dir: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let target = path(dir, name);
    match fs::read(&target) {
        Ok(data) => Ok(Some(trim(&data).to_vec())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::io("could not read", &target, &error)),
    }
}

pub fn read_count(dir: &Path, name: &str) -> Result<Option<i32>> {
    let Some(text) = read_trimmed(dir, name)? else { return Ok(None) };
    let mut rest = text.as_slice();
    let negative = rest.first() == Some(&b'-');
    if negative || rest.first() == Some(&b'+') {
        rest = &rest[1..];
    }
    let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let mut value: i64 = 0;
    for &byte in &rest[..digits] {
        value = value.saturating_mul(10).saturating_add(i64::from(byte - b'0'));
    }
    if negative {
        value = -value;
    }
    Ok(Some(i32::try_from(value).unwrap_or(0)))
}

pub enum AuthorScript {
    Missing,
    Fields { name: Vec<u8>, email: Vec<u8>, date: Vec<u8> },
}

/// Upstream `read_author_script` with `allow_missing`. A missing or empty file has no fields.
pub fn read_author_script(dir: &Path) -> Result<AuthorScript> {
    let target = path(dir, "author-script");
    let data = match fs::read(&target) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(AuthorScript::Missing),
        Err(error) => {
            let reason = errno_text(&error);
            return Err(Error::Failed {
                message: [
                    b"could not open '".as_slice(),
                    target.as_os_str().as_bytes(),
                    b"' for reading: ",
                    reason.as_bytes(),
                ]
                .concat(),
                status: 1,
            });
        }
    };
    if data.is_empty() {
        return Ok(AuthorScript::Missing);
    }
    let mut name: Option<Vec<u8>> = None;
    let mut email: Option<Vec<u8>> = None;
    let mut date: Option<Vec<u8>> = None;
    let mut rest = &data[..];
    let mut problem: Option<Vec<u8>> = None;
    while !rest.is_empty() {
        let line_end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
        let line = &rest[..line_end];
        rest = if line_end < rest.len() { &rest[line_end + 1..] } else { &[] };
        let Some(eq) = line.iter().position(|&byte| byte == b'=') else {
            problem = Some([b"no key present in '", line, b"'"].concat());
            break;
        };
        let key = &line[..eq];
        let raw = &line[eq + 1..];
        let Some((value, after)) = quote::shell_unquote(raw) else {
            problem = Some([b"unable to dequote value of '", key, b"'"].concat());
            break;
        };
        if !after.is_empty() {
            problem = Some([b"unable to dequote value of '", key, b"'"].concat());
            break;
        }
        let slot = match key {
            b"GIT_AUTHOR_NAME" => &mut name,
            b"GIT_AUTHOR_EMAIL" => &mut email,
            b"GIT_AUTHOR_DATE" => &mut date,
            _ => {
                problem = Some([b"unknown variable '", key, b"'"].concat());
                continue;
            }
        };
        if slot.is_some() {
            let text = [b"'", key, b"' already given"].concat();
            problem = Some(text);
        } else {
            *slot = Some(value);
        }
    }
    if let Some(problem) = problem {
        return Err(Error::Failed { message: problem, status: 1 });
    }
    let missing_name = name.is_none();
    let missing_email = email.is_none();
    let missing_date = date.is_none();
    if !missing_name && !missing_email && !missing_date {
        return Ok(AuthorScript::Fields {
            name: name.unwrap_or_default(),
            email: email.unwrap_or_default(),
            date: date.unwrap_or_default(),
        });
    }
    let mut missing = Vec::new();
    if missing_name {
        missing.extend_from_slice(b"missing 'GIT_AUTHOR_NAME'\n");
    }
    if missing_email {
        missing.extend_from_slice(b"missing 'GIT_AUTHOR_EMAIL'\n");
    }
    if missing_date {
        missing.extend_from_slice(b"missing 'GIT_AUTHOR_DATE'\n");
    }
    Err(Error::Failed { message: missing, status: 1 })
}

pub fn write_author_script(
    dir: &Path,
    name: &[u8],
    email: &[u8],
    date: &[u8],
) -> Result<()> {
    let mut out = b"GIT_AUTHOR_NAME=".to_vec();
    quote::shell(name, &mut out);
    out.extend_from_slice(b"\nGIT_AUTHOR_EMAIL=");
    quote::shell(email, &mut out);
    out.extend_from_slice(b"\nGIT_AUTHOR_DATE=");
    quote::shell(date, &mut out);
    out.push(b'\n');
    write_text(dir, "author-script", &out)
}

/// Upstream `sq_quote_argv`: each word quoted, with a leading space.
pub fn quote_argv(tokens: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for token in tokens {
        out.push(b' ');
        quote::shell(token, &mut out);
    }
    out
}

/// Upstream `sq_dequote_to_strvec`.
pub fn dequote_argv(text: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut tokens = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let (word, after) = quote::shell_unquote(rest)?;
        tokens.push(word);
        if after.is_empty() {
            break;
        }
        if !is_space(after[0]) {
            return None;
        }
        let mut next = &after[1..];
        while !next.is_empty() && is_space(next[0]) {
            next = &next[1..];
        }
        rest = next;
    }
    Some(tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_quotes_and_dequotes() {
        for tokens in [
            vec![b"--reject".to_vec()],
            vec![b"--directory=frotz nitfol".to_vec()],
            vec![b"-C1".to_vec(), b"it's!".to_vec()],
        ] {
            let quoted = quote_argv(&tokens);
            assert_eq!(dequote_argv(trim(&quoted)), Some(tokens));
        }
        assert_eq!(dequote_argv(b"'a' 'b"), None);
        assert_eq!(dequote_argv(b"bare"), None);
    }
}
