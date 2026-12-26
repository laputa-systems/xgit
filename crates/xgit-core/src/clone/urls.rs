//! Finding the source repository and naming the destination directory, as upstream
//! `get_repo_path`, `git_url_basename` and the local helpers in `dir.c` and `setup.c` do.

use std::ffi::OsString;
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use rustix::fs::Access;

use crate::environment::Environment;
use crate::error::message;
use crate::{Error, Result};

fn path_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

pub fn path_exists(path: &Path) -> bool {
    fs::metadata(path).is_ok()
}

pub fn is_empty_dir(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir(path) else { return false };
    entries.into_iter().next().is_none()
}

/// Upstream `strbuf_add_absolute_path`.
pub fn absolute_pathdup(environment: &Environment, path: &[u8]) -> Result<Vec<u8>> {
    if path.is_empty() {
        return Err(Error::fatal("The empty string is not a valid path"));
    }
    if path.first() == Some(&b'/') {
        return Ok(path.to_vec());
    }
    let cwd = std::env::current_dir().map_err(|error| Error::io("getcwd", Path::new("."), &error))?;
    let mut base = cwd.as_os_str().as_bytes().to_vec();
    if let Some(pwd) = environment.get("PWD") {
        let pwd_path = Path::new(pwd);
        let same = |path: &Path| fs::metadata(path).map(|m| (m.dev(), m.ino())).ok();
        if pwd.as_bytes() != cwd.as_os_str().as_bytes()
            && let (Some(cwd_id), Some(pwd_id)) = (same(&cwd), same(pwd_path))
            && cwd_id == pwd_id
        {
            base = pwd.as_bytes().to_vec();
        }
    }
    if base.last() != Some(&b'/') {
        base.push(b'/');
    }
    base.extend_from_slice(path);
    Ok(base)
}

/// Upstream `git_url_basename`.
pub fn git_url_basename(repo: &[u8], is_bundle: bool, is_bare: bool) -> Result<Vec<u8>> {
    let mut start = match repo.windows(3).position(|window| window == b"://") {
        Some(at) => at + 3,
        None => 0,
    };
    let mut ptr = start;
    while ptr < repo.len() && repo[ptr] != b'/' {
        if repo[ptr] == b'@' {
            start = ptr + 1;
        }
        ptr += 1;
    }
    let mut end = repo.len();
    while start < end && (repo[end - 1] == b'/' || crate::ctype::is_space(repo[end - 1])) {
        end -= 1;
    }
    if end.saturating_sub(start) > 5
        && repo[end - 5] == b'/'
        && &repo[end - 4..end] == b".git"
    {
        end -= 5;
        while start < end && repo[end - 1] == b'/' {
            end -= 1;
        }
    }
    if end < start {
        return Err(Error::fatal(
            "No directory name could be guessed.\nPlease specify a directory on the command line",
        ));
    }
    if !repo[start..end].contains(&b'/') && repo[start..end].contains(&b':') {
        let mut cut = end;
        while start < cut && repo[cut - 1].is_ascii_digit() && repo[cut - 1] != b':' {
            cut -= 1;
        }
        if start < cut && repo[cut - 1] == b':' {
            end = cut - 1;
        }
    }
    let mut component = end;
    while start < component && repo[component - 1] != b'/' && repo[component - 1] != b':' {
        component -= 1;
    }
    start = component;
    let suffix: &[u8] = if is_bundle { b".bundle" } else { b".git" };
    let mut len = end - start;
    if repo[start..start + len].ends_with(suffix) {
        len -= suffix.len();
    }
    if len == 0 || (len == 1 && repo[start] == b'/') {
        return Err(Error::fatal(
            "No directory name could be guessed.\nPlease specify a directory on the command line",
        ));
    }
    let mut dir = repo[start..start + len].to_vec();
    if is_bare {
        dir.extend_from_slice(b".git");
    }
    let mut out = Vec::with_capacity(dir.len());
    let mut previous_space = true;
    for &byte in &dir {
        let byte = if byte < 0x20 { b' ' } else { byte };
        if crate::ctype::is_space(byte) {
            if previous_space {
                continue;
            }
            previous_space = true;
        } else {
            previous_space = false;
        }
        out.push(byte);
    }
    if previous_space {
        out.pop();
    }
    Ok(out)
}

pub fn trim_trailing_slashes(path: &mut Vec<u8>) {
    while path.len() > 1 && path.last() == Some(&b'/') {
        path.pop();
    }
}

