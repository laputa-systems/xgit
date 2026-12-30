//! Temporary object directories that hold received objects until a push is accepted.
//!
//! Ported from upstream `tmp-objdir.c` and `odb/transaction.c`. The directory lives under the
//! object database as `tmp_objdir-*` and lists the real object directory as its alternate.
//! Hooks see it as `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES` and
//! `GIT_QUARANTINE_PATH`; ref updates are refused while it exists. On acceptance its objects
//! move into the real object database; otherwise it is removed.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};

use crate::compat_object::Publishing;
use crate::durability::Durability;
use crate::environment::Environment;
use crate::loose::Placement;
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::quote;
use crate::repository::Repository;
use crate::{Error, Result};

/// A quarantine directory inside the object database of one repository.
pub struct Quarantine<'a> {
    odb: &'a Odb,
    path: PathBuf,
    environment: Environment,
    durability: Durability,
    compat: Option<(HashKind, HashKind, Publishing)>,
    committed: bool,
}

impl<'a> Quarantine<'a> {
    /// Places a temporary object directory in front of the object database.
    ///
    /// # Errors
    ///
    /// Fails when the directory cannot be created or the settings are refused.
    pub fn create(odb: &'a Odb, repository: &Repository, environment: &Environment) -> Result<Self> {
        let placement = Placement::from_config(&repository.config)?;
        odb.begin_transaction(placement)?;
        let durability = match Durability::from_config(&repository.config, environment, odb.notices()) {
            Ok(durability) => durability,
            Err(error) => {
                odb.abort_transaction();
                return Err(error);
            }
        };
        let Some((path, _shown)) = odb.transaction_directory() else {
            return Err(Error::fatal("failed to start object transaction"));
        };
        let (main_objects, _) = odb.directory();
        let absolute_path = absolute(&path);
        let absolute_main = absolute(main_objects);
        let mut hook_environment = environment.clone();
        append_alternate(&mut hook_environment, absolute_main.as_os_str().as_encoded_bytes());
        hook_environment.set("GIT_OBJECT_DIRECTORY", absolute_path.as_os_str());
        hook_environment.set("GIT_QUARANTINE_PATH", absolute_path.as_os_str());
        let compat = match repository.format.compat {
            Some(other) => {
                let publishing = match Publishing::from_config(&repository.config, durability) {
                    Ok(publishing) => publishing,
                    Err(error) => {
                        odb.abort_transaction();
                        return Err(error);
                    }
                };
                Some((repository.format.hash, other, publishing))
            }
            None => None,
        };
        Ok(Self {
            odb,
            path,
            environment: hook_environment,
            durability,
            compat,
            committed: false,
        })
    }

    /// Where the received objects are, as hooks see it.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The environment of children that must store their objects in the quarantine too.
    pub fn environment(&self) -> &Environment {
        &self.environment
    }

    /// Records a pack written into the quarantine so a `.keep` lockfile protects it.
    pub fn note_pack(&self, name: &[u8]) {
        self.odb.note_transaction_pack(name);
    }

    /// Removes the `.keep` lockfiles once the refs that name the received objects are updated.
    pub fn finalize(&self) {
        self.odb.finalize_transaction();
    }

    /// Moves the received objects into the real object database and removes the quarantine.
    ///
    /// # Errors
    ///
    /// Fails when an object cannot be moved.
    pub fn commit(&mut self) -> Result<()> {
        if self.committed {
            return Ok(());
        }
        self.merge_mapping_file()?;
        self.odb.commit_transaction(self.durability)?;
        self.committed = true;
        Ok(())
    }

    /// Records the pairs a child process wrote into the quarantine's compatibility index.
    fn merge_mapping_file(&self) -> Result<()> {
        let Some((native, other, publishing)) = self.compat else { return Ok(()) };
        let mapping = self.path.join("loose-object-idx");
        let text = match std::fs::read(&mapping) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(Error::io("unable to read", &mapping, &error)),
        };
        for line in text.split(|&byte| byte == b'\n') {
            let line = crate::ctype::trim(line);
            if line.is_empty() || line.starts_with(b"#") {
                continue;
            }
            let Some(space) = line.iter().position(|&byte| byte == b' ') else { continue };
            let (from, to) = (&line[..space], crate::ctype::trim(&line[space + 1..]));
            let (Some(from), Some(to)) = (Oid::from_hex(native, from), Oid::from_hex(other, to)) else {
                continue;
            };
            self.odb.stage_mapping(from, to, publishing);
        }
        std::fs::remove_file(&mapping).map_err(|error| Error::io("unable to remove", &mapping, &error))
    }
}

impl Drop for Quarantine<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.odb.abort_transaction();
        }
        self.odb.finalize_transaction();
    }
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir().map(|directory| directory.join(path)).unwrap_or_else(|_| path.to_path_buf())
}

/// Upstream `env_append`: keeps an existing value and adds the main object directory after it.
fn append_alternate(environment: &mut Environment, main: &[u8]) {
    let value = if main.contains(&b':') || main.first() == Some(&b'"') {
        let mut text = vec![b'"'];
        let mut quoted = Vec::new();
        quote::quote_c_style(main, true, &mut quoted);
        if quoted.len() >= 2 && quoted.first() == Some(&b'"') && quoted.last() == Some(&b'"') {
            quoted = quoted[1..quoted.len() - 1].to_vec();
        }
        text.extend_from_slice(&quoted);
        text.push(b'"');
        text
    } else {
        main.to_vec()
    };
    let combined = match environment.get("GIT_ALTERNATE_OBJECT_DIRECTORIES") {
        Some(old) if !old.is_empty() => {
            let mut bytes = old.as_encoded_bytes().to_vec();
            bytes.push(b':');
            bytes.extend_from_slice(&value);
            bytes
        }
        _ => value,
    };
    environment.set("GIT_ALTERNATE_OBJECT_DIRECTORIES", OsString::from_vec(combined));
}
