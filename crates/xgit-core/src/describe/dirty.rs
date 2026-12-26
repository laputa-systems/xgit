//! The worktree state that `--dirty` and `--broken` report. Behavior follows upstream
//! `refresh_index` followed by `diff-index --quiet HEAD --`, including its submodule checks.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::message;
use crate::index::{Index, RefreshOptions, Stage, Worktree};
use crate::object::ObjectKind;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::{Refs, Resolution};
use crate::repository::{Discovery, Repository};
use crate::tree::{self, Mode};
use crate::{Error, Result};

use super::commit::lookup_commit;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeState {
    Clean,
    Dirty,
}

fn is_git_directory(directory: &Path) -> bool {
    if !fs::metadata(directory).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let head = directory.join("HEAD");
    let Ok(contents) = fs::read(&head) else { return false };
    let valid_head = contents.starts_with(b"ref: ")
        || contents
            .strip_suffix(b"\n")
            .is_some_and(|text| !text.is_empty() && text.iter().all(u8::is_ascii_hexdigit));
    if !valid_head {
        return false;
    }
    if !directory.join("objects").is_dir() {
        return false;
    }
    directory.join("refs").is_dir() || directory.join("reftable").is_dir()
}

/// The git directory a submodule's `.git` points at, as upstream `read_gitfile` reads it.
enum Gitfile {
    NotAFile,
    Valid(PathBuf),
}

fn read_gitfile(path: &Path, display: &[u8]) -> Result<Gitfile> {
    let display = display.to_vec();
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return Ok(Gitfile::NotAFile),
    };
    if metadata.is_dir() || !metadata.is_file() {
        return Ok(Gitfile::NotAFile);
    }
    const MAX_SIZE: u64 = 1 << 20;
    if metadata.len() > MAX_SIZE {
        return Err(Error::Fatal(message([
            &"too large to be a .git file: '" as _,
            &display as _,
            &"'" as _,
        ])));
    }
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Gitfile::NotAFile),
        Err(_) => {
            return Err(Error::Fatal(message([
                &"error reading " as _,
                &display as _,
            ])))
        }
    };
    if !contents.starts_with(b"gitdir: ") {
        return Err(Error::Fatal(message([
            &"invalid gitfile format: " as _,
            &display as _,
        ])));
    }
    let mut end = contents.len();
    while end > 0 && matches!(contents[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    if end < 9 {
        return Err(Error::Fatal(message([&"no path in gitfile: " as _, &display as _])));
    }
    let target = &contents[8..end];
    let target_path = Path::new(OsStr::from_bytes(target));
    let resolved = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        parent.join(target_path)
    };
    if !is_git_directory(&resolved) {
        return Err(Error::Fatal(message([
            &"gitfile does not point to a valid repository: " as _,
            &display as _,
        ])));
    }
    match fs::canonicalize(&resolved) {
        Ok(path) => Ok(Gitfile::Valid(path)),
        Err(_) => Ok(Gitfile::Valid(resolved)),
    }
}

enum SubmodulePlace {
    NotCheckedOut,
    Valid,
}

fn submodule_gitdir(root: &Path, path: &[u8]) -> Result<SubmodulePlace> {
    let directory = root.join(OsStr::from_bytes(path));
    let dot_git = directory.join(".git");
    let display = [path, b"/.git"].concat();
    let git_dir = match read_gitfile(&dot_git, &display)? {
        Gitfile::Valid(git_dir) => git_dir,
        Gitfile::NotAFile => dot_git,
    };
    if is_git_directory(&git_dir) {
        return Ok(SubmodulePlace::Valid);
    }
    if fs::metadata(&git_dir).is_ok_and(|meta| meta.is_dir()) {
        let text = [
            b"'".as_slice(),
            display.as_slice(),
            b"' not recognized as a git repository".as_slice(),
        ]
        .concat();
        return Err(Error::Fatal(text));
    }
    Ok(SubmodulePlace::NotCheckedOut)
}

fn collect_tree(
    odb: &Odb,
    tree_oid: &Oid,
    prefix: &mut Vec<u8>,
    output: &mut HashMap<Vec<u8>, (Mode, Oid)>,
    subtrees: &mut HashMap<Vec<u8>, Oid>,
) -> Result<()> {
    if !prefix.is_empty() {
        let mut directory = prefix.to_vec();
        if directory.last() == Some(&b'/') {
            directory.pop();
        }
        subtrees.insert(directory, *tree_oid);
    }
    let object = match odb.read(tree_oid) {
        Ok(Some(object)) => object,
        Ok(None) => {
            return Err(Error::Fatal(message([
                &"bad tree object " as _,
                &tree_oid.to_string() as _,
            ])))
        }
        Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        Err(crate::odb::ReadError::Failed(error)) => return Err(error),
    };
    if object.kind != ObjectKind::Tree {
        return Err(Error::Fatal(message([
            &"bad tree object " as _,
            &tree_oid.to_string() as _,
        ])));
    }
    let entries: Vec<(Mode, Vec<u8>, Oid)> = {
        let mut parsed = Vec::new();
        for entry in tree::entries(&object.data, odb.hash()) {
            let entry = entry?;
            parsed.push((entry.mode, entry.name.to_vec(), entry.oid));
        }
        parsed
    };
    for (mode, name, oid) in entries {
        let start = prefix.len();
        prefix.extend_from_slice(&name);
        if mode == Mode::DIRECTORY {
            prefix.push(b'/');
            collect_tree(odb, &oid, prefix, output, subtrees)?;
        } else {
            output.insert(prefix.clone(), (mode, oid));
        }
        prefix.truncate(start);
    }
    Ok(())
}

