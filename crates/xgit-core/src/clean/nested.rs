//! Nested repository checks used while removing directories.
//!
//! Ported from upstream Git `setup.c` and `dir.c` (`is_nonbare_repository_dir`,
//! `read_gitfile_gently`, `read_gitfile_raw`, `is_git_directory`, `validate_headref`).

use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::Access;

use crate::ctype;
use crate::oid::{HashKind, Oid};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitfileError {
    Missing,
    StatFailed,
    IsADirectory,
    NotAFile,
    TooLarge,
    OpenFailed,
    ReadFailed,
    InvalidFormat,
    NoPath,
    NotARepo,
}

/// Upstream `is_nonbare_repository_dir`: whether `dirname` holds a non-bare repository, either
/// as a `.git` directory that looks like one or as a `.git` file naming one.
pub(crate) fn is_nonbare_repository_dir(root: &Path, dirname: &[u8]) -> bool {
    let mut dot_git = dirname.to_vec();
    if dot_git.last() != Some(&b'/') {
        dot_git.push(b'/');
    }
    dot_git.extend_from_slice(b".git");
    let path = root.join(OsStr::from_bytes(&dot_git));
    let read = read_gitfile_gently(&path);
    let valid_file = read.is_ok();
    let directory = !valid_file && is_git_directory(&path);
    let unreadable = matches!(read, Err(GitfileError::OpenFailed | GitfileError::ReadFailed));
    valid_file || directory || unreadable
}

fn read_gitfile_gently(path: &Path) -> std::result::Result<PathBuf, GitfileError> {
    let contents = read_gitfile_raw(path)?;
    let mut resolved = if contents.first() == Some(&b'/') {
        PathBuf::from(OsStr::from_bytes(&contents))
    } else {
        let path_bytes = path.as_os_str().as_bytes();
        match path_bytes.iter().rposition(|&byte| byte == b'/') {
            Some(slash) => {
                let mut joined = path_bytes[..=slash].to_vec();
                joined.extend_from_slice(&contents);
                PathBuf::from(OsStr::from_bytes(&joined))
            }
            None => PathBuf::from(OsStr::from_bytes(&contents)),
        }
    };
    if !is_git_directory(&resolved) {
        return Err(GitfileError::NotARepo);
    }
    resolved = fs::canonicalize(&resolved).map_err(|_| GitfileError::NotARepo)?;
    Ok(resolved)
}

fn read_gitfile_raw(path: &Path) -> std::result::Result<Vec<u8>, GitfileError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Err(GitfileError::Missing);
        }
        Err(_) => return Err(GitfileError::StatFailed),
    };
    if metadata.is_dir() {
        return Err(GitfileError::IsADirectory);
    }
    if !metadata.is_file() {
        return Err(GitfileError::NotAFile);
    }
    if metadata.len() > 1 << 20 {
        return Err(GitfileError::TooLarge);
    }
    let mut file = fs::File::open(path).map_err(|_| GitfileError::OpenFailed)?;
    let mut buffer = Vec::new();
    if file.read_to_end(&mut buffer).is_err() {
        return Err(GitfileError::ReadFailed);
    }
    let expected = metadata.len() as usize;
    if buffer.len() < expected {
        return Err(GitfileError::ReadFailed);
    }
    buffer.truncate(expected);
    if !buffer.starts_with(b"gitdir: ") {
        return Err(GitfileError::InvalidFormat);
    }
    let mut len = buffer.len();
    while len > 0 && matches!(buffer[len - 1], b'\n' | b'\r') {
        len -= 1;
    }
    if len < 9 {
        return Err(GitfileError::NoPath);
    }
    Ok(buffer[8..len].to_vec())
}

fn is_git_directory(path: &Path) -> bool {
    if !is_valid_head(&path.join("HEAD")) {
        return false;
    }
    let common = git_common_dir(path);
    let searchable = |path: &Path| rustix::fs::access(path, Access::EXEC_OK).is_ok();
    searchable(&common.join("objects")) && searchable(&common.join("refs"))
}

fn git_common_dir(git_dir: &Path) -> PathBuf {
    let pointer = git_dir.join("commondir");
    let Ok(text) = fs::read(&pointer) else {
        return git_dir.to_owned();
    };
    let mut end = text.len();
    while end > 0 && matches!(text[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    if end == 0 {
        return git_dir.to_owned();
    }
    let named = Path::new(OsStr::from_bytes(&text[..end]));
    if named.is_absolute() {
        named.to_owned()
    } else {
        git_dir.join(named)
    }
}

fn is_valid_head(path: &Path) -> bool {
    if let Ok(target) = fs::read_link(path) {
        return target.as_os_str().as_bytes().starts_with(b"refs/");
    }
    let mut text = Vec::new();
    let read = fs::File::open(path).and_then(|file| file.take(255).read_to_end(&mut text));
    if read.is_err() {
        return false;
    }
    if let Some(rest) = text.strip_prefix(b"ref:")
        && ctype::trim_start(rest).starts_with(b"refs/")
    {
        return true;
    }
    [HashKind::Sha256, HashKind::Sha1]
        .into_iter()
        .any(|kind| text.get(..kind.hex_len()).is_some_and(|hex| Oid::from_hex(kind, hex).is_some()))
}
