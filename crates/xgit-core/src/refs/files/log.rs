//! Reflogs as files below `logs/`, one line for each change.

use std::fs::{self, DirEntry, File, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::error::{errno_text, message};
use crate::lockfile::{Lock, LockOptions};
use crate::oid::Oid;
use crate::reflog::{Reflog, ReflogEntry};
use crate::refs::name::{self, Owner};
use crate::refs::transaction::{Change, LogPolicy};
use crate::refs::{Backend as _, ReflogExpiry, Resolution, Target, follow};
use crate::{Error, Result};

use super::update::{Settings, commit_ref, reason};
use super::{Files, directory, is_missing};

/// Where a reflog is while its ref gets another name. It is among the other logs, because those
/// can be on another file system than the repository.
const MOVING: &[u8] = b"refs/.tmp-renamed-log";

fn open(path: &Path, creates: bool) -> io::Result<File> {
    OpenOptions::new().append(true).create(creates).open(path)
}

fn failed(parts: &[&[u8]]) -> Error {
    Error::failed(parts.concat())
}

impl Files {
    fn log_path(&self, name: &[u8]) -> PathBuf {
        self.path("logs", name)
    }

    pub(super) fn wants_log(&self, settings: &Settings<'_>, change: &Change) -> bool {
        match change.log {
            LogPolicy::Never => false,
            LogPolicy::Always => true,
            LogPolicy::Configured => settings.log_refs.creates(&change.name) || self.log_path(&change.name).is_file(),
        }
    }

    /// Opens a reflog to add to it. `None` when there is none and `creates` is not set. Upstream
    /// `log_ref_setup`.
    fn open_log(&self, settings: &Settings<'_>, name: &[u8], creates: bool) -> Result<Option<File>, Vec<u8>> {
        let path = self.log_path(name);
        let opened = if creates {
            directory::create_file(&path, settings.sharing, || open(&path, true))
        } else {
            open(&path, false)
        };
        let file = match opened {
            Ok(file) => file,
            Err(error) if !creates && matches!(error.kind(), ErrorKind::NotFound | ErrorKind::IsADirectory) => {
                return Ok(None);
            }
            Err(error) if error.kind() == ErrorKind::IsADirectory => {
                return Err(message([&"there are still logs under '" as _, &path.as_path() as _, &"'" as _]));
            }
            Err(error) => {
                let start = if error.kind() == ErrorKind::NotFound {
                    "unable to create directory for '"
                } else {
                    "unable to append to '"
                };
                return Err(message([&start as _, &path.as_path() as _, &"': " as _, &errno_text(&error) as _]));
            }
        };
        settings.sharing.apply(&path).map_err(|error| unappendable(&path, &error))?;
        Ok(Some(file))
    }

    /// Upstream `files_log_ref_write`.
    pub(super) fn write_log(
        &self,
        settings: &Settings<'_>,
        change: &Change,
        (old, new): (Oid, Oid),
    ) -> Result<(), Vec<u8>> {
        let creates = change.log == LogPolicy::Always || settings.log_refs.creates(&change.name);
        if change.log == LogPolicy::Never {
            return Ok(());
        }
        let Some(mut file) = self.open_log(settings, &change.name, creates)? else { return Ok(()) };
        let mut line = format!("{old} {new} ").into_bytes();
        line.extend_from_slice(settings.committer().map_err(reason)?);
        if !change.message.is_empty() {
            line.push(b'\t');
            line.extend_from_slice(&change.message);
        }
        line.push(b'\n');
        file.write_all(&line).map_err(|error| unappendable(&self.log_path(&change.name), &error))
    }

    /// Appends one entry with every value given, as `ref_transaction_update_reflog` does.
    pub(super) fn append_provided_log(
        &self,
        settings: &Settings<'_>,
        name: &[u8],
        entry: &ReflogEntry,
    ) -> Result<(), Vec<u8>> {
        let Some(mut file) = self.open_log(settings, name, true)? else { return Ok(()) };
        let mut line = Vec::new();
        entry.write_to(&mut line);
        file.write_all(&line).map_err(|error| unappendable(&self.log_path(name), &error))
    }

    pub(super) fn make_log(&self, settings: &Settings<'_>, name: &[u8]) -> Result<()> {
        self.open_log(settings, name, true).map(drop).map_err(Error::Fatal)
    }

    /// Removes a reflog and the directories that held only it. Upstream `remove_path`.
    pub(super) fn remove_log(&self, name: &[u8]) -> Result<()> {
        let path = self.log_path(name);
        directory::remove_file(&path).map_err(|error| Error::io("unable to unlink", &path, &error))?;
        directory::remove_empty_parents(&path, name.split(|&byte| byte == b'/').count());
        Ok(())
    }

    /// The names of all reflogs that this worktree sees, in the order of upstream: first the files
    /// of one directory entry, then those of the next.
    pub(super) fn list_logs(&self) -> Result<Vec<Vec<u8>>> {
        let mut own = Vec::new();
        list_below(&self.git_dir.join("logs"), b"", &mut own)?;
        if self.git_dir == self.common_dir {
            return Ok(own);
        }
        let mut shared = Vec::new();
        list_below(&self.common_dir.join("logs"), b"", &mut shared)?;
        shared.retain(|name| name::owner(name) == Owner::Shared);
        let (mut own, mut shared) = (own.into_iter().peekable(), shared.into_iter().peekable());
        let mut names = Vec::new();
        while let (Some(first), Some(second)) = (own.peek(), shared.peek()) {
            if first == second {
                shared.next();
            } else if first < second {
                names.extend(own.next());
            } else {
                names.extend(shared.next());
            }
        }
        names.extend(own.chain(shared));
        Ok(names)
    }

    /// Upstream `files_reflog_expire`.
    pub(super) fn expire(&self, settings: &Settings<'_>, name: &[u8], expiry: ReflogExpiry<'_>) -> Result<()> {
        let mut lock = self.lock_existing(settings, name).map_err(|reason| {
            failed(&[b"cannot lock ref '", name, b"': ", &reason])
        })?;
        // The lock of a ref is also that of its reflog, which goes away before the ref does.
        let path = self.log_path(name);
        if !fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
            return Ok(());
        }
        let options = LockOptions { sharing: settings.sharing, ..LockOptions::default() };
        let log_lock = if expiry.dry_run { None } else { Some(Lock::acquire(&path, options)) };
        let log_lock = log_lock.transpose().map_err(|error| Error::failed(reason(error)))?;

        let mut kept = Vec::new();
        let mut last = Oid::null(self.hash);
        for mut entry in self.read_log(name)?.unwrap_or_else(Reflog::default).entries {
            if expiry.rewrite {
                entry.old = last;
            }
            if !(expiry.drops)(&entry) {
                entry.write_to(&mut kept);
                // Upstream leaves this out of a dry run, so `drops` sees other old values there.
                if !expiry.dry_run {
                    last = entry.new;
                }
            }
        }
        let Some(mut log_lock) = log_lock else { return Ok(()) };

        // A symbolic ref does not follow its own reflog, and an empty reflog names no value.
        let is_symbolic = || Ok::<_, Error>(matches!(self.read(name)?, Some(Target::Symbolic(_))));
        let updates = expiry.update_ref && !last.is_null() && !is_symbolic()?;
        let unwritten = |path: &Path, error: &io::Error| {
            Error::failed(message([&"couldn't write " as _, &path as _, &": " as _, &errno_text(error) as _]))
        };
        log_lock.write_all(&kept).map_err(|error| unwritten(&path, &error))?;
        if updates {
            settings.write(&mut lock, format!("{last}\n").as_bytes()).map_err(|error| unwritten(lock.path(), &error))?;
        }
        log_lock.commit().map_err(|error| {
            let error = errno_text(&error);
            Error::failed(message([
                &"unable to write reflog '" as _,
                &path.as_path() as _,
                &"' (" as _,
                &error as _,
                &")" as _,
            ]))
        })?;
        if updates {
            commit_ref(lock, &self.path("", name), name).map_err(|_| failed(&[b"couldn't set ", name]))?;
        }
        Ok(())
    }

    /// Takes the reflog of `from` out of the way, or a copy of it. `None` when it has none.
    pub(super) fn detach_log(&self, settings: &Settings<'_>, from: &[u8], copies: bool) -> Result<Option<MovingLog>> {
        let (path, place) = (self.log_path(from), self.log_path(MOVING));
        let Ok(metadata) = fs::symlink_metadata(&path) else { return Ok(None) };
        if metadata.is_symlink() {
            return Err(failed(&[b"reflog for ", from, b" is a symlink"]));
        }
        let moved = if copies { copy(&path, &place) } else { fs::rename(&path, &place) };
        let moved = moved.and_then(|()| if copies { settings.sharing.apply(&place) } else { Ok(()) });
        moved.map_err(|error| {
            let verb: &[u8] = if copies { b"copy" } else { b"move" };
            let end = format!(" to logs/refs/.tmp-renamed-log: {}", errno_text(&error));
            failed(&[b"unable to ", verb, b" logfile logs/", from, end.as_bytes()])
        })?;
        Ok(Some(MovingLog { place, origin: path, copies }))
    }

    /// Puts a detached reflog where that of `to` belongs. Upstream `rename_tmp_log`.
    pub(super) fn attach_log(&self, settings: &Settings<'_>, log: &mut MovingLog, to: &[u8]) -> Result<()> {
        let path = self.log_path(to);
        let moved = directory::create_file(&path, settings.sharing, || fs::rename(&log.place, &path));
        moved.map_err(|error| {
            Error::failed(if error.kind() == ErrorKind::IsADirectory {
                message([&"directory not empty: " as _, &path.as_path() as _])
            } else {
                message([
                    &"unable to move logfile " as _,
                    &log.place.as_path() as _,
                    &" to " as _,
                    &path.as_path() as _,
                    &": " as _,
                    &errno_text(&error) as _,
                ])
            })
        })?;
        log.place = path;
        Ok(())
    }

    /// Whether `HEAD` is a symbolic ref that leads to `name`.
    pub(super) fn head_leads_to(&self, name: &[u8]) -> Result<bool> {
        let head = self.read(b"HEAD")?;
        let is_symbolic = matches!(head, Some(Target::Symbolic(_)));
        let end = follow(self, b"HEAD", head)?;
        Ok(is_symbolic && matches!(end, Resolution::Found { name: found, .. } if found == name))
    }
}

