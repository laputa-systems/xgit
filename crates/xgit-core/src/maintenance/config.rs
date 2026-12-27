//! The `gc.*` settings that maintenance tasks read, as upstream `gc_config`.

use crate::config::Config;
use crate::date;
use crate::environment::Environment;
use crate::repository::Repository;
use crate::{Error, Result};

#[derive(Clone, Debug)]
pub(super) struct GcConfig {
    pub pack_refs: i32,
    pub prune_reflogs: bool,
    pub cruft_packs: bool,
    pub max_cruft_size: u64,
    pub prune_expire: Option<Vec<u8>>,
    pub prune_worktrees_expire: Vec<u8>,
    pub repack_expire_to: Option<Vec<u8>>,
}

pub(super) fn config_flag(config: &Config, key: &str, default: bool) -> Result<bool> {
    Ok(config.get(key).map(|entry| entry.flag()).transpose()?.unwrap_or(default))
}

fn parse_value(config: &Config, environment: &Environment, key: &str, default: &[u8]) -> Result<Vec<u8>> {
    let Some(entry) = config.get(key) else { return Ok(default.to_vec()) };
    let value = entry.string()?.to_vec();
    let now = date::now(environment);
    if date::parse_expiry_date(&value, now).is_none() {
        let mut text = b"failed to parse '".to_vec();
        text.extend_from_slice(key.as_bytes());
        text.extend_from_slice(b"' value '");
        text.extend_from_slice(&value);
        text.push(b'\'');
        return Err(Error::Fatal(text));
    }
    Ok(value)
}

fn timestamp_never(config: &Config, environment: &Environment, key: &str) -> Result<bool> {
    let Some(entry) = config.get(key) else { return Ok(false) };
    let Some(value) = entry.value.as_deref() else { return Ok(false) };
    let now = date::now(environment);
    match date::parse_expiry_date(value, now) {
        Some(0) => Ok(true),
        Some(_) => Ok(false),
        None => {
            let mut text = b"failed to parse '".to_vec();
            text.extend_from_slice(key.as_bytes());
            text.extend_from_slice(b"' value '");
            text.extend_from_slice(value);
            text.push(b'\'');
            Err(Error::Fatal(text))
        }
    }
}

pub(super) fn load(repository: &Repository, environment: &Environment) -> Result<GcConfig> {
    let config = &repository.config;
    let mut pack_refs = 1;
    if let Some(entry) = config.get("gc.packrefs") {
        if entry.value.as_deref() == Some(b"notbare") {
            pack_refs = -1;
        } else {
            pack_refs = i32::from(entry.flag()?);
        }
    }
    let prune_reflogs = !(timestamp_never(config, environment, "gc.reflogexpire")?
        && timestamp_never(config, environment, "gc.reflogexpireunreachable")?);
    let cruft_packs = config_flag(config, "gc.cruftpacks", true)?;
    let max_cruft_size = config.get("gc.maxcruftsize").map(|entry| entry.size()).transpose()?.unwrap_or(0);
    let prune_expire_value = parse_value(config, environment, "gc.pruneexpire", b"2.weeks.ago")?;
    let prune_worktrees_expire = parse_value(config, environment, "gc.worktreepruneexpire", b"3.months.ago")?;
    let _ = parse_value(config, environment, "gc.logexpiry", b"1.day.ago")?;
    Ok(GcConfig {
        pack_refs,
        prune_reflogs,
        cruft_packs,
        max_cruft_size,
        prune_expire: Some(prune_expire_value),
        prune_worktrees_expire,
        repack_expire_to: None,
    })
}
