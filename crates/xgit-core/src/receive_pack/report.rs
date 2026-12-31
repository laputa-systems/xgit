//! The status report sent to the client after the ref updates, with the receive-report hook
//! that can rewrite it. Ported from `generate_report`, `report` and `run_receive_report_hook`
//! of upstream `builtin/receive-pack.c`.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::path::Path;

use crate::config::Config;
use crate::environment::Environment;
use crate::hooks::{self, Hooks, Place, Source};
use crate::odb::Notices;
use crate::pktline;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::Result;

use super::wire::{self, Diagnostics};
use super::{Command, ReportVersion};

fn put(buffer: &mut Vec<u8>, line: &[u8]) -> Result<()> {
    pktline::write(buffer, line).map_err(|error| crate::Error::fatal(error.message()))
}

fn generate(
    commands: &[Command],
    unpack_status: Option<&[u8]>,
    version: ReportVersion,
) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    let status = unpack_status.filter(|status| !status.is_empty()).unwrap_or(b"ok");
    put(&mut buffer, &wire::concat(&[b"unpack ", status, b"\n"]))?;
    for command in commands {
        match &command.error_string {
            Some(reason) => {
                put(
                    &mut buffer,
                    &wire::concat(&[b"ng ", &command.ref_name, b" ", reason, b"\n"]),
                )?;
            }
            None => {
                put(&mut buffer, &wire::concat(&[b"ok ", &command.ref_name, b"\n"]))?;
            }
        }
        if version != ReportVersion::V2 || command.error_string.is_some() {
            continue;
        }
        for (index, report) in command.report.iter().enumerate() {
            if index > 0 {
                put(&mut buffer, &wire::concat(&[b"ok ", &command.ref_name, b"\n"]))?;
            }
            if let Some(name) = &report.ref_name {
                put(&mut buffer, &wire::concat(&[b"option refname ", name, b"\n"]))?;
            }
            if let Some(oid) = &report.old_oid {
                let line = format!("option old-oid {oid}\n");
                put(&mut buffer, line.as_bytes())?;
            }
            if let Some(oid) = &report.new_oid {
                let line = format!("option new-oid {oid}\n");
                put(&mut buffer, line.as_bytes())?;
            }
            if report.forced_update {
                put(&mut buffer, b"option forced-update\n")?;
            }
        }
    }
    pktline::write_flush(&mut buffer).map_err(wire::write_failure)?;
    Ok(buffer)
}

fn receive_report_hook(
    repository: &Repository,
    config: &Config,
    directory: &Path,
    environment: &Environment,
    report: &mut Vec<u8>,
    diag: &mut Diagnostics<'_>,
) -> Result<bool> {
    let notices = Notices::default();
    let place = Place { repository: Some(repository), directory, prefix: OsString::new() };
    let hooks = Hooks::load(place, config, environment, hooks::advises(config)?, &notices)?;
    let program = hooks
        .list(OsStr::new("receive-report"))?
        .into_iter()
        .find(|hook| hook.is_enabled())
        .and_then(|hook| match hook.source {
            Source::Directory(path) => Some(path),
            Source::Configured(_) => None,
        });
    let Some(program) = program else {
        let _ = notices.write_to(&mut *diag.err);
        return Ok(false);
    };
    let arguments = vec![program.into_os_string()];
    let use_sideband = diag.use_sideband;
    let mut process = ChildProcess::new(environment, arguments);
    process.base = Some(directory);
    process.stdin = Stream::Pipe;
    process.stdout = Stream::Pipe;
    process.stderr = if use_sideband { Stream::Pipe } else { Stream::Inherit };
    process.class = Some("hook");
    process.hook = Some("receive-report");
    let mut running = match process.start(&notices) {
        Ok(running) => running,
        Err(_) => {
            let _ = notices.write_to(&mut *diag.err);
            return Ok(true);
        }
    };
    let mut stdin = running.stdin.take().ok_or_else(|| crate::Error::fatal("receive-report hook has no input pipe"))?;
    let mut stdout = running.stdout.take().ok_or_else(|| crate::Error::fatal("receive-report hook has no output pipe"))?;
    let mut stderr = if use_sideband { running.stderr.take() } else { None };
    let input = report.clone();
    let feeder = match std::thread::Builder::new()
        .name("receive-report-input".into())
        .spawn(move || {
            let written = stdin.write_all(&input).and_then(|()| stdin.flush());
            match written {
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                other => other,
            }
        }) {
        Ok(handle) => handle,
        Err(error) => {
            running.terminate();
            let _ = running.finish();
            let reason = crate::error::errno_text(&error);
            return Err(crate::Error::fatal(format!(
                "cannot start a thread to write hook input: {reason}"
            )));
        }
    };
    let consumer = match std::thread::Builder::new()
        .name("receive-report-output".into())
        .spawn(move || -> io::Result<Vec<u8>> {
            let mut output = Vec::new();
            stdout.read_to_end(&mut output)?;
            Ok(output)
        }) {
        Ok(handle) => handle,
        Err(error) => {
            running.terminate();
            let _ = running.finish();
            let _ = feeder.join();
            let reason = crate::error::errno_text(&error);
            return Err(crate::Error::fatal(format!(
                "cannot start a thread to read hook output: {reason}"
            )));
        }
    };
    let mut sideband_error = None;
    if let Some(stream) = stderr.as_mut() {
        let mut buffer = [0u8; 8192];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let written = wire::sideband(&mut *diag.out, 2, &buffer[..count])
                        .and_then(|()| diag.out.flush().map_err(wire::write_failure));
                    if let Err(error) = written {
                        sideband_error = Some(error);
                        running.terminate();
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    sideband_error = Some(crate::Error::fatal(format!(
                        "cannot read hook output: {}",
                        crate::error::errno_text(&error)
                    )));
                    running.terminate();
                    break;
                }
            }
        }
    }
    let status = running.finish();
    let output = match consumer.join() {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(crate::Error::fatal(format!(
            "cannot read hook output: {}",
            crate::error::errno_text(&error)
        ))),
        Err(_) => Err(crate::Error::fatal("the receive-report hook output reader failed")),
    };
    let fed = match feeder.join() {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(crate::Error::fatal(format!(
            "cannot write hook input: {}",
            crate::error::errno_text(&error)
        ))),
        Err(_) => Err(crate::Error::fatal("the receive-report hook input writer failed")),
    };
    let _ = notices.write_to(&mut *diag.err);
    if let Some(error) = sideband_error {
        return Err(error);
    }
    let output = output?;
    fed?;
    if status == 0 {
        *report = output;
        Ok(false)
    } else {
        Ok(true)
    }
}

pub(super) fn report(
    repository: &Repository,
    config: &Config,
    directory: &Path,
    environment: &Environment,
    commands: &mut [Command],
    unpack_status: Option<&[u8]>,
    version: ReportVersion,
    diag: &mut Diagnostics<'_>,
) -> Result<()> {
    let mut buffer = generate(commands, unpack_status, version)?;
    if receive_report_hook(repository, config, directory, environment, &mut buffer, diag)? {
        for command in commands.iter_mut() {
            command.error_string = Some(b"receive-report hook failed".to_vec());
        }
        buffer = generate(commands, unpack_status, version)?;
    }
    diag.write_report(&buffer)?;
    diag.out.flush().map_err(wire::write_failure)?;
    Ok(())
}
