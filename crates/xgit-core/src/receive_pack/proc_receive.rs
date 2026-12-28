//! The `proc-receive` hook of `git receive-pack`: version negotiation, commands, push options
//! and the status report it returns. Ported from `run_proc_receive_hook`,
//! `read_proc_receive_report` and `proc_receive_ref_matches` of upstream
//! `builtin/receive-pack.c`.

use std::fs::File;
use std::io;
use std::path::Path;
use std::process::{ChildStdin, ChildStdout};
use std::thread;

use crate::config::Config;
use crate::environment::Environment;
use crate::interrupt;
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::pktline::{self, ReadStatus};
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::{Error, Result};

use super::run_hooks;
use super::wire::{self, Diagnostics};
use super::{Client, Command, ProcReceiveState, PushReport};

fn write_packet(stdin: &mut ChildStdin, data: &[u8]) -> bool {
    pktline::write(stdin, data).is_ok()
}

fn write_flush(stdin: &mut ChildStdin) -> bool {
    pktline::write_flush(stdin).is_ok()
}

fn atoi(text: &[u8]) -> i32 {
    let mut index = 0;
    while index < text.len() && text[index].is_ascii_whitespace() {
        index += 1;
    }
    let mut negative = false;
    if index < text.len() && matches!(text[index], b'+' | b'-') {
        negative = text[index] == b'-';
        index += 1;
    }
    let mut value: i64 = 0;
    while index < text.len() && text[index].is_ascii_digit() {
        value = value.saturating_mul(10).saturating_add(i64::from(text[index] - b'0'));
        index += 1;
    }
    if negative { -value as i32 } else { value as i32 }
}

fn feature_requested(features: &[u8], key: &[u8]) -> bool {
    features.split(|&byte| byte == b' ').any(|token| {
        token == key
            || (token.len() > key.len()
                && token.starts_with(key)
                && token[key.len()] == b'=')
    })
}

fn read_report(
    reader: &mut pktline::Reader<&mut ChildStdout>,
    hash: HashKind,
    commands: &mut [Command],
    errmsg: &mut Vec<u8>,
) -> Result<i32> {
    let mut hint: Option<usize> = None;
    let mut report: Option<usize> = None;
    let mut new_report = false;
    let mut code = 0;
    let mut once = false;
    let mut response = 0usize;
    loop {
        let line = match reader.read()? {
            ReadStatus::Normal(line) => line,
            ReadStatus::Eof => {
                if response == 0 {
                    errmsg.extend_from_slice(b"proc-receive exited abnormally");
                    return Ok(-1);
                }
                break;
            }
            ReadStatus::Flush | ReadStatus::Delim | ReadStatus::ResponseEnd => break,
        };
        response += 1;
        let Some(space) = line.iter().position(|&byte| byte == b' ') else {
            errmsg.extend_from_slice(b"proc-receive reported incomplete status line: '");
            errmsg.extend_from_slice(&line);
            errmsg.extend_from_slice(b"'\n");
            code = -1;
            continue;
        };
        let head = &line[..space];
        let rest = &line[space + 1..];
        if head == b"option" {
            if hint.is_none() || (report.is_none() && !new_report) {
                if !once {
                    once = true;
                    errmsg.extend_from_slice(
                        b"proc-receive reported 'option' without a matching 'ok/ng' directive\n",
                    );
                }
                code = -1;
                continue;
            }
            let hint_index = hint.unwrap_or_default();
            if new_report {
                let list = &mut commands[hint_index].report;
                list.push(PushReport::default());
                report = Some(list.len() - 1);
                new_report = false;
            }
            let report_index = report.unwrap_or_default();
            let (key, val) = match rest.iter().position(|&byte| byte == b' ') {
                Some(at) => (&rest[..at], Some(&rest[at + 1..])),
                None => (rest, None),
            };
            let target = &mut commands[hint_index].report[report_index];
            match key {
                b"refname" => target.ref_name = val.map(<[u8]>::to_vec),
                b"old-oid" => {
                    if let Some(value) = val
                        && value.len() >= hash.hex_len()
                        && let Some(oid) = Oid::from_hex(hash, &value[..hash.hex_len()])
                    {
                        target.old_oid = Some(oid);
                    }
                }
                b"new-oid" => {
                    if let Some(value) = val
                        && value.len() >= hash.hex_len()
                        && let Some(oid) = Oid::from_hex(hash, &value[..hash.hex_len()])
                    {
                        target.new_oid = Some(oid);
                    }
                }
                b"forced-update" => target.forced_update = true,
                b"fall-through" => commands[hint_index].proc_receive = ProcReceiveState::Unmatched,
                _ => {}
            }
            continue;
        }
        report = None;
        new_report = false;
        let (refname, message) = match rest.iter().position(|&byte| byte == b' ') {
            Some(at) => (&rest[..at], Some(&rest[at + 1..])),
            None => (rest, None),
        };
        if head != b"ok" && head != b"ng" {
            errmsg.extend_from_slice(b"proc-receive reported bad status '");
            errmsg.extend_from_slice(head);
            errmsg.extend_from_slice(b"' on ref '");
            errmsg.extend_from_slice(refname);
            errmsg.extend_from_slice(b"'\n");
            code = -1;
            continue;
        }
        let found = hint
            .and_then(|start| {
                commands
                    .iter()
                    .enumerate()
                    .skip(start)
                    .find(|(_, command)| command.ref_name == refname)
                    .map(|(index, _)| index)
            })
            .or_else(|| {
                commands
                    .iter()
                    .enumerate()
                    .find(|(_, command)| command.ref_name == refname)
                    .map(|(index, _)| index)
            });
        hint = found;
        let Some(index) = found else {
            errmsg.extend_from_slice(b"proc-receive reported status on unknown ref: ");
            errmsg.extend_from_slice(refname);
            errmsg.push(b'\n');
            code = -1;
            continue;
        };
        if commands[index].proc_receive == ProcReceiveState::Unmatched {
            errmsg.extend_from_slice(b"proc-receive reported status on unexpected ref: ");
            errmsg.extend_from_slice(refname);
            errmsg.push(b'\n');
            code = -1;
            continue;
        }
        commands[index].proc_receive = ProcReceiveState::Returned;
        if head == b"ng" {
            commands[index].error_string = Some(
                message.map(<[u8]>::to_vec).unwrap_or_else(|| b"failed".to_vec()),
            );
            code = -1;
            continue;
        }
        new_report = true;
    }
    for command in commands.iter_mut() {
        if command.proc_receive == ProcReceiveState::Scheduled && command.error_string.is_none() {
            command.error_string = Some(b"proc-receive failed to report status".to_vec());
            code = -1;
        }
    }
    Ok(code)
}

