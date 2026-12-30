use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::environment::Environment;
use crate::reffilter::Workspace;
use crate::repository::Repository;
use crate::Result;

use super::fs::{
    bytes, file_exists, is_absolute, is_directory, is_git_directory, path_from, read_gitfile_gently,
    read_gitfile_raw, real_path, real_path_die, strip_suffix, trim_newlines, GITFILE_ERR_IS_A_DIR,
    GITFILE_ERR_NOT_A_FILE, GITFILE_ERR_NOT_A_REPO,
};
use super::linking::write_worktree_linking_files;
use super::list::{get_worktrees, Worktree};

fn report(
    is_error: bool,
    path: &[u8],
    text: &[u8],
    rc: &mut bool,
    err: &mut dyn std::io::Write,
) {
    let prefix: &[u8] = if is_error { b"error: " } else { b"repair: " };
    let mut line = prefix.to_vec();
    line.extend_from_slice(text);
    line.extend_from_slice(b": ");
    line.extend_from_slice(path);
    line.push(b'\n');
    let _ = err.write_all(&line);
    if is_error {
        *rc = true;
    }
}

fn is_main_worktree_path(repository: &Repository, path: &[u8]) -> bool {
    let Some(target) = real_path(Path::new(std::ffi::OsStr::from_bytes(path)), false) else {
        return false;
    };
    let Some(maindir) = real_path(&repository.common_dir, false) else { return false };
    let target = strip_suffix(bytes(&target), b"/.git").to_vec();
    let maindir = strip_suffix(bytes(&maindir), b"/.git").to_vec();
    target == maindir
}

fn infer_backlink(repository: &Repository, gitfile: &Path) -> Option<Vec<u8>> {
    let actual = fs::read(gitfile).ok()?;
    if !actual.starts_with(b"gitdir:") {
        return None;
    }
    let trimmed = trim_newlines(&actual).to_vec();
    let slash = trimmed.iter().rposition(|&byte| byte == b'/')?;
    let id = &trimmed[slash + 1..];
    if id.is_empty() {
        return None;
    }
    let mut inferred = bytes(&repository.common_dir).to_vec();
    inferred.extend_from_slice(b"/worktrees/");
    inferred.extend_from_slice(id);
    is_directory(Path::new(std::ffi::OsStr::from_bytes(&inferred))).then_some(inferred)
}

fn repair_gitfile(
    workspace: &Workspace<'_>,
    wt: &Worktree,
    relative_paths: bool,
    rc: &mut bool,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let repository = workspace.repository;
    let wt_path = Path::new(std::ffi::OsStr::from_bytes(&wt.path));
    if !file_exists(wt_path) {
        return Ok(());
    }
    if !is_directory(wt_path) {
        report(true, &wt.path, b"not a directory", rc, err);
        return Ok(());
    }
    let Some(id) = &wt.id else { return Ok(()) };
    let admin = repository.common_dir.join("worktrees").join(std::ffi::OsStr::from_bytes(id));
    let repo_path = real_path_die(&admin, false)?;
    let mut dotgit = wt.path.clone();
    dotgit.extend_from_slice(b"/.git");
    let mut gitdir = bytes(&repo_path).to_vec();
    gitdir.extend_from_slice(b"/gitdir");
    let raw = read_gitfile_raw(&path_from(&dotgit));
    let contents = raw.as_ref().ok().cloned();
    let error_code = raw.as_ref().err().copied();
    let mut backlink: Vec<u8> = Vec::new();
    if let Some(contents) = &contents {
        if is_absolute(contents) {
            backlink = contents.clone();
        } else {
            let mut joined = wt.path.clone();
            joined.push(b'/');
            joined.extend_from_slice(contents);
            backlink = match real_path(&path_from(&joined), true) {
                Some(resolved) => bytes(&resolved).to_vec(),
                None => joined,
            };
        }
    }
    if error_code == Some(GITFILE_ERR_NOT_A_FILE) || error_code == Some(GITFILE_ERR_IS_A_DIR) {
        report(true, &wt.path, b".git is not a file", rc, err);
        return Ok(());
    }
    let repair: Option<&[u8]> = if error_code.is_some() || !is_git_directory(&path_from(&backlink)) {
        Some(b".git file broken")
    } else if backlink != bytes(&repo_path) {
        Some(b".git file incorrect")
    } else if let Some(contents) = &contents {
        if relative_paths == is_absolute(contents) {
            Some(b".git file absolute/relative path mismatch")
        } else {
            None
        }
    } else {
        None
    };
    if let Some(text) = repair {
        report(false, &wt.path, text, rc, err);
        write_worktree_linking_files(
            workspace.environment,
            repository,
            &path_from(&dotgit),
            &path_from(&gitdir),
            relative_paths,
        )?;
    }
    Ok(())
}

