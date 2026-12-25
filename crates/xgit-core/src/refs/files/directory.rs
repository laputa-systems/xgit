//! The directories that hold loose refs and reflogs. They come and go with the files in them, and
//! other processes add and remove some at the same time.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;

use crate::permissions::Sharing;

/// Why the directories for a file could not be made.
#[derive(Debug)]
pub(super) enum Obstacle {
    /// One of them is something else, such as a file.
    NotADirectory,
    /// Another process removed one again.
    Vanished,
    Other,
}

/// Makes every directory above `path` that is missing. Upstream `safe_create_leading_directories`.
pub(super) fn create_parents(path: &Path, sharing: Sharing) -> Result<(), Obstacle> {
    let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) else { return Ok(()) };
    match fs::metadata(parent) {
        Ok(metadata) if metadata.is_dir() => return Ok(()),
        Ok(_) => return Err(Obstacle::NotADirectory),
        Err(_) => create_parents(parent, sharing)?,
    }
    match fs::create_dir(parent) {
        Ok(()) => sharing.apply(parent).map_err(|_| Obstacle::Other),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => match fs::metadata(parent) {
            Ok(metadata) if metadata.is_dir() => Ok(()),
            _ => Err(Obstacle::NotADirectory),
        },
        Err(error) if error.kind() == ErrorKind::NotFound => Err(Obstacle::Vanished),
        Err(_) => Err(Obstacle::Other),
    }
}

/// Runs `create`, which makes the file `path`, and clears the way for it: directories that are
/// missing are made, and an empty one in its place is removed. Upstream `raceproof_create_file`.
pub(super) fn create_file<T>(
    path: &Path,
    sharing: Sharing,
    mut create: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let mut may_remove = true;
    // Another process may remove empty directories as fast as they are made here.
    let mut attempts = 3;
    loop {
        let error = match create() {
            Ok(created) => return Ok(created),
            Err(error) => error,
        };
        match error.kind() {
            ErrorKind::IsADirectory if may_remove => {
                may_remove = false;
                if remove_empty(path).is_err() {
                    return Err(error);
                }
            }
            // macOS says "invalid argument" when the directory goes away during the call.
            ErrorKind::NotFound | ErrorKind::InvalidInput if attempts > 0 => {
                attempts -= 1;
                if let Err(Obstacle::NotADirectory | Obstacle::Other) = create_parents(path, sharing) {
                    return Err(error);
                }
            }
            _ => return Err(error),
        }
    }
}

/// Removes a directory that holds nothing but empty directories. Upstream
/// `remove_dir_recursively` with `REMOVE_DIR_EMPTY_ONLY`.
pub(super) fn remove_empty(directory: &Path) -> io::Result<()> {
    let mut problem = None;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let removed = if entry.file_type()?.is_dir() {
            remove_empty(&entry.path())
        } else {
            Err(ErrorKind::DirectoryNotEmpty.into())
        };
        problem = problem.or(removed.err());
    }
    match problem {
        Some(problem) => Err(problem),
        None => fs::remove_dir(directory),
    }
}

/// Removes up to `count` directories above `path`, until one is in use.
pub(super) fn remove_empty_parents(path: &Path, count: usize) {
    for directory in path.ancestors().skip(1).take(count) {
        if fs::remove_dir(directory).is_err() {
            break;
        }
    }
}

/// Removes a file that may be gone already.
pub(super) fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if !super::is_missing(&error) => Err(error),
        _ => Ok(()),
    }
}
