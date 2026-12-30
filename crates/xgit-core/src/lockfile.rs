//! `<path>.lock` files: the one way Git replaces a shared file. Refs, the index, config and
//! `packed-refs` all go through here, which makes xgit and C Git exclude each other.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::durability::{Component, Durability};
use crate::error::{errno_text, message};
use crate::interrupt::{create_temporary, finish_temporary};
use crate::permissions::Sharing;
use crate::{Error, Result};

const MAX_SYMLINKS: usize = 5;
const MAX_BACKOFF: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
pub struct LockOptions {
    /// Creation mode before the umask: 0o666, or 0o444 for files nobody edits.
    pub mode: u32,
    pub sharing: Sharing,
    /// How long to retry while another process holds the lock. `None` waits forever.
    pub timeout: Option<Duration>,
    /// Lock the file a symlink points at, not the symlink.
    pub follow_symlinks: bool,
    /// `core.lockfilePid`: leave `<path>~pid.lock` so others can tell a stale lock.
    pub record_pid: bool,
}

impl Default for LockOptions {
    fn default() -> Self {
        Self {
            mode: 0o666,
            sharing: Sharing::Umask,
            timeout: Some(Duration::ZERO),
            follow_symlinks: true,
            record_pid: false,
        }
    }
}

/// An exclusive claim on `path`. Write the new content, then `commit`; dropping the lock
/// removes it and leaves `path` untouched.
#[derive(Debug)]
pub struct Lock {
    target: PathBuf,
    lock: PathBuf,
    pid: Option<PathBuf>,
    file: Option<File>,
}

impl Lock {
    pub fn acquire(path: &Path, options: LockOptions) -> Result<Self> {
        Self::try_acquire(path, options).map_err(|error| Error::Fatal(refusal(path, &error)))
    }

    /// The raw failure, for callers with their own wording. `AlreadyExists` means held.
    pub fn try_acquire(path: &Path, options: LockOptions) -> io::Result<Self> {
        let target = if options.follow_symlinks { resolve(path) } else { path.to_owned() };
        let lock = suffixed(&target, ".lock");
        let started = Instant::now();
        let mut backoff = Duration::from_millis(1);
        let file = loop {
            match create_temporary(&lock, || create(&lock, options.mode)) {
                Err(error)
                    if error.kind() == io::ErrorKind::AlreadyExists
                        && options.timeout.is_none_or(|limit| started.elapsed() < limit) =>
                {
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                opened => break opened?,
            }
        };
        let mut held = Self { target, lock, pid: None, file: Some(file) };
        options.sharing.apply(&held.lock)?;
        if options.record_pid {
            let pid = suffixed(&held.target, "~pid.lock");
            if let Ok(mut file) = create_temporary(&pid, || create(&pid, options.mode)) {
                held.pid = Some(pid);
                writeln!(file, "pid {}", std::process::id())?;
            }
        }
        Ok(held)
    }

    pub fn path(&self) -> &Path {
        &self.lock
    }

    /// Replaces the target atomically. Durability is the caller's choice: sync first when
    /// `core.fsync` covers this kind of file.
    pub fn commit(mut self) -> io::Result<()> {
        self.file = None;
        finish_temporary(&self.lock, || fs::rename(&self.lock, &self.target))?;
        self.lock = PathBuf::new();
        Ok(())
    }

    /// Gives the file descriptor back and keeps the claim. Nothing more can be written.
    pub fn close(&mut self) {
        self.file = None;
    }

    pub fn sync(&self) -> io::Result<()> {
        self.file.as_ref().map_or(Ok(()), File::sync_all)
    }

    /// Syncs what was written when `core.fsync` covers this kind of file.
    pub fn sync_component(&self, durability: Durability, component: Component) -> io::Result<()> {
        self.file.as_ref().map_or(Ok(()), |file| durability.sync(component, file))
    }
}

impl Write for Lock {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.file.as_mut().ok_or(io::ErrorKind::BrokenPipe)?.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if !self.lock.as_os_str().is_empty() {
            let _ = finish_temporary(&self.lock, || fs::remove_file(&self.lock));
        }
        if let Some(pid) = &self.pid {
            let _ = finish_temporary(pid, || fs::remove_file(pid));
        }
    }
}

