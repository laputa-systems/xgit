use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::message;
use crate::index::Index;
use crate::odb::Notices;
use crate::refs::Refs;
use crate::reffilter::Workspace;
use crate::repository::{Discovery, Repository};
use crate::tree::Mode;
use crate::{Error, Result};

use super::fs::{
    bytes, file_exists, is_directory, is_git_directory, path_from, read_gitfile_gently, real_path_die,
};
use super::linking::write_worktree_linking_files;
use super::list::{find_worktree, get_worktrees, Worktree};

fn errno_tail(error: &std::io::Error) -> Vec<u8> {
    crate::error::errno_text(error).into_bytes()
}

fn validate_worktree(repository: &Repository, wt: &Worktree, missing_ok: bool) -> Result<(), Vec<u8>> {
    let mut wt_path = wt.path.clone();
    wt_path.extend_from_slice(b"/.git");
    let wt_path_obj = path_from(&wt_path);
    if wt.is_main {
        if is_directory(&wt_path_obj) {
            return Ok(());
        }
        let mut text = b"'".to_vec();
        text.extend_from_slice(&wt_path);
        text.extend_from_slice(b"' at main working tree is not the repository directory");
        return Err(text);
    }
    let id = wt.id.clone().unwrap_or_default();
    if wt.path.first() != Some(&b'/') {
        let mut file = bytes(&repository.common_dir).to_vec();
        file.extend_from_slice(b"/worktrees/");
        file.extend_from_slice(&id);
        file.extend_from_slice(b"/gitdir");
        let mut text = b"'".to_vec();
        text.extend_from_slice(&file);
        text.extend_from_slice(b"' file does not contain absolute path to the working tree location");
        return Err(text);
    }
    if missing_ok && !file_exists(Path::new(OsStr::from_bytes(&wt.path))) {
        return Ok(());
    }
    if !file_exists(&wt_path_obj) {
        let mut text = b"'".to_vec();
        text.extend_from_slice(&wt_path);
        text.extend_from_slice(b"' does not exist");
        return Err(text);
    }
    match read_gitfile_gently(&wt_path_obj) {
        Ok(path) => {
            let admin = repository.common_dir.join("worktrees").join(OsStr::from_bytes(&id));
            let resolved = real_path_die(&admin, false).unwrap_or(admin);
            if path != bytes(&resolved) {
                let mut text = b"'".to_vec();
                text.extend_from_slice(&wt.path);
                text.extend_from_slice(b"' does not point back to '");
                text.extend_from_slice(bytes(&repository.common_dir));
                text.extend_from_slice(b"/worktrees/");
                text.extend_from_slice(&id);
                text.extend_from_slice(b"'");
                return Err(text);
            }
            Ok(())
        }
        Err(code) => {
            let mut text = b"'".to_vec();
            text.extend_from_slice(&wt_path);
            text.extend_from_slice(format!("' is not a .git file, error code {code}").as_bytes());
            Err(text)
        }
    }
}

fn submodule_populated(path: &Path) -> bool {
    let dotgit = path.join(".git");
    if is_git_directory(&dotgit) {
        return true;
    }
    read_gitfile_gently(&dotgit).is_ok()
}

fn validate_no_submodules(repository: &Repository, wt: &Worktree) -> Result<()> {
    let git_dir = match &wt.id {
        Some(id) => repository.common_dir.join("worktrees").join(OsStr::from_bytes(id)),
        None => repository.common_dir.clone(),
    };
    let mut found = is_directory(&git_dir.join("modules"));
    if !found {
        let index_path = git_dir.join("index");
        let notices = Notices::default();
        if let Ok(index) = Index::read(&index_path, repository.format.hash, &notices) {
            let root = PathBuf::from(OsStr::from_bytes(&wt.path));
            for entry in index.entries() {
                if entry.mode != Mode::GITLINK {
                    continue;
                }
                let sub = root.join(OsStr::from_bytes(&entry.path));
                if submodule_populated(&sub) {
                    found = true;
                    break;
                }
            }
        }
    }
    if found {
        return Err(Error::fatal(
            "working trees containing submodules cannot be moved or removed",
        ));
    }
    Ok(())
}