fn is_valid_head(path: &Path) -> bool {
    if let Ok(target) = fs::read_link(path) {
        return target.as_os_str().as_bytes().starts_with(b"refs/");
    }
    let mut buffer = Vec::new();
    let read = fs::File::open(path).and_then(|file| file.take(255).read_to_end(&mut buffer));
    if read.is_err() {
        return false;
    }
    if let Some(rest) = buffer.strip_prefix(b"ref:") {
        let rest = rest.iter().position(|&byte| !crate::ctype::is_space(byte)).map_or(&[][..], |at| &rest[at..]);
        return rest.starts_with(b"refs/");
    }
    let hex_len = |n: usize| buffer.len() >= n && buffer[..n].iter().all(u8::is_ascii_hexdigit);
    hex_len(40) || hex_len(64)
}

pub fn is_git_directory(environment: &Environment, path: &Path) -> bool {
    if !is_valid_head(&path.join("HEAD")) {
        return false;
    }
    let common = match crate::repository::common_dir(environment, path) {
        Ok(common) => common,
        Err(_) => return false,
    };
    let objects = environment
        .get("GIT_OBJECT_DIRECTORY")
        .map(PathBuf::from)
        .unwrap_or_else(|| common.join("objects"));
    let searchable = |path: &Path| rustix::fs::access(path, Access::EXEC_OK).is_ok();
    searchable(&objects) && searchable(&common.join("refs"))
}

/// Upstream `read_gitfile_gently` with the fatal error handling of `read_gitfile`.
pub fn read_gitfile(environment: &Environment, path: &Path) -> Result<Option<PathBuf>> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(Error::Fatal(message([&"error opening '" as _, &path as _, &"'" as _])));
        }
        Err(error) => return Err(Error::io("failed to stat", path, &error)),
    };
    if metadata.is_dir() {
        return Ok(None);
    }
    if !metadata.is_file() {
        return Ok(None);
    }
    if metadata.len() > (1 << 20) {
        return Err(Error::Fatal(message([&"too large to be a .git file: '" as _, &path as _, &"'" as _])));
    }
    let mut data = Vec::new();
    fs::File::open(path)
        .and_then(|mut file| file.read_to_end(&mut data))
        .map_err(|error| Error::io("error reading", path, &error))?;
    if !data.starts_with(b"gitdir: ") {
        return Err(Error::Fatal(message([&"invalid gitfile format: " as _, &path as _])));
    }
    let mut end = data.len();
    while end > 0 && matches!(data[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    if end < 9 {
        return Err(Error::Fatal(message([&"no path in gitfile: " as _, &path as _])));
    }
    let target = &data[8..end];
    let target_path = path_bytes_buf(target);
    let joined = path.parent().unwrap_or(Path::new("")).join(&target_path);
    if !is_git_directory(environment, &joined) {
        return Err(Error::Fatal(message([
            &"gitfile does not point to a valid repository: " as _,
            &path as _,
        ])));
    }
    fs::canonicalize(&joined).map(Some).map_err(|error| Error::io("Invalid path", &joined, &error))
}

fn path_bytes_buf(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

fn get_repo_path_1(environment: &Environment, path: &mut Vec<u8>) -> Result<Option<(Vec<u8>, bool)>> {
    let base_len = path.len();
    for suffix in [&b"/.git"[..], b"", b".git/.git", b".git"] {
        path.truncate(base_len);
        path.extend_from_slice(suffix);
        let candidate = path_bytes_buf(path);
        let Ok(metadata) = fs::metadata(&candidate) else { continue };
        if metadata.is_dir() {
            if is_git_directory(environment, &candidate) {
                return Ok(Some((path.clone(), false)));
            }
        } else if metadata.is_file() && metadata.len() > 8 {
            let mut signature = [0u8; 8];
            let read = fs::File::open(&candidate).and_then(|mut file| file.read_exact(&mut signature));
            if read.is_ok() && &signature == b"gitdir: " {
                if let Some(target) = read_gitfile(environment, &candidate)? {
                    let bytes = path_bytes(&target).to_vec();
                    return Ok(Some((bytes, false)));
                }
            }
        }
    }
    for suffix in [&b".bundle"[..], b""] {
        path.truncate(base_len);
        path.extend_from_slice(suffix);
        let candidate = path_bytes_buf(path);
        if fs::metadata(&candidate).is_ok_and(|metadata| metadata.is_file()) {
            return Ok(Some((path.clone(), true)));
        }
    }
    Ok(None)
}

/// Upstream `get_repo_path`. The path is absolute, not canonicalized, except that a gitfile
/// names the canonical directory it points to.
pub fn get_repo_path(environment: &Environment, repo: &[u8]) -> Result<Option<(PathBuf, bool)>> {
    let mut path = repo.to_vec();
    let Some((raw, is_bundle)) = get_repo_path_1(environment, &mut path)? else { return Ok(None) };
    let absolute = absolute_pathdup(environment, &raw)?;
    Ok(Some((PathBuf::from(OsString::from_vec(absolute)), is_bundle)))
}


/// Upstream `transport_anonymize_url`, as `fetch` displays it.
pub fn anonymize_url(url: &[u8]) -> Vec<u8> {
    crate::fetch::display::anonymize_url(url)
}





#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_basenames_follow_upstream() {
        let name = |url: &str, bundle: bool, bare: bool| {
            String::from_utf8(git_url_basename(url.as_bytes(), bundle, bare).unwrap()).unwrap()
        };
        assert_eq!(name("host:foo", false, false), "foo");
        assert_eq!(name("host:foo", false, true), "foo.git");
        assert_eq!(name("host:foo.git", false, false), "foo");
        assert_eq!(name("ssh://host/foo/", false, false), "foo");
        assert_eq!(name("ssh://host/", false, false), "host");
        assert_eq!(name("ssh://user:password@host/", false, false), "host");
        assert_eq!(name("ssh://user:password@host/test:1234", false, false), "1234");
        assert_eq!(name("ssh://host/foo@bar.git", false, false), "foo@bar");
        assert_eq!(name("b4", true, false), "b4");
        assert_eq!(name("b1.bundle", true, false), "b1");
        assert_eq!(name("foo/bar:baz", false, false), "baz");
    }
}

