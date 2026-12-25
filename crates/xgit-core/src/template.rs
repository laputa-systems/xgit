//! The files that a new repository starts with. Upstream `copy_templates` in `setup.c`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use crate::config::{Config, Scope, installation_path};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::odb::Notices;
use crate::permissions::Sharing;
use crate::repo::create_directory;
use crate::repository::{Format, Verdict};
use crate::{Error, Result};

/// A template directory that may be copied from.
#[derive(Debug)]
pub struct Template(PathBuf);

impl Template {
    /// The directory that the option, the environment or a setting names, or else the installed
    /// one. An empty name asks for none. Upstream `get_template_dir`.
    fn locate(option: Option<&OsStr>, environment: &Environment) -> Result<Option<PathBuf>> {
        if let Some(path) = option.or_else(|| environment.get("GIT_TEMPLATE_DIR")) {
            return Ok((!path.is_empty()).then(|| PathBuf::from(path)));
        }
        let mut configured = None;
        for entry in Config::load_protected(environment)?.get_all("init.templatedir") {
            configured = match &entry.value {
                Some(value) => Some(entry.path(environment)?.unwrap_or_else(|| OsStr::from_bytes(value).into())),
                None => None,
            };
        }
        match configured {
            Some(path) => Ok((!path.as_os_str().is_empty()).then_some(path)),
            None => Ok(Some(PathBuf::from(OsString::from_vec(installation_path(b"share/git-core/templates")?)))),
        }
    }

    /// Finds the template and checks that it is for repositories of a format that xgit knows.
    /// `None` when there is nothing to copy.
    pub fn open(option: Option<&OsStr>, environment: &Environment, notices: &Notices) -> Result<Option<Self>> {
        let Some(path) = Self::locate(option, environment)? else { return Ok(None) };
        let name = path.as_path();
        if fs::read_dir(&path).is_err() {
            notices.warning(message([&"templates not found in " as _, &name as _]));
            return Ok(None);
        }
        let config = Config::from_file(environment, &path.join("config"), Scope::Local)?;
        match Format::read(&config)? {
            Verdict::Unversioned | Verdict::Supported(_) => Ok(Some(Self(path))),
            Verdict::Unsupported { reason, .. } => Err(reason),
            Verdict::Rejected(reason) => {
                let text = [&"not copying templates from '" as _, &name as _, &"': " as _, &reason as _];
                notices.warning(message(text));
                Ok(None)
            }
        }
    }

    /// Copies what `directory` does not have yet.
    pub fn copy_to(&self, directory: &Path, sharing: Sharing, notices: &Notices) -> Result<()> {
        copy_directory(&self.0, directory, sharing, notices)
    }
}

fn copy_directory(from: &Path, to: &Path, sharing: Sharing, notices: &Notices) -> Result<()> {
    let unreadable = |error: &std::io::Error| Error::io("cannot opendir", from, error);
    let entries = fs::read_dir(from).map_err(|error| unreadable(&error))?;
    create_directory(to, sharing, notices)?;
    for entry in entries {
        let name = entry.map_err(|error| unreadable(&error))?.file_name();
        if name.as_bytes().starts_with(b".") {
            continue;
        }
        let (from, to) = (from.join(&name), to.join(&name));
        let exists = match fs::symlink_metadata(&to) {
            Ok(_) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) => return Err(Error::io("cannot stat", &to, &error)),
        };
        let metadata = fs::symlink_metadata(&from).map_err(|error| Error::io("cannot stat template", &from, &error))?;
        let kind = metadata.file_type();
        if kind.is_dir() {
            copy_directory(&from, &to, sharing, notices)?;
        } else if exists {
            continue;
        } else if kind.is_symlink() {
            let target = fs::read_link(&from).map_err(|error| Error::io("cannot readlink", &from, &error))?;
            symlink(&target, &to).map_err(|error| two_paths("cannot symlink '", &target, "' '", &to, &error))?;
        } else if kind.is_file() {
            copy_file(&from, &to, metadata.permissions().mode(), sharing)
                .map_err(|error| two_paths("cannot copy '", &from, "' to '", &to, &error))?;
        } else {
            notices.error(message([&"ignoring template " as _, &from.as_path() as _]));
        }
    }
    Ok(())
}

/// Copies a file. Only whether it is executable is kept of its mode. Upstream `copy_file`.
fn copy_file(from: &Path, to: &Path, mode: u32, sharing: Sharing) -> std::io::Result<()> {
    let mode = if mode & 0o111 == 0 { 0o666 } else { 0o777 };
    let mut source = fs::File::open(from)?;
    let mut copy = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(to)?;
    std::io::copy(&mut source, &mut copy)?;
    sharing.apply(to)
}

fn two_paths(start: &str, one: &Path, middle: &str, other: &Path, error: &std::io::Error) -> Error {
    let end = format!("': {}", errno_text(error));
    Error::Fatal(message([&start as _, &one as _, &middle as _, &other as _, &end as _]))
}
