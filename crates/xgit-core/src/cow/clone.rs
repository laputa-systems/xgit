//! Filesystem clone primitives for linked worktrees.
//!
//! Ported from git-build `src/git-2.56.0/worktree-cow.c` and `src/git-2.56.0/src/worktree_cow.rs`.
//!
//! MIT License
//!
//! Copyright (c) 2026 Leandro Ostera
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.

use std::fs;
use std::io;
use std::path::Path;

use super::CowFile;

#[cfg(target_os = "linux")]
pub(super) fn clone_files(
    donor: &Path,
    files: &mut [CowFile],
    _mask: u32,
    destination: &Path,
) -> io::Result<usize> {
    linux::clone_files(donor, files, destination)
}

#[cfg(target_os = "macos")]
pub(super) fn clone_files(
    donor: &Path,
    files: &mut [CowFile],
    mask: u32,
    destination: &Path,
) -> io::Result<usize> {
    macos::clone_files(donor, files, mask, destination)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn clone_files(
    _donor: &Path,
    _files: &mut [CowFile],
    _mask: u32,
    _destination: &Path,
) -> io::Result<usize> {
    Ok(0)
}

#[cfg(target_os = "linux")]
pub(super) fn open_for_hash(root: &Path, relative: &[u8]) -> io::Result<fs::File> {
    linux::open_for_hash(root, relative)
}

#[cfg(target_os = "macos")]
pub(super) fn open_for_hash(root: &Path, relative: &[u8]) -> io::Result<fs::File> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    crate::system::open_nofollow_any(&root.join(OsStr::from_bytes(relative)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn open_for_hash(_root: &Path, _relative: &[u8]) -> io::Result<fs::File> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

pub(super) fn open_no_follow(path: &Path) -> io::Result<fs::File> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    Ok(fs::File::from(fd))
}

#[cfg(target_os = "linux")]
mod linux {
    use crate::cow::CowFile;
    use rustix::fd::OwnedFd;
    use rustix::fs::{AtFlags, Mode, OFlags, ResolveFlags, Timespec, Timestamps};
    use rustix::io::Errno;
    use std::ffi::OsStr;
    use std::fs;
    use std::io;
    use std::os::fd::AsFd;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    enum CloneError {
        Failed,
        Cleanup,
    }

    fn open_cow_path<Fd: AsFd>(
        dirfd: Fd,
        path: &[u8],
        flags: OFlags,
        mode: Mode,
    ) -> Result<OwnedFd, Errno> {
        rustix::fs::openat2(
            dirfd,
            OsStr::from_bytes(path),
            flags,
            mode,
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        )
    }

    pub(super) fn open_for_hash(root: &Path, relative: &[u8]) -> io::Result<fs::File> {
        let root = rustix::fs::open(
            root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let fd = open_cow_path(
            &root,
            relative,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        Ok(fs::File::from(fd))
    }

    fn open_parent_xfs(root: &OwnedFd, path: &[u8]) -> Option<OwnedFd> {
        if !path.is_empty() {
            match open_cow_path(
                root,
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => return Some(fd),
                Err(Errno::NOENT) => {}
                Err(_) => return None,
            }
        }
        let mut fd = rustix::io::dup(root).ok()?;
        if path.is_empty() {
            return Some(fd);
        }
        let mut components = path.split(|&byte| byte == b'/').peekable();
        while let Some(component) = components.next() {
            let component = OsStr::from_bytes(component);
            if let Err(error) = rustix::fs::mkdirat(&fd, component, Mode::from_raw_mode(0o777))
                && error != Errno::EXIST
            {
                return None;
            }
            let next = rustix::fs::openat(
                &fd,
                component,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .ok()?;
            fd = next;
            if components.peek().is_none() {
                break;
            }
        }
        Some(fd)
    }

    fn clone_xfs(
        donor: &fs::File,
        name: &[u8],
        parent: &OwnedFd,
        leaf: &[u8],
        mode: u32,
    ) -> Result<(), CloneError> {
        let source = open_cow_path(
            donor.as_fd(),
            name,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(fs::File::from)
        .map_err(|_| CloneError::Failed)?;
        let metadata = source.metadata().map_err(|_| CloneError::Failed)?;
        if !metadata.is_file() {
            return Err(CloneError::Failed);
        }
        let target = rustix::fs::openat(
            parent,
            OsStr::from_bytes(leaf),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::from_raw_mode(mode as _),
        )
        .map(fs::File::from)
        .map_err(|_| CloneError::Failed)?;
        let mut result = rustix::fs::ioctl_ficlone(&target, &source).map_err(|_| ());
        if result.is_ok() {
            let times = Timestamps {
                last_access: Timespec { tv_sec: 0, tv_nsec: rustix::fs::UTIME_OMIT },
                last_modification: Timespec {
                    tv_sec: metadata.mtime(),
                    tv_nsec: metadata.mtime_nsec() as _,
                },
            };
            result = rustix::fs::futimens(&target, &times).map_err(|_| ());
        }
        drop(target);
        if result.is_err() {
            if rustix::fs::unlinkat(parent, OsStr::from_bytes(leaf), AtFlags::empty()).is_err() {
                return Err(CloneError::Cleanup);
            }
            return Err(CloneError::Failed);
        }
        Ok(())
    }

    pub(super) fn clone_files(
        donor: &Path,
        files: &mut [CowFile],
        destination: &Path,
    ) -> io::Result<usize> {
        let Ok(donor_file) = fs::File::open(donor) else { return Ok(0) };
        if !files.iter().any(|file| file.name.is_some()) {
            return Ok(0);
        }
        let Ok(root) = rustix::fs::open(
            destination,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            return Ok(0);
        };
        let mut previous_parent: Option<Vec<u8>> = None;
        let mut parent_fd: Option<OwnedFd> = None;
        for pos in 0..files.len() {
            let Some(name) = files[pos].name.clone() else { continue };
            let (parent, leaf) = match name.iter().rposition(|&byte| byte == b'/') {
                Some(sep) => (&name[..sep], &name[sep + 1..]),
                None => (&name[..0], &name[..]),
            };
            if previous_parent.as_deref() != Some(parent) {
                parent_fd = open_parent_xfs(&root, parent);
                previous_parent = Some(parent.to_vec());
            }
            let Some(fd) = parent_fd.as_ref() else { continue };
            files[pos].cloned = match clone_xfs(&donor_file, &name, fd, leaf, files[pos].mode) {
                Ok(()) => true,
                Err(CloneError::Failed) => false,
                Err(CloneError::Cleanup) => {
                    return Err(io::Error::other("failed to discard an unsuccessful reflink"));
                }
            };
        }
        Ok(0)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use crate::cow::CowFile;
    use std::collections::BTreeMap;
    use std::ffi::OsStr;
    use std::fs;
    use std::io;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
    use std::path::{Path, PathBuf};

    #[derive(Default)]
    struct Directory {
        directories: BTreeMap<Vec<u8>, Directory>,
        files: BTreeMap<Vec<u8>, usize>,
    }

    impl Directory {
        fn matches(
            &self,
            path: &Path,
            sanitize_with_mask: Option<u32>,
            files: &[CowFile],
        ) -> io::Result<bool> {
            if let Some(mask) = sanitize_with_mask
                && !normalize(path, 0o777 & !mask)
            {
                return Ok(false);
            }
            let mut seen = 0usize;
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let name = entry.file_name();
                let kind = entry.file_type()?;
                let tracked = if kind.is_dir() {
                    match self.directories.get(name.as_bytes()) {
                        Some(child) => child.matches(&entry.path(), sanitize_with_mask, files)?,
                        None => false,
                    }
                } else {
                    match self.files.get(name.as_bytes()) {
                        Some(&index) => {
                            let file = &files[index];
                            let same_type = if file.symlink { kind.is_symlink() } else { kind.is_file() };
                            same_type
                                && sanitize_with_mask
                                    .is_none_or(|mask| normalize(&entry.path(), file.mode & !mask))
                        }
                        None => false,
                    }
                };
                if !tracked {
                    return Ok(false);
                }
                seen += 1;
            }
            Ok(seen == self.files.len() + self.directories.len())
        }

        fn mark_cloned(&self, files: &mut [CowFile]) {
            for &index in self.files.values() {
                files[index].cloned = true;
            }
            for child in self.directories.values() {
                child.mark_cloned(files);
            }
        }

        fn populate(
            &self,
            donor: &Path,
            target: &Path,
            snapshot: Option<&Path>,
            mask: u32,
            directories: &mut usize,
            files: &mut [CowFile],
        ) -> io::Result<()> {
            for (name, dir) in &self.directories {
                let source = donor.join(OsStr::from_bytes(name));
                let destination = target.join(OsStr::from_bytes(name));
                if let Some(snapshot) = snapshot {
                    if fs::symlink_metadata(&source).is_ok_and(|meta| meta.is_dir())
                        && dir.matches(&source, None, files).unwrap_or(false)
                        && clone_file(&source, snapshot)
                    {
                        if dir.matches(snapshot, Some(mask), files).unwrap_or(false)
                            && crate::system::renameatx_excl(snapshot, &destination).is_ok()
                        {
                            dir.mark_cloned(files);
                            *directories += 1;
                            continue;
                        }
                        discard(snapshot)?;
                    }
                }
                if fs::create_dir(&destination).is_ok()
                    || fs::symlink_metadata(&destination).is_ok_and(|meta| meta.is_dir())
                {
                    dir.populate(&source, &destination, snapshot, mask, directories, files)?;
                }
            }
            for (name, &index) in &self.files {
                let source = donor.join(OsStr::from_bytes(name));
                let destination = target.join(OsStr::from_bytes(name));
                let file = &mut files[index];
                if !file.symlink
                    && fs::symlink_metadata(&source).is_ok_and(|meta| meta.is_file())
                    && clone_file(&source, &destination)
                {
                    if normalize(&destination, file.mode & !mask) {
                        file.cloned = true;
                    } else {
                        discard(&destination)?;
                    }
                }
            }
            Ok(())
        }
    }

    fn clone_file(source: &Path, destination: &Path) -> bool {
        crate::system::clonefile_apfs(source, destination).is_ok()
    }

    fn clear_flags(path: &Path) -> io::Result<()> {
        let flags = crate::system::lstat_flags(path)?;
        crate::system::clear_clone_flags(path, flags)
    }

    fn list_xattrs(path: &Path) -> io::Result<Vec<Vec<u8>>> {
        let size = rustix::fs::llistxattr_query(path).map_err(io::Error::from)?;
        if size == 0 {
            return Ok(Vec::new());
        }
        let mut buffer = vec![0_u8; size];
        let len = rustix::fs::llistxattr(path, &mut buffer[..]).map_err(io::Error::from)?;
        buffer.truncate(len);
        Ok(buffer
            .split(|&byte| byte == 0)
            .filter(|name| !name.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    }

    fn normalize(path: &Path, mode: u32) -> bool {
        let Ok(meta) = fs::symlink_metadata(path) else { return false };
        if clear_flags(path).is_err() {
            return false;
        }
        if !meta.file_type().is_symlink()
            && (meta.mode() & 0o7777) != mode
            && fs::set_permissions(path, fs::Permissions::from_mode(mode)).is_err()
        {
            return false;
        }
        let Ok(names) = list_xattrs(path) else { return false };
        for name in names {
            if name == b"com.apple.provenance" {
                continue;
            }
            if rustix::fs::lremovexattr(path, OsStr::from_bytes(&name)).is_err() {
                return false;
            }
        }
        true
    }

    fn discard(path: &Path) -> io::Result<()> {
        clear_flags(path)?;
        let meta = fs::symlink_metadata(path)?;
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                discard(&entry?.path())?;
            }
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
    }

    fn scratch(destination: &Path) -> Option<PathBuf> {
        if !crate::system::acl_can_snapshot(destination) {
            return None;
        }
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        (0..16).find_map(|counter| {
            let path = destination.join(format!(".git-cow-{}-{counter}", std::process::id()));
            builder.create(&path).ok().map(|()| path)
        })
    }

    pub(super) fn clone_files(
        donor: &Path,
        files: &mut [CowFile],
        mask: u32,
        destination: &Path,
    ) -> io::Result<usize> {
        let mut tree = Directory::default();
        for (index, file) in files.iter().enumerate() {
            let Some(name) = file.name.as_deref() else { continue };
            let mut parts: Vec<&[u8]> = name.split(|&byte| byte == b'/').collect();
            let Some(leaf) = parts.pop() else { continue };
            if leaf.is_empty() {
                continue;
            }
            let mut node = &mut tree;
            for part in parts {
                node = node.directories.entry(part.to_vec()).or_default();
            }
            node.files.insert(leaf.to_vec(), index);
        }
        let scratch = scratch(destination);
        let snapshot = scratch.as_ref().map(|path| path.join("snapshot"));
        let mut directories = 0usize;
        let result = tree.populate(
            donor,
            destination,
            snapshot.as_deref(),
            mask,
            &mut directories,
            files,
        );
        if let Some(path) = scratch {
            discard(&path)?;
        }
        result.map(|()| directories)
    }
}
