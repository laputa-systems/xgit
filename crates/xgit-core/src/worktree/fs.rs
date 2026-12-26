use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::{Error, Result};

pub const GITFILE_ERR_STAT_FAILED: u8 = 1;
pub const GITFILE_ERR_NOT_A_FILE: u8 = 2;
pub const GITFILE_ERR_OPEN_FAILED: u8 = 3;
pub const GITFILE_ERR_READ_FAILED: u8 = 4;
pub const GITFILE_ERR_INVALID_FORMAT: u8 = 5;
pub const GITFILE_ERR_NO_PATH: u8 = 6;
pub const GITFILE_ERR_NOT_A_REPO: u8 = 7;
pub const GITFILE_ERR_TOO_LARGE: u8 = 8;
pub const GITFILE_ERR_MISSING: u8 = 9;
pub const GITFILE_ERR_IS_A_DIR: u8 = 10;

pub fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

pub fn path_from(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

pub fn trim_newlines(text: &[u8]) -> &[u8] {
    let mut end = text.len();
    while end > 0 && matches!(text[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &text[..end]
}

pub fn is_absolute(bytes: &[u8]) -> bool {
    bytes.first() == Some(&b'/')
}

pub fn strip_suffix<'a>(text: &'a [u8], suffix: &[u8]) -> &'a [u8] {
    text.strip_suffix(suffix).unwrap_or(text)
}

pub fn file_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

pub fn is_directory(path: &Path) -> bool {
    fs::metadata(path).map(|meta| meta.is_dir()).unwrap_or(false)
}

pub fn is_empty_dir(path: &Path) -> bool {
    let Ok(mut entries) = fs::read_dir(path) else { return false };
    entries.next().is_none()
}

fn strip_last_component(resolved: &mut Vec<u8>) {
    if resolved == b"/" {
        return;
    }
    while resolved.len() > 1 && resolved.last() != Some(&b'/') {
        resolved.pop();
    }
    if resolved.len() > 1 {
        resolved.pop();
    }
    if resolved.is_empty() {
        resolved.push(b'/');
    }
}

fn real_path_result(path: &Path, forgiving: bool) -> std::result::Result<Vec<u8>, (Vec<u8>, io::Error)> {
    let input = path.as_os_str().as_bytes();
    if input.is_empty() {
        return Err((Vec::new(), io::Error::from_raw_os_error(2)));
    }
    let (mut resolved, mut remaining) = if input[0] == b'/' {
        (b"/".to_vec(), input[1..].to_vec())
    } else {
        let cwd = std::env::current_dir()
            .map_err(|error| (input.to_vec(), error))?;
        let mut cwd_bytes = cwd.as_os_str().as_bytes().to_vec();
        while cwd_bytes.len() > 1 && cwd_bytes.last() == Some(&b'/') {
            cwd_bytes.pop();
        }
        (cwd_bytes, input.to_vec())
    };
    let mut symlinks = 0usize;
    loop {
        while remaining.first() == Some(&b'/') {
            remaining.remove(0);
        }
        if remaining.is_empty() {
            break;
        }
        let (component, rest) = match remaining.iter().position(|&byte| byte == b'/') {
            Some(at) => (remaining[..at].to_vec(), remaining[at + 1..].to_vec()),
            None => (remaining.clone(), Vec::new()),
        };
        remaining = rest;
        if component == b"." {
            continue;
        }
        if component == b".." {
            strip_last_component(&mut resolved);
            continue;
        }
        if resolved.last() != Some(&b'/') {
            resolved.push(b'/');
        }
        resolved.extend_from_slice(&component);
        match fs::symlink_metadata(OsStr::from_bytes(&resolved)) {
            Ok(meta) if meta.file_type().is_symlink() => {
                symlinks += 1;
                if symlinks > 40 {
                    return Err((resolved, io::Error::from_raw_os_error(40)));
                }
                let link = fs::read_link(OsStr::from_bytes(&resolved))
                    .map_err(|error| (resolved.clone(), error))?;
                let link_bytes = link.as_os_str().as_bytes().to_vec();
                if is_absolute(&link_bytes) {
                    resolved = b"/".to_vec();
                } else {
                    strip_last_component(&mut resolved);
                }
                let mut next = link_bytes;
                if !remaining.is_empty() {
                    while remaining.first() == Some(&b'/') {
                        remaining.remove(0);
                    }
                    if !remaining.is_empty() {
                        next.push(b'/');
                        next.extend_from_slice(&remaining);
                    }
                }
                remaining = next;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let trailing = remaining.iter().any(|&byte| byte != b'/');
                if !forgiving && trailing {
                    return Err((resolved, error));
                }
            }
            Err(error) => return Err((resolved, error)),
        }
    }
    Ok(resolved)
}

/// Upstream `strbuf_realpath`: the last component may be missing, and with `forgiving` any number.
pub fn real_path(path: &Path, forgiving: bool) -> Option<PathBuf> {
    real_path_result(path, forgiving).ok().map(|bytes| path_from(&bytes))
}

pub fn real_path_die(path: &Path, forgiving: bool) -> Result<PathBuf> {
    match real_path_result(path, forgiving) {
        Ok(bytes) => Ok(path_from(&bytes)),
        Err((resolved, error)) => {
            let name = if resolved.is_empty() { path.as_os_str().as_bytes() } else { &resolved };
            let reason = format!(": {}", errno_text(&error));
            Err(Error::Fatal(message([
                &"Invalid path '" as _,
                &name as _,
                &"'" as _,
                &reason as _,
            ])))
        }
    }
}

pub fn read_gitfile_raw(path: &Path) -> std::result::Result<Vec<u8>, u8> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            return Err(GITFILE_ERR_MISSING);
        }
        Err(_) => return Err(GITFILE_ERR_STAT_FAILED),
    };
    if meta.is_dir() {
        return Err(GITFILE_ERR_IS_A_DIR);
    }
    if !meta.is_file() {
        return Err(GITFILE_ERR_NOT_A_FILE);
    }
    if meta.len() > (1 << 20) {
        return Err(GITFILE_ERR_TOO_LARGE);
    }
    let data = fs::read(path).map_err(|error| {
        if error.kind() == io::ErrorKind::PermissionDenied {
            GITFILE_ERR_OPEN_FAILED
        } else {
            GITFILE_ERR_READ_FAILED
        }
    })?;
    if !data.starts_with(b"gitdir: ") {
        return Err(GITFILE_ERR_INVALID_FORMAT);
    }
    let trimmed = trim_newlines(&data);
    if trimmed.len() < 9 {
        return Err(GITFILE_ERR_NO_PATH);
    }
    Ok(trimmed[8..].to_vec())
}

