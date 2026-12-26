use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::config::parse_bool;
use crate::oid::Oid;
use crate::refname::{RefNameOptions, check_refname_format};
use crate::refs::{Refs, Resolution, Target};
use crate::repository::Repository;
use crate::Result;

use super::fs::{bytes, path_from, real_path, real_path_die, strip_suffix, trim_newlines};

#[derive(Clone, Debug)]
pub struct Worktree {
    pub path: Vec<u8>,
    pub id: Option<Vec<u8>>,
    pub is_main: bool,
    pub is_bare: bool,
    pub is_current: bool,
    pub head_ref: Option<Vec<u8>>,
    pub head_oid: Oid,
    pub is_detached: bool,
    pub lock_reason: Option<Vec<u8>>,
    pub prune_reason: Option<Vec<u8>>,
}

impl Worktree {
    pub fn git_dir(&self, repository: &Repository) -> PathBuf {
        match &self.id {
            Some(id) => repository.common_dir.join("worktrees").join(OsStr::from_bytes(id)),
            None => repository.common_dir.clone(),
        }
    }
}

fn head_info(refs: &Refs, hash: crate::oid::HashKind) -> (Option<Vec<u8>>, Oid, bool, bool) {
    let raw = match refs.read(b"HEAD") {
        Ok(Some(target)) => target,
        _ => return (None, Oid::null(hash), false, false),
    };
    match raw {
        Target::Symbolic(name) => {
            let valid = check_refname_format(&name, RefNameOptions { allow_onelevel: true, refspec_pattern: false });
            if !valid {
                return (None, Oid::null(hash), false, false);
            }
            let oid = match refs.resolve(&name) {
                Ok(Resolution::Found { oid, .. }) => oid,
                _ => Oid::null(hash),
            };
            (Some(name), oid, false, true)
        }
        Target::Oid(oid) => (None, oid, true, true),
        Target::Broken => (None, Oid::null(hash), false, false),
    }
}

fn main_worktree_path(common_dir: &Path) -> Vec<u8> {
    let resolved = real_path_die(common_dir, false).unwrap_or_else(|_| common_dir.to_path_buf());
    let raw = bytes(&resolved).to_vec();
    strip_suffix(&raw, b"/.git").to_vec()
}

fn main_bare(repository: &Repository, is_current: bool) -> Result<bool> {
    if repository.config.flag("core.bare")? == Some(true) {
        return Ok(true);
    }
    if is_current {
        return Ok(false);
    }
    let config_file = repository.common_dir.join("config.worktree");
    let Ok(text) = fs::read(&config_file) else { return Ok(false) };
    let (entries, _) = crate::config::parse_text(&text);
    let mut bare = false;
    for entry in entries {
        if entry.key == b"core.bare" {
            if let Some(value) = entry.value
                && let Some(flag) = parse_bool(&value)
            {
                bare = flag;
            }
            break;
        }
    }
    Ok(bare)
}

fn lock_reason(repository: &Repository, id: &[u8]) -> Result<Option<Vec<u8>>> {
    let path = repository.common_dir.join("worktrees").join(OsStr::from_bytes(id)).join("locked");
    if fs::symlink_metadata(&path).is_err() {
        return Ok(None);
    }
    let text = fs::read(&path).map_err(|error| crate::Error::io("failed to read", &path, &error))?;
    Ok(Some(crate::ctype::trim(&text).to_vec()))
}

/// The path named by `worktrees/<id>/gitdir` and whether that path is absolute.
pub fn linked_path(repository: &Repository, id: &[u8]) -> Option<(Vec<u8>, bool)> {
    let dir = repository.common_dir.join("worktrees").join(OsStr::from_bytes(id));
    let text = fs::read(dir.join("gitdir")).ok()?;
    if text.is_empty() {
        return None;
    }
    let raw = trim_newlines(&text).to_vec();
    let absolute = raw.first() == Some(&b'/');
    let mut path = raw;
    if path.ends_with(b"/.git") {
        path.truncate(path.len() - 5);
    }
    if !absolute {
        let mut joined = bytes(&dir).to_vec();
        joined.push(b'/');
        joined.extend_from_slice(&path);
        path = match real_path(&path_from(&joined), true) {
            Some(found) => bytes(&found).to_vec(),
            None => joined,
        };
    }
    Some((path, absolute))
}

pub fn worktree_refs(repository: &Repository, git_dir: &Path) -> Result<Refs> {
    let view = Repository {
        git_dir: git_dir.to_owned(),
        common_dir: repository.common_dir.clone(),
        work_tree: None,
        worktree_config_is_bogus: repository.worktree_config_is_bogus,
        format: repository.format.clone(),
        config: repository.config.clone(),
        setup: repository.setup.clone(),
    };
    Refs::open(&view)
}