fn submodule_state(
    root: &Path,
    path: &[u8],
    expected: &Oid,
    environment: &Environment,
) -> Result<WorktreeState> {
    match submodule_gitdir(root, path)? {
        SubmodulePlace::NotCheckedOut => return Ok(WorktreeState::Clean),
        SubmodulePlace::Valid => {}
    }
    let sub_path = root.join(OsStr::from_bytes(path));
    let mut sub_env = environment.clone();
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_GRAFT_FILE",
    ] {
        sub_env.remove(variable);
    }
    let repository = match Repository::discover(&sub_env, &sub_path)? {
        Discovery::Found(repository) => repository,
        Discovery::NotFound(error) => return Err(error),
    };
    let refs = Refs::open(&repository)?;
    if let Resolution::Found { oid, .. } = refs.resolve(b"HEAD")?
        && !oid.is_null()
        && oid != *expected
    {
        return Ok(WorktreeState::Dirty);
    }
    let odb = Odb::open(&repository, &sub_env, &sub_path, &refs)?;
    let names = ObjectNames::new(&repository, &sub_env, &sub_path, &refs, &odb);
    let index_path = Index::path(&repository, &sub_env, &sub_path);
    let mut index = Index::read(&index_path, repository.format.hash, odb.notices())?;
    if index.is_sparse() {
        return Err(Error::unsupported("describe --dirty in a sparse submodule checkout"));
    }
    let worktree = Worktree::open(&repository, &sub_env, &odb)?;
    let stale = index.refresh(
        &worktree,
        RefreshOptions { really: false, unmerged: true, ignore_missing: false, ignore_submodules: false },
    )?;
    if !stale.is_empty() || index.entries().iter().any(|entry| entry.stage != Stage::Merged) {
        return Ok(WorktreeState::Dirty);
    }
    check_repository(&repository, &sub_env, &sub_path, &odb, &names)
}

fn check_repository(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    names: &ObjectNames<'_>,
) -> Result<WorktreeState> {
    let Some(root) = repository.work_tree.as_deref() else {
        return Err(Error::fatal("this operation must be run in a work tree"));
    };
    let index_path = Index::path(repository, environment, directory);
    let mut index = Index::read(&index_path, repository.format.hash, odb.notices())?;
    let worktree = Worktree::open(repository, environment, odb)?;
    let stale = index.refresh(
        &worktree,
        RefreshOptions { really: false, unmerged: true, ignore_missing: false, ignore_submodules: false },
    )?;
    let mut dirty = !stale.is_empty();
    let unmerged = index.entries().iter().any(|entry| entry.stage != Stage::Merged);
    if unmerged {
        dirty = true;
    }

    let head = match names.resolve(b"HEAD", &crate::object_name::Options::default())? {
        crate::object_name::Answer::Found(named) => named.oid,
        _ => {
            return Err(Error::fatal("bad revision 'HEAD'"));
        }
    };
    let head_commit = match lookup_commit(odb, &head)? {
        Some(commit) => commit,
        None => return Err(Error::fatal("bad revision 'HEAD'")),
    };
    let tree_oid = match odb.commit(&head_commit) {
        Ok(Some(commit)) => commit.tree,
        Ok(None) => return Err(Error::fatal("bad revision 'HEAD'")),
        Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        Err(crate::odb::ReadError::Failed(error)) => return Err(error),
    };
    let mut in_tree: HashMap<Vec<u8>, (Mode, Oid)> = HashMap::new();
    let mut subtrees: HashMap<Vec<u8>, Oid> = HashMap::new();
    let mut prefix = Vec::new();
    collect_tree(odb, &tree_oid, &mut prefix, &mut in_tree, &mut subtrees)?;
    let mut links: Vec<(Vec<u8>, Oid)> = Vec::new();
    for entry in index.entries() {
        if entry.stage != Stage::Merged {
            continue;
        }
        if entry.mode == Mode::DIRECTORY {
            // A sparse directory stands for the whole subtree in HEAD: it matches when
            // HEAD's tree at that path is the same object. The index keeps its trailing slash.
            let directory = entry.path.strip_suffix(b"/").unwrap_or(&entry.path);
            let prefix = [directory, b"/"].concat();
            in_tree.retain(|path, _| !path.starts_with(&prefix));
            if subtrees.get(directory) != Some(&entry.oid) {
                dirty = true;
            }
            continue;
        }
        if entry.mode == Mode::GITLINK {
            links.push((entry.path.clone(), entry.oid));
        }
        match in_tree.remove(&entry.path) {
            Some((mode, oid)) if mode == entry.mode && oid == entry.oid => {}
            _ => dirty = true,
        }
    }
    if !in_tree.is_empty() {
        dirty = true;
    }
    for (path, expected) in links {
        if submodule_state(root, &path, &expected, environment)? == WorktreeState::Dirty {
            dirty = true;
        }
    }
    Ok(if dirty { WorktreeState::Dirty } else { WorktreeState::Clean })
}

pub fn check_worktree(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    names: &ObjectNames<'_>,
) -> Result<WorktreeState> {
    check_repository(repository, environment, directory, odb, names)
}
