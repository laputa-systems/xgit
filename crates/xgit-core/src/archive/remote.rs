//! The client side of `git archive --remote`, ported from `builtin/archive.c` and `sideband.c`.

use std::io::{Read, Write as _};

use crate::connect::{self, Connection, ProtocolVersion};
use crate::environment::Environment;
use crate::error::errno_text;
use crate::oid::HashKind;
use crate::pktline::{self, Packet, ReadStatus};
use crate::repository::Repository;
use crate::transport;
use crate::url::UrlScheme;
use crate::{Error, Result};

use super::{load_archivers, match_extension, print_list, write_local, Config, ExtraOption, Request};

fn write_stdout(sink: &mut dyn std::io::Write, bytes: &[u8]) -> Result<()> {
    sink.write_all(bytes).map_err(super::map_write)
}

fn write_stderr(bytes: &[u8]) {
    let _ = std::io::stderr().lock().write_all(bytes);
}

fn write_remote_message(payload: &[u8]) {
    let mut out = Vec::new();
    let mut start = 0;
    while start < payload.len() {
        let end = payload[start..]
            .iter()
            .position(|&byte| byte == b'\n' || byte == b'\r')
            .map_or(payload.len(), |at| start + at);
        out.extend_from_slice(b"remote: ");
        out.extend_from_slice(&payload[start..end]);
        if end < payload.len() {
            out.push(payload[end]);
            start = end + 1;
        } else {
            break;
        }
    }
    write_stderr(&out);
}

fn consume_response<R: Read>(input: &mut R, hash: HashKind, sink: &mut dyn std::io::Write) -> Result<bool> {
    let mut failed = false;
    let mut packets = pktline::Reader::new(&mut *input, hash);
    packets.die_on_err = true;
    match packets.read()? {
        ReadStatus::Normal(line) if line == b"ACK" => {}
        ReadStatus::Normal(line) => {
            if let Some(reason) = line.strip_prefix(b"NACK ") {
                let mut text = b"git archive: NACK ".to_vec();
                text.extend_from_slice(reason);
                return Err(Error::fatal(text));
            }
            return Err(Error::fatal("git archive: protocol error"));
        }
        ReadStatus::Flush | ReadStatus::Eof | ReadStatus::ResponseEnd => {
            return Err(Error::fatal("git archive: expected ACK/NAK, got a flush packet"));
        }
        ReadStatus::Delim => return Err(Error::fatal("git archive: protocol error")),
    }
    match packets.read()? {
        ReadStatus::Flush => {}
        _ => return Err(Error::fatal("git archive: expected a flush")),
    }
    loop {
        match pktline::read(packets.input_mut()) {
            Ok(Packet::Data(data)) => {
                if data.is_empty() {
                    write_stderr(b"archive: protocol error: missing sideband designator\n");
                    failed = true;
                    continue;
                }
                let band = data[0];
                let payload = &data[1..];
                match band {
                    1 => write_stdout(sink, payload)?,
                    2 | 3 => write_remote_message(payload),
                    other => {
                        write_stderr(format!("archive: protocol error: bad band #{other}\n").as_bytes());
                        failed = true;
                    }
                }
            }
            Ok(Packet::Flush) => break,
            Ok(Packet::Delim | Packet::ResponseEnd) => {
                write_stderr(b"archive: protocol error: unexpected packet\n");
                failed = true;
                break;
            }
            Err(pktline::ReadError::Closed) => {
                write_stderr(b"archive: unexpected disconnect while reading sideband packet\n");
                failed = true;
                break;
            }
            Err(error) => {
                let mut text = b"archive: ".to_vec();
                text.extend_from_slice(&error.message());
                text.push(b'\n');
                write_stderr(&text);
                failed = true;
                break;
            }
        }
    }
    Ok(failed)
}

