//! The smart HTTP services of `http-backend.c`: `info/refs?service=...` advertisements
//! and the `git-upload-pack`/`git-receive-pack` RPCs.

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::connect::ProtocolVersion;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::odb::Notices;
use crate::receive_pack;
use crate::run_command::{ChildProcess, Stream};
use crate::repository::Repository;
use crate::upload_pack;
use crate::url;
use crate::{Error, Result};

use super::{
    Headers, Settings, content_length, forbidden, gzip, read_request, read_some, write_out,
    write_service_error,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ServiceKind {
    UploadPack,
    ReceivePack,
    UploadArchive,
}

impl ServiceKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::UploadPack => "upload-pack",
            Self::ReceivePack => "receive-pack",
            Self::UploadArchive => "upload-archive",
        }
    }

    /// `None` means enabled only for an authenticated user (`REMOTE_USER`).
    pub(super) fn default_enabled(self) -> Option<bool> {
        match self {
            Self::UploadPack => Some(true),
            Self::ReceivePack | Self::UploadArchive => None,
        }
    }

    fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"upload-pack" => Some(Self::UploadPack),
            b"receive-pack" => Some(Self::ReceivePack),
            b"upload-archive" => Some(Self::UploadArchive),
            _ => None,
        }
    }
}

fn query_parameter(environment: &Environment, wanted: &[u8]) -> Option<Vec<u8>> {
    let mut query = environment.get("QUERY_STRING").map(OsStr::as_bytes).unwrap_or_default();
    let mut found = None;
    while !query.is_empty() {
        let name = url::url_decode_parameter_name(&mut query);
        let value = url::url_decode_parameter_value(&mut query);
        if name == wanted {
            found = Some(value);
        }
    }
    found
}

fn select_service(
    service: &[u8],
    settings: &Settings,
    environment: &Environment,
) -> std::result::Result<ServiceKind, Vec<u8>> {
    let Some(name) = service.strip_prefix(b"git-") else {
        let mut text = b"Unsupported service: '".to_vec();
        text.extend_from_slice(service);
        text.push(b'\'');
        return Err(text);
    };
    let Some(kind) = ServiceKind::from_name(name) else {
        let mut text = b"Unsupported service: '".to_vec();
        text.extend_from_slice(service);
        text.push(b'\'');
        return Err(text);
    };
    if !settings.service_enabled(kind, environment) {
        let mut text = b"Service not enabled: '".to_vec();
        text.extend_from_slice(kind.name().as_bytes());
        text.push(b'\'');
        return Err(text);
    }
    Ok(kind)
}

fn add_committer(environment: &Environment) -> Environment {
    let mut service = environment.clone();
    let user = environment
        .get("REMOTE_USER")
        .map(OsStr::as_bytes)
        .filter(|user| !user.is_empty())
        .unwrap_or(b"anonymous");
    let host = environment
        .get("REMOTE_ADDR")
        .map(OsStr::as_bytes)
        .filter(|host| !host.is_empty())
        .unwrap_or(b"(none)");
    if service.get("GIT_COMMITTER_NAME").is_none() {
        service.set("GIT_COMMITTER_NAME", OsString::from_vec(user.to_vec()));
    }
    if service.get("GIT_COMMITTER_EMAIL").is_none() {
        let mut email = user.to_vec();
        email.extend_from_slice(b"@http.");
        email.extend_from_slice(host);
        service.set("GIT_COMMITTER_EMAIL", OsString::from_vec(email));
    }
    service
}

fn gzipped(environment: &Environment) -> bool {
    matches!(
        environment.get("HTTP_CONTENT_ENCODING").map(OsStr::as_bytes),
        Some(b"gzip") | Some(b"x-gzip")
    )
}

