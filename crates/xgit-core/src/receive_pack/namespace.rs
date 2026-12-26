//! Ref namespaces: logical names a client sees and the names they are stored under.
//! Ported from `get_git_namespace` and `strip_namespace` of upstream `environment.c`.

use std::os::unix::ffi::OsStrExt as _;

use crate::environment::Environment;
use crate::error::message;
use crate::refname::{self, RefNameOptions};
use crate::{Error, Result};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Namespace {
    prefix: Vec<u8>,
}

impl Namespace {
    /// Reads `GIT_NAMESPACE`. Upstream builds one `refs/namespaces/<part>/` for every
    /// non-empty `/`-separated part and refuses a name that is not a valid ref path.
    pub fn from_environment(environment: &Environment) -> Result<Self> {
        let Some(raw) = environment.get("GIT_NAMESPACE") else { return Ok(Self::default()) };
        let raw = raw.as_bytes();
        if raw.is_empty() {
            return Ok(Self::default());
        }
        let mut prefix = Vec::new();
        for component in raw.split(|&byte| byte == b'/') {
            if component.is_empty() {
                continue;
            }
            prefix.extend_from_slice(b"refs/namespaces/");
            prefix.extend_from_slice(component);
            prefix.push(b'/');
        }
        while prefix.last() == Some(&b'/') {
            prefix.pop();
        }
        let options = RefNameOptions { allow_onelevel: false, refspec_pattern: false };
        if !refname::check_refname_format(&prefix, options) {
            return Err(Error::Fatal(message([
                &"bad git namespace path \"" as _,
                &raw as _,
                &"\"" as _,
            ])));
        }
        prefix.push(b'/');
        Ok(Self { prefix })
    }

    /// The name the ref is stored under.
    pub fn store(&self, logical: &[u8]) -> Vec<u8> {
        let mut stored = self.prefix.clone();
        stored.extend_from_slice(logical);
        stored
    }

    /// The name a ref is advertised as, or `None` when it is outside the namespace.
    pub fn strip<'a>(&self, stored: &'a [u8]) -> Option<&'a [u8]> {
        if self.prefix.is_empty() {
            return Some(stored);
        }
        stored.strip_prefix(self.prefix.as_slice())
    }
}
