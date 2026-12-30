//! Reading the client's commands and writing what goes back: packets, sideband and diagnostics.
//! Ported from `read_head_info`, `report_message` and `send_sideband` of upstream
//! `builtin/receive-pack.c` and `sideband.c`.

use std::fs::File;
use std::io::{self, Read as _, Write};

use crate::error::errno_text;
use crate::oid::{HashKind, Oid};
use crate::pktline;
use crate::{Error, Result, trace2};

use super::config::Settings;
use super::{Client, Command, ReportVersion};

/// The most data one sideband packet carries, beside its band byte.
const SIDEBAND_CHUNK: usize = pktline::MAX_DATA - 1;

pub(super) fn concat(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

pub(super) fn write_all(stream: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    stream.write_all(bytes).map_err(write_failure)
}

pub(super) fn write_failure(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::BrokenPipe {
        return Error::ClosedOutput;
    }
    Error::fatal(format!("write failure: {}", errno_text(&error)))
}

pub(super) fn packet(out: &mut dyn Write, data: &[u8]) -> Result<()> {
    let mut handle = out;
    pktline::write(&mut handle, data).map_err(|error| Error::fatal(error.message()))
}

pub(super) fn flush(out: &mut dyn Write) -> Result<()> {
    let mut handle = out;
    pktline::write_flush(&mut handle).map_err(write_failure)
}

pub(super) fn sideband(out: &mut dyn Write, band: u8, data: &[u8]) -> Result<()> {
    for chunk in data.chunks(SIDEBAND_CHUNK) {
        let mut packet_bytes = Vec::with_capacity(chunk.len() + 1);
        packet_bytes.push(band);
        packet_bytes.extend_from_slice(chunk);
        packet(out, &packet_bytes)?;
    }
    Ok(())
}

/// A writer that sends whatever the unpackers report to the client's sideband or to standard
/// error, as upstream's `copy_to_sideband` does for a child's standard error.
pub(super) struct Sink<'a> {
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    pub use_sideband: bool,
}

impl Write for Sink<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        if self.use_sideband {
            sideband(self.out, 2, data).map_err(|error| io::Error::other(format!("{error:?}")))?;
        } else {
            self.err.write_all(data)?;
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush().and_then(|()| self.err.flush())
    }
}

/// Where the diagnostics of this command go. Upstream `report_message`: `error:` and `warning:`
/// lines of receive-pack itself go to Band 2 when the client asked for side-band-64k, while
/// `error()` calls of the library go to the process's real standard error.
pub(super) struct Diagnostics<'a> {
    pub out: &'a mut dyn Write,
    pub err: &'a mut dyn Write,
    pub use_sideband: bool,
}

impl Diagnostics<'_> {
    pub fn report(&mut self, prefix: &'static [u8], text: &[u8]) -> Result<()> {
        let mut line = Vec::with_capacity(prefix.len() + text.len() + 1);
        line.extend_from_slice(prefix);
        line.extend_from_slice(text);
        line.push(b'\n');
        if self.use_sideband {
            sideband(self.out, 2, &line)
        } else {
            write_all(self.err, &line)
        }
    }

    pub fn rp_error(&mut self, text: &[u8]) -> Result<()> {
        self.report(b"error: ", text)
    }

    pub fn rp_warning(&mut self, text: &[u8]) -> Result<()> {
        self.report(b"warning: ", text)
    }

    /// Upstream `error()`, which does not go through the sideband.
    pub fn error(&mut self, text: &[u8]) -> Result<()> {
        let line = concat(&[b"error: ", text, b"\n"]);
        write_all(self.err, &line)
    }

    pub fn write_report(&mut self, report: &[u8]) -> Result<()> {
        if self.use_sideband {
            sideband(self.out, 1, report)?;
        } else {
            write_all(self.out, report)?;
        }
        self.out.flush().map_err(write_failure)
    }
}

/// Reads one packet as a line of the protocol. `None` for any end marker or end of input.
fn next_line(input: &mut File) -> Result<Option<Vec<u8>>> {
    match pktline::read(input) {
        Ok(pktline::Packet::Data(mut data)) => {
            if data.last() == Some(&b'\n') {
                data.pop();
            }
            if data.starts_with(b"ERR ") {
                return Err(Error::fatal(concat(&[b"remote error: ", &data[4..]])));
            }
            Ok(Some(data))
        }
        Ok(pktline::Packet::Flush | pktline::Packet::Delim | pktline::Packet::ResponseEnd) => Ok(None),
        Err(pktline::ReadError::Closed) => Err(Error::fatal("the remote end hung up unexpectedly")),
        Err(error) => Err(Error::fatal(error.message())),
    }
}

pub(super) fn read_head_info(
    input: &mut File,
    hash: HashKind,
    settings: &Settings,
    client: &mut Client,
) -> Result<(Vec<Command>, Vec<Oid>, Vec<u8>)> {
    let mut commands = Vec::new();
    let mut shallow = Vec::new();
    let mut push_cert = Vec::new();
    while let Some(line) = next_line(input)? {
        if line.starts_with(b"shallow ") && line.len() > 8 {
            let Some(oid) = Oid::from_hex(hash, &line[8..]) else {
                return Err(Error::fatal(concat(&[
                    b"protocol error: expected shallow sha, got '",
                    &line[8..],
                    b"'",
                ])));
            };
            shallow.push(oid);
            continue;
        }
        let nul = line.iter().position(|&byte| byte == 0);
        if let Some(nul) = nul {
            let features = &line[nul + 1..];
            read_features(features, hash, settings, client)?;
        }
        let content = &line[..nul.unwrap_or(line.len())];
        if content == b"push-cert" {
            let mut true_flush = false;
            loop {
                match pktline::read(input) {
                    Ok(pktline::Packet::Data(data)) => {
                        if data.starts_with(b"ERR ") {
                            return Err(Error::fatal(concat(&[b"remote error: ", &data[4..]])));
                        }
                        if data == b"push-cert-end\n" {
                            break;
                        }
                        push_cert.extend_from_slice(&data);
                    }
                    Ok(pktline::Packet::Flush) => {
                        true_flush = true;
                        break;
                    }
                    Ok(_) | Err(pktline::ReadError::Closed) => {
                        return Err(Error::fatal("protocol error: got an unexpected packet"));
                    }
                    Err(error) => return Err(Error::fatal(error.message())),
                }
            }
            if true_flush {
                break;
            }
            continue;
        }
        commands.push(parse_command(content, hash)?);
    }
    if !push_cert.is_empty() {
        queue_commands_from_cert(&mut commands, &push_cert, hash)?;
    }
    Ok((commands, shallow, push_cert))
}

