//! Removing submodules: `.gitmodules`, absorbed git directories and dirty work tree checks.
//!
//! Ported from upstream `submodule.c`, `builtin/submodule--helper.c`, `worktree.c` and the
//! submodule parts of `dir.c`.

use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::config::{self, Change, Pattern, WriteOptions};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::index::{FullIndex, Index, Stage, Worktree};
use crate::lockfile::Lock;
use crate::object::ObjectKind;
use crate::odb::{Notices, Odb};
use crate::path::relative_path;
use crate::pathspec::{Global, Magic, ParseOptions, Pathspec};
use crate::refs::Refs;
use crate::repository::{Discovery, Repository};
use crate::tree::Mode;
use crate::wt_status::{Format, ShowUntracked, Status};
use crate::{Error, Result};

use super::Listed;

fn as_path(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

fn as_bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

pub(crate) fn is_empty_dir(path: &Path) -> bool {
    fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none())
}

pub(crate) fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn gitmodules_data(repository: &Repository, odb: &Odb, index: &Index) -> Result<Option<Vec<u8>>> {
    if let Some(root) = repository.work_tree.as_deref() {
        let path = root.join(".gitmodules");
        match fs::read(&path) {
            Ok(data) => return Ok(Some(data)),
            Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(error) => return Err(Error::io("could not open", &path, &error)),
        }
    }
    let Some(entry) = index.find(b".gitmodules", Stage::Merged)? else { return Ok(None) };
    let Some(object) = odb.read(&entry.oid)? else { return Ok(None) };
    Ok((object.kind == ObjectKind::Blob).then_some(object.data))
}

pub(crate) fn name_for_path(
    repository: &Repository,
    odb: &Odb,
    index: &Index,
    path: &[u8],
) -> Result<Option<Vec<u8>>> {
    let Some(data) = gitmodules_data(repository, odb, index)? else { return Ok(None) };
    let (entries, _) = config::parse_text(&data);
    for entry in entries.iter().rev() {
        let Some(key) = entry.key.strip_prefix(b"submodule.") else { continue };
        let Some(dot) = key.iter().rposition(|&byte| byte == b'.') else { continue };
        if &key[dot + 1..] == b"path" && entry.value.as_deref() == Some(path) {
            return Ok(Some(key[..dot].to_vec()));
        }
    }
    Ok(None)
}

fn gitmodules_unmerged(index: &Index) -> bool {
    index
        .entries()
        .iter()
        .any(|entry| entry.path == b".gitmodules" && entry.stage != Stage::Merged)
}

