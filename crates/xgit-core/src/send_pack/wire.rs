//! The push wire protocol: the receive-pack advertisement, the ref commands, the pack and
//! the status report. Ported from upstream `connect.c` (`discover_version`,
//! `get_remote_heads`) and `send-pack.c`.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::{self, Cursor, Read, Write};
use std::path::Path;

use crate::color::{self, ColorBool};
use crate::config::Config;
use crate::date;
use crate::connect::{ProtocolVersion, Tunnel};
use crate::transport::{RemoteHelper, StdioStream};
use crate::environment::Environment;
use crate::gpg::{self, SigningKey};
use crate::odb::{Notices, Odb, ReadError};
use crate::oid::{HashKind, Oid};
use crate::pktline;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Stream};
use crate::error::message;
use crate::{Error, Result};

use super::{put, warning_line, Args, PushReport, Ref, RefStatus};

fn object_exists(odb: &Odb, oid: &Oid) -> Result<bool> {
    match odb.exists(oid) {
        Ok(exists) => Ok(exists),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

fn io_failure(action: &str, error: &io::Error) -> Error {
    Error::fatal(format!("{action}: {}", crate::error::errno_text(error)))
}

#[allow(clippy::too_many_arguments)]
fn send_pack_data(
    out: &mut dyn Write,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    refs: &[Ref],
    extra_have: &[Oid],
    shallow_oids: &[Oid],
    use_thin_pack: bool,
    use_ofs_delta: bool,
    disable_bitmaps: bool,
    args: &Args,
    _err: &mut dyn Write,
) -> Result<()> {
    let mut input = Vec::new();
    let mut wants = HashSet::new();
    for reference in refs {
        if !reference.new_oid.is_null() && wants.insert(reference.new_oid) {
            input.extend_from_slice(reference.new_oid.to_string().as_bytes());
            input.push(b'\n');
        }
    }
    input.extend_from_slice(b"--not\n");
    let mut haves = HashSet::new();
    let mut append_have = |oid: Oid, input: &mut Vec<u8>| -> Result<()> {
        if oid.is_null() || !haves.insert(oid) || !object_exists(odb, &oid)? {
            return Ok(());
        }
        input.extend_from_slice(oid.to_string().as_bytes());
        input.push(b'\n');
        Ok(())
    };
    for oid in extra_have {
        append_have(*oid, &mut input)?;
    }
    for reference in refs {
        append_have(reference.old_oid, &mut input)?;
    }
    input.push(b'\n');
    let mut child_environment = environment.clone();
    let program = crate::transport::git_program(&mut child_environment);
    let mut arguments: Vec<OsString> = vec![
        program,
        OsString::from("pack-objects"),
        OsString::from("--revs"),
        OsString::from("--stdout"),
    ];
    if use_thin_pack {
        arguments.push(OsString::from("--thin"));
    }
    if !shallow_oids.is_empty() {
        arguments.push(OsString::from("--shallow"));
    }
    if use_ofs_delta {
        arguments.push(OsString::from("--delta-base-offset"));
    }
    if disable_bitmaps {
        arguments.push(OsString::from("--no-use-bitmap-index"));
    }
    if args.progress {
        arguments.push(OsString::from("--all-progress"));
    } else {
        arguments.push(OsString::from("--quiet"));
    }
    let mut process = ChildProcess::new(&child_environment, arguments);
    process.directory = Some(directory);
    process.stdin = Stream::Pipe;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Inherit;
    process.class = Some("pack-objects");
    let notices = Notices::default();
    let mut running = process.start(&notices).map_err(|error| {
        let _ = notices.write_to(&mut io::stderr().lock());
        io_failure("cannot run pack-objects", &error)
    })?;
    let mut child_in = running.stdin.take();
    let mut child_out = running.stdout.take();
    let write_result = std::thread::scope(|scope| -> Result<()> {
        let writer = std::thread::Builder::new().spawn_scoped(scope, move || {
            if let Some(stdin) = &mut child_in {
                let _ = stdin.write_all(&input);
            }
        });
        let mut buffer = vec![0u8; 65536];
        if let Some(stdout) = &mut child_out {
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => out
                        .write_all(&buffer[..count])
                        .map_err(|error| io_failure("write failure", &error))?,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(io_failure("read error", &error)),
                }
            }
        }
        let joined = writer.map_err(|error| Error::fatal(format!("pack-objects thread: {error}")));
        joined?.join().map_err(|_| Error::fatal("pack-objects writer failed"))?;
        Ok(())
    });
    let status = running.finish();
    write_result?;
    if status != 0 {
        return Err(Error::fatal("git pack-objects failed"));
    }
    Ok(())
}

pub trait WireStream: Read + Write {
    fn half_close(&mut self);
}

impl WireStream for Tunnel {
    fn half_close(&mut self) {
        self.close_write();
    }
}

impl WireStream for RemoteHelper {
    fn half_close(&mut self) {
        self.close_write();
    }
}