fn queue_commands_from_cert(
    commands: &mut Vec<Command>,
    push_cert: &[u8],
    hash: HashKind,
) -> Result<()> {
    if !commands.is_empty() {
        return Err(Error::fatal("protocol error: got both push certificate and unsigned commands"));
    }
    let Some(blank) = push_cert.windows(2).position(|window| window == b"\n\n") else {
        let shown = &push_cert[..push_cert.len().min(100)];
        return Err(Error::fatal(concat(&[b"malformed push certificate ", shown])));
    };
    let mut at = blank + 2;
    let end = crate::gpg::parse_signed_buffer(push_cert);
    while at < end {
        let eol = push_cert[at..end].iter().position(|&byte| byte == b'\n').map(|offset| at + offset);
        let stop = eol.unwrap_or(end);
        commands.push(parse_command(&push_cert[at..stop], hash)?);
        at = match eol {
            Some(eol) => eol + 1,
            None => end,
        };
    }
    Ok(())
}

fn parse_command(content: &[u8], hash: HashKind) -> Result<Command> {
    let bad = || {
        Error::fatal(concat(&[b"protocol error: expected old/new/ref, got '", content, b"'"]))
    };
    let width = hash.hex_len();
    if content.len() < width * 2 + 2 {
        return Err(bad());
    }
    let old_oid = Oid::from_hex(hash, &content[..width]).ok_or_else(bad)?;
    if content[width] != b' ' {
        return Err(bad());
    }
    let new_start = width + 1;
    let new_oid = Oid::from_hex(hash, &content[new_start..new_start + width]).ok_or_else(bad)?;
    if content[new_start + width] != b' ' {
        return Err(bad());
    }
    let ref_name = content[new_start + width + 1..].to_vec();
    Ok(Command {
        index: 0,
        old_oid,
        new_oid,
        ref_name,
        error_string: None,
        skip_update: false,
        did_not_exist: false,
        proc_receive: Default::default(),
        report: Vec::new(),
    })
}

fn token_is(token: &[u8], key: &[u8]) -> bool {
    token == key || (token.len() > key.len() && token.starts_with(key) && token[key.len()] == b'=')
}

fn requested(features: &[u8], key: &[u8]) -> bool {
    features.split(|&byte| byte == b' ').any(|token| token_is(token, key))
}

fn feature_value<'a>(features: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    for token in features.split(|&byte| byte == b' ') {
        if token == key {
            return None;
        }
        if token.len() > key.len() && token.starts_with(key) && token[key.len()] == b'=' {
            return Some(&token[key.len() + 1..]);
        }
    }
    None
}

fn read_features(
    features: &[u8],
    hash: HashKind,
    settings: &Settings,
    client: &mut Client,
) -> Result<()> {
    if requested(features, b"report-status") {
        client.version = ReportVersion::V0;
    }
    if requested(features, b"report-status-v2") {
        client.version = ReportVersion::V2;
    }
    if requested(features, b"side-band-64k") {
        client.use_sideband = true;
    }
    if requested(features, b"quiet") {
        client.quiet = true;
    }
    if settings.advertise_atomic_push && requested(features, b"atomic") {
        client.use_atomic = true;
    }
    if settings.advertise_push_options && requested(features, b"push-options") {
        client.use_push_options = true;
    }
    let format = feature_value(features, b"object-format").unwrap_or(b"sha1");
    let name = hash.name().as_bytes();
    if format.len() > name.len() || name[..format.len()] != *format {
        return Err(Error::fatal(concat(&[
            b"error: unsupported object format '",
            format,
            b"'",
        ])));
    }
    if let Some(session) = feature_value(features, b"session-id") {
        trace2::data("transfer", None, "client-sid", session);
    }
    Ok(())
}

pub(super) fn read_push_options(input: &mut File) -> Result<Vec<Vec<u8>>> {
    let mut options = Vec::new();
    while let Some(line) = next_line(input)? {
        options.push(line);
    }
    Ok(options)
}

pub(super) fn read_twelve(input: &mut File) -> Result<Vec<u8>> {
    let mut header = [0u8; 12];
    let mut read = 0;
    while read < header.len() {
        match input.read(&mut header[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(Error::fatal(format!("read error: {}", errno_text(&error)))),
        }
    }
    Ok(header[..read].to_vec())
}

pub(super) fn parse_pack_header(header: &[u8]) -> std::result::Result<u32, &'static [u8]> {
    if header.len() < 12 {
        return Err(b"eof before pack header was fully read");
    }
    if &header[..4] != b"PACK" {
        return Err(b"protocol error (pack signature mismatch detected)");
    }
    let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if !matches!(version, 2 | 3) {
        return Err(b"protocol error (pack version unsupported)");
    }
    Ok(u32::from_be_bytes([header[8], header[9], header[10], header[11]]))
}
