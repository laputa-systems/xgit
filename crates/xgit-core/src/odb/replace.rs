use std::collections::HashMap;

use crate::environment::Environment;
use crate::error::message;
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::{Error, Result};

/// How many replacements may follow each other.
const MAX_DEPTH: usize = 5;

/// Which object is read in place of another, from `refs/replace/`.
#[derive(Clone, Debug, Default)]
pub(super) struct Replacements(HashMap<Oid, Oid>);

impl Replacements {
    pub fn load(repository: &Repository, environment: &Environment, refs: &Refs) -> Result<Self> {
        let enabled = repository.config.flag("core.usereplacerefs")?.unwrap_or(true);
        if !enabled || environment.get("GIT_NO_REPLACE_OBJECTS").is_some() {
            return Ok(Self::default());
        }
        let base = environment.get("GIT_REPLACE_REF_BASE").map_or(&b"refs/replace/"[..], |base| base.as_encoded_bytes());
        let mut map = HashMap::new();
        for reference in refs.list(base)? {
            let name = reference.name;
            let hex = name.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
            let Some(original) = Oid::from_hex(repository.format.hash, hex) else {
                let name = name.strip_prefix(base).unwrap_or(&name);
                refs.notices().warning(message([&"bad replace ref name: " as _, &name as _]));
                continue;
            };
            if map.insert(original, reference.oid).is_some() {
                return Err(Error::Fatal(message([&"duplicate replace ref: " as _, &name as _])));
            }
        }
        Ok(Self(map))
    }

    pub fn resolve(&self, oid: &Oid) -> Result<Oid> {
        let mut current = *oid;
        for _ in 0..MAX_DEPTH {
            match self.0.get(&current) {
                Some(next) => current = *next,
                None => return Ok(current),
            }
        }
        Err(Error::fatal(format!("replace depth too high for object {oid}")))
    }
}