fn valid_head(path: &Path) -> bool {
    if let Ok(target) = fs::read_link(path) {
        return target.as_os_str().as_bytes().starts_with(b"refs/");
    }
    let mut text = Vec::new();
    let read = fs::File::open(path)
        .and_then(|file| io::Read::read_to_end(&mut io::Read::take(file, 255), &mut text));
    if read.is_err() {
        return false;
    }
    if let Some(target) = text.strip_prefix(b"ref:") {
        return crate::ctype::trim_start(target).starts_with(b"refs/");
    }
    [crate::oid::HashKind::Sha256, crate::oid::HashKind::Sha1]
        .into_iter()
        .any(|kind| text.get(..kind.hex_len()).is_some_and(|hex| crate::oid::Oid::from_hex(kind, hex).is_some()))
}

pub fn is_git_directory(path: &Path) -> bool {
    if !valid_head(&path.join("HEAD")) {
        return false;
    }
    let common = match fs::read(path.join("commondir")) {
        Ok(text) if !text.is_empty() => {
            let trimmed = trim_newlines(&text);
            match real_path(&path.join(OsStr::from_bytes(trimmed)), false) {
                Some(common) => common,
                None => return false,
            }
        }
        _ => path.to_owned(),
    };
    let accessible = |path: &Path| rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok();
    accessible(&common.join("objects")) && accessible(&common.join("refs"))
}

pub fn read_gitfile_gently(path: &Path) -> std::result::Result<Vec<u8>, u8> {
    let mut contents = read_gitfile_raw(path)?;
    if !is_absolute(&contents)
        && let Some(at) = path.as_os_str().as_bytes().iter().rposition(|&byte| byte == b'/')
    {
        let mut joined = path.as_os_str().as_bytes()[..=at].to_vec();
        joined.extend_from_slice(&contents);
        contents = joined;
    }
    if !is_git_directory(&path_from(&contents)) {
        return Err(GITFILE_ERR_NOT_A_REPO);
    }
    match real_path_die(&path_from(&contents), false) {
        Ok(resolved) => Ok(bytes(&resolved).to_vec()),
        Err(_) => Err(GITFILE_ERR_NOT_A_REPO),
    }
}

pub fn remove_recursively(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if meta.is_dir() {
        for entry in fs::read_dir(path)? {
            remove_recursively(&entry?.path())?;
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

fn disposition(byte: u8) -> u8 {
    match byte {
        0 => 1,
        b'/' => 1,
        b'.' => 2,
        b'{' => 3,
        b'*' => 5,
        b' ' | b':' | b'?' | b'[' | b'\\' | b'^' | b'~' | 0x01..=0x1f | 0x7f => 4,
        _ => 0,
    }
}

pub fn sanitize_refname_component(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut last = 0u8;
    let mut at = 0usize;
    while at < input.len() {
        let ch = input[at];
        at += 1;
        let disp = disposition(ch);
        if disp != 1 {
            out.push(ch);
        }
        match disp {
            1 => break,
            2 => {
                if last == b'.' && !out.is_empty() {
                    out.pop();
                }
            }
            3 => {
                if last == b'@' && !out.is_empty() {
                    let end = out.len() - 1;
                    out[end] = b'-';
                }
            }
            4 => {
                if let Some(last) = out.last_mut() {
                    *last = b'-';
                }
            }
            5 => {
                if let Some(last) = out.last_mut() {
                    *last = b'-';
                }
            }
            _ => {}
        }
        last = ch;
    }
    if out.is_empty() {
        return out;
    }
    if out[0] == b'.' {
        out[0] = b'-';
    }
    while out.ends_with(b".lock") {
        out.truncate(out.len() - 5);
    }
    out
}

pub fn worktree_basename(path: &[u8]) -> Vec<u8> {
    let mut end = path.len();
    while end > 0 && path[end - 1] == b'/' {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && path[start - 1] != b'/' {
        start -= 1;
    }
    path[start..end].to_vec()
}
