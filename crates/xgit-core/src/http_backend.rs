//! `git http-backend`: the CGI server side of Git's HTTP transport.
//!
//! Ported from upstream `http-backend.c`.

mod dumb;
mod gzip;
mod service;
#[cfg(test)]
mod tests;

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt as _;

use crate::config::Config;
use crate::connect;
use crate::ctype;
use crate::date::{self, DateMode, DateModeType};
use crate::environment::Environment;
use crate::error::errno_text;
use crate::repository::Repository;
use crate::url;
use crate::{Error, Result};

use service::ServiceKind;

/// One CGI response's headers, accumulated until the blank line ends them.
#[derive(Default)]
pub(super) struct Headers {
    buffer: Vec<u8>,
}

impl Headers {
    pub(super) fn status(&mut self, code: u16, text: &str) {
        self.buffer.extend_from_slice(format!("Status: {code} {text}\r\n").as_bytes());
    }

    pub(super) fn string(&mut self, name: &str, value: &[u8]) {
        self.buffer.extend_from_slice(name.as_bytes());
        self.buffer.extend_from_slice(b": ");
        self.buffer.extend_from_slice(value);
        self.buffer.extend_from_slice(b"\r\n");
    }

    pub(super) fn integer(&mut self, name: &str, value: u64) {
        self.string(name, value.to_string().as_bytes());
    }

    pub(super) fn date(&mut self, name: &str, when: i64) -> Result<()> {
        let mode = DateMode::from_type(DateModeType::Rfc2822);
        let value = date::show_date(when, 0, &mode, 0)?;
        self.string(name, &value);
        Ok(())
    }

    pub(super) fn nocache(&mut self) {
        self.string("Expires", b"Fri, 01 Jan 1980 00:00:00 GMT");
        self.string("Pragma", b"no-cache");
        self.string("Cache-Control", b"no-cache, max-age=0, must-revalidate");
    }

    pub(super) fn cache_forever(&mut self) -> Result<()> {
        let now = date::current_time();
        self.date("Date", now)?;
        self.date("Expires", now + 31536000)?;
        self.string("Cache-Control", b"public, max-age=31536000");
        Ok(())
    }

    pub(super) fn end(&mut self, out: &mut dyn Write) -> Result<()> {
        self.buffer.extend_from_slice(b"\r\n");
        let written = write_out(out, &self.buffer);
        self.buffer.clear();
        written
    }
}

pub(super) fn write_out(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!("write failure on standard output: {}", errno_text(&error)))
        }
    })
}

pub(super) fn write_service_error(err: &mut dyn Write, error: &Error) {
    let (prefix, text): (&[u8], Vec<u8>) = match error {
        Error::Fatal(text) => (b"fatal: ", ctype::without_controls(text)),
        Error::Failed { message, .. } => (b"error: ", ctype::without_controls(message)),
        Error::Unsupported(what) => (b"xgit: unsupported: ", ctype::without_controls(what)),
        Error::Usage { text, requested: false } => {
            let _ = err.write_all(text);
            return;
        }
        Error::Usage { requested: true, .. } | Error::Status(_) | Error::ClosedOutput => return,
    };
    let mut line = prefix.to_vec();
    line.extend_from_slice(&text);
    line.push(b'\n');
    let _ = err.write_all(&line);
}

pub(super) fn not_found(
    headers: &mut Headers,
    out: &mut dyn Write,
    err: &mut dyn Write,
    text: &[u8],
) -> Result<()> {
    headers.status(404, "Not Found");
    headers.nocache();
    headers.end(out)?;
    if !text.is_empty() {
        let _ = err.write_all(text);
        let _ = err.write_all(b"\n");
    }
    Ok(())
}

pub(super) fn forbidden(
    headers: &mut Headers,
    out: &mut dyn Write,
    err: &mut dyn Write,
    text: &[u8],
) -> Result<()> {
    headers.status(403, "Forbidden");
    headers.nocache();
    headers.end(out)?;
    if !text.is_empty() {
        let _ = err.write_all(text);
        let _ = err.write_all(b"\n");
    }
    Ok(())
}