pub(crate) fn remove_path_from_gitmodules(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    root: &Path,
    index: &Index,
    path: &[u8],
    notices: &Notices,
) -> Result<bool> {
    let file = root.join(".gitmodules");
    if !path_exists(&file) {
        return Ok(false);
    }
    if gitmodules_unmerged(index) {
        return Err(Error::fatal("Cannot change unmerged .gitmodules, resolve merge conflicts first"));
    }
    let Some(name) = name_for_path(repository, odb, index, path)? else {
        notices.warning(message([&"Could not find section in .gitmodules where path=" as _, &path as _]));
        return Ok(false);
    };
    let section = [b"submodule.".as_slice(), name.as_slice()].concat();
    let options = WriteOptions::new(environment, &repository.config)?;
    match config::rename_section(&file, Path::new(".gitmodules"), &section, None, options, notices) {
        Ok(_) => Ok(true),
        Err(error @ Error::Unsupported(_)) => Err(error),
        Err(_) => {
            notices.warning(message([&"Could not remove .gitmodules entry for " as _, &path as _]));
            Ok(false)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn stage_updated_gitmodules(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &mut Index,
    worktree: &Worktree<'_>,
    writer: &crate::loose::Writer<'_>,
    notices: &Notices,
) -> Result<()> {
    let mut sink = Vec::new();
    let staged = crate::add::stage_file(
        repository,
        environment,
        odb,
        index,
        worktree,
        writer,
        b".gitmodules",
        crate::add::StageFlags::default(),
        &mut sink,
        notices,
    );
    match staged {
        Ok(true) => Ok(()),
        Ok(false) => Err(Error::fatal("staging updated .gitmodules failed")),
        Err(error @ Error::Unsupported(_)) => Err(error),
        Err(_) => Err(Error::fatal("staging updated .gitmodules failed")),
    }
}

pub(crate) fn is_staging_gitmodules_ok(index: &Index, worktree: &Worktree<'_>) -> Result<bool> {
    let Some(entry) = index.find(b".gitmodules", Stage::Merged)? else { return Ok(true) };
    let Ok(meta) = worktree.lstat(b".gitmodules") else { return Ok(true) };
    Ok(!worktree.ie_modified(index, entry, &meta)?)
}

fn read_gitfile(path: &Path) -> Option<PathBuf> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > (1 << 20) {
        return None;
    }
    let data = fs::read(path).ok()?;
    let rest = data.strip_prefix(b"gitdir: ")?;
    let line = rest.split(|&byte| byte == b'\n').next()?;
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    if line.is_empty() || line.contains(&b'\r') {
        return None;
    }
    let target = if line.first() == Some(&b'/') {
        PathBuf::from(OsStr::from_bytes(line))
    } else {
        path.parent()?.join(OsStr::from_bytes(line))
    };
    if !is_git_directory(&target) {
        return None;
    }
    Some(fs::canonicalize(&target).unwrap_or(target))
}

fn is_git_directory(path: &Path) -> bool {
    if path.join("commondir").is_file() {
        return path.join("HEAD").is_file();
    }
    path.join("HEAD").is_file() && path.join("objects").is_dir() && path.join("refs").is_dir()
}

fn submodule_environment(environment: &Environment) -> Environment {
    let mut env = environment.clone();
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        env.remove(name);
    }
    env
}

struct Submodule {
    repository: Repository,
    refs: Refs,
    odb: Odb,
    environment: Environment,
    directory: PathBuf,
}

fn open_submodule(parent: &Environment, directory: &Path) -> Result<Option<Submodule>> {
    let environment = submodule_environment(parent);
    let dot_git = directory.join(".git");
    if fs::symlink_metadata(&dot_git).is_err() {
        return Ok(None);
    }
    let repository = match Repository::discover(&environment, directory)? {
        Discovery::Found(repository) => repository,
        Discovery::NotFound(_) => {
            if fs::metadata(&dot_git).is_ok_and(|meta| meta.is_dir()) {
                return Err(Error::fatal(message([
                    &"'" as _,
                    &dot_git.as_path() as _,
                    &"' not recognized as a git repository" as _,
                ])));
            }
            return Ok(None);
        }
    };
    if repository.work_tree.is_none() {
        return Ok(None);
    }
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &environment, directory, &refs)?;
    Ok(Some(Submodule { repository, refs, odb, environment, directory: directory.to_owned() }))
}

fn config_value<'a>(
    config: &'a config::Config,
    name: &[u8],
    field: &[u8],
) -> Option<&'a config::Entry> {
    config.entries().iter().rev().find(|entry| {
        let Some(rest) = entry.key.strip_prefix(b"submodule.") else { return false };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { return false };
        &rest[..dot] == name && &rest[dot + 1..] == field
    })
}

fn is_submodule_active(
    repository: &Repository,
    odb: &Odb,
    index: &Index,
    path: &[u8],
) -> Result<bool> {
    let Some(name) = name_for_path(repository, odb, index, path)? else { return Ok(false) };
    if let Some(entry) = config_value(&repository.config, &name, b"active")
        && let Ok(enabled) = entry.flag()
    {
        return Ok(enabled);
    }
    let active: Vec<&[u8]> = repository
        .config
        .entries()
        .iter()
        .filter(|entry| entry.key == b"submodule.active")
        .filter_map(|entry| entry.value.as_deref())
        .collect();
    if !active.is_empty() {
        let options = ParseOptions {
            flags: crate::pathspec::ParseFlags::default(),
            globals: Global::default(),
            prefix: None,
            work_tree: None,
            git_dir: None,
        };
        let pathspec = Pathspec::parse(&options, Magic::NONE, &active)?;
        return Ok(pathspec.match_pathspec(path, 0, None, true).is_matched());
    }
    Ok(config_value(&repository.config, &name, b"url").is_some_and(|entry| entry.value.is_some()))
}