fn create(path: &Path, mode: u32) -> io::Result<File> {
    OpenOptions::new().write(true).create_new(true).mode(mode).open(path)
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

fn resolve(path: &Path) -> PathBuf {
    let mut path = path.to_owned();
    for _ in 0..MAX_SYMLINKS {
        let Ok(link) = fs::read_link(&path) else { break };
        path = match path.parent() {
            Some(parent) => parent.join(link),
            None => link,
        };
    }
    path
}

/// Upstream `unable_to_lock_message`.
fn refusal(path: &Path, error: &io::Error) -> Vec<u8> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    let lock = suffixed(&absolute, ".lock");
    let reason = errno_text(error);
    let mut text = message([&"Unable to create '" as _, &lock.as_path() as _, &"': " as _, &reason as _]);
    if error.kind() != io::ErrorKind::AlreadyExists {
        return text;
    }
    let holder = fs::read_to_string(suffixed(&absolute, "~pid.lock")).ok();
    let holder = holder.and_then(|text| text.trim_end().strip_prefix("pid ")?.parse::<i32>().ok());
    let holder = holder.and_then(rustix::process::Pid::from_raw);
    let advice = match holder.map(|pid| (pid.as_raw_nonzero(), rustix::process::test_kill_process(pid))) {
        Some((pid, Err(rustix::io::Errno::SRCH))) => format!(
            "Lock was held by process {pid}, which is no longer running; the lock file appears to be stale"
        ),
        Some((pid, Ok(()) | Err(rustix::io::Errno::PERM))) => format!(
            "Lock may be held by process {pid}; if no git process is running, the lock file may be \
             stale (PIDs can be reused)"
        ),
        _ => "Another git process seems to be running in this repository, or the lock file may be stale"
            .to_owned(),
    };
    text.extend_from_slice(format!(".\n\n{advice}").as_bytes());
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!("xgit-lock-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn commit_replaces_the_target_and_drop_does_not() {
        let directory = scratch("commit");
        let path = directory.join("config");
        fs::write(&path, "old").unwrap();
        let mut lock = Lock::acquire(&path, LockOptions::default()).unwrap();
        lock.write_all(b"dropped").unwrap();
        drop(lock);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        let mut lock = Lock::acquire(&path, LockOptions::default()).unwrap();
        lock.write_all(b"new").unwrap();
        lock.commit().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_closed_lock_still_commits_what_was_written() {
        let directory = scratch("close");
        let path = directory.join("ref");
        let mut lock = Lock::acquire(&path, LockOptions::default()).unwrap();
        lock.write_all(b"kept").unwrap();
        lock.close();
        assert!(lock.write_all(b"lost").is_err());
        assert!(Lock::try_acquire(&path, LockOptions::default()).is_err());
        lock.commit().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"kept");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_held_lock_is_refused_and_survives_the_refusal() {
        let directory = scratch("held");
        let path = directory.join("index");
        let held = Lock::acquire(&path, LockOptions { record_pid: true, ..Default::default() }).unwrap();
        let Err(Error::Fatal(text)) = Lock::acquire(&path, LockOptions::default()) else {
            panic!("a second lock was granted");
        };
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("index.lock': File exists.\n\nLock may be held by process "), "{text}");
        assert!(held.path().exists());
        drop(held);
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 0);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_symlinked_file_is_locked_where_it_lives() {
        let directory = scratch("link");
        fs::write(directory.join("real"), "old").unwrap();
        std::os::unix::fs::symlink("real", directory.join("link")).unwrap();
        let mut lock = Lock::acquire(&directory.join("link"), LockOptions::default()).unwrap();
        assert_eq!(lock.path(), directory.join("real.lock"));
        lock.write_all(b"new").unwrap();
        lock.commit().unwrap();
        assert_eq!(fs::read(directory.join("real")).unwrap(), b"new");
        assert!(directory.join("link").is_symlink());
        fs::remove_dir_all(directory).unwrap();
    }
}