impl WireStream for StdioStream {
    fn half_close(&mut self) {}
}

impl<T: WireStream + ?Sized> WireStream for &mut T {
    fn half_close(&mut self) {
        (**self).half_close();
    }
}

pub struct Advertised {
    pub refs: Vec<Ref>,
    pub extra_have: Vec<Oid>,
    pub capabilities: Vec<u8>,
}

fn initial_contact(unexpected: bool) -> Error {
    if unexpected {
        return Error::fatal("the remote end hung up upon initial contact");
    }
    Error::fatal(
        "Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.",
    )
}

fn feature_tokens(caps: &[u8]) -> impl Iterator<Item = &[u8]> {
    caps.split(|&byte| byte == b' ' || byte == b'\t' || byte == b'\n')
        .filter(|token| !token.is_empty())
}

pub fn server_supports(caps: &[u8], feature: &[u8]) -> bool {
    feature_tokens(caps).any(|token| {
        token == feature
            || (token.len() > feature.len()
                && token.starts_with(feature)
                && token[feature.len()] == b'=')
    })
}

fn feature_value<'a>(caps: &'a [u8], feature: &[u8]) -> Option<&'a [u8]> {
    feature_tokens(caps).find_map(|token| {
        token.strip_prefix(feature).and_then(|rest| rest.strip_prefix(b"="))
    })
}

fn update_hash_from_caps(caps: &[u8], hash: &mut HashKind) {
    match feature_value(caps, b"object-format") {
        Some(value) => {
            if let Some(kind) = HashKind::from_name(value) {
                *hash = kind;
            }
        }
        None => *hash = HashKind::Sha1,
    }
}

fn split_capabilities(line: &[u8]) -> (&[u8], Option<&[u8]>) {
    match line.iter().position(|&byte| byte == 0) {
        Some(nul) => (&line[..nul], Some(&line[nul + 1..])),
        None => (line, None),
    }
}

fn parse_oid_ref(line: &[u8], hash: HashKind) -> Option<(Oid, &[u8])> {
    let hex_len = hash.hex_len();
    if line.len() <= hex_len || line[hex_len] != b' ' {
        return None;
    }
    let oid = Oid::from_hex(hash, &line[..hex_len])?;
    Some((oid, &line[hex_len + 1..]))
}

fn is_dummy_ref(line: &[u8], hash: HashKind) -> bool {
    let Some((oid, name)) = parse_oid_ref(line, hash) else { return false };
    oid.is_null() && name == b"capabilities^{}"
}

fn process_shallow(line: &[u8], hash: HashKind, shallow: &mut Vec<Oid>) -> Result<bool> {
    let Some(rest) = line.strip_prefix(b"shallow ") else { return Ok(false) };
    let hex_len = hash.hex_len();
    let Some(oid) = rest.get(..hex_len).and_then(|hex| Oid::from_hex(hash, hex)) else {
        return Err(Error::Fatal(message([
            &"protocol error: expected shallow sha-1, got '" as _,
            &rest as _,
            &"'" as _,
        ])));
    };
    if rest.len() > hex_len && rest[hex_len] != 0 {
        return Err(Error::Fatal(message([
            &"protocol error: expected shallow sha-1, got '" as _,
            &rest as _,
            &"'" as _,
        ])));
    }
    shallow.push(oid);
    Ok(true)
}