fn nested_use_gitfile(environment: &Environment, directory: &Path) -> Result<bool> {
    let Some(child) = open_submodule(environment, directory)? else { return Ok(false) };
    let index_path = Index::path(&child.repository, &child.environment, &child.directory);
    let index = match Index::read_with_sparsity(
        &child.repository,
        &child.environment,
        &child.odb,
        &index_path,
        FullIndex::NotRequired,
    ) {
        Ok(index) => index,
        Err(error @ Error::Unsupported(_)) => return Err(error),
        Err(_) => return Ok(false),
    };
    for entry in index.entries() {
        if entry.mode != Mode::GITLINK || entry.stage != Stage::Merged {
            continue;
        }
        if !is_submodule_active(&child.repository, &child.odb, &index, &entry.path)? {
            continue;
        }
        let nested = child.directory.join(as_path(&entry.path));
        if !fs::metadata(nested.join(".git")).is_ok_and(|meta| meta.is_file()) {
            return Ok(false);
        }
        if !nested_use_gitfile(environment, &nested)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn submodule_uses_gitfile(environment: &Environment, directory: &Path) -> Result<bool> {
    if read_gitfile(&directory.join(".git")).is_none() {
        return Ok(false);
    }
    nested_use_gitfile(environment, directory)
}

pub(crate) fn bad_to_remove_submodule(
    environment: &Environment,
    root: &Path,
    path: &[u8],
) -> Result<bool> {
    let full = root.join(as_path(path));
    if !path_exists(&full) || is_empty_dir(&full) {
        return Ok(false);
    }
    if !submodule_uses_gitfile(environment, &full)? {
        return Ok(true);
    }
    let failed = |what: &str| {
        Error::fatal(message([
            &"could not " as _,
            &what as _,
            &" 'git status' in submodule '" as _,
            &path as _,
            &"'" as _,
        ]))
    };
    let Some(child) = open_submodule(environment, &full)? else { return Err(failed("start")) };
    let index_path = Index::path(&child.repository, &child.environment, &child.directory);
    let index = match Index::read_with_sparsity(
        &child.repository,
        &child.environment,
        &child.odb,
        &index_path,
        FullIndex::NotRequired,
    ) {
        Ok(index) => index,
        Err(error @ Error::Unsupported(_)) => return Err(error),
        Err(_) => return Err(failed("run")),
    };
    let worktree = Worktree::open(&child.repository, &child.environment, &child.odb)?;
    let mut status =
        Status::new(&child.repository, &child.environment, &child.odb, &child.refs, b"")?;
    status.show_untracked_files = ShowUntracked::All;
    status.ignore_submodule_arg = Some(b"none".to_vec());
    status.status_format = Format::Porcelain;
    status.hints = false;
    status.detect_rename = 0;
    status.finalize_config();
    if let Err(error) = status.collect(&index, &worktree) {
        return match error {
            Error::Unsupported(_) => Err(error),
            _ => Err(failed("run")),
        };
    }
    let dirty = !status.untracked.is_empty()
        || status.change.values().any(|data| {
            data.worktree_status != 0 || data.index_status != 0 || data.stagemask != 0
        });
    Ok(dirty)
}

struct Level<'a> {
    repository: &'a Repository,
    root: &'a Path,
    index: &'a Index,
    odb: &'a Odb,
    environment: &'a Environment,
    notices: &'a Notices,
    common_dir: PathBuf,
}

pub(crate) fn absorb_gitdir_if_needed(
    repository: &Repository,
    environment: &Environment,
    root: &Path,
    odb: &Odb,
    index: &Index,
    list: &[Listed],
    notices: &Notices,
) -> Result<()> {
    let common_dir =
        fs::canonicalize(&repository.common_dir).unwrap_or_else(|_| repository.common_dir.clone());
    let level = Level { repository, root, index, odb, environment, notices, common_dir };
    for item in list.iter().filter(|item| item.is_submodule) {
        let entry = match index.find(&item.name, Stage::Merged)? {
            Some(entry) => entry,
            None => match index.find(&item.name, Stage::Ours)? {
                Some(entry) => entry,
                None => continue,
            },
        };
        if entry.mode != Mode::GITLINK {
            continue;
        }
        let full = root.join(as_path(&item.name));
        if !path_exists(&full) || is_empty_dir(&full) {
            continue;
        }
        if !submodule_uses_gitfile(environment, &full)? {
            absorb_git_dir_into_superproject(&level, &item.name, b"")?;
        }
    }
    Ok(())
}

enum Resolved {
    Missing,
    NotRepo,
    Found(PathBuf),
}

fn resolve_gitdir(path: &Path) -> Resolved {
    match fs::symlink_metadata(path) {
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Resolved::Missing;
        }
        Err(_) => return Resolved::NotRepo,
        Ok(_) => {}
    }
    if is_git_directory(path) {
        return Resolved::Found(fs::canonicalize(path).unwrap_or_else(|_| path.to_owned()));
    }
    match read_gitfile(path) {
        Some(target) => Resolved::Found(target),
        None => Resolved::NotRepo,
    }
}

