use std::cell::RefCell;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::rc::Rc;

use crate::error::message;
use crate::oid::{HashKind, Oid};
use crate::reflog::Reflog;
use crate::{Error, Result};

use super::name::{self, Owner};
use super::packed::PackedRefs;
use super::{Backend, Peeled, Stored, Target};

/// Loose ref files over `packed-refs`. Upstream `refs/files-backend.c`.
pub(super) struct Files {
    git_dir: PathBuf,
    common_dir: PathBuf,
    hash: HashKind,
    packed: RefCell<Option<(Stamp, Rc<PackedRefs>)>>,
}

/// Tells whether `packed-refs` was replaced since it was read.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        let modified = (metadata.mtime(), metadata.mtime_nsec());
        Self { inode: metadata.ino(), size: metadata.size(), modified }
    }
}

pub(super) fn is_missing(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

impl Files {
    pub fn new(git_dir: PathBuf, common_dir: PathBuf, hash: HashKind) -> Self {
        Self { git_dir, common_dir, hash, packed: RefCell::default() }
    }

    fn path(&self, below: &str, name: &[u8]) -> PathBuf {
        let (root, name) = match name::owner(name) {
            Owner::Current => (self.git_dir.clone(), name),
            Owner::Shared => (self.common_dir.clone(), name),
            Owner::Main { name } => (self.common_dir.clone(), name),
            Owner::Linked { id, name } => (self.common_dir.join("worktrees").join(OsStr::from_bytes(id)), name),
        };
        root.join(below).join(OsStr::from_bytes(name))
    }

    fn packed(&self) -> Result<Rc<PackedRefs>> {
        let path = self.common_dir.join("packed-refs");
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if is_missing(&e) => return Ok(Rc::default()),
            Err(e) => return Err(Error::io("couldn't stat", &path, &e)),
        };
        let stamp = Stamp::of(&metadata);
        if let Some((known, packed)) = &*self.packed.borrow() && *known == stamp {
            return Ok(packed.clone());
        }
        let text = match fs::read(&path) {
            Ok(text) => text,
            Err(e) if is_missing(&e) => return Ok(Rc::default()),
            Err(e) => return Err(Error::io("couldn't read", &path, &e)),
        };
        let packed = Rc::new(PackedRefs::parse(&path, &text, self.hash)?);
        self.packed.replace(Some((stamp, packed.clone())));
        Ok(packed)
    }

    fn read_packed(&self, name: &[u8]) -> Result<Option<Target>> {
        Ok(self.packed()?.find(name).map(|stored| stored.target.clone()))
    }

    /// Reads the loose file of a ref. `None` when there is none.
    fn read_loose(&self, name: &[u8]) -> Result<Option<Target>> {
        let path = self.path("", name);
        let fail = |e: &io::Error| Error::io("unable to read ref", &path, e);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if is_missing(&e) => return Ok(None),
            Err(e) => return Err(fail(&e)),
        };
        if metadata.is_symlink() {
            let link = fs::read_link(&path).map_err(|e| fail(&e))?;
            let link = link.as_os_str().as_bytes();
            if link.starts_with(b"refs/") && name::is_valid(link) {
                return Ok(Some(Target::Symbolic(link.to_vec())));
            }
        }
        match fs::read(&path) {
            Ok(text) => Ok(Some(parse_loose(&text, self.hash))),
            Err(e) if is_missing(&e) || e.kind() == ErrorKind::IsADirectory => Ok(None),
            Err(e) => Err(fail(&e)),
        }
    }

    /// Appends the loose refs below `directory`, which ends with a slash.
    fn list_loose(&self, directory: &[u8], prefix: &[u8], found: &mut Vec<Stored>) -> Result<()> {
        let path = self.path("", directory);
        let fail = |e: &io::Error| Error::io("unable to read ref directory", &path, e);
        let entries = match fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(e) if is_missing(&e) => return Ok(()),
            Err(e) => return Err(fail(&e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| fail(&e))?;
            let file_name = entry.file_name();
            let file_name = file_name.as_bytes();
            if file_name.starts_with(b".") || file_name.ends_with(b".lock") {
                continue;
            }
            let mut name = [directory, file_name].concat();
            let is_directory = match fs::metadata(self.path("", &name)) {
                Ok(metadata) => metadata.is_dir(),
                Err(e) if is_missing(&e) => false,
                Err(e) => return Err(fail(&e)),
            };
            if is_directory {
                name.push(b'/');
                if !is_own_directory(&name) && (name.starts_with(prefix) || prefix.starts_with(&name)) {
                    self.list_loose(&name, prefix, found)?;
                }
                continue;
            }
            if !name.starts_with(prefix) {
                continue;
            }
            let valid = name::is_valid(&name);
            if !valid && !name::is_safe(&name) {
                return Err(Error::Fatal(message([&"loose refname is dangerous: " as _, &name as _])));
            }
            if let Some(target) = self.read_loose(&name)? {
                let target = if valid { target } else { Target::Broken };
                found.push(Stored { name, target, peeled: Peeled::Unknown });
            }
        }
        Ok(())
    }
}

/// The directories below `refs/` that each worktree has for itself.
const OWN: [&[u8]; 3] = [b"refs/bisect/", b"refs/rewritten/", b"refs/worktree/"];

fn is_own_directory(name: &[u8]) -> bool {
    OWN.contains(&name)
}

impl Backend for Files {
    fn read(&self, name: &[u8]) -> Result<Option<Target>> {
        if let Some(target) = self.read_loose(name)? {
            return Ok(Some(target));
        }
        if let Some(target) = self.read_packed(name)? {
            return Ok(Some(target));
        }
        // `git pack-refs` may have moved the ref between the two reads, or back.
        self.read_loose(name)
    }

    fn list(&self, prefix: &[u8]) -> Result<Vec<Stored>> {
        let mut found = Vec::new();
        self.list_loose(b"refs/", prefix, &mut found)?;
        for own in OWN {
            if own.starts_with(prefix) || prefix.starts_with(own) {
                self.list_loose(own, prefix, &mut found)?;
            }
        }
        found.extend(self.packed()?.with_prefix(prefix).cloned());
        found.sort_by(|a, b| a.name.cmp(&b.name));
        found.dedup_by(|a, b| a.name == b.name);
        Ok(found)
    }

    fn read_log(&self, name: &[u8]) -> Result<Option<Reflog>> {
        let path = self.path("logs", name);
        match fs::read(&path) {
            Ok(text) => Ok(Some(Reflog::parse(&text, self.hash))),
            Err(e) if is_missing(&e) || e.kind() == ErrorKind::IsADirectory => Ok(None),
            Err(e) => Err(Error::io("unable to read reflog", &path, &e)),
        }
    }
}

/// The content of a loose ref, or of a file such as `FETCH_HEAD` that starts with an id.
pub(super) fn parse_loose(text: &[u8], hash: HashKind) -> Target {
    let text = text.trim_ascii_end();
    if let Some(name) = text.strip_prefix(b"ref:") {
        return Target::Symbolic(name.trim_ascii_start().to_vec());
    }
    let (hex, rest) = text.split_at(text.len().min(hash.hex_len()));
    match Oid::from_hex(hash, hex) {
        Some(oid) if rest.first().is_none_or(u8::is_ascii_whitespace) => Target::Oid(oid),
        _ => Target::Broken,
    }
}
