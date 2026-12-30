//! The client's shallow boundaries while a fetch deepens or unshallows.
//!
//! Ported from upstream `shallow.c` (`register_shallow`, `setup_alternate_shallow`,
//! `commit_shallow_file`) and the `update_shallow` tail of `fetch-pack.c`.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::lockfile::{Lock, LockOptions};
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::{Error, Result};

pub struct ClientShallow {
    path: PathBuf,
    set: BTreeSet<Oid>,
    lock: Option<Lock>,
    hash: HashKind,
}

impl ClientShallow {
    pub fn load(repository: &Repository, hash: HashKind) -> Result<Self> {
        let path = repository.common_dir.join("shallow");
        let mut set = BTreeSet::new();
        let text = match std::fs::read(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(Error::io("unable to read", &path, &error)),
        };
        for line in text.split(|&byte| byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let oid = line
                .get(..hash.hex_len())
                .and_then(|hex| Oid::from_hex(hash, hex))
                .ok_or_else(|| Error::fatal(crate::error::message([&"bad shallow line: " as _, &line as _])))?;
            set.insert(oid);
        }
        Ok(Self { path, set, lock: None, hash })
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    pub fn contains(&self, oid: &Oid) -> bool {
        self.set.contains(oid)
    }

    pub fn oids(&self) -> impl Iterator<Item = &Oid> {
        self.set.iter()
    }

    pub fn roots(&self) -> &BTreeSet<Oid> {
        &self.set
    }

    pub fn register(&mut self, oid: Oid) {
        self.set.insert(oid);
    }

    pub fn unregister(&mut self, oid: &Oid) -> bool {
        self.set.remove(oid)
    }

    pub fn setup_alternate(&mut self) -> Result<()> {
        if self.lock.is_some() {
            return Ok(());
        }
        let mut lock = Lock::acquire(&self.path, LockOptions::default())?;
        for oid in &self.set {
            let line = format!("{oid}\n");
            lock.write_all(line.as_bytes())
                .map_err(|error| Error::fatal(format!("write error: {}", crate::error::errno_text(&error))))?;
        }
        self.lock = Some(lock);
        Ok(())
    }

    pub fn alternate_path(&self) -> Option<&Path> {
        self.lock.as_ref().map(Lock::path)
    }

    /// Upstream `update_shallow`: an empty boundary removes `.git/shallow`; otherwise the
    /// prepared lock file takes its place.
    pub fn update(&mut self) -> Result<()> {
        let Some(lock) = self.lock.take() else { return Ok(()) };
        if self.set.is_empty() {
            let _ = std::fs::remove_file(&self.path);
            drop(lock);
        } else {
            lock.commit().map_err(|error| Error::io("unable to write", &self.path, &error))?;
        }
        let _ = self.hash;
        Ok(())
    }

    pub fn rollback(&mut self) {
        self.lock.take();
    }
}