/// The HTTP settings read once per request, after the repository and export check.
pub(super) struct Settings {
    pub(super) getanyfile: bool,
    pub(super) max_request_buffer: u64,
    pub(super) uploadpack: Option<bool>,
    pub(super) receivepack: Option<bool>,
    pub(super) uploadarchive: Option<bool>,
}

impl Settings {
    fn read(config: &Config, environment: &Environment) -> Result<Self> {
        let mut max_request_buffer = config.size("http.maxrequestbuffer")?.unwrap_or(10 * 1024 * 1024);
        if let Some(text) = environment.get("GIT_HTTP_MAX_REQUEST_BUFFER") {
            let bytes = text.as_bytes();
            let parsed = if bytes.contains(&b'-') {
                None
            } else {
                crate::config::parse_integer(bytes).filter(|value| *value >= 0)
            };
            max_request_buffer = parsed
                .map(|value| value as u64)
                .ok_or_else(|| Error::fatal("failed to parse GIT_HTTP_MAX_REQUEST_BUFFER"))?;
        }
        Ok(Self {
            getanyfile: config.flag("http.getanyfile")?.unwrap_or(true),
            max_request_buffer,
            uploadpack: config.flag("http.uploadpack")?,
            receivepack: config.flag("http.receivepack")?,
            uploadarchive: config.flag("http.uploadarchive")?,
        })
    }

