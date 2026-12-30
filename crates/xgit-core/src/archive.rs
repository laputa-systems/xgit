//! Creating archives from trees: the local archive pipeline of upstream `archive.c` with the
//! tar and zip writers beside it.

pub mod pretty;
mod http;
mod tar;
mod zip;

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use crate::attributes::{Attributes, Sources, Value};
use crate::commit_object::Headers;
use crate::config::Config;
use crate::convert::{CheckoutMetadata, Converter};
use crate::date;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::index::Index;
use crate::object::ObjectKind;
use crate::object_name::{Answer, ObjectNames, Options as NameOptions};
use crate::odb::{Notices, ObjectStream, Odb};
use crate::oid::Oid;
use crate::path::relative_path;
use crate::pathspec::{self, Magic, ParseFlags, ParseOptions, Pathspec};
use crate::quote;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::tree::{self, Mode, Visit};
use crate::{Error, Result};

use pretty::{PrettyCommit, Subst};
use tar::TarArchive;
use zip::ZipArchive;

const INTERNAL_GZIP_COMMAND: &[u8] = b"git archive gzip";
const DEFAULT_MAX_TREE_DEPTH: i64 = 2048;
const FIRST_FEW_BYTES: usize = 8000;

pub trait Output {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()>;
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

pub struct RawOutput<'a> {
    inner: &'a mut dyn io::Write,
}

impl<'a> RawOutput<'a> {
    pub fn new(inner: &'a mut dyn io::Write) -> Self {
        Self { inner }
    }
}

fn map_write(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::BrokenPipe {
        Error::ClosedOutput
    } else {
        Error::fatal(format!("write failure: {}", errno_text(&error)))
    }
}

impl Output for RawOutput<'_> {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.inner.write_all(bytes).map_err(map_write)
    }

    fn finish(&mut self) -> Result<()> {
        self.inner.flush().map_err(map_write)
    }
}

struct FilterOutput<'a> {
    sink: Box<dyn Output + 'a>,
    environment: Environment,
    command: Vec<u8>,
    level: i32,
    buffer: Vec<u8>,
}

impl Output for FilterOutput<'_> {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let mut command = self.command.clone();
        if self.level >= 0 {
            command.extend_from_slice(format!(" -{}", self.level).as_bytes());
        }
        let process = ChildProcess {
            shell: true,
            stdin: Stream::Pipe,
            stdout: Stream::Pipe,
            ..ChildProcess::new(&self.environment, vec![OsString::from_vec(command.clone())])
        };
        let notices = Notices::default();
        let mut child = process.start(&notices).map_err(|error| {
            let mut text = b"unable to start '".to_vec();
            text.extend_from_slice(&command);
            text.extend_from_slice(format!("' filter: {}", errno_text(&error)).as_bytes());
            Error::fatal(text)
        })?;
        let exchange = child.exchange(&self.buffer);
        let status = child.finish();
        if let Err(error) = exchange.write {
            return Err(map_write(error));
        }
        if let Err(error) = exchange.read {
            return Err(map_write(error));
        }
        if status != 0 {
            let mut text = b"'".to_vec();
            text.extend_from_slice(&command);
            text.extend_from_slice(b"' filter reported error");
            return Err(Error::fatal(text));
        }
        self.sink.write_all(&exchange.output)?;
        self.sink.finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Flags(u8);

impl Flags {
    const REMOTE: Self = Self(1);
    const WANT_COMPRESSION_LEVELS: Self = Self(2);
    const HIGH_COMPRESSION_LEVELS: Self = Self(4);

    fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    fn set(&mut self, other: Self, on: bool) {
        if on {
            self.0 |= other.0;
        } else {
            self.0 &= !other.0;
        }
    }
}

#[derive(Clone)]
enum ArchiverKind {
    Tar,
    Zip,
    Filter { command: Option<Vec<u8>> },
}

#[derive(Clone)]
struct Archiver {
    name: Vec<u8>,
    kind: ArchiverKind,
    flags: Flags,
}

#[derive(Clone)]
pub enum ExtraOption {
    File { arg: Vec<u8>, base: Vec<u8> },
    Virtual { arg: Vec<u8> },
}