pub fn advertisement<R: Read>(tunnel: &mut R, repository_hash: HashKind) -> Result<Advertised> {
    let mut reader = pktline::Reader::new(&mut *tunnel, HashKind::Sha1);
    reader.die_on_err = true;
    let version = match reader.peek()? {
        pktline::ReadStatus::Eof => return Err(initial_contact(false)),
        pktline::ReadStatus::Flush
        | pktline::ReadStatus::Delim
        | pktline::ReadStatus::ResponseEnd => ProtocolVersion::V0,
        pktline::ReadStatus::Normal(line) => match line.strip_prefix(b"version ") {
            Some(b"1") => ProtocolVersion::V1,
            Some(b"2") => ProtocolVersion::V2,
            Some(b"0") => return Err(Error::fatal("protocol error: server explicitly said version 0")),
            Some(_) => return Err(Error::fatal("server is speaking an unknown protocol")),
            None => ProtocolVersion::V0,
        },
    };
    match version {
        ProtocolVersion::V2 => return Err(Error::fatal("support for protocol v2 not implemented yet")),
        ProtocolVersion::V1 => {
            let _ = reader.read()?;
        }
        ProtocolVersion::V0 => {}
    }
    crate::trace2::data_integer("transfer", None, "negotiated-version", i64::from(version.number()));
    let mut hash = repository_hash;
    let mut reader_hash = HashKind::Sha1;
    reader.hash = reader_hash;
    let mut refs = Vec::new();
    let mut extra_have = Vec::new();
    let mut shallow = Vec::new();
    let mut capabilities = Vec::new();
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        First,
        Ref,
        Shallow,
    }
    let mut state = State::First;
    loop {
        let line = match reader.read()? {
            pktline::ReadStatus::Eof => return Err(initial_contact(true)),
            pktline::ReadStatus::Flush => break,
            pktline::ReadStatus::Delim | pktline::ReadStatus::ResponseEnd => {
                return Err(Error::fatal("invalid packet"));
            }
            pktline::ReadStatus::Normal(line) => line,
        };
        if state == State::First {
            let (content, caps) = split_capabilities(&line);
            if let Some(caps) = caps {
                capabilities = caps.to_vec();
                update_hash_from_caps(caps, &mut hash);
                reader_hash = hash;
                reader.hash = reader_hash;
            } else {
                hash = HashKind::Sha1;
                reader_hash = hash;
                reader.hash = reader_hash;
            }
            let content = &line[..content.len()];
            if is_dummy_ref(content, hash) {
                state = State::Shallow;
                continue;
            }
            state = State::Ref;
            if process_ref(content, &line, hash, &mut refs, &mut extra_have, false)? {
                continue;
            }
            state = State::Shallow;
            if process_shallow(content, hash, &mut shallow)? {
                continue;
            }
            return Err(Error::Fatal(message([
                &"protocol error: unexpected '" as _,
                &line as _,
                &"'" as _,
            ])));
        }
        let (content, _) = split_capabilities(&line);
        match state {
            State::Ref => {
                if process_ref(content, &line, hash, &mut refs, &mut extra_have, true)? {
                    continue;
                }
                state = State::Shallow;
                if process_shallow(content, hash, &mut shallow)? {
                    continue;
                }
                return Err(Error::Fatal(message([
                    &"protocol error: unexpected '" as _,
                    &line as _,
                    &"'" as _,
                ])));
            }
            State::Shallow => {
                if process_shallow(content, hash, &mut shallow)? {
                    continue;
                }
                return Err(Error::Fatal(message([
                    &"protocol error: unexpected '" as _,
                    &line as _,
                    &"'" as _,
                ])));
            }
            State::First => {}
        }
    }
    let _ = shallow;
    let _ = hash;
    if let Some(sid) = feature_value(&capabilities, b"session-id") {
        crate::trace2::data("transfer", None, "server-sid", sid);
    }
    Ok(Advertised { refs, extra_have, capabilities })
}

fn process_ref(
    content: &[u8],
    full_line: &[u8],
    hash: HashKind,
    refs: &mut Vec<Ref>,
    extra_have: &mut Vec<Oid>,
    check_caps: bool,
) -> Result<bool> {
    let Some((oid, name)) = parse_oid_ref(content, hash) else { return Ok(false) };
    if name == b".have" {
        extra_have.push(oid);
    } else if name == b"capabilities^{}" {
        return Err(Error::fatal("protocol error: unexpected capabilities^{}"));
    } else if super::check_ref_normal(name) {
        refs.push(Ref::with_old(hash, name.to_vec(), oid));
    }
    if check_caps && let Some(nul) = full_line.iter().position(|&byte| byte == 0) {
        let shown = &full_line[nul + 1..];
        warning_line(&mut std::io::stderr().lock(), &message([
            &"ignoring capabilities after first line '" as _,
            &shown as _,
            &"'" as _,
        ]))?;
    }
    Ok(true)
}

fn packet(out: &mut Vec<u8>, data: &[u8]) -> Result<()> {
    pktline::write(out, data).map_err(|error| Error::fatal(error.message()))
}

fn flush(out: &mut Vec<u8>) -> Result<()> {
    pktline::write_flush(out).map_err(|error| Error::fatal(format!("write failure: {error}")))
}

struct SidebandDisplay {
    colored: bool,
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    reset: Vec<u8>,
    /// `(keyword, color)` in upstream's order: hint, warning, success, error.
    keywords: Vec<(Vec<u8>, Vec<u8>)>,
}

fn final_color_bool(config: &Config, key: &[u8]) -> Result<Option<ColorBool>> {
    let mut chosen = None;
    for entry in config.entries() {
        if entry.key == key {
            chosen = Some(ColorBool::from_entry(entry)?);
        }
    }
    Ok(chosen)
}

