//! Diff drivers: the `diff` attribute, their settings, funcname patterns and textconv commands.
//!
//! Ported from upstream `userdiff.c` and the textconv part of `diff.c`.

mod builtin;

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
use crate::regex::{self, LineStart, Regex};
use crate::run_command::{ChildProcess, Stream};
use crate::tempfile::random_suffix;
use crate::{Error, Result};

/// One diff driver: a built-in language or a `diff.<name>.*` section.
#[derive(Clone, Debug, Default)]
pub struct Driver {
    pub textconv: Option<Vec<u8>>,
    pub cache_textconv: bool,
    /// `diff.<name>.binary`: `Some(true)` forces binary, `Some(false)` forces text, `None`
    /// decides from the content.
    pub binary: Option<bool>,
    pub funcname: Option<FuncnameSpec>,
    pub word_regex: Option<Vec<u8>>,
    pub algorithm: Option<Vec<u8>>,
    /// `diff.<name>.command`: an external diff program for the driver.
    pub command: Option<Vec<u8>>,
    pub trust_exit_code: bool,
}

/// A hunk header pattern before it is compiled. Upstream `struct userdiff_funcname`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FuncnameSpec {
    pub pattern: Vec<u8>,
    /// `xfuncname` patterns are extended; `funcname` patterns are basic.
    pub extended: bool,
    pub ignore_case: bool,
}

/// A compiled hunk header pattern: one rule per line of the pattern text.
pub struct Funcname {
    rules: Vec<(bool, Regex)>,
}

impl Funcname {
    /// Upstream `xdiff_set_find_func` plus `ff_regexp`: a negated line stops a match, and the
    /// first group of the first matching line is the hunk header.
    pub fn compile(spec: &FuncnameSpec) -> Result<Self> {
        let syntax = if spec.extended { regex::Syntax::Extended } else { regex::Syntax::Basic };
        let flags = regex::Flags { ignore_case: spec.ignore_case, newline: false, utf8: false };
        let mut lines = spec.pattern.split(|&byte| byte == b'\n').peekable();
        let mut rules = Vec::new();
        while let Some(line) = lines.next() {
            let last = lines.peek().is_none();
            let (negate, expression) = match line.strip_prefix(b"!") {
                Some(rest) => (true, rest),
                None => (false, line),
            };
            if negate && last {
                return Err(Error::Fatal(message([
                    &"Last expression must not be negated: " as _,
                    &line as _,
                ])));
            }
            let compiled = Regex::compile(expression, syntax, flags).map_err(|_| {
                Error::Fatal(message([
                    &"Invalid regexp to look for hunk header: " as _,
                    &expression as _,
                ]))
            })?;
            rules.push((negate, compiled));
        }
        Ok(Self { rules })
    }