pub struct Request {
    pub format: Option<Vec<u8>>,
    pub prefix: Option<Vec<u8>>,
    pub name_hint: Option<Vec<u8>>,
    pub worktree_attributes: bool,
    pub verbose: bool,
    pub mtime: Option<Vec<u8>>,
    pub compression_level: Option<i32>,
    pub treeish: Option<Vec<u8>>,
    pub paths: Vec<Vec<u8>>,
    pub extras: Vec<ExtraOption>,
    pub list: bool,
    pub is_remote: bool,
}

fn load_archivers(config: &Config) -> Result<(Vec<Archiver>, u16)> {
    let mut tar_umask = 0o002_u16;
    if let Some(entry) = config.get("tar.umask") {
        match entry.value.as_deref() {
            Some(b"user") => {
                let old = rustix::process::umask(rustix::fs::Mode::empty());
                rustix::process::umask(old);
                tar_umask = (old.bits() & 0o777) as u16;
            }
            Some(_) => tar_umask = entry.small_integer()? as u16,
            None => return Err(Error::fatal("missing value for 'tar.umask'")),
        }
    }
    let mut archivers = vec![
        Archiver { name: b"tar".to_vec(), kind: ArchiverKind::Tar, flags: Flags::REMOTE },
        Archiver {
            name: b"zip".to_vec(),
            kind: ArchiverKind::Zip,
            flags: Flags(Flags::WANT_COMPRESSION_LEVELS.0 | Flags::REMOTE.0),
        },
    ];
    let mut filters: Vec<Archiver> = vec![
        Archiver {
            name: b"tgz".to_vec(),
            kind: ArchiverKind::Filter { command: Some(INTERNAL_GZIP_COMMAND.to_vec()) },
            flags: Flags(Flags::WANT_COMPRESSION_LEVELS.0 | Flags::HIGH_COMPRESSION_LEVELS.0 | Flags::REMOTE.0),
        },
        Archiver {
            name: b"tar.gz".to_vec(),
            kind: ArchiverKind::Filter { command: Some(INTERNAL_GZIP_COMMAND.to_vec()) },
            flags: Flags(Flags::WANT_COMPRESSION_LEVELS.0 | Flags::HIGH_COMPRESSION_LEVELS.0 | Flags::REMOTE.0),
        },
    ];
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"tar.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        let (name, kind) = (&rest[..dot], &rest[dot + 1..]);
        if name.is_empty() {
            continue;
        }
        let at = match filters.iter().position(|filter| filter.name.as_slice() == name) {
            Some(at) => at,
            None => {
                filters.push(Archiver {
                    name: name.to_vec(),
                    kind: ArchiverKind::Filter { command: None },
                    flags: Flags(
                        Flags::WANT_COMPRESSION_LEVELS.0 | Flags::HIGH_COMPRESSION_LEVELS.0,
                    ),
                });
                filters.len() - 1
            }
        };
        match kind {
            b"command" => {
                let value = entry
                    .value
                    .as_deref()
                    .ok_or_else(|| {
                        let mut text = b"missing value for '".to_vec();
                        text.extend_from_slice(&entry.key);
                        text.push(b'\'');
                        Error::fatal(text)
                    })?;
                filters[at].kind = ArchiverKind::Filter { command: Some(value.to_vec()) };
            }
            b"remote" => {
                let on = entry.flag()?;
                filters[at].flags.set(Flags::REMOTE, on);
            }
            _ => {}
        }
    }
    for filter in filters {
        if let ArchiverKind::Filter { command: Some(_) } = &filter.kind {
            archivers.push(filter);
        }
    }
    Ok((archivers, tar_umask))
}

fn match_extension(filename: &[u8], ext: &[u8]) -> bool {
    if filename.len() < ext.len() + 2 {
        return false;
    }
    let prefixlen = filename.len() - ext.len();
    if prefixlen < 2 || filename[prefixlen - 1] != b'.' {
        return false;
    }
    &filename[prefixlen..] == ext
}

