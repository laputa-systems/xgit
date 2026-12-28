//! The remote-helper command loop of `git remote-http`. Ported from upstream `remote-curl.c`.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, IsTerminal as _, Read as _, Write};
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

use crate::config::Config;
use crate::connect::{self, ProtocolVersion};
use crate::credential::{self, Credential};
use crate::environment::Environment;
use crate::error::message;
use crate::http::client::{Client, Method, Request};
use crate::http::url::{self, HttpUrl};
use crate::odb::Notices;
use crate::oid::{HashKind, Oid};
use crate::pktline;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Running, Stream};
use crate::trace2;
use crate::{Error, Result};

#[derive(Clone, Debug)]
struct RemoteRef {
    name: Vec<u8>,
    oid: Option<Oid>,
    symref: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
struct Discovery {
    service: Vec<u8>,
    version: ProtocolVersion,
    proto_git: bool,
    body: Vec<u8>,
    refs: Vec<RemoteRef>,
    hash: HashKind,
    hash_set: bool,
}

#[derive(Clone, Debug)]
struct Options {
    verbosity: i32,
    progress: bool,
    thin: bool,
    depth: u64,
    deepen_since: Option<Vec<u8>>,
    deepen_not: Vec<Vec<u8>>,
    push_options: Vec<Vec<u8>>,
    filter: Option<Vec<u8>>,
    check_self_contained_and_connected: bool,
    cloning: bool,
    update_shallow: bool,
    followtags: bool,
    dry_run: bool,
    push_cert: u8,
    deepen_relative: bool,
    from_promisor: bool,
    refetch: bool,
    atomic: bool,
    object_format: bool,
    force_if_includes: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            verbosity: 1,
            progress: std::io::stderr().is_terminal(),
            thin: true,
            depth: 0,
            deepen_since: None,
            deepen_not: Vec::new(),
            push_options: Vec::new(),
            filter: None,
            check_self_contained_and_connected: false,
            cloning: false,
            update_shallow: false,
            followtags: false,
            dry_run: false,
            push_cert: 0,
            deepen_relative: false,
            from_promisor: false,
            refetch: false,
            atomic: false,
            object_format: false,
            force_if_includes: false,
        }
    }
}

struct RemoteCurl<'a> {
    environment: Environment,
    config: Config,
    repository: Option<&'a Repository>,
    directory: &'a std::path::Path,
    repository_hash: HashKind,
    has_repository: bool,
    base: Vec<u8>,
    client: Client,
    options: Options,
    last_discovery: Option<Discovery>,
    cas_options: Vec<Vec<u8>>,
}

pub fn run<'a>(
    environment: &'a Environment,
    repository: Option<&'a Repository>,
    directory: &'a std::path::Path,
    arguments: &[Vec<u8>],
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<u8> {
    if arguments.is_empty() {
        return Err(Error::failed("remote-curl: usage: git remote-curl <remote> [<url>]"));
    }
    let config = match repository {
        Some(repository) => repository.config.clone(),
        None => Config::load(environment, None)?,
    };
    let hash = repository.map_or(HashKind::Sha1, |repository| repository.format.hash);
    let repo_id = repository.map(trace2::RepositoryId::of);
    let raw_url = if let Some(url) = arguments.get(1) {
        url.clone()
    } else {
        match crate::transport::remote_get(environment, &config, repository, hash, Some(&arguments[0]))?
        {
            Some(remote) => remote.url.first().cloned().ok_or_else(|| {
                Error::fatal(message([&"no such remote '" as _, &arguments[0] as _, &"'" as _]))
            })?,
            None => {
                return Err(Error::fatal(message([
                    &"no such remote '" as _,
                    &arguments[0] as _,
                    &"'" as _,
                ])));
            }
        }
    };
    let base = crate::url::str_end_url_with_slash(&raw_url);
    let notices = Notices::default();
    let mut auth = Credential::new();
    let parsed_auth = credential::from_url(&mut auth, &base, &notices);
    let _ = notices.write_to(&mut std::io::stderr().lock());
    parsed_auth?;
    let parsed = url::parse(&base)?;
    let client = Client::new(environment, &config, parsed, repo_id)?;
    let mut remote = RemoteCurl {
        environment: environment.clone(),
        config,
        repository,
        directory,
        repository_hash: hash,
        has_repository: repository.is_some(),
        base,
        client,
        options: Options::default(),
        last_discovery: None,
        cas_options: Vec::new(),
    };
    let status = remote.main_loop(input, out);
    remote.client.save_cookies();
    status
}

/// The client side of a dumb HTTP fetch: runs the walker against the remote directly.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dumb_fetch(
    environment: &Environment,
    config: &Config,
    repository: &Repository,
    directory: &std::path::Path,
    url: &[u8],
    verbosity: i32,
    progress: bool,
    targets: &[Oid],
) -> Result<()> {
    let base = crate::url::str_end_url_with_slash(url);
    let notices = Notices::default();
    let mut auth = Credential::new();
    let parsed_auth = credential::from_url(&mut auth, &base, &notices);
    let _ = notices.write_to(&mut std::io::stderr().lock());
    parsed_auth?;
    let parsed = url::parse(&base)?;
    let repo_id = Some(trace2::RepositoryId::of(repository));
    let mut client = Client::new(environment, config, parsed, repo_id)?;
    let status = super::walker::fetch(
        environment,
        config,
        repository,
        directory,
        &mut client,
        &base,
        repository.format.hash,
        verbosity,
        progress,
        targets,
    );
    client.save_cookies();
    status
}

fn read_command_line(input: &mut dyn BufRead) -> Result<Option<Vec<u8>>> {
    let mut buffer = Vec::new();
    let count = input
        .read_until(b'\n', &mut buffer)
        .map_err(|error| Error::failed(format!("remote-curl: error reading command stream from git: {}", crate::error::errno_text(&error))))?;
    if count == 0 {
        return Ok(None);
    }
    if buffer.last() == Some(&b'\n') {
        buffer.pop();
    }
    if buffer.last() == Some(&b'\r') {
        buffer.pop();
    }
    Ok(Some(buffer))
}

fn write_out(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes)
        .and_then(|()| out.flush())
        .map_err(|error| Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error))))
}