fn candidate_path(
    workspace: &Workspace<'_>,
    path: &[u8],
    force: u32,
    cmd: &str,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let path_obj = Path::new(OsStr::from_bytes(path));
    if file_exists(path_obj) && !super::fs::is_empty_dir(path_obj) {
        return Err(Error::Fatal(message([&"'" as _, &path as _, &"' already exists" as _])));
    }
    let entries = get_worktrees(workspace.repository, workspace.refs())?;
    let Some(wt) = super::list::find_by_path(&entries, path_obj) else { return Ok(()) };
    let locked = wt.lock_reason.is_some();
    if (!locked && force > 0) || (locked && force > 1) {
        let Some(id) = &wt.id else { return Ok(()) };
        if !super::ops::delete_git_dir(workspace.repository, id, err) {
            return Err(Error::Fatal(message([
                &"unusable worktree destination '" as _,
                &path as _,
                &"'" as _,
            ])));
        }
        return Ok(());
    }
    if locked {
        return Err(Error::Fatal(message([
            &"'" as _,
            &path as _,
            &"' is a missing but locked worktree;\nuse '" as _,
            &cmd as _,
            &" -f -f' to override, or 'unlock' and 'prune' or 'remove' to clear" as _,
        ])));
    }
    Err(Error::Fatal(message([
        &"'" as _,
        &path as _,
        &"' is a missing but already registered worktree;\nuse '" as _,
        &cmd as _,
        &" -f' to override, or 'prune' or 'remove' to clear" as _,
    ])))
}

fn prefix_filename(prefix: &[u8], argument: &[u8]) -> Vec<u8> {
    if prefix.is_empty() || argument.first() == Some(&b'/') {
        return argument.to_vec();
    }
    [prefix, argument].concat()
}

fn update_worktree_location(
    workspace: &Workspace<'_>,
    wt: &Worktree,
    dst: &[u8],
    relative_paths: bool,
) -> Result<()> {
    let Some(id) = &wt.id else {
        return Err(Error::fatal("can't relocate main worktree"));
    };
    let mut gitdir = bytes(&workspace.repository.common_dir).to_vec();
    gitdir.extend_from_slice(b"/worktrees/");
    gitdir.extend_from_slice(id);
    gitdir.extend_from_slice(b"/gitdir");
    let gitdir_path = real_path_die(&path_from(&gitdir), false)?;
    let new_path = real_path_die(Path::new(OsStr::from_bytes(dst)), false)?;
    let mut dotgit = bytes(&new_path).to_vec();
    dotgit.extend_from_slice(b"/.git");
    if bytes(&new_path) != wt.path.as_slice() {
        write_worktree_linking_files(
            workspace.environment,
            workspace.repository,
            &path_from(&dotgit),
            &gitdir_path,
            relative_paths,
        )?;
    }
    Ok(())
}

pub fn move_worktree(
    workspace: &Workspace<'_>,
    prefix: &[u8],
    arguments: &[Vec<u8>],
    force: u32,
    relative_paths: bool,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    if arguments.len() != 2 {
        return Err(Error::Status(129));
    }
    let repository = workspace.repository;
    let mut dst = prefix_filename(prefix, &arguments[1]);
    let entries = get_worktrees(repository, workspace.refs())?;
    let Some(wt) = find_worktree(&entries, prefix, &arguments[0]) else {
        return Err(Error::Fatal(message([
            &"'" as _,
            &arguments[0].as_slice() as _,
            &"' is not a working tree" as _,
        ])));
    };
    if wt.is_main {
        return Err(Error::Fatal(message([
            &"'" as _,
            &arguments[0].as_slice() as _,
            &"' is a main working tree" as _,
        ])));
    }
    let wt = wt.clone();
    if is_directory(Path::new(OsStr::from_bytes(&dst))) {
        let Some(sep) = wt.path.iter().rposition(|&byte| byte == b'/') else {
            return Err(Error::Fatal(message([
                &"could not figure out destination name from '" as _,
                &wt.path.as_slice() as _,
                &"'" as _,
            ])));
        };
        while dst.last() == Some(&b'/') {
            dst.pop();
        }
        dst.extend_from_slice(&wt.path[sep..]);
    }
    candidate_path(workspace, &dst, force, "move", err)?;
    validate_no_submodules(repository, &wt)?;
    if force < 2
        && let Some(reason) = &wt.lock_reason
    {
        let mut text = b"cannot move a locked working tree".to_vec();
        if !reason.is_empty() {
            text.extend_from_slice(b", lock reason: ");
            text.extend_from_slice(reason);
        }
        text.extend_from_slice(b"\nuse 'move -f -f' to override or unlock first");
        return Err(Error::Fatal(text));
    }
    if let Err(errmsg) = validate_worktree(repository, &wt, false) {
        let mut text = b"validation failed, cannot move working tree: ".to_vec();
        text.extend_from_slice(&errmsg);
        return Err(Error::Fatal(text));
    }
    if let Err(error) = fs::rename(Path::new(OsStr::from_bytes(&wt.path)), Path::new(OsStr::from_bytes(&dst))) {
        let mut text = b"failed to move '".to_vec();
        text.extend_from_slice(&wt.path);
        text.extend_from_slice(b"' to '");
        text.extend_from_slice(&dst);
        text.extend_from_slice(b"': ");
        text.extend_from_slice(&errno_tail(&error));
        return Err(Error::Fatal(text));
    }
    update_worktree_location(workspace, &wt, &dst, relative_paths)?;
    Ok(0)
}