fn serve_local(
    environment: &Environment,
    repository: &Repository,
    request: Request,
    sink: &mut dyn std::io::Write,
) -> Result<()> {
    for extra in &request.extras {
        if matches!(extra, ExtraOption::File { .. }) {
            return Err(Error::fatal("options '--add-file' and '--remote' cannot be used together"));
        }
    }
    if request.list {
        if let Some(first) = request.treeish.as_deref() {
            let mut text = b"extra command line parameter '".to_vec();
            text.extend_from_slice(first);
            text.push(b'\'');
            return Err(Error::fatal(text));
        }
        return print_list(&repository.config, true, sink);
    }
    let directory = repository.work_tree.clone().unwrap_or_else(|| repository.git_dir.clone());
    write_local(environment, repository, &directory, Vec::new(), &request, sink)
}

fn argument_body(inferred: &Option<Vec<u8>>, arguments: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    if let Some(format) = inferred {
        let mut line = b"argument --format=".to_vec();
        line.extend_from_slice(format);
        line.push(b'\n');
        let _ = pktline::write(&mut body, &line);
    }
    for argument in arguments {
        let mut line = b"argument ".to_vec();
        line.extend_from_slice(argument);
        line.push(b'\n');
        let _ = pktline::write(&mut body, &line);
    }
    let _ = pktline::write_flush(&mut body);
    body
}

#[allow(clippy::too_many_arguments, reason = "the archive client and its server request")]
pub fn write_remote(
    environment: &Environment,
    config: &Config,
    repository: Option<&Repository>,
    name_hint: Option<&[u8]>,
    remote: &[u8],
    exec: Option<&[u8]>,
    arguments: Vec<Vec<u8>>,
    mut server_request: Request,
    sink: &mut dyn std::io::Write,
) -> Result<()> {
    let hash = match repository {
        Some(repository) => repository.format.hash,
        None => HashKind::Sha1,
    };
    let chosen = transport::remote_get(environment, config, repository, hash, Some(remote))?
        .ok_or_else(|| {
            let mut text = b"No such remote '".to_vec();
            text.extend_from_slice(remote);
            text.push(b'\'');
            Error::fatal(text)
        })?;
    let url = chosen.url.first().cloned().unwrap_or_default();
    let (archivers, _) = load_archivers(config)?;
    let inferred = name_hint
        .and_then(|hint| archivers.iter().find(|archiver| match_extension(hint, &archiver.name)))
        .map(|archiver| archiver.name.clone());

    if url.starts_with(b"https://") {
        return Err(Error::unsupported("https transport"));
    }
    if url.starts_with(b"http://") {
        let version = connect::client_protocol_version(environment, config)?;
        if version != ProtocolVersion::V2 {
            return Err(Error::fatal("can't connect to subservice git-upload-archive"));
        }
        let body = argument_body(&inferred, &arguments);
        let mut response = super::http::post(environment, config, &url, &body)?;
        if consume_response(&mut response, hash, sink)? {
            return Err(Error::Status(1));
        }
        let _ = sink.flush();
        return Ok(());
    }
    let parsed = connect::parse_connect_url(&url)?;
    if exec.is_none() && matches!(parsed.scheme, UrlScheme::Local | UrlScheme::File) {
        let remote_repository = connect::open_local_repository(environment, &parsed.path)?;
        if server_request.format.is_none() {
            server_request.format = inferred;
        }
        server_request.name_hint = None;
        return serve_local(environment, &remote_repository, server_request, sink);
    }
    let program = exec.unwrap_or(b"git-upload-archive").to_vec();
    let mut connection = connect::connect(environment, config, &url, &program, ProtocolVersion::V0)?;
    let body = argument_body(&inferred, &arguments);
    let stream_failed;
    {
        let Connection::Tunnel(tunnel) = &mut connection else {
            return Err(Error::unsupported("local upload-archive service"));
        };
        tunnel.write_all(&body).map_err(|error| {
            Error::fatal(format!("write failure: {}", errno_text(&error)))
        })?;
        tunnel
            .flush()
            .map_err(|error| Error::fatal(format!("write failure: {}", errno_text(&error))))?;
        stream_failed = consume_response(tunnel, hash, sink)?;
    }
    let status = match connection {
        Connection::Tunnel(tunnel) => tunnel.finish(),
        Connection::Local(_) => 0,
    };
    let failed = stream_failed || status != 0;
    if failed {
        return Err(Error::Status(1));
    }
    let _ = sink.flush();
    Ok(())
}