impl RemoteCurl<'_> {
    fn main_loop(&mut self, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<u8> {
        loop {
            let Some(line) = read_command_line(input)? else {
                return Ok(1);
            };
            if line.is_empty() {
                return Ok(0);
            }
            if line.starts_with(b"fetch ") {
                if !self.has_repository {
                    return Err(Error::fatal("remote-curl: fetch attempted without a local repo"));
                }
                let status = self.parse_fetch(&line, input, out)?;
                if status != 0 {
                    return Ok(status);
                }
                write_out(out, b"\n")?;
                continue;
            }
            if line == b"list" || line.starts_with(b"list ") {
                let for_push = line.len() > 4 && line[4..].windows(8).any(|window| window == b"for-push");
                let discovery = self.discover_refs(if for_push { b"git-receive-pack" } else { b"git-upload-pack" }, for_push)?;
                self.output_refs(&discovery, out)?;
                continue;
            }
            if line.starts_with(b"push ") {
                let status = self.parse_push(&line, input, out)?;
                write_out(out, b"\n")?;
                if status != 0 {
                    return Ok(status);
                }
                continue;
            }
            if let Some(arg) = line.strip_prefix(b"option ") {
                let (name, value) = match arg.iter().position(|&byte| byte == b' ') {
                    Some(at) => (&arg[..at], &arg[at + 1..]),
                    None => (arg, b"true".as_slice()),
                };
                match self.set_option(name, value)? {
                    Some(0) => write_out(out, b"ok\n")?,
                    Some(-1) => write_out(out, b"error invalid value\n")?,
                    _ => write_out(out, b"unsupported\n")?,
                }
                continue;
            }
            if let Some(arg) = line.strip_prefix(b"get ") {
                self.parse_get(arg, out)?;
                continue;
            }
            if line == b"capabilities" {
                write_out(
                    out,
                    b"stateless-connect\nfetch\nget\noption\npush\ncheck-connectivity\nobject-format\n\n",
                )?;
                continue;
            }
            if let Some(arg) = line.strip_prefix(b"stateless-connect ") {
                if self.stateless_connect(arg, input, out)? {
                    return Ok(0);
                }
                continue;
            }
            if let Some(arg) = line.strip_prefix(b"stateless-rpc ") {
                if self.stateless_rpc(arg, input, out)? {
                    return Ok(0);
                }
                continue;
            }
            return Err(Error::failed(message([
                &"remote-curl: unknown command '" as _,
                &line as _,
                &"' from git" as _,
            ])));
        }
    }

    fn output_refs(&mut self, discovery: &Discovery, out: &mut dyn Write) -> Result<()> {
        let mut block = Vec::new();
        if !discovery.proto_git {
            block.extend_from_slice(b":dumb\n");
        }
        if self.options.object_format && discovery.hash_set {
            let mut line = b":object-format ".to_vec();
            line.extend_from_slice(discovery.hash.name().as_bytes());
            line.push(b'\n');
            write_out(out, &line)?;
        }
        for reference in &discovery.refs {
            if let Some(target) = &reference.symref {
                block.push(b'@');
                block.extend_from_slice(target);
                block.push(b' ');
                block.extend_from_slice(&reference.name);
                block.push(b'\n');
            } else if let Some(oid) = reference.oid {
                block.extend_from_slice(oid.to_string().as_bytes());
                block.push(b' ');
                block.extend_from_slice(&reference.name);
                block.push(b'\n');
            }
        }
        block.push(b'\n');
        write_out(out, &block)
    }

    fn set_option(&mut self, name: &[u8], value: &[u8]) -> Result<Option<i32>> {
        fn bool_value(value: &[u8], slot: &mut bool) -> Option<i32> {
            match value {
                b"true" => {
                    *slot = true;
                    Some(0)
                }
                b"false" => {
                    *slot = false;
                    Some(0)
                }
                _ => Some(-1),
            }
        }
        if b"verbosity".starts_with(name) {
            let text = std::str::from_utf8(value).ok();
            let Ok(number) = text.unwrap_or("").parse::<i32>() else { return Ok(Some(-1)) };
            self.options.verbosity = number;
            return Ok(Some(0));
        }
        if b"progress".starts_with(name) {
            return Ok(bool_value(value, &mut self.options.progress));
        }
        if b"depth".starts_with(name) {
            let text = std::str::from_utf8(value).ok();
            let Ok(number) = text.unwrap_or("").parse::<u64>() else { return Ok(Some(-1)) };
            self.options.depth = number;
            return Ok(Some(0));
        }
        if b"deepen-since".starts_with(name) {
            self.options.deepen_since = Some(value.to_vec());
            return Ok(Some(0));
        }
        if b"deepen-not".starts_with(name) {
            self.options.deepen_not.push(value.to_vec());
            return Ok(Some(0));
        }
        if b"deepen-relative".starts_with(name) {
            return Ok(bool_value(value, &mut self.options.deepen_relative));
        }
        if b"followtags".starts_with(name) {
            return Ok(bool_value(value, &mut self.options.followtags));
        }
        if b"dry-run".starts_with(name) {
            return Ok(bool_value(value, &mut self.options.dry_run));
        }
        if b"check-connectivity".starts_with(name) {
            return Ok(bool_value(value, &mut self.options.check_self_contained_and_connected));
        }
        if b"cas".starts_with(name) {
            let mut option = b"--force-with-lease=".to_vec();
            if value.first() != Some(&b'"') {
                option.extend_from_slice(value);
            } else {
                let Some((unquoted, _)) = crate::quote::unquote_c_style(value) else { return Ok(Some(-1)) };
                option.extend_from_slice(&unquoted);
            }
            self.cas_options.push(option);
            return Ok(Some(0));
        }
        if b"force-if-includes".starts_with(name) {
            return Ok(bool_value(value, &mut self.options.force_if_includes));
        }
        if b"cloning".starts_with(name) {
            return Ok(bool_value(value, &mut self.options.cloning));
        }
        if b"update-shallow".starts_with(name) {
            return Ok(bool_value(value, &mut self.options.update_shallow));
        }
        if b"pushcert".starts_with(name) {
            self.options.push_cert = match value {
                b"true" => 2,
                b"false" => 0,
                b"if-asked" => 1,
                _ => return Ok(Some(-1)),
            };
            return Ok(Some(0));
        }
        if b"atomic".starts_with(name) {
            return Ok(bool_value(value, &mut self.options.atomic));
        }
        if b"thin".starts_with(name) {
            return Ok(bool_value(value, &mut self.options.thin));
        }
        if b"push-option".starts_with(name) {
            if value.first() != Some(&b'"') {
                self.options.push_options.push(value.to_vec());
            } else {
                let Some((unquoted, _)) = crate::quote::unquote_c_style(value) else {
                    return Err(Error::fatal(message([
                        &"invalid quoting in push-option value: '" as _,
                        &value as _,
                        &"'" as _,
                    ])));
                };
                self.options.push_options.push(unquoted);
            }
            return Ok(Some(0));
        }
        if b"family".starts_with(name) {
            self.client.family = match value {
                b"ipv4" => crate::http::client::Family::Ipv4,
                b"ipv6" => crate::http::client::Family::Ipv6,
                b"all" => crate::http::client::Family::All,
                _ => return Ok(Some(-1)),
            };
            return Ok(Some(0));
        }
        if b"from-promisor".starts_with(name) {
            self.options.from_promisor = true;
            return Ok(Some(0));
        }
        if b"refetch".starts_with(name) {
            self.options.refetch = true;
            return Ok(Some(0));
        }
        if b"filter".starts_with(name) {
            self.options.filter = Some(value.to_vec());
            return Ok(Some(0));
        }
        if b"object-format".starts_with(name) {
            self.options.object_format = true;
            if value != b"true" {
                return Err(Error::fatal(message([
                    &"unknown value for object-format: " as _,
                    &value as _,
                ])));
            }
            return Ok(Some(0));
        }
        Ok(Some(1))
    }
}