impl SidebandDisplay {
    fn new(config: &Config, environment: &Environment) -> Result<Self> {
        let when = match final_color_bool(config, b"color.remote")? {
            Some(when) => when,
            None => match final_color_bool(config, b"color.ui")? {
                Some(when) => when,
                None => ColorBool::Auto,
            },
        };
        let colored = when.wants_color(environment, std::io::IsTerminal::is_terminal(&std::io::stderr()))?;
        let mut keywords: Vec<(Vec<u8>, Vec<u8>)> = vec![
            (b"hint".to_vec(), color::parse(b"yellow").unwrap_or_default()),
            (b"warning".to_vec(), color::parse(b"bold yellow").unwrap_or_default()),
            (b"success".to_vec(), color::parse(b"bold green").unwrap_or_default()),
            (b"error".to_vec(), color::parse(b"bold red").unwrap_or_default()),
        ];
        for (keyword, value) in &mut keywords {
            let mut key = b"color.remote.".to_vec();
            key.extend_from_slice(keyword);
            let mut chosen: Option<&[u8]> = None;
            for entry in config.entries() {
                if entry.key == key {
                    chosen = Some(entry.string()?);
                }
            }
            if let Some(value_bytes) = chosen
                && let Some(parsed) = color::parse(value_bytes)
            {
                *value = parsed;
            }
        }
        let tty = std::io::IsTerminal::is_terminal(&std::io::stderr())
            && environment.get("TERM").is_none_or(|term| term != OsStr::new("dumb"));
        let (prefix, suffix) = if tty {
            (b"\x1b[Kremote: ".to_vec(), Vec::new())
        } else {
            (b"remote: ".to_vec(), b"        ".to_vec())
        };
        Ok(Self {
            colored,
            prefix,
            suffix,
            reset: color::parse(b"reset").unwrap_or_default(),
            keywords,
        })
    }

    fn colorize(&self, line: &[u8], out: &mut Vec<u8>) {
        let mut at = 0usize;
        while at < line.len() && crate::ctype::is_space(line[at]) {
            out.push(line[at]);
            at += 1;
        }
        if self.colored {
            for (keyword, color) in &self.keywords {
                let rest = &line[at..];
                if rest.len() >= keyword.len()
                    && rest[..keyword.len()].eq_ignore_ascii_case(keyword)
                    && (rest.len() == keyword.len() || !rest[keyword.len()].is_ascii_alphanumeric())
                {
                    out.extend_from_slice(color);
                    out.extend_from_slice(&rest[..keyword.len()]);
                    out.extend_from_slice(&self.reset);
                    at += keyword.len();
                    break;
                }
            }
        }
        sanitize_sideband(&line[at..], out);
    }

    fn show(&self, line: &[u8], newline: bool, err: &mut dyn Write) -> Result<()> {
        let mut shown = self.prefix.clone();
        self.colorize(line, &mut shown);
        if !line.is_empty() {
            shown.extend_from_slice(&self.suffix);
        }
        if newline {
            shown.push(b'\n');
        }
        put(err, &shown)
    }
}

/// Keeps tabs and printable bytes, allows ANSI SGR color sequences, and escapes other controls.
fn sanitize_sideband(text: &[u8], out: &mut Vec<u8>) {
    let mut at = 0usize;
    while at < text.len() {
        let byte = text[at];
        if byte == 0x1b
            && let Some(length) = ansi_color_sequence(&text[at..])
        {
            out.extend_from_slice(&text[at..at + length]);
            at += length;
            continue;
        }
        if byte == b'\t' || (0x20..0x7f).contains(&byte) {
            out.push(byte);
        } else if byte == 0x7f {
            out.extend_from_slice(b"^?");
        } else if byte < 0x20 {
            out.push(b'^');
            out.push(0x40 + byte);
        } else {
            out.push(byte);
        }
        at += 1;
    }
}

fn ansi_color_sequence(text: &[u8]) -> Option<usize> {
    if text.len() < 3 || text[0] != 0x1b || text[1] != b'[' {
        return None;
    }
    let mut at = 2usize;
    while at < text.len() {
        let byte = text[at];
        if byte == b'm' {
            return Some(at + 1);
        }
        if !(byte.is_ascii_digit() || byte == b':' || byte == b';') {
            return None;
        }
        at += 1;
    }
    None
}

fn feed_sideband(
    pending: &mut Vec<u8>,
    data: &[u8],
    display: &SidebandDisplay,
    err: &mut dyn Write,
) -> Result<()> {
    pending.extend_from_slice(data);
    while let Some(position) = pending.iter().position(|&byte| byte == b'\n') {
        let mut line = pending[..position].to_vec();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        pending.drain(..=position);
        display.show(&line, true, err)?;
    }
    Ok(())
}

fn finish_sideband(
    pending: &mut Vec<u8>,
    display: &SidebandDisplay,
    err: &mut dyn Write,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let line = std::mem::take(pending);
    display.show(&line, true, err)
}