fn absorb_git_dir_into_superproject(
    level: &Level<'_>,
    path: &[u8],
    super_prefix: &[u8],
) -> Result<()> {
    let full = level.root.join(as_path(path));
    let dot_git = full.join(".git");
    let sub_git_dir = match resolve_gitdir(&dot_git) {
        Resolved::Missing => return Ok(()),
        Resolved::NotRepo => {
            let name = name_for_path(level.repository, level.odb, level.index, path)?
                .ok_or_else(|| {
                    Error::fatal(message([
                        &"could not lookup name for submodule '" as _,
                        &path as _,
                        &"'" as _,
                    ]))
                })?;
            let target = level
                .repository
                .common_dir
                .join("modules")
                .join(OsStr::from_bytes(&name));
            connect_work_tree_and_git_dir(
                &full,
                &target,
                level.environment,
                &level.repository.config,
                level.notices,
            )?;
            target
        }
        Resolved::Found(found) => found,
    };
    if !sub_git_dir.starts_with(&level.common_dir) {
        relocate_single_git_dir_into_superproject(level, path, super_prefix)?;
    }
    absorb_git_dir_into_superproject_recurse(level, path, super_prefix)
}

fn relocate_single_git_dir_into_superproject(
    level: &Level<'_>,
    path: &[u8],
    super_prefix: &[u8],
) -> Result<()> {
    let full = level.root.join(as_path(path));
    let old_git_dir = full.join(".git");
    if read_gitfile(&old_git_dir).is_some() {
        return Ok(());
    }
    if old_git_dir.join("worktrees").is_dir()
        && fs::read_dir(old_git_dir.join("worktrees")).is_ok_and(|mut entries| entries.next().is_some())
    {
        return Err(Error::fatal(message([
            &"relocate_gitdir for submodule '" as _,
            &path as _,
            &"' with more than one worktree not supported" as _,
        ])));
    }
    let real_old = fs::canonicalize(&old_git_dir)
        .map_err(|error| Error::io("could not read", &old_git_dir, &error))?;
    let name = name_for_path(level.repository, level.odb, level.index, path)?.ok_or_else(|| {
        Error::fatal(message([
            &"could not lookup name for submodule '" as _,
            &path as _,
            &"'" as _,
        ]))
    })?;
    let new_git_dir = level
        .repository
        .common_dir
        .join("modules")
        .join(OsStr::from_bytes(&name));
    if let Some(parent) = new_git_dir.parent() {
        fs::create_dir_all(parent).map_err(|_| {
            Error::fatal(message([
                &"could not create directory '" as _,
                &new_git_dir.as_path() as _,
                &"'" as _,
            ]))
        })?;
    }
    let real_new = fs::canonicalize(&new_git_dir).unwrap_or_else(|_| {
        new_git_dir
            .parent()
            .and_then(|parent| fs::canonicalize(parent).ok())
            .unwrap_or_else(|| new_git_dir.parent().unwrap_or(Path::new("")).to_owned())
            .join(new_git_dir.file_name().unwrap_or_default())
    });
    level.notices.push(crate::odb::Notice::Plain(message([
        &"Migrating git directory of '" as _,
        &super_prefix as _,
        &path as _,
        &"' from\n'" as _,
        &real_old.as_path() as _,
        &"' to\n'" as _,
        &real_new.as_path() as _,
        &"'" as _,
    ])));
    fs::rename(&real_old, &real_new).map_err(|error| {
        Error::fatal(message([
            &"could not migrate git directory from '" as _,
            &real_old.as_path() as _,
            &"' to '" as _,
            &real_new.as_path() as _,
            &"': " as _,
            &errno_text(&error) as _,
        ]))
    })?;
    connect_work_tree_and_git_dir(
        &full,
        &real_new,
        level.environment,
        &level.repository.config,
        level.notices,
    )
}