fn exchange(
    stdin: &mut ChildStdin,
    stdout: &mut ChildStdout,
    hash: HashKind,
    commands: &mut [Command],
    push_options: &[Vec<u8>],
    client: &Client,
) -> Result<(i32, Vec<u8>)> {
    let mut reader = pktline::Reader::new(stdout, hash);
    let mut errmsg = Vec::new();
    let mut code = 0i32;
    let mut version_line = b"version=1".to_vec();
    let mut features: Vec<&[u8]> = Vec::new();
    if client.use_atomic {
        features.push(b"atomic");
    }
    if client.use_push_options {
        features.push(b"push-options");
    }
    if !features.is_empty() {
        version_line.push(0);
        for (index, feature) in features.iter().enumerate() {
            if index > 0 {
                version_line.push(b' ');
            }
            version_line.extend_from_slice(feature);
        }
    }
    version_line.push(b'\n');
    if !write_packet(stdin, &version_line) || !write_flush(stdin) {
        code = -1;
    }
    let mut version = 0i32;
    let mut hook_use_push_options = false;
    if code == 0 {
        loop {
            match reader.read()? {
                ReadStatus::Normal(line) => {
                    let (head, feature_part) = match line.iter().position(|&byte| byte == 0) {
                        Some(at) => (&line[..at], Some(&line[at + 1..])),
                        None => (line.as_slice(), None),
                    };
                    if head.starts_with(b"version=") && line.len() > 8 {
                        version = atoi(&head[8..]);
                        if let Some(features) = feature_part
                            && feature_requested(features, b"push-options")
                        {
                            hook_use_push_options = true;
                        }
                    }
                }
                ReadStatus::Flush => break,
                ReadStatus::Eof => {
                    code = -1;
                    break;
                }
                ReadStatus::Delim | ReadStatus::ResponseEnd => break,
            }
        }
    }
    if code != 0 {
        errmsg.extend_from_slice(b"fail to negotiate version with proc-receive hook");
    } else if version != 0 && version != 1 {
        errmsg.extend_from_slice(format!("proc-receive version '{version}' is not supported").as_bytes());
        code = -1;
    }
    if code == 0 {
        let mut ok = true;
        for command in commands.iter() {
            if command.proc_receive == ProcReceiveState::Unmatched
                || command.skip_update
                || command.error_string.is_some()
            {
                continue;
            }
            let mut line = format!("{} {} ", command.old_oid, command.new_oid).into_bytes();
            line.extend_from_slice(&command.ref_name);
            line.push(b'\n');
            if !write_packet(stdin, &line) {
                ok = false;
                break;
            }
        }
        if ok && !write_flush(stdin) {
            ok = false;
        }
        if !ok {
            errmsg.extend_from_slice(b"fail to write commands to proc-receive hook");
            code = -1;
        }
    }
    if code == 0 && hook_use_push_options {
        let mut ok = true;
        for option in push_options {
            let mut line = option.clone();
            line.push(b'\n');
            if !write_packet(stdin, &line) {
                ok = false;
                break;
            }
        }
        if ok && !write_flush(stdin) {
            ok = false;
        }
        if !ok {
            errmsg.extend_from_slice(b"fail to write push-options to proc-receive hook");
            code = -1;
        }
    }
    if code == 0 {
        code = read_report(&mut reader, hash, commands, &mut errmsg)?;
    }
    Ok((code, errmsg))
}