fn collect_report<R: Read>(
    tunnel: &mut R,
    use_sideband: bool,
    display: &SidebandDisplay,
    err: &mut dyn Write,
) -> Result<Option<std::collections::VecDeque<pktline::Packet>>> {
    let mut packets = std::collections::VecDeque::new();
    if !use_sideband {
        loop {
            match pktline::read(tunnel) {
                Ok(packet @ pktline::Packet::Data(_)) => packets.push_back(packet),
                Ok(pktline::Packet::Flush) => {
                    packets.push_back(pktline::Packet::Flush);
                    break;
                }
                Ok(pktline::Packet::Delim) | Ok(pktline::Packet::ResponseEnd) => break,
                Err(pktline::ReadError::Closed) => break,
                Err(error) => return Err(Error::fatal(error.message())),
            }
        }
        return Ok(Some(packets));
    }
    let mut report = Vec::new();
    let mut pending = Vec::new();
    loop {
        match pktline::read(tunnel) {
            Ok(pktline::Packet::Data(data)) => {
                let Some((&band, payload)) = data.split_first() else {
                    return Err(Error::fatal("send-pack: protocol error: missing sideband designator"));
                };
                match band {
                    1 => report.extend_from_slice(payload),
                    2 | 3 => feed_sideband(&mut pending, payload, display, err)?,
                    other => {
                        let text = format!("send-pack: protocol error: bad band #{other}").into_bytes();
                        return Err(Error::Fatal(text));
                    }
                }
            }
            Ok(pktline::Packet::Flush)
            | Ok(pktline::Packet::Delim)
            | Ok(pktline::Packet::ResponseEnd) => break,
            Err(pktline::ReadError::Closed) => {
                finish_sideband(&mut pending, display, err)?;
                return Err(Error::fatal(
                    "send-pack: unexpected disconnect while reading sideband packet",
                ));
            }
            Err(error) => return Err(Error::fatal(error.message())),
        }
    }
    finish_sideband(&mut pending, display, err)?;
    let mut cursor = Cursor::new(report);
    loop {
        match pktline::read(&mut cursor) {
            Ok(packet @ pktline::Packet::Data(_)) => packets.push_back(packet),
            Ok(pktline::Packet::Flush) => {
                packets.push_back(pktline::Packet::Flush);
                break;
            }
            Ok(pktline::Packet::Delim) | Ok(pktline::Packet::ResponseEnd) => break,
            Err(pktline::ReadError::Closed) => break,
            Err(error) => return Err(Error::fatal(error.message())),
        }
    }
    Ok(Some(packets))
}

fn next_report_line(
    packets: &mut std::collections::VecDeque<pktline::Packet>,
) -> Result<Option<Vec<u8>>> {
    let Some(packet) = packets.pop_front() else { return Ok(None) };
    match packet {
        pktline::Packet::Data(mut data) => {
            if data.last() == Some(&b'\n') {
                data.pop();
            }
            if data.starts_with(b"ERR ") {
                return Err(Error::fatal(message([&"remote error: " as _, &&data[4..] as _])));
            }
            Ok(Some(data))
        }
        pktline::Packet::Flush | pktline::Packet::Delim | pktline::Packet::ResponseEnd => Ok(None),
    }
}

fn find_ref_from(refs: &[Ref], start: usize, name: &[u8]) -> Option<usize> {
    refs.iter().enumerate().skip(start).find(|(_, reference)| reference.name == name).map(|(at, _)| at)
}

fn receive_status<R: Read>(
    tunnel: &mut R,
    hash: HashKind,
    refs: &mut [Ref],
    use_sideband: bool,
    display: &SidebandDisplay,
    err: &mut dyn Write,
) -> Result<i32> {
    let mut packets = collect_report(tunnel, use_sideband, display, err)?.unwrap_or_default();
    let mut ret = 0i32;
    match next_report_line(&mut packets)? {
        None => {
            super::error_line(err, b"unexpected flush packet while reading remote unpack status")?;
            return Ok(-1);
        }
        Some(line) => {
            if let Some(detail) = line.strip_prefix(b"unpack ") {
                if detail != b"ok" {
                    super::error_line(
                        err,
                        &message([&"remote unpack failed: " as _, &detail as _]),
                    )?;
                    ret = -1;
                }
            } else {
                super::error_line(
                    err,
                    &message([&"unable to parse remote unpack status: " as _, &line as _]),
                )?;
                ret = -1;
            }
        }
    }
    let mut hint: Option<usize> = None;
    let mut report_index: Option<usize> = None;
    let mut new_report = false;
    let mut once = false;
    while let Some(line) = next_report_line(&mut packets)? {
        let Some(space) = line.iter().position(|&byte| byte == b' ') else {
            super::error_line(
                err,
                &message([&"invalid status line from remote: " as _, &line as _]),
            )?;
            ret = -1;
            break;
        };
        let head = &line[..space];
        let rest = &line[space + 1..];
        if head == b"option" {
            let Some(hint_index) = hint else {
                if !once {
                    once = true;
                    super::error_line(err, b"'option' without a matching 'ok/ng' directive")?;
                }
                ret = -1;
                continue;
            };
            if report_index.is_none() && !new_report {
                if !once {
                    once = true;
                    super::error_line(err, b"'option' without a matching 'ok/ng' directive")?;
                }
                ret = -1;
                continue;
            }
            if new_report {
                refs[hint_index].report.push(PushReport::default());
                let at = refs[hint_index].report.len() - 1;
                report_index = Some(at);
                new_report = false;
            }
            let (key, val) = match rest.iter().position(|&byte| byte == b' ') {
                Some(at) => (&rest[..at], Some(&rest[at + 1..])),
                None => (rest, None),
            };
            let report = &mut refs[hint_index].report[report_index.unwrap_or(0)];
            let parse_oid_prefix = |value: &[u8]| -> Option<Oid> {
                if value.len() < hash.hex_len() {
                    return None;
                }
                Oid::from_hex(hash, &value[..hash.hex_len()])
            };
            match key {
                b"refname" => report.ref_name = val.map(<[u8]>::to_vec),
                b"old-oid" => {
                    if let Some(oid) = val.and_then(parse_oid_prefix) {
                        report.old_oid = Some(oid);
                    }
                }
                b"new-oid" => {
                    if let Some(oid) = val.and_then(parse_oid_prefix) {
                        report.new_oid = Some(oid);
                    }
                }
                b"forced-update" => report.forced_update = true,
                _ => {}
            }
            continue;
        }
        report_index = None;
        new_report = false;
        if head != b"ok" && head != b"ng" {
            super::error_line(
                err,
                &message([&"invalid ref status from remote: " as _, &head as _]),
            )?;
            ret = -1;
            break;
        }
        let (refname, reason) = match rest.iter().position(|&byte| byte == b' ') {
            Some(at) => (&rest[..at], Some(&rest[at + 1..])),
            None => (rest, None),
        };
        let found = hint
            .and_then(|start| find_ref_from(refs, start, refname))
            .or_else(|| find_ref_from(refs, 0, refname));
        let Some(index) = found else {
            super::warning_line(
                err,
                &message([&"remote reported status on unknown ref: " as _, &refname as _]),
            )?;
            continue;
        };
        hint = Some(index);
        if !matches!(
            refs[index].status,
            RefStatus::ExpectingReport | RefStatus::Ok | RefStatus::RemoteReject
        ) {
            super::warning_line(
                err,
                &message([&"remote reported status on unexpected ref: " as _, &refname as _]),
            )?;
            continue;
        }
        refs[index].remote_status = None;
        if head == b"ng" {
            refs[index].status = RefStatus::RemoteReject;
            refs[index].remote_status =
                Some(reason.map(<[u8]>::to_vec).unwrap_or_else(|| b"failed".to_vec()));
        } else {
            refs[index].status = RefStatus::Ok;
            refs[index].remote_status = reason.map(<[u8]>::to_vec);
            new_report = true;
        }
    }
    Ok(ret)
}