fn select_archiver<'a>(
    archivers: &'a [Archiver],
    request: &Request,
) -> Result<(&'a Archiver, i32)> {
    let unknown = |name: &[u8]| {
        let mut text = b"Unknown archive format '".to_vec();
        text.extend_from_slice(name);
        text.push(b'\'');
        Error::fatal(text)
    };
    let archiver = if let Some(format) = &request.format {
        let found = archivers
            .iter()
            .find(|archiver| archiver.name == *format)
            .ok_or_else(|| unknown(format))?;
        if request.is_remote && !found.flags.has(Flags::REMOTE) {
            return Err(unknown(format));
        }
        found
    } else if let Some(hint) = &request.name_hint {
        let found = archivers
            .iter()
            .find(|archiver| match_extension(hint, &archiver.name))
            .or_else(|| archivers.iter().find(|archiver| archiver.name == b"tar"))
            .ok_or_else(|| unknown(b"tar"))?;
        if request.is_remote && !found.flags.has(Flags::REMOTE) {
            return Err(unknown(&found.name));
        }
        found
    } else {
        archivers.iter().find(|archiver| archiver.name == b"tar").ok_or_else(|| unknown(b"tar"))?
    };
    let level = match request.compression_level {
        None => -1,
        Some(level) => {
            let levels_ok = archiver.flags.has(Flags::WANT_COMPRESSION_LEVELS);
            let high_ok = archiver.flags.has(Flags::HIGH_COMPRESSION_LEVELS);
            if !(levels_ok && (level <= 9 || high_ok)) {
                let mut text = b"Argument not supported for format '".to_vec();
                text.extend_from_slice(&archiver.name);
                text.extend_from_slice(format!("': -{level}").as_bytes());
                return Err(Error::fatal(text));
            }
            level
        }
    };
    Ok((archiver, level))
}