fn anonymize_url(url: &[u8]) -> Vec<u8> {
    let Some(sep) = url.windows(3).position(|window| window == b"://") else { return url.to_vec() };
    let rest = &url[sep + 3..];
    let end = rest.iter().position(|&byte| matches!(byte, b'/' | b'?' | b'#')).unwrap_or(rest.len());
    let authority = &rest[..end];
    let Some(at) = authority.iter().rposition(|&byte| byte == b'@') else { return url.to_vec() };
    let mut out = url[..sep + 3].to_vec();
    out.extend_from_slice(&authority[at + 1..]);
    out.extend_from_slice(&rest[end..]);
    out
}

fn normalize_content_type(raw: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    let mut media = Vec::new();
    let mut charset = None;
    let mut parts = raw.split(|&byte| byte == b';');
    if let Some(first) = parts.next() {
        for &byte in first {
            if !byte.is_ascii_whitespace() {
                media.push(byte.to_ascii_lowercase());
            }
        }
    }
    for part in parts {
        let trimmed = part.trim_ascii();
        if trimmed.len() >= 8 && trimmed[..8].eq_ignore_ascii_case(b"charset=") {
            charset = Some(trimmed[8..].trim_ascii().to_vec());
        }
    }
    (media, charset)
}

fn show_http_message(content_type: &[u8], charset: Option<&[u8]>, body: &[u8]) -> bool {
    let (media, _) = normalize_content_type(content_type);
    if media != b"text/plain" {
        return false;
    }
    let _ = charset;
    let trimmed = body.trim_ascii();
    if trimmed.is_empty() {
        return false;
    }
    let mut out = Vec::new();
    for line in trimmed.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        out.extend_from_slice(b"remote: ");
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    let _ = std::io::stderr().write_all(&out);
    true
}

fn initial_contact_error(unexpected: bool) -> Error {
    if unexpected {
        return Error::fatal("the remote end hung up upon initial contact");
    }
    Error::fatal("Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.")
}

impl RemoteCurl<'_> {
    fn http_get(
        &mut self,
        target: &[u8],
        initial: bool,
        no_cache: bool,
        update_base: bool,
        extra: Vec<Vec<u8>>,
    ) -> Result<(crate::http::client::Response, Vec<u8>)> {
        let parsed: HttpUrl = url::parse(target)?;
        let mut headers = self.client.settings.extra_headers.clone();
        if let Some(language) = self.client.accept_language.clone() {
            headers.push(language);
        }
        if no_cache {
            headers.push(b"Pragma: no-cache".to_vec());
        }
        headers.extend(extra);
        let verbosity = self.options.verbosity;
        let request = Request {
            method: Method::Get,
            url: parsed,
            headers,
            body: b"",
            initial,
            update_base,
            all_capabilities: true,
            probe: false,
            service: None,
            verbosity,
        };
        let mut body = Vec::new();
        let mut sink = |chunk: &[u8]| -> Result<()> {
            body.extend_from_slice(chunk);
            Ok(())
        };
        let response = self.client.execute(&request, &mut sink)?;
        if body.is_empty() && !response.body.is_empty() {
            body = response.body.clone();
        }
        Ok((response, body))
    }

    fn discover_refs(&mut self, service: &[u8], for_push: bool) -> Result<Discovery> {
        if let Some(last) = &self.last_discovery
            && last.service == service
        {
            return Ok(last.clone());
        }
        self.last_discovery = None;
        let version_config = connect::client_protocol_version(&self.environment, &self.config)?;
        let version = if version_config == ProtocolVersion::V2 && service != b"git-upload-pack" {
            ProtocolVersion::V0
        } else {
            version_config
        };
        let maybe_smart = self.environment.flag("GIT_SMART_HTTP", true)?;
        let mut refs_url = self.base.clone();
        refs_url.extend_from_slice(b"info/refs");
        if maybe_smart {
            refs_url.push(if refs_url.contains(&b'?') { b'&' } else { b'?' });
            refs_url.extend_from_slice(b"service=");
            refs_url.extend_from_slice(service);
        }
        let mut headers = Vec::new();
        if version.number() > 0 {
            let mut header = b"Git-Protocol: version=".to_vec();
            header.extend_from_slice(version.number().to_string().as_bytes());
            headers.push(header);
        }
        let (response, body) = self.http_get(&refs_url, true, true, true, headers)?;
        if self.client.redirected {
            self.base = self.client.base_url.absolute();
        }
        let anon = anonymize_url(&self.base);
        let content_type = response.header(b"content-type").unwrap_or_default().to_vec();
        let (media, charset) = normalize_content_type(&content_type);
        if self.client.redirected && self.options.verbosity != 0 {
            let mut line = b"warning: redirecting to ".to_vec();
            line.extend_from_slice(&anon);
            line.push(b'\n');
            let _ = std::io::stderr().write_all(&line);
        }
        self.client.redirected = false;
        match response.status {
            200 => {}
            404 => {
                show_http_message(&content_type, charset.as_deref(), &body);
                return Err(Error::fatal(message([
                    &"repository '" as _,
                    &anon as _,
                    &"' not found" as _,
                ])));
            }
            401 => {
                show_http_message(&content_type, charset.as_deref(), &body);
                return Err(Error::fatal(message([
                    &"Authentication failed for '" as _,
                    &anon as _,
                    &"'" as _,
                ])));
            }
            status if crate::http::client::is_retryable_status(&self.client.settings, status) => {
                show_http_message(&content_type, charset.as_deref(), &body);
                let retry_after = crate::http::client::parse_retry_after(&response);
                if let Some(seconds) = retry_after.filter(|seconds| *seconds > 0) {
                    return Err(Error::fatal(message([
                        &"rate limited by '" as _,
                        &anon as _,
                        &"', please try again in " as _,
                        &seconds.to_string() as _,
                        &" seconds" as _,
                    ])));
                }
                return Err(Error::fatal(message([
                    &"rate limited by '" as _,
                    &anon as _,
                    &"', please try again later" as _,
                ])));
            }
            status => {
                show_http_message(&content_type, charset.as_deref(), &body);
                return Err(Error::fatal(message([
                    &"unable to access '" as _,
                    &anon as _,
                    &"': The requested URL returned error: " as _,
                    &status.to_string() as _,
                ])));
            }
        }
        let mut discovery = Discovery {
            service: service.to_vec(),
            version: ProtocolVersion::V0,
            proto_git: false,
            body,
            refs: Vec::new(),
            hash: self.repository_hash,
            hash_set: false,
        };
        if maybe_smart {
            self.check_smart_http(&mut discovery, service, &media)?;
        }
        if discovery.proto_git {
            self.parse_git_refs(&mut discovery, for_push)?;
        } else {
            self.parse_info_refs(&mut discovery)?;
        }
        if discovery.hash_set {
            self.repository_hash = discovery.hash;
        }
        self.last_discovery = Some(discovery.clone());
        Ok(discovery)
    }

    fn check_smart_http(&self, discovery: &mut Discovery, service: &[u8], media: &[u8]) -> Result<()> {
        let mut expected = b"application/x-".to_vec();
        expected.extend_from_slice(service);
        expected.extend_from_slice(b"-advertisement");
        if media != expected.as_slice() {
            return Ok(());
        }
        let mut cursor = std::io::Cursor::new(discovery.body.as_slice());
        let first = match pktline::read(&mut cursor) {
            Ok(pktline::Packet::Data(data)) => data,
            Ok(_) => return Err(Error::fatal("invalid server response; expected service, got flush packet")),
            Err(error) => return Err(Error::fatal(error.message())),
        };
        let line = first.strip_suffix(b"\n").unwrap_or(&first);
        if let Some(rest) = line.strip_prefix(b"# service=") {
            if rest != service {
                return Err(Error::fatal(message([
                    &"invalid server response; got '" as _,
                    &line as _,
                    &"'" as _,
                ])));
            }
            loop {
                match pktline::read(&mut cursor) {
                    Ok(pktline::Packet::Data(_)) => {}
                    Ok(_) => break,
                    Err(pktline::ReadError::Closed) => break,
                    Err(error) => return Err(Error::fatal(error.message())),
                }
            }
            let position = cursor.position() as usize;
            discovery.body = discovery.body[position..].to_vec();
            discovery.proto_git = true;
            Ok(())
        } else if line == b"version 2" {
            discovery.proto_git = true;
            Ok(())
        } else {
            Err(Error::fatal(message([
                &"invalid server response; got '" as _,
                &line as _,
                &"'" as _,
            ])))
        }
    }
}

