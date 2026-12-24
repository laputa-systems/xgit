//! Commits whose parents are not the ones they name, because the history was cut there.

use std::cell::OnceCell;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::error::message;
use crate::odb::Commit;
use crate::oid::{HashKind, Oid};
use crate::repository::Repository;
use crate::{Error, Result};

/// Upstream reads the file in pieces of this size when a line is longer.
const LINE: usize = 1023;

/// The commits at which a shallow repository's history ends, read when the first commit needs
/// them.
#[derive(Debug, Default)]
pub(super) struct Grafts {
    /// None when nothing can cut the history: outside of a repository, or by request.
    shallow: Option<PathBuf>,
    /// The deprecated file that gives commits other parents.
    replaced: Option<PathBuf>,
    ends: OnceCell<HashSet<Oid>>,
}

impl Grafts {
    pub fn new(repository: &Repository, environment: &Environment, directory: &Path) -> Self {
        let place = |variable: &str, default: &str| match environment.get(variable) {
            Some(path) if path == OsStr::new("") => None,
            Some(path) => Some(directory.join(path)),
            None => Some(repository.common_dir.join(default)),
        };
        Self {
            shallow: place("GIT_SHALLOW_FILE", "shallow"),
            replaced: place("GIT_GRAFT_FILE", "info/grafts"),
            ends: OnceCell::new(),
        }
    }

    /// Leaves a commit the parents that the repository gives it. Upstream
    /// `parse_commit_buffer`.
    pub fn apply(&self, oid: &Oid, commit: &mut Commit) -> Result<()> {
        if self.ends(oid.kind())?.contains(oid) {
            commit.parents.clear();
        }
        Ok(())
    }

    fn ends(&self, hash: HashKind) -> Result<&HashSet<Oid>> {
        if let Some(ends) = self.ends.get() {
            return Ok(ends);
        }
        if let Some(path) = &self.replaced
            && fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0)
        {
            return Err(Error::unsupported("commit parents in a repository with info/grafts"));
        }
        let ends = self.shallow.as_deref().map_or_else(|| Ok(HashSet::new()), |path| read(path, hash))?;
        Ok(self.ends.get_or_init(|| ends))
    }
}

/// Upstream `is_repository_shallow`.
fn read(path: &Path, hash: HashKind) -> Result<HashSet<Oid>> {
    let text = match fs::read(path) {
        Ok(text) => text,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(HashSet::new());
        }
        Err(error) => return Err(Error::io("cannot read", path, &error)),
    };
    text.split_inclusive(|byte| *byte == b'\n')
        .flat_map(|line| line.chunks(LINE))
        .map(|line| {
            let id = line.get(..hash.hex_len()).and_then(|hex| Oid::from_hex(hash, hex));
            id.ok_or_else(|| Error::Fatal(message([&"bad shallow line: " as _, &line as _])))
        })
        .collect()
}
