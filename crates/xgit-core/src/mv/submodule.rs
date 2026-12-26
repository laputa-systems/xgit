//! Submodule moves: `.gitmodules` path updates, worktree gitfiles and nested submodules.
//! Ported from upstream Git `submodule.c`, `submodule-config.c`, `dir.c` and `setup.c`.

use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::{self, Change, Pattern, WriteOptions};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::index::{Index, Stage, Worktree};
use crate::odb::Notices;
use crate::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use crate::repository::{Discovery, Repository};
use crate::tree::Mode;
use crate::{Error, Result};

fn split_key<'a>(key: &'a [u8], section: &[u8]) -> Option<(Option<&'a [u8]>, &'a [u8])> {
    let dot = key.iter().position(|&byte| byte == b'.')?;
    if !key[..dot].eq_ignore_ascii_case(section) {
        return None;
    }
    let rest = &key[dot + 1..];
    match rest.iter().rposition(|&byte| byte == b'.') {
        Some(last) => Some((Some(&rest[..last]), &rest[last + 1..])),
        None => Some((None, rest)),
    }
}

fn trim_end_newlines(data: &[u8]) -> &[u8] {
    let mut end = data.len();
    while end > 0 && matches!(data[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &data[..end]
}

fn valid_head(data: &[u8]) -> bool {
    if data.starts_with(b"ref: ") {
        return true;
    }
    let hex = trim_end_newlines(data);
    matches!(hex.len(), 40 | 64) && hex.iter().all(u8::is_ascii_hexdigit)
}

fn is_git_directory(path: &Path) -> bool {
    let Ok(head) = fs::read(path.join("HEAD")) else { return false };
    if !valid_head(&head) {
        return false;
    }
    let common = match fs::read(path.join("commondir")) {
        Ok(data) => {
            let trimmed = trim_end_newlines(&data);
            let bytes = trimmed;
            if bytes.first() == Some(&b'/') {
                PathBuf::from(crate::mv::plan::path_from_bytes(bytes))
            } else {
                path.join(crate::mv::plan::path_from_bytes(bytes))
            }
        }
        Err(_) => path.to_path_buf(),
    };
    common.join("objects").is_dir() && common.join("refs").is_dir()
}

/// Upstream `read_gitfile`: the git directory named by a `.git` file, `None` when the path is
/// missing or a directory, and fatal errors for malformed files.
pub(super) fn read_gitfile(root: &Path, path: &[u8]) -> Result<Option<PathBuf>> {
    let full = crate::mv::plan::join(root, path);
    let meta = match fs::metadata(&full) {
        Ok(meta) => meta,
        Err(_) => return Ok(None),
    };
    if meta.is_dir() || !meta.is_file() {
        return Ok(None);
    }
    let shown = crate::mv::plan::path_from_bytes(path);
    if meta.len() > 1 << 20 {
        return Err(Error::fatal(message([
            &"too large to be a .git file: '" as _,
            &shown as _,
            &"'" as _,
        ])));
    }
    let mut file = fs::File::open(&full).map_err(|error| {
        Error::fatal(message([
            &"error opening '" as _,
            &shown as _,
            &"': " as _,
            &errno_text(&error) as _,
        ]))
    })?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .map_err(|_| Error::fatal(message([&"error reading " as _, &shown as _])))?;
    if !data.starts_with(b"gitdir: ") {
        return Err(Error::fatal(message([&"invalid gitfile format: " as _, &shown as _])));
    }
    let trimmed = trim_end_newlines(&data);
    if trimmed.len() < 9 {
        return Err(Error::fatal(message([&"no path in gitfile: " as _, &shown as _])));
    }
    let contents = &trimmed[8..];
    let joined = if contents.first() == Some(&b'/') {
        PathBuf::from(crate::mv::plan::path_from_bytes(contents))
    } else {
        match path.iter().rposition(|&byte| byte == b'/') {
            Some(slash) => {
                let mut combined = path[..=slash].to_vec();
                combined.extend_from_slice(contents);
                PathBuf::from(crate::mv::plan::path_from_bytes(&combined))
            }
            None => PathBuf::from(crate::mv::plan::path_from_bytes(contents)),
        }
    };
    let target = crate::mv::plan::join(root, joined.as_os_str().as_bytes());
    if !is_git_directory(&target) {
        return Err(Error::fatal(message([
            &"gitfile does not point to a valid repository: " as _,
            &shown as _,
        ])));
    }
    let resolved = fs::canonicalize(&target).map_err(|_| {
        Error::fatal(message([&"gitfile does not point to a valid repository: " as _, &shown as _]))
    })?;
    Ok(Some(resolved))
}

/// Upstream `is_staging_gitmodules_ok`.
pub(super) fn is_staging_gitmodules_ok(index: &Index, worktree: &Worktree<'_>) -> Result<bool> {
    let Some(entry) = index.find(b".gitmodules", Stage::Merged)? else { return Ok(true) };
    let Ok(meta) = worktree.lstat(b".gitmodules") else { return Ok(true) };
    Ok(!worktree.ie_modified(index, entry, &meta)?)
}

/// Upstream `is_gitmodules_unmerged`.
pub(super) fn is_gitmodules_unmerged(index: &Index) -> Result<bool> {
    if index.find(b".gitmodules", Stage::Merged)?.is_some() {
        return Ok(false);
    }
    Ok(index.entries().iter().any(|entry| entry.path == b".gitmodules"))
}

/// Upstream `update_path_in_gitmodules`. Returns true when `.gitmodules` was changed.
pub(super) fn update_path_in_gitmodules(
    repository: &Repository,
    environment: &Environment,
    index: &Index,
    root: &Path,
    notices: &Notices,
    oldpath: &[u8],
    newpath: &[u8],
) -> Result<bool> {
    let gitmodules = root.join(".gitmodules");
    if fs::symlink_metadata(&gitmodules).is_err() {
        return Ok(false);
    }
    if is_gitmodules_unmerged(index)? {
        return Err(Error::fatal(
            "Cannot change unmerged .gitmodules, resolve merge conflicts first",
        ));
    }
    let data = fs::read(&gitmodules).map_err(|error| Error::io("unable to read", &gitmodules, &error))?;
    let (entries, _) = config::parse_text(&data);
    let mut found = None;
    for entry in entries {
        if let Some((Some(name), subkey)) = split_key(&entry.key, b"submodule")
            && subkey.eq_ignore_ascii_case(b"path")
            && entry.value.as_deref() == Some(oldpath)
        {
            found = Some(name.to_vec());
            break;
        }
    }
    let Some(name) = found else {
        notices.warning(message([&"Could not find section in .gitmodules where path=" as _, &oldpath as _]));
        return Ok(false);
    };
    let mut key = b"submodule.".to_vec();
    key.extend_from_slice(&name);
    key.extend_from_slice(b".path");
    let options = WriteOptions::new(environment, &repository.config)?;
    let change = Change {
        key: &key,
        value: Some(newpath),
        pattern: Pattern::Any,
        comment: None,
        replace_all: false,
    };
    match config::set_multivar(&gitmodules, &gitmodules, &change, options, notices) {
        Ok(()) => Ok(true),
        Err(_) => {
            notices.warning(message([&"Could not update .gitmodules entry " as _, &key as _]));
            Ok(false)
        }
    }
}

fn open_submodule(
    environment: &Environment,
    git_dir: &Path,
    work_tree: &Path,
) -> Result<Option<Repository>> {
    let work = match fs::canonicalize(work_tree) {
        Ok(path) => path,
        Err(_) => return Ok(None),
    };
    let git_dir = fs::canonicalize(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
    let mut environment = environment.clone();
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
    ] {
        environment.remove(name);
    }
    environment.set("GIT_DIR", git_dir.as_os_str());
    environment.set("GIT_WORK_TREE", work.as_os_str());
    match Repository::discover(&environment, &work)? {
        Discovery::Found(repository) => Ok(Some(repository)),
        Discovery::NotFound(_) => Ok(None),
    }
}

fn module_name_for_path(data: &[u8], path: &[u8]) -> Option<Vec<u8>> {
    let (entries, _) = config::parse_text(data);
    for entry in entries {
        if let Some((Some(name), subkey)) = split_key(&entry.key, b"submodule")
            && subkey.eq_ignore_ascii_case(b"path")
            && entry.value.as_deref() == Some(path)
        {
            return Some(name.to_vec());
        }
    }
    None
}

fn submodule_active(
    repository: &Repository,
    environment: &Environment,
    name: &[u8],
    path: &[u8],
) -> Result<bool> {
    let mut exact = None;
    let mut url_set = false;
    let mut active_specs = Vec::new();
    for entry in repository.config.entries() {
        if entry.key.eq_ignore_ascii_case(b"submodule.active") {
            if let Some(value) = &entry.value {
                active_specs.push(value.clone());
            }
            continue;
        }
        let Some((Some(found), subkey)) = split_key(&entry.key, b"submodule") else { continue };
        if found != name {
            continue;
        }
        if subkey.eq_ignore_ascii_case(b"active") {
            exact = Some(entry.flag()?);
        } else if subkey.eq_ignore_ascii_case(b"url") {
            url_set = entry.value.is_some();
        }
    }
    if let Some(value) = exact {
        return Ok(value);
    }
    if !active_specs.is_empty() {
        let globals = Global::from_environment(environment)?;
        let parse_options = ParseOptions {
            flags: ParseFlags::default(),
            globals,
            prefix: None,
            work_tree: repository.work_tree.as_deref(),
            git_dir: None,
        };
        let refs: Vec<&[u8]> = active_specs.iter().map(Vec::as_slice).collect();
        let pathspec = Pathspec::parse(&parse_options, Magic::NONE, &refs)?;
        return Ok(pathspec.match_pathspec(path, 0, None, true).is_matched());
    }
    Ok(url_set)
}

fn connect_wt_gitdir_in_nested(
    repository: &Repository,
    environment: &Environment,
    notices: &Notices,
    sub_worktree: &Path,
    sub_gitdir: &Path,
) -> Result<()> {
    let Some(subrepo) = open_submodule(environment, sub_gitdir, sub_worktree)? else {
        return Ok(());
    };
    if subrepo.config.flag("extensions.submodulepathconfig")?.unwrap_or(false) {
        return Err(Error::unsupported("extensions.submodulePathConfig in nested submodule moves"));
    }
    let index_path = subrepo.git_dir.join("index");
    let index = Index::read(&index_path, subrepo.format.hash, &Notices::default()).map_err(|_| {
        Error::fatal(message([
            &"index file corrupt in repo " as _,
            &subrepo.git_dir.as_os_str().as_bytes() as _,
        ]))
    })?;
    let work_tree = subrepo.work_tree.as_deref().unwrap_or(sub_worktree);
    let gitmodules = fs::read(work_tree.join(".gitmodules")).unwrap_or_default();
    let mut seen: Option<&[u8]> = None;
    let entries = index.entries();
    let mut i = 0;
    while i < entries.len() {
        let entry = &entries[i];
        if entry.mode != Mode::GITLINK {
            i += 1;
            continue;
        }
        if seen == Some(entry.path.as_slice()) {
            i += 1;
            continue;
        }
        seen = Some(entry.path.as_slice());
        i += 1;
        let Some(name) = module_name_for_path(&gitmodules, &entry.path) else { continue };
        if !submodule_active(&subrepo, environment, &name, &entry.path)? {
            continue;
        }
        let nested_worktree = work_tree.join(crate::mv::plan::path_from_bytes(&entry.path));
        let nested_gitdir =
            subrepo.git_dir.join("modules").join(OsStr::from_bytes(&name));
        connect_work_tree_and_git_dir(
            repository,
            environment,
            notices,
            &nested_worktree,
            &nested_gitdir,
            true,
        )?;
    }
    Ok(())
}

/// Upstream `connect_work_tree_and_git_dir`: point the worktree's `.git` file at the git
/// directory and update `core.worktree` inside it, recursively for nested submodules.
pub(super) fn connect_work_tree_and_git_dir(
    repository: &Repository,
    environment: &Environment,
    notices: &Notices,
    work_tree: &Path,
    git_dir: &Path,
    recurse: bool,
) -> Result<()> {
    let gitfile = work_tree.join(".git");
    fs::create_dir_all(work_tree).map_err(|_| {
        Error::fatal(message([
            &"could not create directories for " as _,
            &gitfile.as_os_str().as_bytes() as _,
        ]))
    })?;
    let cfg = git_dir.join("config");
    fs::create_dir_all(git_dir).map_err(|_| {
        Error::fatal(message([
            &"could not create directories for " as _,
            &cfg.as_os_str().as_bytes() as _,
        ]))
    })?;
    let git_dir = fs::canonicalize(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
    let work_tree = fs::canonicalize(work_tree).unwrap_or_else(|_| work_tree.to_path_buf());
    let relative_to_worktree =
        crate::path::relative_path(git_dir.as_os_str().as_bytes(), work_tree.as_os_str().as_bytes());
    let mut content = b"gitdir: ".to_vec();
    content.extend_from_slice(&relative_to_worktree);
    content.push(b'\n');
    fs::write(work_tree.join(".git"), content)
        .map_err(|error| Error::io("unable to write", &work_tree.join(".git"), &error))?;
    let relative_to_gitdir =
        crate::path::relative_path(work_tree.as_os_str().as_bytes(), git_dir.as_os_str().as_bytes());
    let options = WriteOptions::new(environment, &repository.config)?;
    let change = Change {
        key: b"core.worktree",
        value: Some(relative_to_gitdir.as_slice()),
        pattern: Pattern::Any,
        comment: None,
        replace_all: true,
    };
    config::set_multivar(&cfg, &cfg, &change, options, notices).map_err(|_| {
        Error::fatal(message([&"could not update core.worktree in " as _, &cfg.as_os_str().as_bytes() as _]))
    })?;
    if recurse {
        connect_wt_gitdir_in_nested(repository, environment, notices, &work_tree, &git_dir)?;
    }
    Ok(())
}