enum Pkt {
    Data(Vec<u8>),
    Marker,
    Closed,
}

fn next_packet(cursor: &mut std::io::Cursor<&[u8]>) -> Result<Pkt> {
    match pktline::read(cursor) {
        Ok(pktline::Packet::Data(data)) => Ok(Pkt::Data(data)),
        Ok(pktline::Packet::Flush) => Ok(Pkt::Marker),
        Ok(pktline::Packet::Delim) | Ok(pktline::Packet::ResponseEnd) => {
            Err(Error::fatal("invalid packet"))
        }
        Err(pktline::ReadError::Closed) => Ok(Pkt::Closed),
        Err(error) => Err(Error::fatal(error.message())),
    }
}

fn split_nul(line: &[u8]) -> (&[u8], Option<&[u8]>) {
    match line.iter().position(|&byte| byte == 0) {
        Some(nul) => (&line[..nul], Some(&line[nul + 1..])),
        None => (line, None),
    }
}

fn check_normal_ref(name: &[u8]) -> bool {
    let Some(rest) = name.strip_prefix(b"refs/") else { return false };
    crate::refname::check_refname_format(
        rest,
        crate::refname::RefNameOptions { allow_onelevel: true, refspec_pattern: false },
    )
}

impl RemoteCurl<'_> {
    fn parse_git_refs(&mut self, discovery: &mut Discovery, for_push: bool) -> Result<()> {
        let mut cursor = std::io::Cursor::new(discovery.body.as_slice());
        let mut pending: Option<Vec<u8>> = None;
        let mut version = ProtocolVersion::V0;
        match next_packet(&mut cursor)? {
            Pkt::Closed => return Err(initial_contact_error(false)),
            Pkt::Marker => {
                discovery.version = ProtocolVersion::V0;
                discovery.hash = HashKind::Sha1;
                discovery.hash_set = true;
                discovery.refs.clear();
                return Ok(());
            }
            Pkt::Data(data) => {
                let line = data.strip_suffix(b"\n").unwrap_or(&data);
                if line == b"version 2" {
                    let mut hash = HashKind::Sha1;
                    loop {
                        match next_packet(&mut cursor)? {
                            Pkt::Data(data) => {
                                let line = data.strip_suffix(b"\n").unwrap_or(&data);
                                if let Some(value) = line.strip_prefix(b"object-format=") {
                                    if let Some(kind) = HashKind::from_name(value) {
                                        hash = kind;
                                    }
                                }
                            }
                            Pkt::Marker => break,
                            Pkt::Closed => return Err(Error::fatal("expected flush after capabilities")),
                        }
                    }
                    discovery.version = ProtocolVersion::V2;
                    discovery.hash = hash;
                    discovery.hash_set = false;
                    discovery.refs.clear();
                    return Ok(());
                }
                if line == b"version 1" {
                    version = ProtocolVersion::V1;
                } else if line == b"version 0" {
                    return Err(Error::fatal("protocol error: server explicitly said version 0"));
                } else {
                    pending = Some(line.to_vec());
                }
            }
        }
        let mut refs: Vec<RemoteRef> = Vec::new();
        let mut symrefs: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut hash = HashKind::Sha1;
        let mut first = true;
        let mut allow_refs = true;
        loop {
            let data = match pending.take() {
                Some(line) => line,
                None => match next_packet(&mut cursor)? {
                    Pkt::Data(mut data) => {
                        if data.last() == Some(&b'\n') {
                            data.pop();
                        }
                        data
                    }
                    Pkt::Marker => break,
                    Pkt::Closed => return Err(Error::fatal("the remote end hung up upon initial contact")),
                },
            };
            let (content, caps) = split_nul(&data);
            if first {
                first = false;
                if let Some(caps) = caps {
                    for token in caps.split(|&byte| byte == b' ') {
                        if let Some(value) = token.strip_prefix(b"object-format=") {
                            if let Some(kind) = HashKind::from_name(value) {
                                hash = kind;
                            }
                        } else if let Some(value) = token.strip_prefix(b"symref=") {
                            if let Some(colon) = value.iter().position(|&byte| byte == b':') {
                                let (name, target) = (&value[..colon], &value[colon + 1..]);
                                let options = crate::refname::RefNameOptions {
                                    allow_onelevel: true,
                                    refspec_pattern: false,
                                };
                                if crate::refname::check_refname_format(name, options)
                                    && crate::refname::check_refname_format(target, options)
                                {
                                    symrefs.push((name.to_vec(), target.to_vec()));
                                }
                            }
                        }
                    }
                }
                discovery.hash = hash;
                discovery.hash_set = true;
            } else if let Some(after) = caps {
                let mut line = b"warning: ignoring capabilities after first line '".to_vec();
                line.extend_from_slice(after);
                line.extend_from_slice(b"'\n");
                let _ = std::io::stderr().write_all(&line);
            }
            if content.starts_with(b"ERR ") {
                let rest = &content[4..];
                return Err(Error::fatal(message([&"remote error: " as _, &rest as _])));
            }
            if let Some(arg) = content.strip_prefix(b"shallow ") {
                if arg.len() != hash.hex_len() || Oid::from_hex(hash, arg).is_none() {
                    return Err(Error::fatal(message([
                        &"protocol error: expected shallow sha-1, got '" as _,
                        &arg as _,
                        &"'" as _,
                    ])));
                }
                continue;
            }
            let hex_len = hash.hex_len();
            let parsed = content
                .get(..hex_len)
                .and_then(|hex| Oid::from_hex(hash, hex))
                .filter(|_| content.get(hex_len) == Some(&b' '));
            let Some(oid) = parsed else {
                return Err(Error::fatal(message([
                    &"protocol error: unexpected '" as _,
                    &content as _,
                    &"'" as _,
                ])));
            };
            let name = &content[hex_len + 1..];
            if oid.is_null() && name == b"capabilities^{}" && refs.is_empty() && allow_refs {
                allow_refs = false;
                continue;
            }
            if name == b".have" {
                continue;
            }
            if name == b"capabilities^{}" {
                return Err(Error::fatal("protocol error: unexpected capabilities^{}"));
            }
            if !allow_refs {
                return Err(Error::fatal(message([
                    &"protocol error: unexpected '" as _,
                    &content as _,
                    &"'" as _,
                ])));
            }
            if for_push && !check_normal_ref(name) {
                continue;
            }
            refs.push(RemoteRef { name: name.to_vec(), oid: Some(oid), symref: None });
        }
        for (name, target) in symrefs {
            for reference in &mut refs {
                if reference.name == name {
                    reference.symref = Some(target.clone());
                }
            }
        }
        discovery.version = version;
        discovery.hash = hash;
        discovery.hash_set = true;
        discovery.refs = refs;
        Ok(())
    }

    fn parse_info_refs(&mut self, discovery: &mut Discovery) -> Result<()> {
        let anon = anonymize_url(&self.base);
        let hash = match discovery.body.iter().position(|&byte| byte == b'\t') {
            Some(tab) => match tab / 2 {
                20 => HashKind::Sha1,
                32 => HashKind::Sha256,
                _ => {
                    return Err(Error::fatal(message([
                        &anon as _,
                        &"info/refs not valid: could not determine hash algorithm; is this a git repository?" as _,
                    ])));
                }
            },
            None => HashKind::Sha1,
        };
        let mut refs = Vec::new();
        for line in discovery.body.split(|&byte| byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            let Some(tab) = line.iter().position(|&byte| byte == b'\t') else {
                return Err(Error::fatal(message([
                    &anon as _,
                    &"info/refs not valid: is this a git repository?" as _,
                ])));
            };
            let oid = line
                .get(..tab)
                .filter(|hex| hex.len() == hash.hex_len())
                .and_then(|hex| Oid::from_hex(hash, hex));
            let Some(oid) = oid else {
                return Err(Error::fatal(message([
                    &anon as _,
                    &"info/refs not valid: is this a git repository?" as _,
                ])));
            };
            refs.push(RemoteRef { name: line[tab + 1..].to_vec(), oid: Some(oid), symref: None });
        }
        let head_target = url::quote_ref_url(&self.base, b"HEAD");
        if let Ok((response, body)) = self.http_get(&head_target, false, true, false, Vec::new())
            && response.status == 200
        {
            let text = body.trim_ascii();
            if text.len() == hash.hex_len()
                && let Some(oid) = Oid::from_hex(hash, text)
            {
                refs.insert(0, RemoteRef { name: b"HEAD".to_vec(), oid: Some(oid), symref: None });
            } else if let Some(target) = text.strip_prefix(b"ref: ") {
                let target = target.to_vec();
                if let Some(found) = refs.iter().find(|reference| reference.name == target) {
                    let oid = found.oid;
                    refs.insert(
                        0,
                        RemoteRef {
                            name: b"HEAD".to_vec(),
                            oid,
                            symref: Some(target),
                        },
                    );
                }
            }
        }
        discovery.version = ProtocolVersion::V0;
        discovery.hash = hash;
        discovery.hash_set = true;
        discovery.refs = refs;
        Ok(())
    }

    fn rpc_headers(&self, service_name: &[u8], version: ProtocolVersion) -> Vec<Vec<u8>> {
        let mut headers = self.client.settings.extra_headers.clone();
        let mut content_type = b"Content-Type: application/x-".to_vec();
        content_type.extend_from_slice(service_name);
        content_type.extend_from_slice(b"-request");
        headers.push(content_type);
        let mut accept = b"Accept: application/x-".to_vec();
        accept.extend_from_slice(service_name);
        accept.extend_from_slice(b"-result");
        headers.push(accept);
        if let Some(language) = self.client.accept_language.clone() {
            headers.push(language);
        }
        if version.number() > 0 {
            let mut header = b"Git-Protocol: version=".to_vec();
            header.extend_from_slice(version.number().to_string().as_bytes());
            headers.push(header);
        }
        headers
    }

    #[allow(clippy::too_many_arguments)]
    fn post_rpc(
        &mut self,
        parsed_service: &HttpUrl,
        headers: &[Vec<u8>],
        service_name: &[u8],
        body: &[u8],
        check_pktline: bool,
        response_end: bool,
        out: &mut dyn Write,
    ) -> Result<bool> {
        let verbosity = self.options.verbosity;
        let post = Request {
            method: Method::Post,
            url: parsed_service.clone(),
            headers: headers.to_vec(),
            body,
            initial: false,
            update_base: false,
            all_capabilities: false,
            probe: false,
            service: Some(service_name.to_vec()),
            verbosity,
        };
        let mut check = PktCheck::default();
        let mut any_written = false;
        let mut failed = false;
        let result = {
            let mut sink = |chunk: &[u8]| -> Result<()> {
                if !chunk.is_empty() {
                    any_written = true;
                }
                if check_pktline {
                    check.check(chunk)?;
                }
                out.write_all(chunk).map_err(|error| {
                    Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error)))
                })
            };
            self.client.execute(&post, &mut sink)
        };
        let mut stop = false;
        match result {
            Ok(response) if response.status == 200 => {
                if !any_written {
                    failed = true;
                }
            }
            Ok(response) => {
                let line = format!("error: RPC failed; HTTP {}\n", response.status);
                let _ = std::io::stderr().write_all(line.as_bytes());
                failed = true;
                stop = true;
            }
            Err(error) => return Err(error),
        }
        if check.len_filled > 0 {
            let line = format!("error: {} bytes of length header were received\n", check.len_filled);
            let _ = std::io::stderr().write_all(line.as_bytes());
            failed = true;
        }
        if check.remaining > 0 {
            let line = format!("error: {} bytes of body are still expected\n", check.remaining);
            let _ = std::io::stderr().write_all(line.as_bytes());
            failed = true;
        }
        out.flush().map_err(|error| {
            Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error)))
        })?;
        if response_end {
            write_out(out, b"0002")?;
        }
        Ok(failed || stop)
    }

    fn stateless_connect(
        &mut self,
        service_name: &[u8],
        input: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> Result<bool> {
        let discovery_service = if service_name == b"git-upload-archive" {
            b"git-upload-pack".as_slice()
        } else {
            service_name
        };
        let discovery = self.discover_refs(discovery_service, false)?;
        if discovery.version != ProtocolVersion::V2 {
            write_out(out, b"fallback\n")?;
            return Ok(false);
        }
        write_out(out, b"\n")?;
        let mut service_url = self.base.clone();
        service_url.extend_from_slice(service_name);
        let parsed_service = url::parse(&service_url)?;
        let headers = self.rpc_headers(service_name, discovery.version);
        out.write_all(&discovery.body)
            .and_then(|()| out.flush())
            .map_err(|error| Error::fatal(format!("write failure on standard output: {}", crate::error::errno_text(&error))))?;
        loop {
            let mut request = Vec::new();
            match read_request_until_flush(input, &mut request)? {
                RequestRead::Eof => return Ok(true),
                RequestRead::Flushed => {}
            }
            if self.post_rpc(&parsed_service, &headers, service_name, &request, true, true, out)? {
                return Ok(true);
            }
        }
    }

    fn stateless_rpc(
        &mut self,
        service_name: &[u8],
        input: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> Result<bool> {
        let discovery = self.discover_refs(service_name, service_name == b"git-receive-pack")?;
        if !discovery.proto_git {
            return Err(Error::unsupported(if service_name == b"git-receive-pack" {
                "dumb HTTP push"
            } else {
                "dumb HTTP fetch"
            }));
        }
        let mut service_url = self.base.clone();
        service_url.extend_from_slice(service_name);
        let parsed_service = url::parse(&service_url)?;
        let headers = self.rpc_headers(service_name, discovery.version);
        write_out(out, &discovery.body)?;
        loop {
            let Some(body) = read_outer_request(input)? else { return Ok(true) };
            if self.post_rpc(&parsed_service, &headers, service_name, &body, false, false, out)? {
                return Ok(true);
            }
        }
    }

    fn start_git(&self, arguments: Vec<Vec<u8>>) -> Result<Running> {
        let mut child_environment = self.environment.clone();
        let program = crate::transport::git_program(&mut child_environment);
        let mut words = vec![program];
        for argument in arguments {
            words.push(OsString::from_vec(argument));
        }
        let mut process = ChildProcess::new(&child_environment, words);
        process.stdin = Stream::Pipe;
        process.stdout = Stream::Pipe;
        process.stderr = Stream::Inherit;
        let notices = Notices::default();
        process.start(&notices).map_err(|error| {
            let _ = notices.write_to(&mut std::io::stderr().lock());
            Error::fatal(format!("unable to run remote command: {}", crate::error::errno_text(&error)))
        })
    }

    fn rpc_service(
        &mut self,
        service_name: &[u8],
        discovery: &Discovery,
        arguments: &[Vec<u8>],
        preamble: &[u8],
    ) -> Result<(bool, Vec<u8>)> {
        let mut running = self.start_git(arguments.to_vec())?;
        let Some(mut child_in) = running.stdin.take() else {
            return Err(Error::fatal("unable to run remote command"));
        };
        let Some(child_out) = running.stdout.take() else {
            return Err(Error::fatal("unable to run remote command"));
        };
        let mut initial = preamble.to_vec();
        initial.extend_from_slice(&discovery.body);
        if let Err(error) = child_in.write_all(&initial).and_then(|()| child_in.flush()) {
            let _ = std::io::stderr().write_all(
                format!("write failure on standard output: {}\n", crate::error::errno_text(&error)).as_bytes(),
            );
        }
        let mut service_url = self.base.clone();
        service_url.extend_from_slice(service_name);
        let parsed_service = url::parse(&service_url)?;
        let headers = self.rpc_headers(service_name, discovery.version);
        let mut child_out = BufReader::new(child_out);
        let mut err = false;
        loop {
            match read_outer_request(&mut child_out)? {
                None => break,
                Some(body) => {
                    if self.post_rpc(&parsed_service, &headers, service_name, &body, false, false, &mut child_in)? {
                        err = true;
                        break;
                    }
                }
            }
        }
        let _ = child_in.flush();
        drop(child_in);
        let mut result = Vec::new();
        let read = child_out.read_to_end(&mut result);
        drop(child_out);
        if read.is_err() {
            err = true;
        }
        let status = running.finish();
        if status != 0 {
            err = true;
        }
        Ok((err, result))
    }

    fn parse_get(&mut self, arg: &[u8], out: &mut dyn Write) -> Result<()> {
        let Some(space) = arg.iter().position(|&byte| byte == b' ') else {
            return Err(Error::fatal("protocol error: expected '<url> <path>', missing space"));
        };
        let url = &arg[..space];
        let path = &arg[space + 1..];
        if !self.download_file(url, path)? {
            return Err(Error::fatal(message([
                &"failed to download file at URL '" as _,
                &url as _,
                &"'" as _,
            ])));
        }
        write_out(out, b"\n")?;
        Ok(())
    }

    fn download_file(&mut self, url_bytes: &[u8], path: &[u8]) -> Result<bool> {
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::path::Path::new(std::ffi::OsStr::from_bytes(path));
        let mut temp = path.as_os_str().as_bytes().to_vec();
        temp.extend_from_slice(b".temp");
        let temp = PathBuf::from(std::ffi::OsStr::from_bytes(&temp));
        let existing = std::fs::metadata(&temp).map(|meta| meta.len()).unwrap_or(0);
        let parsed = url::parse(url_bytes)?;
        let mut headers = self.client.settings.extra_headers.clone();
        if let Some(language) = self.client.accept_language.clone() {
            headers.push(language);
        }
        if existing > 0 {
            headers.push(format!("Range: bytes={existing}-").into_bytes());
        }
        let target = url::parse(&parsed.absolute())?;
        let verbosity = self.options.verbosity;
        let request = Request {
            method: Method::Get,
            url: target,
            headers,
            body: b"",
            initial: false,
            update_base: false,
            all_capabilities: true,
            probe: false,
            service: None,
            verbosity,
        };
        let mut file = if existing > 0 {
            std::fs::OpenOptions::new().append(true).open(&temp)
        } else {
            std::fs::OpenOptions::new().create(true).truncate(true).write(true).open(&temp)
        }
        .map_err(|error| Error::io("Unable to open local file", &temp, &error))?;
        let mut write_error = None;
        let mut sink = |chunk: &[u8]| -> Result<()> {
            if let Err(error) = std::io::Write::write_all(&mut file, chunk) {
                write_error = Some(error);
                return Err(Error::fatal("unable to write local file"));
            }
            Ok(())
        };
        let response = self.client.execute(&request, &mut sink)?;
        drop(file);
        if let Some(error) = write_error {
            return Err(Error::io("Unable to write local file", &temp, &error));
        }
        if response.status != 200 {
            return Ok(false);
        }
        std::fs::rename(&temp, path).map_err(|error| Error::io("Unable to rename", &temp, &error))?;
        Ok(true)
    }

    fn parse_fetch(&mut self, first: &[u8], input: &mut dyn BufRead, out: &mut dyn Write) -> Result<u8> {
        let mut line = first.to_vec();
        let hash = self.repository_hash;
        let hex_len = hash.hex_len();
        let mut refs: Vec<(Oid, Vec<u8>)> = Vec::new();
        loop {
            if !line.starts_with(b"fetch ") {
                return Err(Error::fatal(message([
                    &"http transport does not support " as _,
                    &line as _,
                ])));
            }
            let rest = &line[6..];
            let parsed = rest
                .get(..hex_len)
                .and_then(|hex| Oid::from_hex(hash, hex))
                .filter(|_| rest.len() == hex_len || rest[hex_len] == b' ');
            let Some(oid) = parsed else {
                return Err(Error::fatal(message([
                    &"protocol error: expected sha/ref, got '" as _,
                    &rest as _,
                    &"'" as _,
                ])));
            };
            let name = if rest.len() > hex_len { rest[hex_len + 1..].to_vec() } else { Vec::new() };
            refs.push((oid, name));
            let Some(next) = read_command_line(input)? else { return Ok(0) };
            if next.is_empty() {
                break;
            }
            line = next;
        }
        let discovery = self.discover_refs(b"git-upload-pack", false)?;
        if !discovery.proto_git {
            if self.options.depth > 0 || self.options.deepen_since.is_some() {
                return Err(Error::fatal("dumb http transport does not support shallow capabilities"));
            }
            let repository = self
                .repository
                .ok_or_else(|| Error::fatal("remote-curl: fetch attempted without a local repo"))?;
            let targets: Vec<Oid> = refs.iter().map(|(oid, _)| *oid).collect();
            super::walker::fetch(
                &self.environment,
                &self.config,
                repository,
                self.directory,
                &mut self.client,
                &self.base,
                self.repository_hash,
                self.options.verbosity,
                self.options.progress,
                &targets,
            )?;
            return Ok(0);
        }
        let mut preamble = Vec::new();
        for (oid, name) in &refs {
            if name.is_empty() {
                return Err(Error::fatal("cannot fetch by sha1 over smart http"));
            }
            let mut text = format!("{oid} ").into_bytes();
            text.extend_from_slice(name);
            text.push(b'\n');
            pktline::write(&mut preamble, &text).map_err(|error| Error::fatal(error.message()))?;
        }
        pktline::write_flush(&mut preamble)
            .map_err(|error| Error::fatal(format!("packet write failed: {error}")))?;
        let mut arguments: Vec<Vec<u8>> = vec![
            b"fetch-pack".to_vec(),
            b"--stateless-rpc".to_vec(),
            b"--stdin".to_vec(),
            b"--lock-pack".to_vec(),
        ];
        let options = &self.options;
        if options.followtags {
            arguments.push(b"--include-tag".to_vec());
        }
        if options.thin {
            arguments.push(b"--thin".to_vec());
        }
        if options.verbosity >= 3 {
            arguments.push(b"-v".to_vec());
            arguments.push(b"-v".to_vec());
        }
        if options.check_self_contained_and_connected {
            arguments.push(b"--check-self-contained-and-connected".to_vec());
        }
        if options.cloning {
            arguments.push(b"--cloning".to_vec());
        }
        if options.update_shallow {
            arguments.push(b"--update-shallow".to_vec());
        }
        if !options.progress {
            arguments.push(b"--no-progress".to_vec());
        }
        if options.depth > 0 {
            arguments.push(format!("--depth={}", options.depth).into_bytes());
        }
        if let Some(since) = &options.deepen_since {
            let mut argument = b"--shallow-since=".to_vec();
            argument.extend_from_slice(since);
            arguments.push(argument);
        }
        for name in &options.deepen_not {
            let mut argument = b"--shallow-exclude=".to_vec();
            argument.extend_from_slice(name);
            arguments.push(argument);
        }
        if options.deepen_relative && options.depth > 0 {
            arguments.push(b"--deepen-relative".to_vec());
        }
        if options.from_promisor {
            arguments.push(b"--from-promisor".to_vec());
        }
        if options.refetch {
            arguments.push(b"--refetch".to_vec());
        }
        if let Some(filter) = &options.filter {
            let mut argument = b"--filter=".to_vec();
            argument.extend_from_slice(filter);
            arguments.push(argument);
        }
        arguments.push(self.base.clone());
        let (failed, result) = self.rpc_service(b"git-upload-pack", &discovery, &arguments, &preamble)?;
        if !result.is_empty() {
            write_out(out, &result)?;
        }
        Ok(if failed { 128 } else { 0 })
    }

    fn parse_push(&mut self, first: &[u8], input: &mut dyn BufRead, out: &mut dyn Write) -> Result<u8> {
        let mut line = first.to_vec();
        let mut specs: Vec<Vec<u8>> = Vec::new();
        loop {
            let Some(arg) = line.strip_prefix(b"push ") else {
                return Err(Error::fatal(message([
                    &"http transport does not support " as _,
                    &line as _,
                ])));
            };
            specs.push(arg.to_vec());
            let Some(next) = read_command_line(input)? else { return Ok(0) };
            if next.is_empty() {
                break;
            }
            line = next;
        }
        let discovery = self.discover_refs(b"git-receive-pack", true)?;
        if !discovery.proto_git {
            return Err(Error::unsupported("dumb HTTP push"));
        }
        let mut preamble = Vec::new();
        for spec in &specs {
            let mut text = spec.clone();
            text.push(b'\n');
            pktline::write(&mut preamble, &text).map_err(|error| Error::fatal(error.message()))?;
        }
        pktline::write_flush(&mut preamble)
            .map_err(|error| Error::fatal(format!("packet write failed: {error}")))?;
        let options = &self.options;
        let mut arguments: Vec<Vec<u8>> = vec![
            b"send-pack".to_vec(),
            b"--stateless-rpc".to_vec(),
            b"--helper-status".to_vec(),
        ];
        if options.thin {
            arguments.push(b"--thin".to_vec());
        }
        if options.dry_run {
            arguments.push(b"--dry-run".to_vec());
        }
        match options.push_cert {
            2 => arguments.push(b"--signed=yes".to_vec()),
            1 => arguments.push(b"--signed=if-asked".to_vec()),
            _ => {}
        }
        if options.atomic {
            arguments.push(b"--atomic".to_vec());
        }
        if options.verbosity == 0 {
            arguments.push(b"--quiet".to_vec());
        } else if options.verbosity > 1 {
            arguments.push(b"--verbose".to_vec());
        }
        for option in &options.push_options {
            let mut argument = b"--push-option=".to_vec();
            argument.extend_from_slice(option);
            arguments.push(argument);
        }
        arguments.push(if options.progress { b"--progress".to_vec() } else { b"--no-progress".to_vec() });
        for cas in &self.cas_options {
            arguments.push(cas.clone());
        }
        arguments.push(self.base.clone());
        if options.force_if_includes {
            arguments.push(b"--force-if-includes".to_vec());
        }
        arguments.push(b"--stdin".to_vec());
        let (failed, result) = self.rpc_service(b"git-receive-pack", &discovery, &arguments, &preamble)?;
        if !result.is_empty() {
            write_out(out, &result)?;
        }
        Ok(if failed { 128 } else { 0 })
    }
}

enum RequestRead {
    Eof,
    Flushed,
}

fn read_outer_request(input: &mut dyn BufRead) -> Result<Option<Vec<u8>>> {
    let mut body = Vec::new();
    let mut first = true;
    loop {
        let mut header = [0u8; 4];
        let count = read_exact_or_eof(input, &mut header)?;
        if count == 0 {
            if first {
                return Ok(None);
            }
            return Err(Error::fatal("the remote end hung up unexpectedly"));
        }
        if count != 4 {
            return Err(Error::fatal("the remote end hung up unexpectedly"));
        }
        let length = std::str::from_utf8(&header)
            .ok()
            .and_then(|text| u32::from_str_radix(text, 16).ok())
            .ok_or_else(|| {
                Error::fatal(message([
                    &"protocol error: bad line length character: " as _,
                    &&header[..] as _,
                ]))
            })?;
        match length {
            0 => {
                if first {
                    return Ok(None);
                }
                return Ok(Some(body));
            }
            1 => {
                if first {
                    return Ok(None);
                }
                continue;
            }
            2 => return Err(Error::fatal("remote server sent unexpected response end packet")),
            3 => return Err(Error::fatal("protocol error: bad line length 3")),
            length => {
                let mut payload = vec![0u8; length as usize - 4];
                let got = read_exact_or_eof(input, &mut payload)?;
                if got != payload.len() {
                    return Err(Error::fatal("the remote end hung up unexpectedly"));
                }
                body.extend_from_slice(&payload);
                first = false;
            }
        }
    }
}

fn read_exact_or_eof(input: &mut dyn BufRead, buffer: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        let count = input
            .read(&mut buffer[filled..])
            .map_err(|error| Error::fatal(format!("read error: {}", crate::error::errno_text(&error))))?;
        if count == 0 {
            break;
        }
        filled += count;
    }
    Ok(filled)
}