    fn service_enabled(&self, kind: ServiceKind, environment: &Environment) -> bool {
        let configured = match kind {
            ServiceKind::UploadPack => self.uploadpack,
            ServiceKind::ReceivePack => self.receivepack,
            ServiceKind::UploadArchive => self.uploadarchive,
        };
        if let Some(enabled) = configured {
            return enabled;
        }
        match kind.default_enabled() {
            Some(enabled) => enabled,
            None => environment
                .get("REMOTE_USER")
                .is_some_and(|user| !user.as_bytes().is_empty()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Head,
    InfoRefs,
    Alternates,
    HttpAlternates,
    InfoPacks,
    Loose,
    Pack,
    Index,
    UploadPack,
    UploadArchive,
    ReceivePack,
}

impl Route {
    fn method(self) -> &'static str {
        match self {
            Self::UploadPack | Self::UploadArchive | Self::ReceivePack => "POST",
            _ => "GET",
        }
    }
}

fn suffix(dir: &[u8], suffix: &[u8]) -> Option<usize> {
    dir.len().checked_sub(suffix.len()).filter(|&offset| &dir[offset..] == suffix)
}

fn is_hex(bytes: &[u8]) -> bool {
    bytes.iter().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn loose_object(dir: &[u8], length: usize) -> Option<usize> {
    let total = b"/objects/".len() + 2 + 1 + length;
    let offset = dir.len().checked_sub(total)?;
    let tail = &dir[offset..];
    if !tail.starts_with(b"/objects/") || !is_hex(&tail[9..11]) || tail[11] != b'/' {
        return None;
    }
    is_hex(&tail[12..]).then_some(offset)
}

fn pack_like(dir: &[u8], hex_len: usize, extension: &[u8]) -> Option<usize> {
    let prefix = b"/objects/pack/pack-";
    let total = prefix.len() + hex_len + extension.len();
    let offset = dir.len().checked_sub(total)?;
    let tail = &dir[offset..];
    if !tail.starts_with(prefix) || !tail.ends_with(extension) {
        return None;
    }
    is_hex(&tail[prefix.len()..prefix.len() + hex_len]).then_some(offset)
}

fn match_route(dir: &[u8]) -> Option<(Route, usize)> {
    let routes: [(Route, fn(&[u8]) -> Option<usize>); 14] = [
        (Route::Head, |dir| suffix(dir, b"/HEAD")),
        (Route::InfoRefs, |dir| suffix(dir, b"/info/refs")),
        (Route::Alternates, |dir| suffix(dir, b"/objects/info/alternates")),
        (Route::HttpAlternates, |dir| suffix(dir, b"/objects/info/http-alternates")),
        (Route::InfoPacks, |dir| suffix(dir, b"/objects/info/packs")),
        (Route::Loose, |dir| loose_object(dir, 38)),
        (Route::Loose, |dir| loose_object(dir, 62)),
        (Route::Pack, |dir| pack_like(dir, 40, b".pack")),
        (Route::Pack, |dir| pack_like(dir, 64, b".pack")),
        (Route::Index, |dir| pack_like(dir, 40, b".idx")),
        (Route::Index, |dir| pack_like(dir, 64, b".idx")),
        (Route::UploadPack, |dir| suffix(dir, b"/git-upload-pack")),
        (Route::UploadArchive, |dir| suffix(dir, b"/git-upload-archive")),
        (Route::ReceivePack, |dir| suffix(dir, b"/git-receive-pack")),
    ];
    for (route, matcher) in routes {
        if let Some(offset) = matcher(dir) {
            return Some((route, offset));
        }
    }
    None
}

/// Upstream `daemon_avoid_alias`: true when `path` is aliased or escapes by `..`/`.`.
fn daemon_avoid_alias(path: &[u8]) -> bool {
    let Some(&first) = path.first() else { return true };
    if first != b'/' && first != b'~' {
        return true;
    }
    let mut sl = true;
    let mut ndot = 0usize;
    let mut at = 1usize;
    loop {
        let byte = path.get(at).copied().unwrap_or(0);
        at += 1;
        if sl {
            if byte == b'.' {
                ndot += 1;
            } else if byte == b'/' {
                if ndot < 3 {
                    return true;
                }
                ndot = 0;
            } else if byte == 0 {
                return ndot > 0 && ndot < 3;
            } else {
                sl = false;
                ndot = 0;
            }
        } else if byte == 0 {
            return false;
        } else if byte == b'/' {
            sl = true;
            ndot = 0;
        }
    }
}

/// Upstream `getdir`: the path the request names, from `GIT_PROJECT_ROOT` and `PATH_INFO`
/// or else `PATH_TRANSLATED`.
fn request_dir(environment: &Environment) -> Result<Vec<u8>> {
    let root = environment
        .get("GIT_PROJECT_ROOT")
        .map(OsStr::as_bytes)
        .filter(|root| !root.is_empty());
    if let Some(root) = root {
        let path_info = environment
            .get("PATH_INFO")
            .map(OsStr::as_bytes)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| Error::fatal("GIT_PROJECT_ROOT is set but PATH_INFO is not"))?;
        if daemon_avoid_alias(path_info) {
            let mut text = b"'".to_vec();
            text.extend_from_slice(path_info);
            text.extend_from_slice(b"': aliased");
            return Err(Error::Fatal(text));
        }
        let mut dir = Vec::new();
        url::end_url_with_slash(&mut dir, root);
        let path = if path_info.first() == Some(&b'/') { &path_info[1..] } else { path_info };
        dir.extend_from_slice(path);
        return Ok(dir);
    }
    if let Some(path) = environment.get("PATH_TRANSLATED").map(OsStr::as_bytes).filter(|path| !path.is_empty()) {
        return Ok(path.to_vec());
    }
    Err(Error::fatal("No GIT_PROJECT_ROOT or PATH_TRANSLATED from server"))
}

fn missing_repository(error: &Error, path: &[u8]) -> bool {
    let Error::Fatal(text) = error else { return false };
    let mut prefix = b"'".to_vec();
    prefix.extend_from_slice(path);
    prefix.extend_from_slice(b"' does not appear to be a git repository");
    text.starts_with(&prefix)
}

fn open_repository(environment: &Environment, path: &[u8]) -> Result<Repository> {
    let mut open = environment.clone();
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_IMPLICIT_WORK_TREE"] {
        open.remove(name);
    }
    connect::open_local_repository(&open, path)
}

pub(super) fn content_length(environment: &Environment) -> Result<i64> {
    let Some(value) = environment.get("CONTENT_LENGTH") else { return Ok(-1) };
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return Ok(-1);
    }
    crate::config::parse_integer(bytes).ok_or_else(|| {
        let mut text = b"failed to parse CONTENT_LENGTH: ".to_vec();
        text.extend_from_slice(bytes);
        Error::Fatal(text)
    })
}