fn copy_stream(mut from: impl io::Read, to: &mut impl io::Write) -> io::Result<()> {
    let mut buffer = [0u8; 8192];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => to.write_all(&buffer[..count])?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Runs the `proc-receive` hook over the commands that matched `receive.procReceiveRefs`.
/// Returns whether it succeeded, as upstream returns zero from `run_proc_receive_hook`.
pub(super) fn run(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    config: &Config,
    commands: &mut [Command],
    push_options: &[Vec<u8>],
    client: &Client,
    diag: &mut Diagnostics<'_>,
) -> Result<bool> {
    let Some(program) = run_hooks::directory_hook(
        repository,
        config,
        directory,
        "proc-receive",
        environment,
        diag,
    )?
    else {
        diag.rp_error(b"cannot find hook 'proc-receive'")?;
        return Ok(false);
    };
    let notices = Notices::default();
    let child_env = run_hooks::child_environment(repository, config, directory, environment);
    let capture_file = if diag.use_sideband {
        Some(run_hooks::create_temporary_file(directory, ".proc-receive-stderr-")?)
    } else {
        None
    };
    let mut process = ChildProcess::new(&child_env, vec![program.into_os_string()]);
    process.base = Some(directory);
    process.stdin = Stream::Pipe;
    process.stdout = Stream::Pipe;
    process.stderr = if diag.use_sideband { Stream::Pipe } else { Stream::Inherit };
    process.clean_on_exit = true;
    process.class = Some("hook");
    process.hook = Some("proc-receive");
    let mut running = match process.start(&notices) {
        Ok(running) => running,
        Err(_) => {
            if let Some((path, _)) = capture_file {
                let _ = interrupt::finish_temporary(&path, || std::fs::remove_file(&path));
            }
            let mut sink = wire::Sink {
                out: &mut *diag.out,
                err: &mut *diag.err,
                use_sideband: diag.use_sideband,
            };
            let _ = notices.write_to(&mut sink);
            return Ok(false);
        }
    };
    let (mut stdin, mut stdout) = match (running.stdin.take(), running.stdout.take()) {
        (Some(stdin), Some(stdout)) => (stdin, stdout),
        _ => {
            running.terminate();
            let _ = running.finish();
            if let Some((path, _)) = capture_file {
                let _ = interrupt::finish_temporary(&path, || std::fs::remove_file(&path));
            }
            return Err(Error::fatal("proc-receive hook has no pipes"));
        }
    };
    let mut capture: Option<(std::path::PathBuf, Option<thread::JoinHandle<io::Result<()>>>)> =
        None;
    if let Some((path, file)) = capture_file {
        let handle = match running.stderr.take() {
            Some(mut stderr) => {
                let mut writer = file;
                match thread::Builder::new()
                    .name("proc-receive-stderr".into())
                    .spawn(move || copy_stream(&mut stderr, &mut writer))
                {
                    Ok(handle) => Some(handle),
                    Err(error) => {
                        running.terminate();
                        let _ = running.finish();
                        let _ = interrupt::finish_temporary(&path, || std::fs::remove_file(&path));
                        let reason = crate::error::errno_text(&error);
                        return Err(Error::fatal(format!(
                            "cannot start a thread to read hook output: {reason}"
                        )));
                    }
                }
            }
            None => {
                drop(file);
                None
            }
        };
        capture = Some((path, handle));
    }
    let hash = repository.format.hash;
    let result = exchange(&mut stdin, &mut stdout, hash, commands, push_options, client);
    drop(stdin);
    drop(stdout);
    let status = running.finish();
    let mut capture_path = None;
    let mut capture_error = None;
    if let Some((path, handle)) = capture {
        if let Some(handle) = handle {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => capture_error = Some(error),
                Err(_) => capture_error = Some(io::Error::other("hook stderr thread failed")),
            }
        }
        capture_path = Some(path);
    }
    let cleanup = |path: &Option<std::path::PathBuf>| {
        if let Some(path) = path {
            let _ = interrupt::finish_temporary(path, || std::fs::remove_file(path));
        }
    };
    if let Some(path) = &capture_path {
        let opened = File::open(path);
        match opened {
            Ok(mut reader) => {
                let mut sink = wire::Sink {
                    out: &mut *diag.out,
                    err: &mut *diag.err,
                    use_sideband: diag.use_sideband,
                };
                if let Err(error) = copy_stream(&mut reader, &mut sink) {
                    capture_error = Some(error);
                }
            }
            Err(error) => capture_error = Some(error),
        }
    }
    cleanup(&capture_path);
    let (mut code, mut errmsg) = result?;
    if let Some(error) = capture_error {
        return Err(Error::fatal(format!(
            "cannot read proc-receive hook output: {}",
            crate::error::errno_text(&error)
        )));
    }
    if status != 0 {
        code = -1;
    }
    if !errmsg.is_empty() {
        if errmsg.last() == Some(&b'\n') {
            errmsg.pop();
        }
        diag.rp_error(&errmsg)?;
    }
    Ok(code == 0)
}