fn open_source_repository(
    environment: &Environment,
    repo_name: &[u8],
    source_path: Option<&Path>,
    is_bundle: bool,
) -> Option<crate::repository::Repository> {
    if is_bundle {
        return None;
    }
    if let Some(path) = source_path {
        return crate::connect::open_local_repository(environment, path.as_os_str().as_bytes()).ok();
    }
    let parsed = crate::connect::parse_connect_url(repo_name).ok()?;
    if matches!(parsed.scheme, crate::url::UrlScheme::Local | crate::url::UrlScheme::File) {
        return crate::connect::open_local_repository(environment, &parsed.path).ok();
    }
    None
}

/// The unborn branch the source's `HEAD` names, when it names one.
pub fn source_unborn_head(
    environment: &Environment,
    repo_name: &[u8],
    source_path: Option<&Path>,
    is_bundle: bool,
) -> Option<Vec<u8>> {
    let repository = open_source_repository(environment, repo_name, source_path, is_bundle)?;
    let refs = crate::refs::Refs::open(&repository).ok()?;
    let crate::refs::Target::Symbolic(target) = refs.read(b"HEAD").ok()?? else { return None };
    if !target.starts_with(b"refs/heads/") {
        return None;
    }
    if !crate::refname::check_refname_format(&target, crate::refname::RefNameOptions::default()) {
        return None;
    }
    Some(target)
}

fn tree_or_ref_has_gitlink(odb: &crate::odb::Odb, oid: &crate::oid::Oid, hash: crate::oid::HashKind, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    let Some(object) = odb.read(oid).ok().flatten() else { return false };
    match object.kind {
        crate::object::ObjectKind::Commit => {
            let Ok(Some(headers)) = odb.commit(oid) else { return false };
            tree_or_ref_has_gitlink(odb, &headers.tree, hash, depth + 1)
        }
        crate::object::ObjectKind::Tag => {
            let Some(tag) = crate::odb::Tag::parse(oid, &object.data).ok().flatten() else { return false };
            tree_or_ref_has_gitlink(odb, &tag.target, hash, depth + 1)
        }
        crate::object::ObjectKind::Tree => {
            for entry in crate::tree::entries(&object.data, hash) {
                let Ok(entry) = entry else { return false };
                if entry.mode == crate::tree::Mode::GITLINK {
                    return true;
                }
                if entry.mode == crate::tree::Mode::DIRECTORY
                    && tree_or_ref_has_gitlink(odb, &entry.oid, hash, depth + 1)
                {
                    return true;
                }
            }
            false
        }
        crate::object::ObjectKind::Blob => false,
    }
}

/// Whether any local branch or HEAD of the source tree holds a gitlink. `None` when the source
/// is not locally readable.
pub fn source_has_gitlinks(
    environment: &Environment,
    repo_name: &[u8],
    source_path: Option<&Path>,
    is_bundle: bool,
) -> Option<bool> {
    let repository = open_source_repository(environment, repo_name, source_path, is_bundle)?;
    let refs = crate::refs::Refs::open(&repository).ok()?;
    let odb = crate::odb::Odb::open(&repository, environment, &repository.git_dir, &refs).ok()?;
    let hash = repository.format.hash;
    let mut roots = Vec::new();
    if let Ok(crate::refs::Resolution::Found { oid, .. }) = refs.resolve(b"HEAD") {
        roots.push(oid);
    }
    for reference in refs.list(b"refs/heads/").ok().unwrap_or_default() {
        roots.push(reference.oid);
    }
    for root in roots {
        if tree_or_ref_has_gitlink(&odb, &root, hash, 0) {
            return Some(true);
        }
    }
    Some(false)
}
