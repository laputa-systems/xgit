//! Diff drivers: the `diff` attribute, their settings, and textconv commands.
//!
//! Ported from upstream `userdiff.c` and the textconv part of `diff.c`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use crate::attributes::{Attributes, Sources, Value};
use crate::config::Config;
use crate::convert::{CheckoutMetadata, Converter};
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::interrupt::{
    create_temporary, create_temporary_directory, finish_temporary, finish_temporary_directory,
};
use crate::odb::Notices;
use crate::oid::Oid;
use crate::run_command::{ChildProcess, Stream};
use crate::tempfile::random_suffix;
use crate::{Error, Result};

#[derive(Clone, Debug, Default)]
struct Driver {
    textconv: Option<Vec<u8>>,
    cache_textconv: bool,
}

/// What a textconv command needs around the object: the attributes and settings that choose
/// the driver, and the converter that its temporary file is smudged with.
#[derive(Debug)]
pub struct Textconv<'a> {
    pub attributes: &'a Attributes,
    pub sources: Sources<'a>,
    pub environment: &'a Environment,
    pub converter: &'a Converter,
    pub notices: &'a Notices,
}

/// The drivers configured under `diff.<name>.*`.
#[derive(Clone, Debug, Default)]
pub struct UserDiff {
    drivers: BTreeMap<Vec<u8>, Driver>,
}

impl UserDiff {
    pub fn load(config: &Config) -> Result<Self> {
        let mut drivers: BTreeMap<Vec<u8>, Driver> = BTreeMap::new();
        for entry in config.entries() {
            let Some(rest) = entry.key.strip_prefix(b"diff.") else { continue };
            let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
            let (name, kind) = (&rest[..dot], &rest[dot + 1..]);
            if name.is_empty() {
                continue;
            }
            match kind {
                b"textconv" => {
                    let command = entry.string()?.to_vec();
                    drivers.entry(name.to_vec()).or_default().textconv = Some(command);
                }
                b"cachetextconv" => {
                    let cache = entry.flag()?;
                    drivers.entry(name.to_vec()).or_default().cache_textconv = cache;
                }
                _ => {}
            }
        }
        Ok(Self { drivers })
    }

    /// The driver that the `diff` attribute of `path` names, when it has a textconv command.
    /// Upstream `userdiff_find_by_path` and `userdiff_get_textconv`.
    fn driver<'d>(
        &'d self,
        attributes: &Attributes,
        sources: Sources<'_>,
        path: &[u8],
    ) -> Result<Option<(&'d Driver, &'d [u8])>> {
        let values = attributes.get(sources, path)?;
        let Some(Value::Value(name)) = values.get(b"diff".as_slice()) else { return Ok(None) };
        Ok(self.drivers.get(name).and_then(|driver| Some((driver, driver.textconv.as_deref()?))))
    }

    /// Whether `path` has a textconv command, without reading any object.
    pub fn has_textconv(&self, attributes: &Attributes, sources: Sources<'_>, path: &[u8]) -> Result<bool> {
        Ok(self.driver(attributes, sources, path)?.is_some())
    }

    /// Upstream `textconv_object`: `data`, the object `oid` as stored, converted to what the
    /// textconv command of `path` prints. `None` when the path's driver has no textconv command.
    pub fn textconv(
        &self,
        context: &Textconv<'_>,
        path: &[u8],
        oid: Oid,
        data: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let Some((driver, command)) = self.driver(context.attributes, context.sources, path)? else {
            return Ok(None);
        };
        if driver.cache_textconv {
            return Err(Error::unsupported("diff.<driver>.cacheTextconv"));
        }
        let blob = TempBlob::create(context, path, data, oid)?;
        let arguments = vec![OsString::from(OsStr::from_bytes(command)), blob.path.clone().into_os_string()];
        let process = ChildProcess {
            shell: true,
            stdout: Stream::Pipe,
            ..ChildProcess::new(context.environment, arguments)
        };
        let Ok(mut child) = process.start(context.notices) else {
            return Err(Error::fatal("unable to read files to diff"));
        };
        let exchange = child.exchange(b"");
        let status = child.finish();
        let read_failed = exchange.read.is_err();
        if read_failed {
            let text = message([&"error reading from textconv command '" as _, &command as _, &"'" as _]);
            context.notices.error(text);
        }
        if status != 0 || read_failed {
            return Err(Error::fatal("unable to read files to diff"));
        }
        Ok(Some(exchange.output))
    }
}