/// `read` with the retries on `EINTR` that upstream `xread` makes.
pub(super) fn read_some(input: &mut dyn Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match input.read(buffer) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

/// Upstream `read_in_full`: reads up to `buffer.len()` bytes, stopping early at end of input.
pub(super) fn read_in_full(input: &mut dyn Read, buffer: &mut [u8]) -> Result<usize> {
    let mut read = 0usize;
    while read < buffer.len() {
        match read_some(input, &mut buffer[read..]) {
            Ok(0) => break,
            Ok(amount) => read += amount,
            Err(error) => return Err(Error::fatal(format!("error reading request body: {}", errno_text(&error)))),
        }
    }
    Ok(read)
}

fn read_request_eof(input: &mut dyn Read, max_request_buffer: u64) -> Result<Vec<u8>> {
    let mut alloc = 8192usize;
    let max = max_request_buffer.max(alloc as u64);
    let mut buffer = vec![0u8; alloc];
    let mut length = 0usize;
    loop {
        while length < alloc {
            let amount = match read_some(input, &mut buffer[length..alloc]) {
                Ok(amount) => amount,
                Err(error) => return Err(Error::fatal(format!("error reading request body: {}", errno_text(&error)))),
            };
            if amount == 0 {
                buffer.truncate(length);
                return Ok(buffer);
            }
            length += amount;
        }
        if alloc as u64 == max {
            return Err(Error::fatal(format!(
                "request was larger than our maximum size ({max}); try setting GIT_HTTP_MAX_REQUEST_BUFFER"
            )));
        }
        let next = (alloc.saturating_add(16).saturating_mul(3)) / 2;
        let bounded = u64::try_from(next).unwrap_or(max).min(max);
        alloc = usize::try_from(bounded).unwrap_or(alloc);
        buffer.resize(alloc, 0);
    }
}

fn read_request_fixed_len(input: &mut dyn Read, length: u64, max_request_buffer: u64) -> Result<Vec<u8>> {
    if max_request_buffer < length {
        return Err(Error::fatal(format!(
            "request was larger than our maximum size ({max_request_buffer}): {length}; try setting GIT_HTTP_MAX_REQUEST_BUFFER"
        )));
    }
    let length = usize::try_from(length).map_err(|_| Error::fatal("request was larger than our address space"))?;
    let mut buffer = vec![0u8; length];
    let read = read_in_full(input, &mut buffer)?;
    buffer.truncate(read);
    Ok(buffer)
}

pub(super) fn read_request(input: &mut dyn Read, content_length: i64, max_request_buffer: u64) -> Result<Vec<u8>> {
    if content_length < 0 {
        read_request_eof(input, max_request_buffer)
    } else {
        read_request_fixed_len(input, content_length as u64, max_request_buffer)
    }
}

/// Upstream `cmd_main`: one CGI request.
pub fn run(environment: &Environment, input: std::fs::File, out: &mut dyn Write, err: &mut dyn Write) -> Result<u8> {
    run_with_program(environment, input, out, err, None)
}

/// Like [`run`], with the xgit executable that serves `upload-archive` requests.
pub fn run_with_program(
    environment: &Environment,
    input: std::fs::File,
    out: &mut dyn Write,
    err: &mut dyn Write,
    program: Option<&std::path::Path>,
) -> Result<u8> {
    match serve(environment, input, out, err, program) {
        Ok(status) => Ok(status),
        Err(error) if error == Error::ClosedOutput => Err(error),
        Err(error) => {
            write_service_error(err, &error);
            let mut headers = Headers::default();
            headers.status(500, "Internal Server Error");
            headers.nocache();
            let _ = headers.end(out);
            Ok(0)
        }
    }
}

fn serve(
    environment: &Environment,
    input: std::fs::File,
    out: &mut dyn Write,
    err: &mut dyn Write,
    program: Option<&std::path::Path>,
) -> Result<u8> {
    let method = environment
        .get("REQUEST_METHOD")
        .ok_or_else(|| Error::fatal("No REQUEST_METHOD from server"))?;
    let method = method.as_bytes();
    let method = if method == b"HEAD" { b"GET".as_slice() } else { method };
    let dir = request_dir(environment)?;
    let mut headers = Headers::default();
    let Some((route, offset)) = match_route(&dir) else {
        let mut text = b"Request not supported: '".to_vec();
        text.extend_from_slice(&dir);
        text.extend_from_slice(b"'");
        not_found(&mut headers, out, err, &text)?;
        return Ok(0);
    };
    if route.method().as_bytes() != method {
        if environment.get("SERVER_PROTOCOL").map(OsStr::as_bytes) == Some(b"HTTP/1.1".as_slice()) {
            headers.status(405, "Method Not Allowed");
            let allow = if route.method() == "GET" { "GET, HEAD" } else { route.method() };
            headers.string("Allow", allow.as_bytes());
        } else {
            headers.status(400, "Bad Request");
        }
        headers.nocache();
        headers.end(out)?;
        return Ok(0);
    }
    let repo_path = dir[..offset].to_vec();
    let arg = dir[offset + 1..].to_vec();
    let repository = match open_repository(environment, &repo_path) {
        Ok(repository) => repository,
        Err(error) if missing_repository(&error, &repo_path) => {
            let mut text = b"Not a git repository: '".to_vec();
            text.extend_from_slice(&repo_path);
            text.extend_from_slice(b"'");
            not_found(&mut headers, out, err, &text)?;
            return Ok(0);
        }
        Err(error) => return Err(error),
    };
    if environment.get("GIT_HTTP_EXPORT_ALL").is_none() {
        let marker = repository.git_dir.join("git-daemon-export-ok");
        if rustix::fs::access(&marker, rustix::fs::Access::empty()).is_err() {
            let mut text = b"Repository not exported: '".to_vec();
            text.extend_from_slice(&repo_path);
            text.extend_from_slice(b"'");
            not_found(&mut headers, out, err, &text)?;
            return Ok(0);
        }
    }
    let settings = Settings::read(&repository.config, environment)?;
    let mut service_environment = environment.clone();
    if let Some(protocol) = environment.get("HTTP_GIT_PROTOCOL")
        && service_environment.get("GIT_PROTOCOL").is_none()
    {
        service_environment.set("GIT_PROTOCOL", protocol.to_os_string());
    }
    let directory = repository.git_dir.clone();
    match route {
        Route::Head => dumb::get_head(&repository, environment, &settings, &mut headers, out, err).map(|()| 0),
        Route::InfoRefs => service::get_info_refs(
            repository,
            &service_environment,
            &settings,
            &directory,
            &mut headers,
            out,
            err,
        ),
        Route::Alternates | Route::HttpAlternates => dumb::get_text_file(
            &repository,
            environment,
            &settings,
            &arg,
            &mut headers,
            out,
            err,
        )
        .map(|()| 0),
        Route::InfoPacks => {
            dumb::get_info_packs(&repository, environment, &settings, &mut headers, out, err).map(|()| 0)
        }
        Route::Loose => dumb::get_local_object(
            &repository,
            environment,
            &settings,
            &arg,
            "application/x-git-loose-object",
            &mut headers,
            out,
            err,
        )
        .map(|()| 0),
        Route::Pack => dumb::get_local_object(
            &repository,
            environment,
            &settings,
            &arg,
            "application/x-git-packed-objects",
            &mut headers,
            out,
            err,
        )
        .map(|()| 0),
        Route::Index => dumb::get_local_object(
            &repository,
            environment,
            &settings,
            &arg,
            "application/x-git-packed-objects-toc",
            &mut headers,
            out,
            err,
        )
        .map(|()| 0),
        Route::UploadPack | Route::UploadArchive | Route::ReceivePack => service::service_rpc(
            &arg,
            repository,
            &service_environment,
            &settings,
            &directory,
            input,
            &mut headers,
            out,
            err,
            program,
        ),
    }
}