    /// Upstream `ff_regexp`. `line` may end in a newline, which is not part of the match.
    pub fn find(&self, line: &[u8]) -> Option<Vec<u8>> {
        let mut text = line;
        if text.last() == Some(&b'\n') {
            text = &text[..text.len() - 1];
            if text.last() == Some(&b'\r') {
                text = &text[..text.len() - 1];
            }
        }
        for (negate, regex) in &self.rules {
            let Ok(found) = regex.find_captures(text, LineStart::Yes) else { continue };
            let Some(groups) = found else { continue };
            if *negate {
                return None;
            }
            let matched = groups.get(1).cloned().flatten().or_else(|| groups.first().cloned().flatten())?;
            let mut out = text[matched].to_vec();
            while out.last().is_some_and(|&byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)) {
                out.pop();
            }
            return Some(out);
        }
        None
    }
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
            let rest = match entry.key.strip_prefix(b"diff.") {
                Some(rest) => rest,
                None => continue,
            };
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
                b"funcname" => {
                    let pattern = entry.string()?.to_vec();
                    drivers.entry(name.to_vec()).or_default().funcname =
                        Some(FuncnameSpec { pattern, extended: false, ignore_case: false });
                }
                b"xfuncname" => {
                    let pattern = entry.string()?.to_vec();
                    drivers.entry(name.to_vec()).or_default().funcname =
                        Some(FuncnameSpec { pattern, extended: true, ignore_case: false });
                }
                b"binary" => {
                    let value = entry.string()?;
                    let binary = if value.eq_ignore_ascii_case(b"auto") {
                        None
                    } else {
                        Some(crate::config::parse_bool(value).ok_or_else(|| {
                            Error::fatal(format!(
                                "bad boolean config value '{}' for 'diff.{}.binary'",
                                String::from_utf8_lossy(value),
                                String::from_utf8_lossy(name)
                            ))
                        })?)
                    };
                    drivers.entry(name.to_vec()).or_default().binary = binary;
                }
                b"wordregex" => {
                    let pattern = entry.string()?.to_vec();
                    drivers.entry(name.to_vec()).or_default().word_regex = Some(pattern);
                }
                b"algorithm" => {
                    let value = entry.string()?.to_vec();
                    drivers.entry(name.to_vec()).or_default().algorithm = Some(value);
                }
                b"command" => {
                    let command = entry.string()?.to_vec();
                    drivers.entry(name.to_vec()).or_default().command = Some(command);
                }
                b"trustexitcode" => {
                    let trust = entry.flag()?;
                    drivers.entry(name.to_vec()).or_default().trust_exit_code = trust;
                }
                _ => {}
            }
        }
        Ok(Self { drivers })
    }

    fn custom(&self, name: &[u8]) -> Option<Driver> {
        self.drivers.get(name).cloned()
    }

    fn builtin(name: &[u8]) -> Option<Driver> {
        if name == b"default" {
            return Some(Driver::default());
        }
        if name == b"diff=true" {
            return Some(Driver { binary: Some(false), ..Driver::default() });
        }
        if name == b"!diff" {
            return Some(Driver { binary: Some(true), ..Driver::default() });
        }
        let found = builtin::BUILTIN.iter().find(|(lang, _, _, _)| lang.as_bytes() == name)?;
        let (_, pattern, word_regex, ignore_case) = *found;
        Some(Driver {
            funcname: Some(FuncnameSpec {
                pattern: pattern.as_bytes().to_vec(),
                extended: true,
                ignore_case,
            }),
            word_regex: Some(word_regex.to_vec()),
            binary: None,
            ..Driver::default()
        })
    }

    /// Upstream `userdiff_find_by_name`. Custom drivers win over built-ins.
    pub fn find_by_name(&self, name: &[u8]) -> Option<Driver> {
        self.custom(name).or_else(|| Self::builtin(name))
    }

    /// Upstream `userdiff_find_by_path`. `None` when the `diff` attribute is unset or names a
    /// driver that does not exist.
    pub fn find_by_path(
        &self,
        attributes: &Attributes,
        sources: Sources<'_>,
        path: &[u8],
    ) -> Result<Option<Driver>> {
        let values = attributes.get(sources, path)?;
        match values.get(b"diff".as_slice()) {
            Some(Value::True) => Ok(self.find_by_name(b"diff=true")),
            Some(Value::False) => Ok(self.find_by_name(b"!diff")),
            Some(Value::Value(name)) => Ok(self.find_by_name(name)),
            Some(Value::Unset) | None => Ok(None),
        }
    }

    /// Upstream `diff_filespec_load_driver`: the driver for a side of `mode`, defaulting to
    /// `default`. Only regular files have a driver chosen by path.
    pub fn load_driver(
        &self,
        attributes: &Attributes,
        sources: Sources<'_>,
        path: &[u8],
        mode: u16,
    ) -> Result<Driver> {
        if mode & 0o170_000 == 0o100_000
            && let Some(driver) = self.find_by_path(attributes, sources, path)?
        {
            return Ok(driver);
        }
        Ok(self.find_by_name(b"default").unwrap_or_default())
    }

    /// Upstream `userdiff_get_textconv` via `find_by_path`: the driver that the `diff`
    /// attribute of `path` names, when it has a textconv command.
    fn driver<'d>(
        &'d self,
        attributes: &Attributes,
        sources: Sources<'_>,
        path: &[u8],
    ) -> Result<Option<Driver>> {
        Ok(self.find_by_path(attributes, sources, path)?.filter(|driver| driver.textconv.is_some()))
    }

    /// Whether `path` has a textconv command, without reading any object.
    pub fn has_textconv(&self, attributes: &Attributes, sources: Sources<'_>, path: &[u8]) -> Result<bool> {
        Ok(self.driver(attributes, sources, path)?.is_some())
    }

    /// The textconv command of the driver chosen for `path`, if any.
    pub fn textconv_driver(
        &self,
        attributes: &Attributes,
        sources: Sources<'_>,
        path: &[u8],
        mode: u16,
    ) -> Result<Option<Vec<u8>>> {
        let driver = self.load_driver(attributes, sources, path, mode)?;
        Ok(driver.textconv)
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
        let Some(driver) = self.driver(context.attributes, context.sources, path)? else {
            return Ok(None);
        };
        let Some(command) = driver.textconv else { return Ok(None) };
        if driver.cache_textconv {
            return Err(Error::unsupported("diff.<driver>.cacheTextconv"));
        }
        run_textconv(context, &command, path, oid, data)
    }

    /// Runs a textconv command already chosen by the caller.
    pub fn run_command(
        &self,
        context: &Textconv<'_>,
        command: &[u8],
        path: &[u8],
        oid: Oid,
        data: &[u8],
    ) -> Result<Vec<u8>> {
        match run_textconv(context, command, path, oid, data)? {
            Some(output) => Ok(output),
            None => Ok(data.to_vec()),
        }
    }
}

fn run_textconv(
    context: &Textconv<'_>,
    command: &[u8],
    path: &[u8],
    oid: Oid,
    data: &[u8],
) -> Result<Option<Vec<u8>>> {
    let blob = TempBlob::create(context.environment, context.converter, context.sources, path, data, oid)?;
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

/// A file below `$TMPDIR/git-blob-XXXXXX/` holding content in worktree form, for textconv and
/// external diff commands. Upstream `mks_tempfile_dt` in `prep_temp_blob`.
pub struct TempBlob {
    directory: PathBuf,
    path: PathBuf,
}

impl TempBlob {
    pub fn create(
        environment: &Environment,
        converter: &Converter,
        sources: Sources<'_>,
        path: &[u8],
        data: &[u8],
        oid: Oid,
    ) -> Result<Self> {
        let root = match environment.get("TMPDIR") {
            Some(value) => PathBuf::from(OsStr::from_bytes(value.as_bytes())),
            None => std::env::temp_dir(),
        };
        let directory = Self::directory(&root)?;
        let created = (|| {
            let base = path.rsplit(|&byte| byte == b'/').next().filter(|name| !name.is_empty()).unwrap_or(b"blob");
            let file = directory.join(OsStr::from_bytes(base));
            let metadata = CheckoutMetadata { blob: Some(oid), ..CheckoutMetadata::default() };
            let content = converter.convert_to_worktree(sources, path, data.to_vec(), &metadata)?;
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

impl TempBlob {
    pub fn path(&self) -> &Path {
        &self.path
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
        let driver = diff.find_by_name(b"txt").unwrap();
        assert_eq!(driver.textconv.as_deref(), Some(&b"tr A-Za-z N-ZA-Mn-za-m"[..]));
        assert!(diff.find_by_name(b"other").is_none());
    }
}
