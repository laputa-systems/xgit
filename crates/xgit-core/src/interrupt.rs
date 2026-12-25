//! Files to remove when a signal ends the process, because destructors do not run then.
//! Upstream `tempfile.c` keeps the same list.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

static TEMPORARY: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
static TEMPORARY_DIRECTORIES: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn temporary() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    TEMPORARY.lock().unwrap_or_else(PoisonError::into_inner)
}

fn temporary_directories() -> MutexGuard<'static, BTreeSet<PathBuf>> {
    TEMPORARY_DIRECTORIES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `create` and records `path` as one step, so no signal falls between them.
pub fn create_temporary<T>(path: &Path, create: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let mut paths = temporary();
    let created = create()?;
    paths.insert(path.to_owned());
    Ok(created)
}

/// Runs `finish`, which renames or removes `path`, and forgets the path if it worked.
pub fn finish_temporary(path: &Path, finish: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let mut paths = temporary();
    finish()?;
    paths.remove(path);
    Ok(())
}

/// Runs `create` and records `path` as a temporary directory for its contents, so no signal
/// falls between them.
pub fn create_temporary_directory<T>(path: &Path, create: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let mut paths = temporary_directories();
    let created = create()?;
    paths.insert(path.to_owned());
    Ok(created)
}

/// Runs `finish`, which removes `path`, and forgets it if that worked.
pub fn finish_temporary_directory(path: &Path, finish: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let mut paths = temporary_directories();
    finish()?;
    paths.remove(path);
    Ok(())
}

/// For the signal owner, just before the process dies: removes every temporary file and
/// directory and lets no other thread create or rename one afterwards.
pub fn remove_temporaries() {
    let paths = temporary();
    for path in paths.iter() {
        let _ = std::fs::remove_file(path);
    }
    std::mem::forget(paths);
    let directories = temporary_directories();
    for path in directories.iter() {
        let _ = std::fs::remove_dir_all(path);
    }
    std::mem::forget(directories);
}
