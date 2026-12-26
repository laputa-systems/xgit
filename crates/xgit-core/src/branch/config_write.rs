//! Editing the repository configuration for `git branch`: single values, multivalues,
//! section renames and section copies that keep comments and formatting.

use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::{Change, NOTHING_SET, Pattern, WriteOptions, rename_section, set_multivar};
use crate::ctype::is_space;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::lockfile::{Lock, LockOptions};
use crate::odb::Notices;
use crate::permissions::Sharing;
use crate::repository::Repository;
use crate::{Error, Result};

const MAX_LINE: usize = 512 * 1024;

/// The local config file and the way branch writes it.
pub(crate) struct ConfigFile {
    pub path: PathBuf,
    pub name: PathBuf,
    pub options: WriteOptions,
    pub notices: Notices,
    sharing: Sharing,
    timeout: Option<Duration>,
}

impl ConfigFile {
    pub(crate) fn new(
        repository: &Repository,
        environment: &Environment,
        directory: &Path,
        notices: &Notices,
    ) -> Result<Self> {
        let path = repository.common_dir.join("config");
        let name = path.strip_prefix(directory).map(Path::to_path_buf).unwrap_or_else(|_| path.clone());
        let timeout = repository
            .config
            .get("core.configlocktimeout")
            .map(crate::config::Entry::small_integer)
            .transpose()?;
        Ok(Self {
            path,
            name,
            options: WriteOptions::new(environment, &repository.config)?,
            notices: notices.clone(),
            sharing: Sharing::from_config(&repository.config)?,
            timeout: u64::try_from(timeout.unwrap_or(1000)).ok().map(Duration::from_millis),
        })
    }

    fn change<'a>(
        &'a self,
        key: &'a [u8],
        value: Option<&'a [u8]>,
        pattern: Pattern<'a>,
        replace_all: bool,
    ) -> Change<'a> {
        Change { key, value, pattern, comment: None, replace_all }
    }

    /// Upstream `repo_config_set_gently`: replaces one value, adds one, or removes one.
    /// A positive status such as nothing set or several matches is not a failure.
    pub(crate) fn set(&self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        let change = self.change(key, value, Pattern::Any, false);
        match set_multivar(&self.path, &self.name, &change, self.options, &self.notices) {
            Ok(()) => Ok(()),
            Err(Error::Status(status)) if status == NOTHING_SET => Ok(()),
            other => other,
        }
    }

    /// Upstream `repo_config_set_multivar_gently(..., CONFIG_REGEX_NONE, 0)`: appends a value.
    pub(crate) fn append(&self, key: &[u8], value: &[u8]) -> Result<()> {
        let change = self.change(key, Some(value), Pattern::Never, false);
        match set_multivar(&self.path, &self.name, &change, self.options, &self.notices) {
            Ok(()) => Ok(()),
            Err(Error::Status(status)) if status == NOTHING_SET => Ok(()),
            other => other,
        }
    }

    /// Upstream `repo_config_set_multivar(..., NULL, NULL, CONFIG_FLAGS_MULTI_REPLACE)`.
    pub(crate) fn remove_all(&self, key: &[u8]) -> Result<()> {
        let change = self.change(key, None, Pattern::Any, true);
        match set_multivar(&self.path, &self.name, &change, self.options, &self.notices) {
            Ok(()) => Ok(()),
            Err(Error::Status(status)) if status == NOTHING_SET => Ok(()),
            other => other,
        }
    }

    pub(crate) fn rename_section(&self, old: &[u8], new: Option<&[u8]>) -> Result<usize> {
        rename_section(&self.path, &self.name, old, new, self.options, &self.notices)
    }

    /// Duplicates section `old` as `new`, keeping comments and formatting. Upstream
    /// `repo_config_copy_section_in_file`.
    pub(crate) fn copy_section(&self, old: &[u8], new: &[u8]) -> Result<usize> {
        if !section_name_is_ok(new) {
            let text = super::cat!([&"invalid section name: ", &new]);
            return Err(Error::Failed { message: text, status: 255 });
        }
        let options = self.lock_options();
        let lock = Lock::acquire(&self.path, options)?;
        let contents = match fs::read(&self.path) {
            Ok(contents) => contents,
            Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound) => return Ok(0),
            Err(error) => return Err(locked(&self.name, &error)),
        };
        let mut out = Vec::with_capacity(contents.len());
        let mut pending: Option<Vec<u8>> = None;
        let mut count = 0usize;
        for line in split_lines(&contents) {
            if line.len() >= MAX_LINE {
                return Err(Error::Failed {
                    message: super::cat!([
                        &"refusing to work with overly long line in '",
                        self.name.as_os_str().as_bytes(),
                        &"'",
                    ]),
                    status: 255,
                });
            }
            let blanks = line.iter().take_while(|&&byte| is_space(byte)).count();
            let text = &line[blanks..];
            let is_section = text.first() == Some(&b'[');
            if is_section {
                if let Some(block) = pending.take() {
                    out.extend_from_slice(&block);
                }
                if section_name_match(text, old) > 0 {
                    count += 1;
                    pending = Some(section_header(new));
                }
            }
            if let Some(block) = pending.as_mut()
                && !is_section
            {
                block.extend_from_slice(line);
            }
            out.extend_from_slice(line);
        }
        if let Some(block) = pending.take() {
            out.extend_from_slice(&block);
        }
        let mut lock = lock;
        if let Ok(metadata) = fs::metadata(&self.path) {
            let _ = fs::set_permissions(lock.path(), fs::Permissions::from_mode(metadata.permissions().mode() & 0o7777));
        }
        lock.write_all(&out).map_err(|error| locked(&self.name, &error))?;
        lock.commit().map_err(|error| locked(&self.name, &error))?;
        Ok(count)
    }

    fn lock_options(&self) -> LockOptions {
        LockOptions {
            mode: 0o666,
            sharing: self.sharing,
            timeout: self.timeout,
            follow_symlinks: true,
            record_pid: false,
        }
    }
}