pub(super) fn get_info_refs(
    repository: Repository,
    environment: &Environment,
    settings: &Settings,
    directory: &Path,
    headers: &mut Headers,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    headers.nocache();
    let Some(service_name) = query_parameter(environment, b"service") else {
        super::dumb::get_info_refs_dumb(&repository, environment, settings, headers, out, err)?;
        return Ok(0);
    };
    let kind = match select_service(&service_name, settings, environment) {
        Ok(kind) => kind,
        Err(text) => {
            forbidden(headers, out, err, &text)?;
            return Ok(0);
        }
    };
    if kind == ServiceKind::UploadArchive {
        return Err(Error::unsupported("the upload-archive service over HTTP"));
    }
    let mut content_type = b"application/x-git-".to_vec();
    content_type.extend_from_slice(kind.name().as_bytes());
    content_type.extend_from_slice(b"-advertisement");
    headers.string("Content-Type", &content_type);
    headers.end(out)?;
    if upload_pack::server_protocol_version(environment) != ProtocolVersion::V2 {
        let mut banner = b"# service=git-".to_vec();
        banner.extend_from_slice(kind.name().as_bytes());
        upload_pack::packet_line(out, &banner)?;
        upload_pack::flush(out)?;
    }
    run_service(
        kind,
        repository,
        environment,
        directory,
        ServiceMode::AdvertiseRefs,
        settings,
        None,
        out,
        err,
        None,
    )
}

