//! Low-level three-way merge drivers, from upstream `merge-ll.c` and `xdiff-interface.c`.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::attributes::Value;
use crate::config::Config;
use crate::ctype;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::interrupt;
use crate::odb::Notices;
use crate::quote;
use crate::run_command::ChildProcess;
use crate::tempfile::random_suffix;
use crate::xdiff;
use crate::xmerge::{ConflictStyle, Favor, Level, MergeParams, DEFAULT_CONFLICT_MARKER_SIZE, MAX_XDIFF_SIZE};
use crate::{Error, Result};

pub(crate) const LL_MERGE_ERROR: i32 = -1;
pub(crate) const LL_MERGE_OK: i32 = 0;
pub(crate) const LL_MERGE_CONFLICT: i32 = 1;
pub(crate) const LL_MERGE_BINARY_CONFLICT: i32 = 2;

/// A low-level merge request, matching upstream `ll_merge` and `ll_merge_options`.
pub(crate) struct Request<'a> {
    pub path: &'a [u8],
    pub ancestor: &'a [u8],
    pub ours: &'a [u8],
    pub theirs: &'a [u8],
    pub ancestor_label: Option<&'a [u8]>,
    pub our_label: &'a [u8],
    pub their_label: &'a [u8],
    pub virtual_ancestor: bool,
    pub favor: Favor,
    pub xdl_flags: u32,
    pub style: ConflictStyle,
    pub marker_size: usize,
    pub extra_marker_size: usize,
}

enum Kind {
    Text,
    Binary,
    Union,
    External { cmdline: Option<Vec<u8>> },
}

struct Driver {
    name: Vec<u8>,
    kind: Kind,
    recursive: Option<Vec<u8>>,
}

fn builtin(name: &[u8], kind: Kind) -> Driver {
    Driver { name: name.to_vec(), kind, recursive: None }
}

fn user_driver(config: &Config, name: &[u8]) -> Result<Option<Driver>> {
    let mut found = false;
    let mut cmdline = None;
    let mut recursive = None;
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"merge.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        if &rest[..dot] != name {
            continue;
        }
        let key = &rest[dot + 1..];
        if !matches!(key, b"driver" | b"name" | b"recursive") {
            continue;
        }
        found = true;
        let Some(value) = entry.value.as_deref() else {
            let parts = [b"missing value for '".as_slice(), &entry.key, b"'"];
            return Err(Error::Fatal(parts.concat()));
        };
        match key {
            b"driver" => cmdline = Some(value.to_vec()),
            b"recursive" => recursive = Some(value.to_vec()),
            _ => {}
        }
    }
    Ok(found.then(|| Driver {
        name: name.to_vec(),
        kind: Kind::External { cmdline },
        recursive,
    }))
}

fn find_named(config: &Config, name: &[u8]) -> Result<Driver> {
    if let Some(driver) = user_driver(config, name)? {
        return Ok(driver);
    }
    Ok(match name {
        b"binary" => builtin(name, Kind::Binary),
        b"union" => builtin(name, Kind::Union),
        b"text" => builtin(name, Kind::Text),
        _ => builtin(name, Kind::Text),
    })
}

fn select_driver(config: &Config, merge_attr: Option<&Value>) -> Result<Driver> {
    match merge_attr {
        Some(Value::True) => Ok(builtin(b"text", Kind::Text)),
        Some(Value::False) => Ok(builtin(b"binary", Kind::Binary)),
        Some(Value::Value(name)) => find_named(config, name),
        Some(Value::Unset) | None => match config.string("merge.default")? {
            Some(name) => find_named(config, name),
            None => Ok(builtin(b"text", Kind::Text)),
        },
    }
}

struct TempFile {
    name: Vec<u8>,
    path: PathBuf,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let path = &self.path;
        let _ = interrupt::finish_temporary(path, || match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        });
    }
}