fn locked(name: &Path, error: &std::io::Error) -> Error {
    Error::Failed {
        message: super::cat!([&"could not write config file ", name.as_os_str().as_bytes(), &": ", &errno_text(error)]),
        status: 255,
    }
}

fn split_lines(contents: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    while start < contents.len() {
        let end = contents[start..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(contents.len(), |at| start + at + 1);
        lines.push(&contents[start..end]);
        start = end;
    }
    lines
}

fn section_name_is_ok(name: &[u8]) -> bool {
    let end = name.iter().position(|&byte| byte == b'.').unwrap_or(name.len());
    !name.is_empty() && name[..end].iter().all(|&byte| byte == b'-' || byte.is_ascii_alphanumeric())
}

fn section_header(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    match name.iter().position(|&byte| byte == b'.') {
        Some(dot) => {
            out.push(b'[');
            out.extend_from_slice(&name[..dot]);
            out.extend_from_slice(b" \"");
            for &byte in &name[dot + 1..] {
                if byte == b'"' || byte == b'\\' {
                    out.push(b'\\');
                }
                out.push(byte);
            }
            out.extend_from_slice(b"\"]\n");
        }
        None => {
            out.push(b'[');
            out.extend_from_slice(name);
            out.extend_from_slice(b"]\n");
        }
    }
    out
}

/// Upstream `section_name_match`.
fn section_name_match(buf: &[u8], name: &[u8]) -> usize {
    let mut j = 0;
    let mut dot = false;
    if buf.first() != Some(&b'[') {
        return 0;
    }
    let mut i = 1;
    while i < buf.len() && buf[i] != b']' {
        if !dot && is_space(buf[i]) {
            dot = true;
            if name.get(j) != Some(&b'.') {
                break;
            }
            j += 1;
            i += 1;
            while i < buf.len() && is_space(buf[i]) {
                i += 1;
            }
            if buf.get(i) != Some(&b'"') {
                break;
            }
            i += 1;
            continue;
        }
        if buf.get(i) == Some(&b'\\') && dot {
            i += 1;
            if i >= buf.len() {
                break;
            }
        } else if buf.get(i) == Some(&b'"') && dot {
            i += 1;
            while i < buf.len() && is_space(buf[i]) {
                i += 1;
            }
            break;
        }
        if name.get(j) != buf.get(i) {
            break;
        }
        j += 1;
        i += 1;
    }
    if buf.get(i) == Some(&b']') && name.get(j).is_none() {
        i += 1;
        while i < buf.len() && is_space(buf[i]) {
            i += 1;
        }
        return i;
    }
    0
}