pub fn print_list(config: &Config, remote: bool, sink: &mut dyn io::Write) -> Result<()> {
    let (archivers, _) = load_archivers(config)?;
    let mut out = RawOutput::new(sink);
    for archiver in &archivers {
        if !remote || archiver.flags.has(Flags::REMOTE) {
            out.write_all(&archiver.name)?;
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

struct PreparedExtra {
    base: Vec<u8>,
    path: Vec<u8>,
    content: Option<Vec<u8>>,
    mode: Mode,
}

fn prefix_filename(prefix: &[u8], argument: &[u8]) -> Vec<u8> {
    if prefix.is_empty() || argument.first() == Some(&b'/') {
        argument.to_vec()
    } else {
        let mut out = Vec::with_capacity(prefix.len() + argument.len());
        out.extend_from_slice(prefix);
        out.extend_from_slice(argument);
        out
    }
}

fn fatal_with(prefix: &str, value: &[u8], suffix: &str) -> Error {
    let mut text = prefix.as_bytes().to_vec();
    text.extend_from_slice(value);
    text.extend_from_slice(suffix.as_bytes());
    Error::fatal(text)
}

fn parse_virtual(arg: &[u8], cwd_prefix: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let (path, content_start) = if arg.first() == Some(&b'"') {
        let Some((unquoted, consumed)) = quote::unquote_c_style(arg) else {
            return Err(fatal_with("unclosed quote: '", arg, "'"));
        };
        if arg.get(consumed) != Some(&b':') {
            return Err(fatal_with("missing colon: '", arg, "'"));
        }
        let name = if !unquoted.is_empty() { unquoted } else { arg[..consumed].to_vec() };
        (name, consumed + 1)
    } else {
        let Some(colon) = arg.iter().position(|&byte| byte == b':') else {
            return Err(fatal_with("missing colon: '", arg, "'"));
        };
        if colon == 0 {
            return Err(fatal_with("empty file name: '", arg, "'"));
        }
        (arg[..colon].to_vec(), colon + 1)
    };
    Ok((prefix_filename(cwd_prefix, &path), arg[content_start..].to_vec()))
}

fn prepare_extras(request: &Request, cwd_prefix: &[u8]) -> Result<Vec<PreparedExtra>> {
    let mut extras = Vec::new();
    for extra in &request.extras {
        match extra {
            ExtraOption::File { arg, base } => {
                let path = prefix_filename(cwd_prefix, arg);
                let metadata = fs::metadata(OsStr::from_bytes(&path))
                    .map_err(|_| fatal_with("File not found: ", &path, ""))?;
                if !metadata.is_file() {
                    return Err(fatal_with("Not a regular file: ", &path, ""));
                }
                let mode = if metadata.mode() & 0o100 != 0 { Mode::EXECUTABLE } else { Mode::FILE };
                extras.push(PreparedExtra { base: base.clone(), path, content: None, mode });
            }
            ExtraOption::Virtual { arg } => {
                let (path, content) = parse_virtual(arg, cwd_prefix)?;
                extras.push(PreparedExtra {
                    base: Vec::new(),
                    path,
                    content: Some(content),
                    mode: Mode::FILE,
                });
            }
        }
    }
    Ok(extras)
}

struct CommitData {
    oid: Oid,
    headers: Headers,
    message: Vec<u8>,
}

struct EntryContext<'a, 's> {
    odb: &'a Odb,
    attributes: &'a Attributes,
    converter: &'a Converter,
    sources: Sources<'a>,
    base: &'a [u8],
    cwd_prefix: &'a [u8],
    verbose: bool,
    commit_oid: Option<Oid>,
    tree_oid: Oid,
    refname: Option<Vec<u8>>,
    commit: Option<&'a CommitData>,
    subst: &'a mut Subst<'s>,
    diff_binary: &'a HashMap<Vec<u8>, Option<bool>>,
    big_file_threshold: u64,
}

enum Backend<'a> {
    Tar(TarArchive<'a>),
    Zip(ZipArchive<'a>),
}

impl Backend<'_> {
    fn write_entry(
        &mut self,
        oid: &Oid,
        path: &[u8],
        mode: Mode,
        buffer: Option<&[u8]>,
        stream: Option<ObjectStream>,
        size: u64,
        binary: Option<bool>,
    ) -> Result<()> {
        match self {
            Backend::Tar(tar) => tar.write_entry(oid, path, mode, buffer, stream, size),
            Backend::Zip(zip) => zip.write_entry(oid, path, mode, buffer, stream, size, binary),
        }
    }

    fn finish(self, commit_oid: Option<Oid>) -> Result<()> {
        match self {
            Backend::Tar(tar) => tar.finish(),
            Backend::Zip(zip) => zip.finish(commit_oid),
        }
    }
}

struct QueuedDir {
    oid: Oid,
    path: Vec<u8>,
}

fn buffer_is_binary(buffer: &[u8]) -> bool {
    let length = buffer.len().min(FIRST_FEW_BYTES);
    buffer[..length].contains(&0)
}

fn binary_from_value(
    value: Option<&Value>,
    diff_binary: &HashMap<Vec<u8>, Option<bool>>,
    buffer: &[u8],
) -> bool {
    match value {
        Some(Value::True) => false,
        Some(Value::False) => true,
        Some(Value::Value(name)) => match diff_binary.get(name) {
            Some(Some(binary)) => *binary,
            _ => buffer_is_binary(buffer),
        },
        _ => buffer_is_binary(buffer),
    }
}

fn stream_binary(
    value: Option<&Value>,
    diff_binary: &HashMap<Vec<u8>, Option<bool>>,
) -> Option<bool> {
    match value {
        Some(Value::True) => Some(false),
        Some(Value::False) => Some(true),
        Some(Value::Value(name)) => diff_binary.get(name).copied().flatten(),
        _ => None,
    }
}

fn write_tree_entry(
    context: &mut EntryContext<'_, '_>,
    backend: &mut Backend<'_>,
    oid: &Oid,
    tree_path: &[u8],
    mode: Mode,
) -> Result<()> {
    let bits = u32::from(mode.bits());
    let kind = bits & 0o170000;
    let is_dir = kind == 0o040000;
    let is_gitlink = kind == 0o160000;
    let is_symlink = kind == 0o120000;
    let is_regular = kind == 0o100000;
    let mut path_without_prefix = tree_path.to_vec();
    if is_dir || is_gitlink {
        path_without_prefix.push(b'/');
    }
    let mut export_subst = false;
    let mut diff_value = None;
    if !is_dir {
        let values = context.attributes.get(context.sources, &path_without_prefix)?;
        if values.get(b"export-ignore".as_slice()) == Some(&Value::True) {
            return Ok(());
        }
        export_subst = values.get(b"export-subst".as_slice()) == Some(&Value::True);
        diff_value = values.get(b"diff".as_slice()).cloned();
    }
    let mut archive_path = context.base.to_vec();
    archive_path.extend_from_slice(&path_without_prefix);
    let mut conversion_path = path_without_prefix.clone();
    if !context.cwd_prefix.is_empty() {
        let rel = relative_path(&path_without_prefix, context.cwd_prefix);
        if rel == b"./" || rel.starts_with(b"../") {
            return Ok(());
        }
        archive_path.clear();
        archive_path.extend_from_slice(context.base);
        archive_path.extend_from_slice(&rel);
        conversion_path = rel;
    }
    if context.verbose {
        let mut line = archive_path.clone();
        line.push(b'\n');
        let _ = io::stderr().lock().write_all(&line);
    }
    if is_dir || is_gitlink {
        return backend.write_entry(oid, &archive_path, mode, None, None, 0, None);
    }
    if is_regular
        && !export_subst
        && let Some(info) = context.odb.info(oid)?
        && info.kind == ObjectKind::Blob
        && info.size > context.big_file_threshold
    {
        let Some(stream) = context.odb.stream(oid)? else {
            return Err(Error::Failed {
                message: format!("cannot stream blob {oid}").into_bytes(),
                status: 255,
            });
        };
        let binary = stream_binary(diff_value.as_ref(), context.diff_binary);
        return backend.write_entry(oid, &archive_path, mode, None, Some(stream), info.size, binary);
    }
    let object = context.odb.read(oid)?.ok_or_else(|| {
        Error::failed([b"cannot read '".as_slice(), oid.to_string().as_bytes(), b"'"].concat())
    })?;
    let mut converted: Vec<u8>;
    let buffer: &[u8] = if is_regular {
        let metadata = CheckoutMetadata {
            ref_name: context.refname.clone(),
            treeish: Some(context.commit_oid.unwrap_or(context.tree_oid)),
            blob: Some(*oid),
        };
        converted = context.converter.convert_to_worktree(
            context.sources,
            &conversion_path,
            object.data,
            &metadata,
        )?;
        if export_subst
            && let Some(commit) = context.commit
        {
            let pretty = PrettyCommit::from_headers(commit.oid, &commit.headers, &commit.message);
            let mut expanded = Vec::new();
            pretty::format_subst(&pretty, &converted, &mut expanded, context.subst)?;
            converted = expanded;
        }
        &converted
    } else {
        &object.data
    };
    let binary = if is_regular || is_symlink {
        Some(binary_from_value(diff_value.as_ref(), context.diff_binary, buffer))
    } else {
        None
    };
    backend.write_entry(
        oid,
        &archive_path,
        mode,
        Some(buffer),
        None,
        buffer.len() as u64,
        binary,
    )
}

fn write_extra(
    context: &mut EntryContext<'_, '_>,
    backend: &mut Backend<'_>,
    index: usize,
    extra: &mut PreparedExtra,
) -> Result<()> {
    let mut fake_raw = [0u8; 32];
    fake_raw[..8].copy_from_slice(&((index as u64) + 1).to_be_bytes());
    let fake_oid = Oid::from_raw(context.tree_oid.kind(), &fake_raw[..context.tree_oid.kind().raw_len()])
        .unwrap_or(context.tree_oid);
    if let Some(content) = &extra.content {
        backend.write_entry(
            &fake_oid,
            &extra.path,
            extra.mode,
            Some(content),
            None,
            content.len() as u64,
            Some(buffer_is_binary(content)),
        )
    } else {
        let content = fs::read(OsStr::from_bytes(&extra.path))
            .map_err(|error| fatal_with("cannot read '", &extra.path, &format!("': {}", errno_text(&error))))?;
        let name = match extra.path.iter().rposition(|&byte| byte == b'/') {
            Some(at) => &extra.path[at + 1..],
            None => extra.path.as_slice(),
        };
        let mut archive_path = extra.base.clone();
        archive_path.extend_from_slice(name);
        let binary = buffer_is_binary(&content);
        backend.write_entry(
            &fake_oid,
            &archive_path,
            extra.mode,
            Some(&content),
            None,
            content.len() as u64,
            Some(binary),
        )
    }
}

mod remote;
mod run_local;

pub use remote::write_remote;
pub use run_local::write_local;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_extension_matching_requires_a_dotted_tail() {
        assert!(match_extension(b"foo.zip", b"zip"));
        assert!(match_extension(b"a/f.tar.gz", b"tar.gz"));
        assert!(!match_extension(b"zip", b"zip"));
        assert!(!match_extension(b".zip", b"zip"));
        assert!(!match_extension(b"foozip", b"zip"));
        assert!(!match_extension(b"foo.ZIP", b"zip"));
    }
}