fn repair_worktree_at_path(
    workspace: &Workspace<'_>,
    path: &[u8],
    relative_paths: bool,
    rc: &mut bool,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let repository = workspace.repository;
    if is_main_worktree_path(repository, path) {
        return Ok(());
    }
    let mut dotgit_raw = path.to_vec();
    dotgit_raw.extend_from_slice(b"/.git");
    let Some(dotgit_resolved) = real_path(&path_from(&dotgit_raw), false) else {
        report(true, path, b"not a valid path", rc, err);
        return Ok(());
    };
    let dotgit_bytes = bytes(&dotgit_resolved).to_vec();
    let mut inferred = infer_backlink(repository, &dotgit_resolved);
    inferred = inferred.and_then(|value| real_path(&path_from(&value), true).as_deref().map(|p| bytes(p).to_vec()));
    let gently = read_gitfile_gently(&dotgit_resolved);
    let mut backlink: Vec<u8>;
    match gently {
        Ok(found) => backlink = found,
        Err(code) if code == GITFILE_ERR_NOT_A_FILE || code == GITFILE_ERR_IS_A_DIR => {
            report(true, &dotgit_bytes, b"unable to locate repository; .git is not a file", rc, err);
            return Ok(());
        }
        Err(code) if code == GITFILE_ERR_NOT_A_REPO => {
            if let Some(inferred) = &inferred {
                backlink = inferred.clone();
            } else {
                report(
                    true,
                    &dotgit_bytes,
                    b"unable to locate repository; .git file does not reference a repository",
                    rc,
                    err,
                );
                return Ok(());
            }
        }
        Err(_) => {
            report(true, &dotgit_bytes, b"unable to locate repository; .git file broken", rc, err);
            return Ok(());
        }
    }
    if let Some(inferred) = &inferred
        && *inferred != backlink
    {
        backlink = inferred.clone();
    }
    let mut gitdir = backlink.clone();
    gitdir.extend_from_slice(b"/gitdir");
    let mut repair: Option<&[u8]> = None;
    match fs::read(path_from(&gitdir)) {
        Err(_) => repair = Some(b"gitdir unreadable"),
        Ok(olddotgit) => {
            if relative_paths == is_absolute(&olddotgit) {
                repair = Some(b"gitdir absolute/relative path mismatch");
            } else {
                let trimmed = trim_newlines(&olddotgit).to_vec();
                let resolved = if is_absolute(&trimmed) {
                    trimmed
                } else {
                    let mut joined = backlink.clone();
                    joined.push(b'/');
                    joined.extend_from_slice(&trimmed);
                    match real_path(&path_from(&joined), true) {
                        Some(found) => bytes(&found).to_vec(),
                        None => joined,
                    }
                };
                if resolved != dotgit_bytes {
                    repair = Some(b"gitdir incorrect");
                }
            }
        }
    }
    if let Some(text) = repair {
        report(false, &gitdir, text, rc, err);
        write_worktree_linking_files(
            workspace.environment,
            repository,
            &dotgit_resolved,
            &path_from(&gitdir),
            relative_paths,
        )?;
    }
    Ok(())
}

/// Repairs linked worktree linking files after the common directory moves from `old_path`.
///
/// Upstream `repair_worktrees_after_gitdir_move`.
///
/// # Errors
///
/// Returns an error when a worktree's linking files cannot be resolved or rewritten.
pub fn repair_worktrees_after_gitdir_move(
    repository: &Repository,
    environment: &Environment,
    old_path: &Path,
) -> Result<()> {
    let directory = repository.common_dir.join("worktrees");
    let Ok(entries) = fs::read_dir(&directory) else { return Ok(()) };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let gitdir_file = directory.join(&name).join("gitdir");
        let Ok(contents) = fs::read(&gitdir_file) else { continue };
        if contents.is_empty() {
            continue;
        }
        let gitdir = real_path_die(&gitdir_file, false)?;
        let mut dotgit = crate::ctype::trim_end(&contents).to_vec();
        let relative = !is_absolute(&dotgit);
        if relative {
            let mut joined = bytes(old_path).to_vec();
            joined.extend_from_slice(b"/worktrees/");
            joined.extend_from_slice(name.as_os_str().as_bytes());
            joined.push(b'/');
            joined.extend_from_slice(&dotgit);
            dotgit = match real_path(&path_from(&joined), true) {
                Some(resolved) => bytes(&resolved).to_vec(),
                None => joined,
            };
        }
        let dotgit_path = path_from(&dotgit);
        if !file_exists(&dotgit_path) {
            continue;
        }
        write_worktree_linking_files(environment, repository, &dotgit_path, &gitdir, relative)?;
    }
    Ok(())
}

fn repair_worktrees(
    workspace: &Workspace<'_>,
    relative_paths: bool,
    rc: &mut bool,
    err: &mut dyn std::io::Write,
) -> Result<()> {
    let entries = get_worktrees(workspace.repository, workspace.refs())?;
    for wt in entries.iter().filter(|wt| wt.id.is_some()) {
        repair_gitfile(workspace, wt, relative_paths, rc, err)?;
    }
    Ok(())
}

pub fn repair(
    workspace: &Workspace<'_>,
    paths: &[Vec<u8>],
    relative_paths: bool,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let mut rc = false;
    let own = [b".".to_vec()];
    let list = if paths.is_empty() { &own[..] } else { paths };
    for path in list {
        repair_worktree_at_path(workspace, path, relative_paths, &mut rc, err)?;
    }
    repair_worktrees(workspace, relative_paths, &mut rc, err)?;
    Ok(if rc { 1 } else { 0 })
}
