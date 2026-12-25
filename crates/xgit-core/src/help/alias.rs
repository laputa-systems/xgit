//! Command aliases as `git help -a`, `--aliases-for-completion` and `alias_lookup` read them.
//! Ported from upstream `alias.c`.

use crate::config::{Config, Entry};
use crate::error::message;
use crate::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alias {
    pub name: Vec<u8>,
    pub value: Vec<u8>,
}

/// The alias name and whether `[alias "<name>"] command` makes it case-sensitive.
fn alias_key(entry: &Entry) -> Option<(Vec<u8>, bool)> {
    let rest = entry.key.strip_prefix(b"alias.")?;
    let dotted = rest.iter().rposition(|&byte| byte == b'.');
    let (subsection, variable) = match dotted {
        Some(0) => (None, &rest[1..]),
        Some(at) => (Some(&rest[..at]), &rest[at + 1..]),
        None => (None, rest),
    };
    match subsection {
        Some(name) if variable == b"command" => Some((name.to_vec(), true)),
        Some(_) => Some((rest.to_vec(), false)),
        None => Some((variable.to_vec(), false)),
    }
}

fn value(entry: &Entry) -> Result<Vec<u8>> {
    match entry.value.as_ref() {
        Some(value) => Ok(value.clone()),
        None => {
            let text = message([&"missing value for '" as _, &entry.key as _, &"'" as _]);
            Err(Error::failed(text))
        }
    }
}

/// Upstream `list_aliases`, in configuration order.
pub(super) fn list(config: &Config) -> Result<Vec<Alias>> {
    let mut aliases = Vec::new();
    for entry in config.entries() {
        if let Some((name, _)) = alias_key(entry) {
            aliases.push(Alias { name, value: value(entry)? });
        }
    }
    Ok(aliases)
}

/// The alias names alone, as `help_unknown_cmd` collects them.
pub(super) fn names(config: &Config) -> Vec<Vec<u8>> {
    config.entries().iter().filter_map(alias_key).map(|(name, _)| name).collect()
}

/// Upstream `alias_lookup`: the value of the last matching alias, if any.
pub(super) fn lookup(config: &Config, name: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut found = None;
    for entry in config.entries() {
        let Some((alias, exact_case)) = alias_key(entry) else { continue };
        let matches = if exact_case { alias == name } else { alias.eq_ignore_ascii_case(name) };
        if matches {
            found = Some(value(entry)?);
        }
    }
    Ok(found)
}
