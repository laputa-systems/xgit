//! Low-level three-way merge for rerere, including external merge drivers, from upstream
//! `merge-ll.c` and `rerere.c`.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use crate::attributes::{Attributes, Sources, Value};
use crate::config::Config;
use crate::environment::Environment;
use crate::index::Index;
use crate::interrupt;
use crate::odb::Odb;
use crate::quote;
use crate::repository::Repository;
use crate::rerere::conflict::{self, read_mmfile};
use crate::rerere::report;
use crate::run_command::ChildProcess;
use crate::tempfile::random_suffix;
use crate::xdiff;
use crate::xmerge::{self, ConflictStyle, Favor, Level, MergeParams};
use crate::{Error, Result};

pub(crate) const LL_MERGE_ERROR: i32 = -1;
pub(crate) const LL_MERGE_OK: i32 = 0;
pub(crate) const LL_MERGE_CONFLICT: i32 = 1;
const LL_MERGE_BINARY_CONFLICT: i32 = 2;

enum Driver {
    Text,
    Binary,
    Union,
    External { name: Vec<u8>, cmdline: Option<Vec<u8>> },
}

fn conflict_style(config: &Config, err: &mut dyn std::io::Write) -> ConflictStyle {
    let Some(entry) = config.get("merge.conflictstyle") else { return ConflictStyle::Merge };
    let Some(value) = entry.value.as_deref() else {
        report::error(err, &[b"missing value for 'merge.conflictstyle'"]);
        return ConflictStyle::Merge;
    };
    match ConflictStyle::parse(value) {
        Some(style) => style,
        None => {
            report::error(err, &[b"unknown style '", value, b"' given for 'merge.conflictstyle'"]);
            ConflictStyle::Merge
        }
    }
}

fn config_driver(config: &Config, name: &[u8]) -> Result<Option<Option<Vec<u8>>>> {
    let mut found = false;
    let mut cmdline = None;
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"merge.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        if &rest[..dot] != name {
            continue;
        }
        match &rest[dot + 1..] {
            b"driver" => {
                found = true;
                let Some(value) = entry.value.as_deref() else {
                    let parts = [b"missing value for '".as_slice(), &entry.key, b"'"];
                    return Err(Error::Fatal(parts.concat()));
                };
                cmdline = Some(value.to_vec());
            }
            b"name" | b"recursive" => found = true,
            _ => {}
        }
    }
    Ok(found.then_some(cmdline))
}

fn driver_for_name(config: &Config, name: &[u8]) -> Result<Driver> {
    if let Some(cmdline) = config_driver(config, name)? {
        return Ok(Driver::External { name: name.to_vec(), cmdline });
    }
    Ok(match name {
        b"binary" => Driver::Binary,
        b"union" => Driver::Union,
        _ => Driver::Text,
    })
}

fn driver_for(config: &Config, merge_attr: Option<&Value>) -> Result<Driver> {
    match merge_attr {
        Some(Value::True) => Ok(Driver::Text),
        Some(Value::False) => Ok(Driver::Binary),
        Some(Value::Value(name)) => driver_for_name(config, name),
        Some(Value::Unset) | None => match config.string("merge.default")? {
            Some(name) => driver_for_name(config, name),
            None => Ok(Driver::Text),
        },
    }
}