fn connect_work_tree_and_git_dir(
    work_tree: &Path,
    git_dir: &Path,
    environment: &Environment,
    config: &config::Config,
    notices: &Notices,
) -> Result<()> {
    let real_git = fs::canonicalize(git_dir)
        .map_err(|error| Error::io("could not read", git_dir, &error))?;
    let real_work = fs::canonicalize(work_tree)
        .map_err(|error| Error::io("could not read", work_tree, &error))?;
    let gitfile = work_tree.join(".git");
    if let Some(parent) = gitfile.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| Error::io("could not create directory", parent, &error))?;
    }
    let relative_git = relative_path(as_bytes(&real_git), as_bytes(&real_work));
    let data = [b"gitdir: ".as_slice(), &relative_git, b"\n" as &[u8]].concat();
    let mut lock = Lock::acquire(&gitfile, crate::lockfile::LockOptions::default())?;
    lock.write_all(&data).map_err(|error| Error::io("could not write", &gitfile, &error))?;
    lock.commit().map_err(|error| Error::io("could not write", &gitfile, &error))?;
    let config_path = real_git.join("config");
    let relative_work = relative_path(as_bytes(&real_work), as_bytes(&real_git));
    let options = WriteOptions::new(environment, config)?;
    let change = Change {
        key: b"core.worktree",
        value: Some(&relative_work),
        pattern: Pattern::Any,
        comment: None,
        replace_all: true,
    };
    config::set_multivar(&config_path, &config_path, &change, options, notices)
}

fn absorb_git_dir_into_superproject_recurse(
    level: &Level<'_>,
    path: &[u8],
    super_prefix: &[u8],
) -> Result<()> {
    let full = level.root.join(as_path(path));
    let Some(child) = open_submodule(level.environment, &full)? else {
        return Err(Error::fatal(message([
            &"could not recurse into submodule '" as _,
            &path as _,
            &"'" as _,
        ])));
    };
    let index_path = Index::path(&child.repository, &child.environment, &child.directory);
    let index = Index::read_with_sparsity(
        &child.repository,
        &child.environment,
        &child.odb,
        &index_path,
        FullIndex::NotRequired,
    )?;
    let common_dir = fs::canonicalize(&child.repository.common_dir)
        .unwrap_or_else(|_| child.repository.common_dir.clone());
    let child_level = Level {
        repository: &child.repository,
        root: &full,
        index: &index,
        odb: &child.odb,
        environment: &child.environment,
        notices: level.notices,
        common_dir,
    };
    let child_prefix = [super_prefix, path, b"/"].concat();
    let mut last: Option<&[u8]> = None;
    for entry in index.entries() {
        if entry.mode != Mode::GITLINK || entry.stage != Stage::Merged {
            continue;
        }
        if last == Some(entry.path.as_slice()) {
            continue;
        }
        last = Some(entry.path.as_slice());
        absorb_git_dir_into_superproject(&child_level, &entry.path, &child_prefix)?;
    }
    Ok(())
}
