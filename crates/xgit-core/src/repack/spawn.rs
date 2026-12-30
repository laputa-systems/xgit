//! Starting this binary's `pack-objects` and reading the packs it names.
//!
//! Ported from upstream Git `repack.c` (`prepare_pack_objects`, `finish_pack_objects_cmd`).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read as _, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::Stdio;

use crate::environment::Environment;
use crate::{Error, Result};

use super::PackArgs;
use super::install::{self, GeneratedPack};

pub fn arg_eq(args: &mut Vec<OsString>, name: &str, value: &[u8]) {
    let mut text = name.as_bytes().to_vec();
    text.push(b'=');
    text.extend_from_slice(value);
    args.push(OsString::from_vec(text));
}

pub fn arg(args: &mut Vec<OsString>, text: &[u8]) {
    args.push(OsString::from_vec(text.to_vec()));
}

pub fn spawn_process(
    environment: &Environment,
    directory: &Path,
    flags: &[OsString],
    input: Option<&[u8]>,
    stderr: &mut dyn Write,
) -> Result<(i32, Vec<u8>)> {
    let exe = crate::run_command::git_executable()
        .map_err(|error| Error::fatal(format!("cannot locate xgit: {error}")))?;
    let mut trace_arguments: Vec<OsString> = vec![OsString::from("pack-objects")];
    trace_arguments.extend(flags.iter().cloned());
    let trace = crate::trace2::child_start(&crate::trace2::ChildCommand {
        class: Some("pack-objects"),
        hook: None,
        directory: Some(directory),
        git: true,
        shell: false,
        arguments: &trace_arguments,
    });
    let mut command = environment.command(&exe);
    command.arg("pack-objects");
    command.args(flags);
    command.current_dir(directory);
    command.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    command.stdout(Stdio::piped());
    command.stderr(Stdio::inherit());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            trace.exit(None, -1);
            let _ = writeln!(stderr, "fatal: cannot exec 'pack-objects': {error}");
            return Err(Error::failed("could not start pack-objects"));
        }
    };
    let pid = child.id();
    if let Some(bytes) = input
        && let Some(mut stdin) = child.stdin.take()
    {
        match stdin.write_all(bytes) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
            Err(error) => {
                let _ = child.wait();
                trace.exit(Some(pid), -1);
                return Err(Error::fatal(format!("failed to feed pack-objects: {error}")));
            }
        }
    }
    let mut output = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        if let Err(error) = stdout.read_to_end(&mut output) {
            let _ = child.wait();
            trace.exit(Some(pid), -1);
            return Err(Error::fatal(format!("read error from pack-objects: {error}")));
        }
    }
    let status = child.wait().map_err(|error| Error::fatal(format!("wait error from pack-objects: {error}")))?;
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or_default());
    trace.exit(Some(pid), code);
    Ok((code, output))
}

pub fn parse_hex_lines(stdout: &[u8], hex_len: usize) -> Result<Vec<Vec<u8>>> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (at, &byte) in stdout.iter().enumerate() {
        if byte != b'\n' {
            continue;
        }
        let line = &stdout[start..at];
        if line.len() != hex_len {
            return Err(Error::fatal(
                "repack: Expecting full hex object ID lines only from pack-objects.",
            ));
        }
        lines.push(line.to_vec());
        start = at + 1;
    }
    if start < stdout.len() {
        let line = &stdout[start..];
        if line.len() != hex_len {
            return Err(Error::fatal(
                "repack: Expecting full hex object ID lines only from pack-objects.",
            ));
        }
        lines.push(line.to_vec());
    }
    Ok(lines)
}

pub fn destination_is_local(destination: &Path, packdir: &Path) -> bool {
    destination
        .as_os_str()
        .as_bytes()
        .starts_with(packdir.as_os_str().as_bytes())
}

pub fn pack_prefix(packtmp: &Path, packdir: &Path) -> Result<Vec<u8>> {
    let pack_bytes = packdir.as_os_str().as_bytes();
    let tmp_bytes = packtmp.as_os_str().as_bytes();
    let Some(rest) = tmp_bytes.strip_prefix(pack_bytes) else {
        return Err(Error::fatal(format!(
            "pack prefix {} does not begin with objdir {}",
            String::from_utf8_lossy(tmp_bytes),
            String::from_utf8_lossy(pack_bytes)
        )));
    };
    Ok(rest.strip_prefix(b"/").unwrap_or(rest).to_vec())
}

pub fn finish_hex_output(
    stdout: &[u8],
    hex_len: usize,
    local: bool,
    packtmp: &Path,
    names: &mut BTreeMap<Vec<u8>, GeneratedPack>,
) -> Result<()> {
    let hashes = parse_hex_lines(stdout, hex_len)?;
    if !local {
        return Ok(());
    }
    for hash in hashes {
        let pack = install::populate(packtmp, &hash);
        names.insert(hash, pack);
    }
    Ok(())
}

pub fn output_base(args: &PackArgs, destination: &Path) -> Vec<OsString> {
    args.prepare(destination.as_os_str().as_bytes())
}