const NONCE_LEN_LIMIT: usize = 256;

fn reject_invalid_nonce(nonce: &[u8]) -> Result<()> {
    let invalid = || {
        Error::fatal(message([
            &"the receiving end asked to sign an invalid nonce <" as _,
            &nonce as _,
            &">" as _,
        ]))
    };
    if nonce.len() >= NONCE_LEN_LIMIT {
        return Err(invalid());
    }
    for &byte in nonce {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'.' | b'/' | b'+' | b'=' | b'_')
        {
            continue;
        }
        return Err(invalid());
    }
    Ok(())
}

fn generate_push_cert(
    request: &mut Vec<u8>,
    remote_refs: &[Ref],
    args: &Args,
    cap_string: &[u8],
    push_cert_nonce: &[u8],
    repository: &Repository,
    environment: &Environment,
    err: &mut dyn Write,
) -> Result<bool> {
    let config = &repository.config;
    let notices = Notices::default();
    let settings = gpg::Settings::from_config(config, environment)?;
    let signature_key_id = gpg::get_signing_key_id(&settings, environment, config, &notices)?;
    let signing_key = gpg::get_signing_key(&settings, environment, config, &notices)?;
    let mut cert = b"certificate version 0.1\n".to_vec();
    cert.extend_from_slice(b"pusher ");
    cert.extend_from_slice(&signature_key_id);
    cert.push(b' ');
    cert.extend_from_slice(&date::datestamp(date::current_time()));
    cert.push(b'\n');
    if !args.url.is_empty() {
        cert.extend_from_slice(b"pushee ");
        cert.extend_from_slice(&super::transport_anonymize_url(&args.url));
        cert.push(b'\n');
    }
    if !push_cert_nonce.is_empty() {
        cert.extend_from_slice(b"nonce ");
        cert.extend_from_slice(push_cert_nonce);
        cert.push(b'\n');
    }
    for option in &args.push_options {
        cert.extend_from_slice(b"push-option ");
        cert.extend_from_slice(option);
        cert.push(b'\n');
    }
    cert.push(b'\n');
    let mut update_seen = false;
    for reference in remote_refs {
        if super::check_to_send_update(reference, args) < 0 {
            continue;
        }
        update_seen = true;
        cert.extend_from_slice(
            format!("{} {} ", reference.old_oid, reference.new_oid).as_bytes(),
        );
        cert.extend_from_slice(&reference.name);
        cert.push(b'\n');
    }
    if !update_seen {
        return Ok(false);
    }
    let mut signed = cert.clone();
    let signed_ok = gpg::sign_buffer(
        &cert,
        &mut signed,
        SigningKey::Explicit(&signing_key),
        &settings,
        environment,
        config,
        &notices,
    )?;
    if !signed_ok {
        let _ = notices.write_to(&mut *err);
        return Err(Error::fatal("failed to sign the push certificate"));
    }
    let mut first = b"push-cert\0".to_vec();
    first.extend_from_slice(cap_string);
    packet(request, &first)?;
    let mut at = 0usize;
    while at < signed.len() {
        let end = signed[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(signed.len(), |offset| at + offset + 1);
        packet(request, &signed[at..end])?;
        at = end;
    }
    packet(request, b"push-cert-end\n")?;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
pub fn exchange<S: WireStream>(
    tunnel: &mut S,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
    args: &Args,
    remote_refs: &mut [Ref],
    extra_have: &[Oid],
    shallow_oids: &[Oid],
    capabilities: &[u8],
    err: &mut dyn Write,
) -> Result<i32> {
    let config = &repository.config;
    let display = SidebandDisplay::new(config, environment)?;
    let mut disable_bitmaps = args.disable_bitmaps;
    if let Some(use_bitmaps) = config.flag("push.usebitmaps")? {
        disable_bitmaps = !use_bitmaps;
    }
    let mut advertise_sid = config.flag("transfer.advertisesid")?.unwrap_or(false);
    let status_report = if server_supports(capabilities, b"report-status-v2") {
        2
    } else if server_supports(capabilities, b"report-status") {
        1
    } else {
        0
    };
    let allow_deleting_refs = server_supports(capabilities, b"delete-refs");
    let use_ofs_delta = server_supports(capabilities, b"ofs-delta");
    let use_sideband = server_supports(capabilities, b"side-band-64k");
    let quiet_supported = server_supports(capabilities, b"quiet");
    let agent_supported = server_supports(capabilities, b"agent");
    if !server_supports(capabilities, b"session-id") {
        advertise_sid = false;
    }
    let mut use_thin_pack = args.use_thin_pack;
    if server_supports(capabilities, b"no-thin") {
        use_thin_pack = false;
    }
    let atomic_supported = server_supports(capabilities, b"atomic");
    let push_options_supported = server_supports(capabilities, b"push-options");
    let mut object_format_supported = false;
    let mut server_formats: Vec<&[u8]> = Vec::new();
    for token in capabilities.split(|&byte| byte == b' ') {
        if token.is_empty() {
            continue;
        }
        if let Some(value) = token.strip_prefix(b"object-format=") {
            object_format_supported = true;
            server_formats.push(value);
        }
    }
    if server_formats.is_empty() {
        server_formats.push(b"sha1");
    }
    let desired = repository.format.hash.name().as_bytes();
    if !server_formats.iter().any(|format| *format == desired) {
        return Err(Error::fatal("the receiving end does not support this repository's hash algorithm"));
    }
    let mut push_cert_nonce: Option<Vec<u8>> = None;
    if args.push_cert != super::PushCertificate::Never {
        match feature_value(capabilities, b"push-cert") {
            Some(nonce) => {
                reject_invalid_nonce(nonce)?;
                push_cert_nonce = Some(nonce.to_vec());
            }
            None => match args.push_cert {
                super::PushCertificate::Always => {
                    return Err(Error::fatal("the receiving end does not support --signed push"));
                }
                super::PushCertificate::IfAsked => {
                    warning_line(
                        err,
                        b"not sending a push certificate since the receiving end does not support --signed push",
                    )?;
                }
                super::PushCertificate::Never => {}
            },
        }
    }
    if args.atomic && !atomic_supported {
        return Err(Error::fatal("the receiving end does not support --atomic push"));
    }
    let use_atomic = atomic_supported && args.atomic;
    if !args.push_options.is_empty() && !push_options_supported {
        return Err(Error::fatal("the receiving end does not support push options"));
    }
    let use_push_options = push_options_supported && !args.push_options.is_empty();
    let mut cap_buf = Vec::new();
    if status_report == 1 {
        cap_buf.extend_from_slice(b" report-status");
    } else if status_report == 2 {
        cap_buf.extend_from_slice(b" report-status-v2");
    }
    if use_sideband {
        cap_buf.extend_from_slice(b" side-band-64k");
    }
    if quiet_supported && (args.quiet || !args.progress) {
        cap_buf.extend_from_slice(b" quiet");
    }
    if use_atomic {
        cap_buf.extend_from_slice(b" atomic");
    }
    if use_push_options {
        cap_buf.extend_from_slice(b" push-options");
    }
    if object_format_supported {
        cap_buf.extend_from_slice(format!(" object-format={}", repository.format.hash.name()).as_bytes());
    }
    if agent_supported {
        cap_buf.extend_from_slice(format!(" agent=git/{}", crate::COMPATIBLE_WITH).as_bytes());
    }
    if advertise_sid {
        let mut session_env = environment.clone();
        let session = crate::trace2::session_id(&mut session_env);
        cap_buf.extend_from_slice(b" session-id=");
        cap_buf.extend_from_slice(&session);
    }
    for reference in remote_refs.iter_mut() {
        if reference.deletion && !allow_deleting_refs {
            reference.status = RefStatus::RejectNoDelete;
        }
    }
    let mut need_pack_data = false;
    let mut cmds_sent = 0usize;
    let mut atomic_refusal: Option<usize> = None;
    for index in 0..remote_refs.len() {
        let action = super::check_to_send_update(&remote_refs[index], args);
        match action {
            0 => {}
            -2 => {
                if use_atomic {
                    atomic_refusal = Some(index);
                    break;
                }
                continue;
            }
            _ => continue,
        }
        if !remote_refs[index].deletion {
            need_pack_data = true;
        }
        remote_refs[index].status = if args.dry_run || status_report == 0 {
            RefStatus::Ok
        } else {
            RefStatus::ExpectingReport
        };
    }
    if let Some(index) = atomic_refusal {
        super::reject_atomic_push(remote_refs, args.send_mirror);
        let name = remote_refs[index].name.clone();
        let status = remote_refs[index].status as u8;
        super::error_line(
            err,
            &message([
                &"atomic push failed for ref " as _,
                &name as _,
                &format!(". status: {status}") as _,
            ]),
        )?;
        pktline::write_flush(tunnel)
            .and_then(|()| tunnel.flush())
            .map_err(|error| Error::fatal(format!("write failure: {}", crate::error::errno_text(&error))))?;
        return Ok(1);
    }
    let mut request = Vec::new();
    if !args.dry_run {
        for oid in shallow_oids {
            let mut line = b"shallow ".to_vec();
            line.extend_from_slice(oid.to_string().as_bytes());
            line.push(b'\n');
            packet(&mut request, &line)?;
        }
        if let Some(nonce) = &push_cert_nonce {
            if generate_push_cert(
                &mut request,
                remote_refs,
                args,
                &cap_buf,
                nonce,
                repository,
                environment,
                err,
            )? {
                cmds_sent = 1;
            }
        } else {
            for reference in remote_refs.iter() {
                if super::check_to_send_update(reference, args) < 0 {
                    continue;
                }
                let mut line = format!("{} {} ", reference.old_oid, reference.new_oid).into_bytes();
                line.extend_from_slice(&reference.name);
                if cmds_sent == 0 {
                    line.push(0);
                    line.extend_from_slice(&cap_buf);
                    cmds_sent = 1;
                }
                packet(&mut request, &line)?;
            }
        }
    }
    if use_push_options {
        flush(&mut request)?;
        for option in &args.push_options {
            packet(&mut request, option)?;
        }
    }
    flush(&mut request)?;
    let mut ret = if args.stateless_rpc {
        let send_body = !args.dry_run && (cmds_sent > 0 || !shallow_oids.is_empty());
        if send_body {
            let mut body = std::mem::take(&mut request);
            if need_pack_data && cmds_sent > 0 {
                send_pack_data(
                    &mut body,
                    environment,
                    directory,
                    odb,
                    remote_refs,
                    extra_have,
                    shallow_oids,
                    use_thin_pack,
                    use_ofs_delta,
                    disable_bitmaps,
                    args,
                    err,
                )?;
            }
            for chunk in body.chunks(pktline::MAX_DATA - 1) {
                pktline::write(tunnel, chunk).map_err(|error| Error::fatal(error.message()))?;
            }
            if cmds_sent > 0 {
                pktline::write_flush(tunnel)
                    .and_then(|()| tunnel.flush())
                    .map_err(|error| Error::fatal(format!("write failure: {}", crate::error::errno_text(&error))))?;
            }
        }
        let received = if status_report != 0 && cmds_sent > 0 {
            receive_status(tunnel, repository.format.hash, remote_refs, use_sideband, &display, err)?
        } else {
            0
        };
        pktline::write_flush(tunnel)
            .and_then(|()| tunnel.flush())
            .map_err(|error| Error::fatal(format!("write failure: {}", crate::error::errno_text(&error))))?;
        received
    } else {
        tunnel.write_all(&request).map_err(|error| {
            Error::fatal(format!("write failure: {}", crate::error::errno_text(&error)))
        })?;
        if need_pack_data && cmds_sent > 0 {
            send_pack_data(
                tunnel,
                environment,
                directory,
                odb,
                remote_refs,
                extra_have,
                shallow_oids,
                use_thin_pack,
                use_ofs_delta,
                disable_bitmaps,
                args,
                err,
            )?;
        }
        tunnel.half_close();
        if status_report != 0 && cmds_sent > 0 {
            receive_status(tunnel, repository.format.hash, remote_refs, use_sideband, &display, err)?
        } else {
            0
        }
    };
    if ret < 0 {
        return Ok(ret);
    }
    let mut bad = false;
    for reference in remote_refs.iter() {
        if !matches!(reference.status, RefStatus::None | RefStatus::UpToDate | RefStatus::Ok) {
            bad = true;
            break;
        }
    }
    ret = if bad { 1 } else { 0 };
    Ok(ret)
}