fn read_request_until_flush(input: &mut dyn BufRead, request: &mut Vec<u8>) -> Result<RequestRead> {
    loop {
        let mut header = [0u8; 4];
        let count = read_exact_or_eof(input, &mut header)?;
        if count == 0 {
            return Ok(RequestRead::Eof);
        }
        if count != 4 {
            return Err(Error::fatal("the remote end hung up unexpectedly"));
        }
        let text = std::str::from_utf8(&header)
            .ok()
            .and_then(|text| u32::from_str_radix(text, 16).ok())
            .ok_or_else(|| {
                let shown = &header[..];
                Error::fatal(message([
                    &"protocol error: bad line length character: " as _,
                    &shown as _,
                ]))
            })?;
        match text {
            0 => {
                request.extend_from_slice(b"0000");
                return Ok(RequestRead::Flushed);
            }
            1 => request.extend_from_slice(b"0001"),
            2 => return Err(Error::fatal("remote server sent unexpected response end packet")),
            3 => return Err(Error::fatal("protocol error: bad line length 3")),
            len => {
                let mut payload = vec![0u8; len as usize - 4];
                let got = read_exact_or_eof(input, &mut payload)?;
                if got != payload.len() {
                    return Err(Error::fatal("the remote end hung up unexpectedly"));
                }
                request.extend_from_slice(format!("{len:04x}").as_bytes());
                request.extend_from_slice(&payload);
            }
        }
    }
}