/// The temporary file a textconv command reads, below `$TMPDIR/git-blob-XXXXXX/`. Upstream
/// `mks_tempfile_dt` in `prep_temp_blob`.
struct TempBlob {
    directory: PathBuf,
    path: PathBuf,
}

impl TempBlob {
    fn create(context: &Textconv<'_>, path: &[u8], data: &[u8], oid: Oid) -> Result<Self> {
        let root = match context.environment.get("TMPDIR") {
            Some(value) => PathBuf::from(OsStr::from_bytes(value.as_bytes())),
            None => std::env::temp_dir(),
        };
        let directory = Self::directory(&root)?;
        let created = (|| {
            let base = path.rsplit(|&byte| byte == b'/').next().filter(|name| !name.is_empty()).unwrap_or(b"blob");
            let file = directory.join(OsStr::from_bytes(base));
            let metadata = CheckoutMetadata { blob: Some(oid), ..CheckoutMetadata::default() };
            let content = context.converter.convert_to_worktree(context.sources, path, data.to_vec(), &metadata)?;
            let options = || OpenOptions::new().write(true).create_new(true).mode(0o600).open(&file);
            let mut handle = create_temporary(&file, options)
                .map_err(|error| temp_file_error("unable to create temp-file", &error))?;
            if let Err(error) = handle.write_all(&content) {
                let _ = finish_temporary(&file, || std::fs::remove_file(&file));
                return Err(temp_file_error("unable to write temp-file", &error));
            }
            Ok(file)
        })();
        match created {
            Ok(path) => Ok(Self { directory, path }),
            Err(error) => {
                let _ = finish_temporary_directory(&directory, || std::fs::remove_dir_all(&directory));
                Err(error)
            }
        }
    }

    fn directory(root: &Path) -> Result<PathBuf> {
        let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
        for _ in 0..16384 {
            let directory = root.join(format!("git-blob-{}", random_suffix()));
            let options = || std::fs::DirBuilder::new().mode(0o700).create(&directory);
            match create_temporary_directory(&directory, options) {
                Ok(()) => return Ok(directory),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => last = error,
                Err(error) => return Err(temp_file_error("unable to create temp-file", &error)),
            }
        }
        Err(temp_file_error("unable to create temp-file", &last))
    }
}

impl Drop for TempBlob {
    fn drop(&mut self) {
        let _ = finish_temporary(&self.path, || std::fs::remove_file(&self.path));
        let _ = finish_temporary_directory(&self.directory, || std::fs::remove_dir_all(&self.directory));
    }
}

fn temp_file_error(action: &str, error: &io::Error) -> Error {
    let reason = errno_text(error);
    Error::fatal(message([&action as _, &": " as _, &reason as _]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drivers_come_from_the_diff_section_of_the_config() {
        let scratch = crate::odb::tests::Scratch::new("userdiff");
        let path = scratch.path().join("config");
        std::fs::write(&path, b"[diff \"txt\"]\n\ttextconv = tr A-Za-z N-ZA-Mn-za-m\n").unwrap();
        let environment = Environment::new(Vec::<(OsString, OsString)>::new());
        let config = Config::from_file(&environment, &path, crate::config::Scope::Local).unwrap();
        let diff = UserDiff::load(&config).unwrap();
        let command = diff.drivers.get(b"txt".as_slice()).and_then(|driver| driver.textconv.as_deref());
        assert_eq!(command, Some(&b"tr A-Za-z N-ZA-Mn-za-m"[..]));
        assert!(!diff.drivers.contains_key(b"other".as_slice()));
    }
}