fn create_temp(data: &[u8]) -> Result<TempFile> {
    let mut last = std::io::Error::from(std::io::ErrorKind::AlreadyExists);
    for _ in 0..16384 {
        let name = [b".merge_file_".as_slice(), random_suffix().as_bytes()].concat();
        let path = PathBuf::from(OsStr::from_bytes(&name));
        let opened = interrupt::create_temporary(&path, || {
            OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)
        });
        match opened {
            Ok(mut file) => {
                if let Err(error) = file.write_all(data) {
                    let reason = errno_text(&error);
                    let parts =
                        [b"unable to write ".as_slice(), &name, b": ", reason.as_bytes()];
                    return Err(Error::Fatal(parts.concat()));
                }
                return Ok(TempFile { name, path });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => last = error,
            Err(error) => {
                let reason = errno_text(&error);
                let parts = [
                    b"Unable to create temporary file '.merge_file_XXXXXX': ".as_slice(),
                    reason.as_bytes(),
                ];
                return Err(Error::Fatal(parts.concat()));
            }
        }
    }
    let reason = errno_text(&last);
    let parts = [
        b"Unable to create temporary file '.merge_file_XXXXXX': ".as_slice(),
        reason.as_bytes(),
    ];
    Err(Error::Fatal(parts.concat()))
}

#[derive(Clone, Copy)]
enum ReadFailure {
    Stat,
    Open,
    Read,
}

impl ReadFailure {
    fn describe(self) -> &'static str {
        match self {
            Self::Stat => "Could not stat",
            Self::Open => "Could not open",
            Self::Read => "Could not read",
        }
    }
}

fn read_mmfile(path: &Path, display: &[u8], err: &mut dyn std::io::Write) -> Option<Vec<u8>> {
    let fail = |err: &mut dyn std::io::Write, problem: ReadFailure, error: &std::io::Error| {
        let mut text = [problem.describe().as_bytes(), b" ", display].concat();
        text.extend_from_slice(b": ");
        text.extend_from_slice(errno_text(error).as_bytes());
        let _ = err.write_all(b"error: ");
        let _ = err.write_all(&ctype::without_controls(&text));
        let _ = err.write_all(b"\n");
    };
    if let Err(error) = fs::metadata(path) {
        fail(err, ReadFailure::Stat, &error);
        return None;
    }
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) => {
            fail(err, ReadFailure::Open, &error);
            return None;
        }
    };
    let mut data = Vec::new();
    if let Err(error) = std::io::Read::read_to_end(&mut file, &mut data) {
        fail(err, ReadFailure::Read, &error);
        return None;
    }
    Some(data)
}

fn expand_driver_command(
    cmdline: &[u8],
    names: &[&[u8]; 3],
    marker_size: usize,
    path: &[u8],
    orig_name: Option<&[u8]>,
    name1: &[u8],
    name2: &[u8],
) -> Vec<u8> {
    let mut cmd = Vec::new();
    let mut pos = 0usize;
    loop {
        let rest = &cmdline[pos..];
        let Some(offset) = rest.iter().position(|&byte| byte == b'%') else {
            cmd.extend_from_slice(rest);
            break;
        };
        cmd.extend_from_slice(&rest[..offset]);
        pos += offset + 1;
        if pos >= cmdline.len() {
            cmd.push(b'%');
            break;
        }
        let placeholder = cmdline[pos];
        pos += 1;
        match placeholder {
            b'%' => cmd.push(b'%'),
            b'O' => cmd.extend_from_slice(names[0]),
            b'A' => cmd.extend_from_slice(names[1]),
            b'B' => cmd.extend_from_slice(names[2]),
            b'L' => cmd.extend_from_slice(marker_size.to_string().as_bytes()),
            b'P' => quote::shell(path, &mut cmd),
            b'S' => quote::shell(orig_name.unwrap_or(b""), &mut cmd),
            b'X' => quote::shell(name1, &mut cmd),
            b'Y' => quote::shell(name2, &mut cmd),
            _ => {
                cmd.push(b'%');
                pos -= 1;
            }
        }
    }
    cmd
}