fn wt_repository(
    wt_path: &Path,
    env: &Environment,
) -> Result<(Repository, Environment)> {
    let dotgit = wt_path.join(".git");
    let mut child_env = env.clone();
    child_env.set("GIT_DIR", std::ffi::OsString::from(OsStr::from_bytes(bytes(&dotgit))));
    child_env.set("GIT_WORK_TREE", std::ffi::OsString::from(OsStr::from_bytes(bytes(wt_path))));
    match Repository::discover(&child_env, wt_path)? {
        Discovery::Found(repository) => Ok((repository, child_env)),
        Discovery::NotFound(error) => Err(error),
    }
}

fn check_clean_worktree(workspace: &Workspace<'_>, wt: &Worktree, original: &[u8]) -> Result<()> {
    let repository = workspace.repository;
    validate_no_submodules(repository, wt)?;
    let wt_path = real_path_die(Path::new(OsStr::from_bytes(&wt.path)), false)?;
    let (wt_repo, env) = wt_repository(&wt_path, workspace.environment)?;
    let wt_refs = Refs::open(&wt_repo)?;
    let mut status = crate::wt_status::Status::new(&wt_repo, &env, workspace.odb(), &wt_refs, b"")?;
    status.status_format = crate::wt_status::Format::Porcelain;
    status.show_untracked_files = crate::wt_status::ShowUntracked::Normal;
    status.show_ignored_mode = crate::wt_status::ShowIgnored::No;
    status.ignore_submodule_arg = Some(b"none".to_vec());
    status.finalize_config();
    let index_path = Index::path(&wt_repo, &env, &wt_path);
    let mut index = Index::read_with_sparsity(
        &wt_repo,
        &env,
        workspace.odb(),
        &index_path,
        crate::index::FullIndex::NotRequired,
    )?;
    let worktree = crate::index::Worktree::open(&wt_repo, &env, workspace.odb())?;
    let refresh = crate::index::RefreshOptions { unmerged: true, ..crate::index::RefreshOptions::default() };
    index.refresh(&worktree, refresh)?;
    status.collect(&index, &worktree)?;
    let mut out = Vec::new();
    status.print(&mut out)?;
    if !out.is_empty() {
        let mut text = b"'".to_vec();
        text.extend_from_slice(original);
        text.extend_from_slice(b"' contains modified or untracked files, use --force to delete it");
        return Err(Error::Fatal(text));
    }
    Ok(())
}

fn delete_git_work_tree(wt: &Worktree, err: &mut dyn std::io::Write) -> bool {
    let path = Path::new(OsStr::from_bytes(&wt.path));
    match super::fs::remove_recursively(path) {
        Ok(()) => true,
        Err(error) => {
            let text = message([
                &"failed to delete '" as _,
                &path as _,
                &"': " as _,
                &errno_tail(&error) as _,
            ]);
            let _ = err.write_all(&[b"error: ".as_slice(), &text, b"\n"].concat());
            false
        }
    }
}

pub fn remove_worktree(
    workspace: &Workspace<'_>,
    prefix: &[u8],
    argument: &[u8],
    force: u32,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let repository = workspace.repository;
    let entries = get_worktrees(repository, workspace.refs())?;
    let Some(wt) = find_worktree(&entries, prefix, argument) else {
        return Err(Error::Fatal(message([
            &"'" as _,
            &argument as _,
            &"' is not a working tree" as _,
        ])));
    };
    if wt.is_main {
        return Err(Error::Fatal(message([
            &"'" as _,
            &argument as _,
            &"' is a main working tree" as _,
        ])));
    }
    let wt = wt.clone();
    if force < 2
        && let Some(reason) = &wt.lock_reason
    {
        let mut text = b"cannot remove a locked working tree".to_vec();
        if !reason.is_empty() {
            text.extend_from_slice(b", lock reason: ");
            text.extend_from_slice(reason);
        }
        text.extend_from_slice(b"\nuse 'remove -f -f' to override or unlock first");
        return Err(Error::Fatal(text));
    }
    if let Err(errmsg) = validate_worktree(repository, &wt, true) {
        let mut text = b"validation failed, cannot remove working tree: ".to_vec();
        text.extend_from_slice(&errmsg);
        return Err(Error::Fatal(text));
    }
    let mut ok = true;
    let path_obj = Path::new(OsStr::from_bytes(&wt.path));
    if file_exists(path_obj) {
        if force == 0 {
            check_clean_worktree(workspace, &wt, argument)?;
        }
        ok &= delete_git_work_tree(&wt, err);
    }
    if let Some(id) = &wt.id {
        ok &= super::ops::delete_git_dir(repository, id, err);
    }
    super::ops::delete_worktrees_dir_if_empty(repository);
    if !ok {
        return Err(Error::Status(255));
    }
    Ok(0)
}