fn attr_marker_size(values: &std::collections::HashMap<Vec<u8>, Value>, err: &mut dyn std::io::Write) -> usize {
    let value = match values.get(b"conflict-marker-size".as_slice()) {
        Some(Value::Value(value)) => Some(value.as_slice()),
        _ => None,
    };
    conflict::parse_marker_size(value, err)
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
                    let reason = crate::error::errno_text(&error);
                    let parts = [
                        b"unable to write ".as_slice(),
                        &name,
                        b": ",
                        reason.as_bytes(),
                    ];
                    return Err(Error::Fatal(parts.concat()));
                }
                return Ok(TempFile { name, path });
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => last = error,
            Err(error) => {
                let reason = crate::error::errno_text(&error);
                let parts = [
                    b"Unable to create temporary file '.merge_file_XXXXXX': ".as_slice(),
                    reason.as_bytes(),
                ];
                return Err(Error::Fatal(parts.concat()));
            }
        }
    }
    let reason = crate::error::errno_text(&last);
    let parts = [
        b"Unable to create temporary file '.merge_file_XXXXXX': ".as_slice(),
        reason.as_bytes(),
    ];
    Err(Error::Fatal(parts.concat()))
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
    notices: &crate::odb::Notices,
    driver_name: &[u8],
    cmdline: Option<&[u8]>,
    path: &[u8],
    ancestor: &[u8],
    ancestor_label: Option<&[u8]>,
    ours: &[u8],
    our_label: &[u8],
    theirs: &[u8],
    their_label: &[u8],
    marker_size: usize,
    err: &mut dyn std::io::Write,
) -> Result<(i32, Vec<u8>)> {
    let Some(cmdline) = cmdline else {
        let parts = [b"custom merge driver ".as_slice(), driver_name, b" lacks command line."];
        return Err(Error::Fatal(parts.concat()));
    };
    let tmp_o = create_temp(ancestor)?;
    let tmp_a = create_temp(ours)?;
    let tmp_b = create_temp(theirs)?;
    let names = [tmp_o.name.as_slice(), tmp_a.name.as_slice(), tmp_b.name.as_slice()];
    let cmd = expand_driver_command(cmdline, &names, marker_size, path, ancestor_label, our_label, their_label);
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

#[allow(clippy::too_many_arguments)]
fn text_merge(
    repository: &Repository,
    ancestor: &[u8],
    ancestor_label: Option<&[u8]>,
    ours: &[u8],
    our_label: &[u8],
    theirs: &[u8],
    their_label: &[u8],
    marker_size: usize,
    union: bool,
    err: &mut dyn std::io::Write,
) -> Result<(i32, Vec<u8>)> {
    if ancestor.len() > xmerge::MAX_XDIFF_SIZE
        || ours.len() > xmerge::MAX_XDIFF_SIZE
        || theirs.len() > xmerge::MAX_XDIFF_SIZE
        || xdiff::is_binary(ancestor)
        || xdiff::is_binary(ours)
        || xdiff::is_binary(theirs)
    {
        return Ok((LL_MERGE_BINARY_CONFLICT, ours.to_vec()));
    }
    let style = conflict_style(&repository.config, err);
    let params = MergeParams {
        flags: 0,
        level: Level::Zealous,
        style,
        favor: if union { Favor::Union } else { Favor::None },
        marker_size,
        ancestor: ancestor_label.unwrap_or(b""),
        file1: our_label,
        file2: their_label,
    };
    let merged = xmerge::merge(ancestor, ours, theirs, &params);
    let ret = if merged.conflicts > 0 { LL_MERGE_CONFLICT } else { LL_MERGE_OK };
    Ok((ret, merged.data))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn merge(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    attributes: &Attributes,
    index: &Index,
    path: &[u8],
    ancestor: &[u8],
    ancestor_label: Option<&[u8]>,
    ours: &[u8],
    our_label: &[u8],
    theirs: &[u8],
    their_label: &[u8],
    err: &mut dyn std::io::Write,
) -> Result<(i32, Vec<u8>)> {
    let sources = Sources { repository: Some(repository), odb: Some(odb), index: Some(index) };
    let values = attributes.get(sources, path)?;
    let merge_attr = values.get(b"merge".as_slice());
    let driver = driver_for(&repository.config, merge_attr)?;
    let marker_size = attr_marker_size(&values, err);
    match driver {
        Driver::Binary => Ok((LL_MERGE_BINARY_CONFLICT, ours.to_vec())),
        Driver::External { name, cmdline } => external_merge(
            environment,
            odb.notices(),
            &name,
            cmdline.as_deref(),
            path,
            ancestor,
            ancestor_label,
            ours,
            our_label,
            theirs,
            their_label,
            marker_size,
            err,
        ),
        Driver::Text => {
            text_merge(repository, ancestor, ancestor_label, ours, our_label, theirs, their_label, marker_size, false, err)
        }
        Driver::Union => {
            text_merge(repository, ancestor, ancestor_label, ours, our_label, theirs, their_label, marker_size, true, err)
        }
    }
}