/// A reflog on its way from one ref to another.
#[derive(Debug)]
pub(super) struct MovingLog {
    place: PathBuf,
    origin: PathBuf,
    copies: bool,
}

impl MovingLog {
    /// Undoes what was done so far.
    pub fn put_back(self) -> io::Result<()> {
        if self.copies { fs::remove_file(self.place) } else { fs::rename(self.place, self.origin) }
    }
}

fn copy(from: &Path, to: &Path) -> io::Result<()> {
    let mut target = OpenOptions::new().write(true).create_new(true).open(to)?;
    let copied = File::open(from).and_then(|mut source| io::copy(&mut source, &mut target));
    if copied.is_err() {
        let _ = fs::remove_file(to);
    }
    copied.map(drop)
}

fn unappendable(path: &Path, error: &io::Error) -> Vec<u8> {
    message([&"unable to append to '" as _, &path as _, &"': " as _, &errno_text(error) as _])
}

/// Adds the regular files below `directory`, as names that start with `start`.
fn list_below(directory: &Path, start: &[u8], names: &mut Vec<Vec<u8>>) -> Result<()> {
    let fail = |error: &io::Error| Error::io("unable to read reflog directory", directory, error);
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if is_missing(&error) => return Ok(()),
        Err(error) => return Err(fail(&error)),
    };
    let mut entries: Vec<DirEntry> = entries.collect::<io::Result<_>>().map_err(|error| fail(&error))?;
    entries.sort_by_key(DirEntry::file_name);
    for entry in entries {
        let file_name = entry.file_name();
        let name = [start, file_name.as_bytes()].concat();
        let kind = entry.file_type().map_err(|error| fail(&error))?;
        if kind.is_dir() {
            list_below(&entry.path(), &[&name[..], b"/"].concat(), names)?;
        } else if kind.is_file() && name::is_valid(file_name.as_bytes()) {
            names.push(name);
        }
    }
    Ok(())
}

/// For messages about a change that could not be made.
pub(super) fn unmade(verb: &str, from: &[u8], to: &[u8], reason: &[u8]) -> Error {
    failed(&[b"unable to ", verb.as_bytes(), b" '", from, b"' to '", to, b"': ", reason])
}