#[allow(clippy::too_many_arguments)]
fn external_merge(
    environment: &Environment,
    notices: &Notices,
    driver_name: &[u8],
    cmdline: Option<&[u8]>,
    request: &Request<'_>,
    marker_size: usize,
    err: &mut dyn std::io::Write,
) -> Result<(i32, Vec<u8>)> {
    let Some(cmdline) = cmdline else {
        let parts = [b"custom merge driver ".as_slice(), driver_name, b" lacks command line."];
        return Err(Error::Fatal(parts.concat()));
    };
    let tmp_o = create_temp(request.ancestor)?;
    let tmp_a = create_temp(request.ours)?;
    let tmp_b = create_temp(request.theirs)?;
    let names = [tmp_o.name.as_slice(), tmp_a.name.as_slice(), tmp_b.name.as_slice()];
    let cmd = expand_driver_command(
        cmdline,
        &names,
        marker_size,
        request.path,
        request.ancestor_label,
        request.our_label,
        request.their_label,
    );
    let mut child = ChildProcess::new(environment, vec![std::ffi::OsString::from(OsStr::from_bytes(&cmd))]);
    child.shell = true;
    let status = child.run(notices);
    let mut ret = if status == 0 {
        LL_MERGE_OK
    } else if status <= 128 {
        LL_MERGE_CONFLICT
    } else {
        LL_MERGE_ERROR
    };
    let result = match read_mmfile(Path::new(OsStr::from_bytes(&tmp_a.name)), &tmp_a.name, err) {
        Some(data) => data,
        None => {
            ret = LL_MERGE_ERROR;
            Vec::new()
        }
    };
    drop((tmp_o, tmp_a, tmp_b));
    Ok((ret, result))
}

fn binary_merge(virtual_ancestor: bool, favor: Favor, request: &Request<'_>) -> (i32, Vec<u8>) {
    if virtual_ancestor {
        (LL_MERGE_OK, request.ancestor.to_vec())
    } else {
        match favor {
            Favor::Ours => (LL_MERGE_OK, request.ours.to_vec()),
            Favor::Theirs => (LL_MERGE_OK, request.theirs.to_vec()),
            _ => (LL_MERGE_BINARY_CONFLICT, request.ours.to_vec()),
        }
    }
}

fn xdl_merge(request: &Request<'_>, variant: Favor, marker_size: usize) -> (i32, Vec<u8>) {
    if request.ancestor.len() > MAX_XDIFF_SIZE
        || request.ours.len() > MAX_XDIFF_SIZE
        || request.theirs.len() > MAX_XDIFF_SIZE
        || xdiff::is_binary(request.ancestor)
        || xdiff::is_binary(request.ours)
        || xdiff::is_binary(request.theirs)
    {
        return binary_merge(request.virtual_ancestor, variant, request);
    }
    let marker_size = if marker_size > 0 { marker_size } else { DEFAULT_CONFLICT_MARKER_SIZE };
    let params = MergeParams {
        flags: request.xdl_flags,
        level: Level::Zealous,
        style: request.style,
        favor: variant,
        marker_size,
        ancestor: request.ancestor_label.unwrap_or(b""),
        file1: request.our_label,
        file2: request.their_label,
    };
    let merged = super::merge(request.ancestor, request.ours, request.theirs, &params);
    let ret = if merged.conflicts > 0 { LL_MERGE_CONFLICT } else { LL_MERGE_OK };
    (ret, merged.data)
}

/// Upstream `ll_merge`: select a driver and merge one path's three versions.
pub(crate) fn merge(
    environment: &Environment,
    config: &Config,
    notices: &Notices,
    merge_attr: Option<&Value>,
    request: &Request<'_>,
    err: &mut dyn std::io::Write,
) -> Result<(i32, Vec<u8>)> {
    let mut driver = select_driver(config, merge_attr)?;
    if request.virtual_ancestor {
        if let Some(name) = driver.recursive.clone() {
            driver = find_named(config, &name)?;
        }
    }
    let marker_size = request.marker_size + request.extra_marker_size;
    Ok(match driver.kind {
        Kind::Binary => binary_merge(request.virtual_ancestor, request.favor, request),
        Kind::Union => xdl_merge(request, Favor::Union, marker_size),
        Kind::Text => xdl_merge(request, request.favor, marker_size),
        Kind::External { cmdline } => external_merge(
            environment,
            notices,
            &driver.name,
            cmdline.as_deref(),
            request,
            marker_size,
            err,
        )?,
    })
}
