//! Running the configured file system monitor hook while reading the index.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::parse_bool;
use crate::index::Index;
use crate::run_command::{ChildProcess, Stream};
use crate::Result;

use super::Status;

fn extension_token(index: &Index) -> Option<Vec<u8>> {
    let data = index.extension(*b"FSMN")?;
    let version = data.get(..4).map(|bytes| u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))?;
    match version {
        1 => {
            let raw = data.get(4..12)?;
            let mut value = 0u64;
            for byte in raw {
                value = (value << 8) | u64::from(*byte);
            }
            Some(value.to_string().into_bytes())
        }
        2 => {
            let rest = data.get(4..)?;
            let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
            if end == 0 {
                None
            } else {
                Some(rest[..end].to_vec())
            }
        }
        _ => None,
    }
}

fn now_token() -> Vec<u8> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    nanos.to_string().into_bytes()
}

fn hook_path(status: &Status<'_>) -> Result<Option<PathBuf>> {
    let entry = status.repository.config.get("core.fsmonitor");
    let Some(entry) = entry else {
        return Ok(None);
    };
    let value = match entry.value.as_deref() {
        Some(value) => value,
        None => return Ok(None),
    };
    if parse_bool(value).is_some() {
        return Ok(None);
    }
    let Some(path) = entry.path(status.environment)? else { return Ok(None) };
    Ok(Some(path))
}

fn run_hook(status: &Status<'_>, path: &std::path::Path, version: &str, token: &[u8]) -> Result<bool> {
    let arguments = vec![
        OsString::from(path.as_os_str()),
        OsString::from(version),
        OsString::from(std::ffi::OsStr::from_bytes(token)),
    ];
    let mut process = ChildProcess::new(status.environment, arguments);
    process.shell = true;
    process.directory = status.repository.work_tree.as_deref();
    process.stdin = Stream::Null;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Inherit;
    let Ok(mut running) = process.start(status.odb.notices()) else { return Ok(false) };
    let _ = running.exchange(b"");
    Ok(running.finish() == 0)
}

impl Status<'_> {
    pub fn run_fsmonitor_hook(&self, index: &Index) -> Result<()> {
        if !self.fsmonitor_enabled() {
            return Ok(());
        }
        let Some(path) = hook_path(self)? else { return Ok(()) };
        let configured = self.repository.config.integer("core.fsmonitorhookversion")?;
        let token = extension_token(index).unwrap_or_else(now_token);
        match configured {
            Some(1) => {
                let _ = run_hook(self, &path, "1", &token)?;
            }
            Some(2) => {
                let _ = run_hook(self, &path, "2", &token)?;
            }
            _ => {
                if !run_hook(self, &path, "2", &token)? {
                    let token = now_token();
                    let _ = run_hook(self, &path, "1", &token)?;
                }
            }
        }
        Ok(())
    }
}