/// Upstream `get_worktrees`.
pub fn get_worktrees(repository: &Repository, _refs: &Refs) -> Result<Vec<Worktree>> {
    let hash = repository.format.hash;
    let current_git_dir = fs::canonicalize(&repository.git_dir).unwrap_or_else(|_| repository.git_dir.clone());
    let main_path = main_worktree_path(&repository.common_dir);
    let main_is_current = fs::canonicalize(&repository.common_dir)
        .map(|path| path == current_git_dir)
        .unwrap_or(false);
    let main_bare = main_bare(repository, main_is_current)?;
    let main_refs = worktree_refs(repository, &repository.common_dir)?;
    let (head_ref, head_oid, is_detached, _) = head_info(&main_refs, hash);
    let mut entries = vec![Worktree {
        path: main_path,
        id: None,
        is_main: true,
        is_bare: main_bare,
        is_current: main_is_current,
        head_ref,
        head_oid,
        is_detached,
        lock_reason: None,
        prune_reason: None,
    }];
    let linked = repository.common_dir.join("worktrees");
    if let Ok(read) = fs::read_dir(&linked) {
        for entry in read.flatten() {
            let id = entry.file_name().as_os_str().as_bytes().to_vec();
            let Some((path, _)) = linked_path(repository, &id) else { continue };
            let dir = linked.join(OsStr::from_bytes(&id));
            let is_current = fs::canonicalize(&dir).map(|p| p == current_git_dir).unwrap_or(false);
            let (head_ref, head_oid, is_detached) = match worktree_refs(repository, &dir) {
                Ok(wt_refs) => {
                    let (head_ref, head_oid, is_detached, _) = head_info(&wt_refs, hash);
                    (head_ref, head_oid, is_detached)
                }
                Err(_) => (None, Oid::null(hash), false),
            };
            entries.push(Worktree {
                path,
                id: Some(id),
                is_main: false,
                is_bare: false,
                is_current,
                head_ref,
                head_oid,
                is_detached,
                lock_reason: None,
                prune_reason: None,
            });
        }
    }
    for entry in &mut entries {
        if let Some(id) = &entry.id {
            entry.lock_reason = lock_reason(repository, id)?;
        }
    }
    Ok(entries)
}

/// Upstream `should_prune_worktree`. `Some((reason, path))`; reason empty means kept.
pub fn should_prune_worktree(repository: &Repository, id: &[u8], expire: u64) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
    let dir = repository.common_dir.join("worktrees").join(OsStr::from_bytes(id));
    if !super::fs::is_directory(&dir) {
        return Some((b"not a valid directory".to_vec(), None));
    }
    if super::fs::file_exists(&dir.join("locked")) {
        return None;
    }
    let gitdir_file = dir.join("gitdir");
    if fs::metadata(&gitdir_file).is_err() {
        return Some((b"gitdir file does not exist".to_vec(), None));
    }
    let data = match fs::read(&gitdir_file) {
        Ok(data) => data,
        Err(error) => {
            let mut reason = b"unable to read gitdir file (".to_vec();
            reason.extend_from_slice(crate::error::errno_text(&error).as_bytes());
            reason.push(b')');
            return Some((reason, None));
        }
    };
    let path = trim_newlines(&data).to_vec();
    if path.is_empty() {
        return Some((b"invalid gitdir file".to_vec(), None));
    }
    let dotgit = if path.first() == Some(&b'/') {
        path
    } else {
        let mut joined = bytes(&dir).to_vec();
        joined.push(b'/');
        joined.extend_from_slice(&path);
        match real_path(&path_from(&joined), true) {
            Some(found) => bytes(&found).to_vec(),
            None => joined,
        }
    };
    if !super::fs::file_exists(&path_from(&dotgit)) {
        let index = dir.join("index");
        let mtime = fs::metadata(&index)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        if fs::metadata(&index).is_err() || mtime <= expire {
            return Some((b"gitdir file points to non-existent location".to_vec(), None));
        }
    }
    Some((Vec::new(), Some(dotgit)))
}

pub fn prune_reason(repository: &Repository, wt: &mut Worktree, expire: u64) {
    if wt.is_main {
        wt.prune_reason = None;
        return;
    }
    let Some(id) = wt.id.clone() else { return };
    match should_prune_worktree(repository, &id, expire) {
        Some((reason, _)) if !reason.is_empty() => wt.prune_reason = Some(reason),
        _ => wt.prune_reason = None,
    }
}

/// Upstream `find_worktree_by_suffix`.
fn by_suffix<'a>(list: &'a [Worktree], suffix: &[u8]) -> Option<&'a Worktree> {
    if suffix.is_empty() {
        return None;
    }
    let mut found = None;
    let mut count = 0usize;
    for wt in list {
        if wt.path.len() < suffix.len() {
            continue;
        }
        let start = wt.path.len() - suffix.len();
        let boundary = start == 0 || wt.path[start - 1] == b'/';
        if boundary && &wt.path[start..] == suffix {
            found = Some(wt);
            count += 1;
        }
    }
    (count == 1).then_some(found).flatten()
}

/// Upstream `find_worktree_by_path`.
fn by_path<'a>(list: &'a [Worktree], path: &Path) -> Option<&'a Worktree> {
    let target = real_path(path, false)?;
    let target = bytes(&target);
    for wt in list {
        let Some(candidate) = real_path(Path::new(OsStr::from_bytes(&wt.path)), false) else { continue };
        if bytes(&candidate) == target {
            return Some(wt);
        }
    }
    None
}

/// Upstream `find_worktree`.
pub fn find_worktree<'a>(list: &'a [Worktree], prefix: &[u8], arg: &[u8]) -> Option<&'a Worktree> {
    if let Some(found) = by_suffix(list, arg) {
        return Some(found);
    }
    let prefixed = if prefix.is_empty() || arg.first() == Some(&b'/') {
        arg.to_vec()
    } else {
        [prefix, arg].concat()
    };
    by_path(list, Path::new(OsStr::from_bytes(&prefixed)))
}

/// Upstream `find_worktree_by_path`.
pub fn find_by_path<'a>(list: &'a [Worktree], path: &Path) -> Option<&'a Worktree> {
    by_path(list, path)
}