pub(super) fn service_rpc(
    service_name: &[u8],
    repository: Repository,
    environment: &Environment,
    settings: &Settings,
    directory: &Path,
    input: std::fs::File,
    headers: &mut Headers,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
    program: Option<&Path>,
) -> Result<u8> {
    let kind = match select_service(service_name, settings, environment) {
        Ok(kind) => kind,
        Err(text) => {
            forbidden(headers, out, err, &text)?;
            return Ok(0);
        }
    };
    if kind == ServiceKind::UploadArchive && program.is_none() {
        return Err(Error::unsupported("the upload-archive service over HTTP"));
    }
    let mut accepted = b"application/x-git-".to_vec();
    accepted.extend_from_slice(kind.name().as_bytes());
    accepted.extend_from_slice(b"-request");
    let actual = environment.get("CONTENT_TYPE").map(OsStr::as_bytes).unwrap_or_default();
    if actual != accepted.as_slice() {
        let mut body = b"Expected POST with Content-Type '".to_vec();
        body.extend_from_slice(&accepted);
        body.extend_from_slice(b"', but received '");
        body.extend_from_slice(actual);
        body.extend_from_slice(b"' instead.\n");
        if body.len() >= 1024 {
            return Err(Error::fatal("protocol error: impossibly long line"));
        }
        headers.status(415, "Unsupported Media Type");
        headers.nocache();
        headers.end(out)?;
        write_out(out, &body)?;
        return Ok(0);
    }
    headers.nocache();
    let mut result_type = b"application/x-git-".to_vec();
    result_type.extend_from_slice(kind.name().as_bytes());
    result_type.extend_from_slice(b"-result");
    headers.string("Content-Type", &result_type);
    headers.end(out)?;
    run_service(
        kind,
        repository,
        environment,
        directory,
        ServiceMode::Rpc,
        settings,
        Some(input),
        out,
        err,
        program,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceMode {
    AdvertiseRefs,
    Rpc,
}

fn finish_service(result: Result<()>, err: &mut dyn std::io::Write) -> Result<u8> {
    match result {
        Ok(()) => Ok(0),
        Err(error) => {
            write_service_error(err, &error);
            Ok(1)
        }
    }
}

fn pipe_error(error: std::io::Error) -> Error {
    Error::fatal(format!("unable to create pipe: {}", errno_text(&error)))
}

fn write_to_child(writer: &mut dyn std::io::Write, chunk: &[u8], program: &str) -> Result<()> {
    writer
        .write_all(chunk)
        .map_err(|_| Error::fatal(format!("unable to write to '{program}'")))
}

fn feed_eof(input: &mut std::fs::File, writer: &mut dyn std::io::Write, program: &str) -> Result<()> {
    let mut buffer = [0u8; 8192];
    loop {
        let amount = match read_some(input, &mut buffer) {
            Ok(0) => return Ok(()),
            Ok(amount) => amount,
            Err(error) => return Err(Error::fatal(format!("error reading request body: {}", errno_text(&error)))),
        };
        write_to_child(writer, &buffer[..amount], program)?;
    }
}

fn feed_fixed(input: &mut std::fs::File, writer: &mut dyn std::io::Write, mut remaining: u64, program: &str) -> Result<()> {
    let mut buffer = [0u8; 8192];
    while remaining > 0 {
        let want = remaining.min(buffer.len() as u64) as usize;
        let amount = match read_some(input, &mut buffer[..want]) {
            Ok(0) => break,
            Ok(amount) => amount,
            Err(error) => return Err(Error::fatal(format!("Reading request failed: {}", errno_text(&error)))),
        };
        write_to_child(writer, &buffer[..amount], program)?;
        remaining -= amount as u64;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_service(
    kind: ServiceKind,
    repository: Repository,
    environment: &Environment,
    directory: &Path,
    mode: ServiceMode,
    settings: &Settings,
    input: Option<std::fs::File>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
    program: Option<&Path>,
) -> Result<u8> {
    let request_length = content_length(environment)?;
    let service_environment = add_committer(environment);
    match mode {
        ServiceMode::AdvertiseRefs => match kind {
            ServiceKind::UploadPack => {
                let options = upload_pack::Options { advertise_refs: true, ..upload_pack::Options::default() };
                let mut empty = std::io::empty();
                let result = upload_pack::run(repository, &service_environment, directory, &mut empty, out, &options);
                finish_service(result, err)
            }
            ServiceKind::ReceivePack => {
                let options = receive_pack::Options { advertise_refs: true, ..receive_pack::Options::default() };
                let input = std::fs::File::open("/dev/null").map_err(|error| Error::fatal(format!("cannot open /dev/null: {}", errno_text(&error))))?;
                let result = receive_pack::run(&repository, &service_environment, directory, input, out, err, &options);
                finish_service(result, err)
            }
            ServiceKind::UploadArchive => Err(Error::unsupported("the upload-archive service over HTTP")),
        },
        ServiceMode::Rpc => match kind {
            ServiceKind::UploadPack => {
                let mut input = input.ok_or_else(|| Error::fatal("missing request body"))?;
                let request = read_request(&mut input, request_length, settings.max_request_buffer)?;
                let body = if gzipped(environment) { gzip::inflate_all(&request)? } else { request };
                let options = upload_pack::Options { stateless_rpc: true, ..upload_pack::Options::default() };
                let mut reader: &[u8] = &body;
                let result = upload_pack::run(repository, &service_environment, directory, &mut reader, out, &options);
                finish_service(result, err)
            }
            ServiceKind::ReceivePack => {
                let options = receive_pack::Options { stateless_rpc: true, ..receive_pack::Options::default() };
                if !gzipped(environment) && request_length < 0 {
                    let input = input.ok_or_else(|| Error::fatal("missing request body"))?;
                    let result = receive_pack::run(&repository, &service_environment, directory, input, out, err, &options);
                    return finish_service(result, err);
                }
                let input = input.ok_or_else(|| Error::fatal("missing request body"))?;
                let (reader, mut writer) = UnixStream::pair().map_err(pipe_error)?;
                let file = std::fs::File::from(std::os::fd::OwnedFd::from(reader));
                let compressed = gzipped(environment);
                let program = kind.name();
                let feeder = std::thread::Builder::new()
                    .name("http-backend-feeder".into())
                    .spawn(move || -> Result<()> {
                        let mut input = input;
                        if compressed {
                            let limit = (request_length >= 0).then_some(request_length as u64);
                            gzip::inflate_stream(&mut input, limit, &mut |chunk| {
                                write_to_child(&mut writer, chunk, program)
                            })
                        } else {
                            feed_fixed(&mut input, &mut writer, request_length as u64, program)
                        }
                    })
                    .map_err(|error| Error::fatal(format!("unable to start feeder: {}", errno_text(&error))))?;
                let result = receive_pack::run(&repository, &service_environment, directory, file, out, err, &options);
                let fed = match feeder.join() {
                    Ok(result) => result,
                    Err(_) => Err(Error::fatal("the request feeder failed")),
                };
                fed?;
                finish_service(result, err)
            }
            ServiceKind::UploadArchive => {
                let program = program.ok_or_else(|| Error::unsupported("the upload-archive service over HTTP"))?;
                let input = input.ok_or_else(|| Error::fatal("missing request body"))?;
                run_upload_archive(program, &service_environment, directory, input, request_length, out, err)
            }
        },
    }
}

fn feed_archive_request(
    mut input: std::fs::File,
    mut stdin: std::process::ChildStdin,
    compressed: bool,
    request_length: i64,
) -> Result<()> {
    if compressed {
        let limit = (request_length >= 0).then_some(request_length as u64);
        gzip::inflate_stream(&mut input, limit, &mut |chunk| write_to_child(&mut stdin, chunk, "upload-archive"))
    } else if request_length >= 0 {
        feed_fixed(&mut input, &mut stdin, request_length as u64, "upload-archive")
    } else {
        feed_eof(&mut input, &mut stdin, "upload-archive")
    }
}

fn run_upload_archive(
    program: &Path,
    environment: &Environment,
    directory: &Path,
    input: std::fs::File,
    request_length: i64,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> Result<u8> {
    let arguments = vec![
        program.as_os_str().to_os_string(),
        OsString::from("upload-archive"),
        OsString::from("."),
    ];
    let mut child = ChildProcess::new(environment, arguments);
    child.directory = Some(directory);
    child.stdin = Stream::Pipe;
    child.stdout = Stream::Pipe;
    child.stderr = Stream::Pipe;
    child.clean_on_exit = true;
    child.class = Some("http-backend");
    let notices = Notices::default();
    let mut running = match child.start(&notices) {
        Ok(running) => running,
        Err(_) => {
            let _ = notices.write_to(err);
            return Ok(1);
        }
    };
    let stdin = running.stdin.take().ok_or_else(|| Error::fatal("upload-archive has no input pipe"))?;
    let mut stdout = running.stdout.take().ok_or_else(|| Error::fatal("upload-archive has no output pipe"))?;
    let mut stderr = running.stderr.take().ok_or_else(|| Error::fatal("upload-archive has no error pipe"))?;
    let compressed = gzipped(environment);
    let feeder = std::thread::Builder::new()
        .name("http-backend-feeder".into())
        .spawn(move || feed_archive_request(input, stdin, compressed, request_length))
        .map_err(|error| Error::fatal(format!("unable to start feeder: {}", errno_text(&error))))?;
    let mut read_result = Ok(());
    let mut buffer = [0u8; 8192];
    loop {
        match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(amount) => {
                if let Err(error) = write_out(out, &buffer[..amount]) {
                    read_result = Err(error);
                    break;
                }
            }
            Err(error) => {
                read_result = Err(Error::fatal(format!("read error on upload-archive: {}", errno_text(&error))));
                break;
            }
        }
    }
    drop(stdout);
    loop {
        match stderr.read(&mut buffer) {
            Ok(0) => break,
            Ok(amount) => {
                let _ = err.write_all(&buffer[..amount]);
            }
            Err(_) => break,
        }
    }
    drop(stderr);
    let status = running.finish();
    let _ = notices.write_to(err);
    let fed = match feeder.join() {
        Ok(result) => result,
        Err(_) => Err(Error::fatal("the request feeder failed")),
    };
    read_result?;
    fed?;
    Ok(if status == 0 { 0 } else { 1 })
}