#[derive(Default)]
struct PktCheck {
    len_buf: [u8; 4],
    len_filled: usize,
    remaining: usize,
}

impl PktCheck {
    fn check(&mut self, bytes: &[u8]) -> Result<()> {
        let mut ptr = bytes;
        while !ptr.is_empty() {
            if self.remaining == 0 {
                let take = (4 - self.len_filled).min(ptr.len());
                self.len_buf[self.len_filled..self.len_filled + take].copy_from_slice(&ptr[..take]);
                self.len_filled += take;
                ptr = &ptr[take..];
                if self.len_filled == 4 {
                    let text = std::str::from_utf8(&self.len_buf).ok();
                    let length = text.and_then(|text| u32::from_str_radix(text, 16).ok());
                    let Some(length) = length else {
                        let shown = &self.len_buf[..];
                        return Err(Error::fatal(message([
                            &"remote-curl: bad line length character: " as _,
                            &shown as _,
                        ])));
                    };
                    if length == 2 {
                        return Err(Error::fatal("remote-curl: unexpected response end packet"));
                    }
                    if length < 4 {
                        self.remaining = 0;
                    } else {
                        self.remaining = length as usize - 4;
                    }
                    self.len_filled = 0;
                }
            }
            if self.remaining > 0 {
                let take = self.remaining.min(ptr.len());
                ptr = &ptr[take..];
                self.remaining -= take;
            }
        }
        Ok(())
    }
}
