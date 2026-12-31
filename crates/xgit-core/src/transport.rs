//! Choosing a transport, finding a remote's settings, and driving a ref advertisement.
//!
//! Ported from upstream `transport.c`, `remote.c` (the parts `ls-remote` uses) and the
//! client side of protocol v0 and v2.

use std::ffi::{OsStr, OsString};
use std::io::{BufRead as _, BufReader, IsTerminal as _, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::process::{ChildStdin, ChildStdout};

use crate::config::{Config, split_key};
use crate::connect::{self, Connection, LocalService, ProtocolVersion};
use crate::environment::Environment;
use crate::error::message;
use crate::odb::{Notices, Odb};
use crate::oid::{HashKind, Oid};
use crate::pktline;
use crate::refs::{Peeled, Reference, Refs, Target};
use crate::trace;
use crate::upload_pack::Namespace;
use crate::refname::{RefNameOptions, check_refname_format};
use crate::refspec::Refspec;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Running, Stream};
use crate::url;
use crate::{BREAKING_CHANGES, Error, Result};

pub(crate) mod helper;

const LOCAL_SERVICE_STORAGE_ENV: [&str; 3] = [
    "GIT_REF_STORAGE_FORMAT",
    "GIT_REFERENCE_BACKEND",
    "GIT_OBJECT_STORAGE_FORMAT",
];

/// The repository a local service names keeps its own storage, not one the environment
/// overrides for the repository of this process. Upstream opens it through `enter_repo`.
pub(crate) fn local_repository_environment(environment: &Environment) -> Environment {
    let mut clean = environment.clone();
    for name in LOCAL_SERVICE_STORAGE_ENV {
        clean.remove(name);
    }
    clean
}

pub(crate) struct RemoteHelper {
    name: Vec<u8>,
    output: Option<ChildStdin>,
    input: BufReader<ChildStdout>,
    running: Running,
}

impl std::fmt::Debug for RemoteHelper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteHelper").finish_non_exhaustive()
    }
}

pub(crate) fn git_program(environment: &mut Environment) -> OsString {
    let exe = crate::run_command::git_executable().ok();
    let sibling = exe.as_ref().and_then(|exe| exe.parent()).filter(|directory| directory.join("git").is_file());
    let Some(directory) = sibling else {
        return exe.map_or_else(|| OsString::from("git"), |exe| exe.into_os_string());
    };
    let mut path = directory.as_os_str().as_bytes().to_vec();
    if let Some(existing) = environment.get("PATH") {
        path.push(b':');
        path.extend_from_slice(existing.as_bytes());
    }
    environment.set("PATH", std::ffi::OsStr::from_bytes(&path));
    OsString::from("git")
}

impl RemoteHelper {
    pub(crate) fn spawn(
        environment: &Environment,
        repository: Option<&Repository>,
        url: &[u8],
    ) -> Result<Self> {
        let mut child_environment = environment.clone();
        if let Some(repository) = repository {
            child_environment.set("GIT_DIR", repository.git_dir.as_os_str());
        }
        let name = http_scheme(url).unwrap_or("http");
        let helper = if name == "https" { "remote-https" } else { "remote-http" };
        let program = git_program(&mut child_environment);
        let url = OsStr::from_bytes(url).to_os_string();
        let arguments = vec![program, OsString::from(helper), url.clone(), url];
        let (running, output, input) = start_helper(&child_environment, arguments, helper)?;
        Ok(Self { name: name.as_bytes().to_vec(), output: Some(output), input, running })
    }

    /// Upstream `get_helper`: runs `git remote-<name> <remote> <url>` with pipes.
    pub(crate) fn spawn_helper(
        environment: &Environment,
        git_dir: Option<&std::path::Path>,
        name: &[u8],
        remote_name: &[u8],
        url: &[u8],
    ) -> Result<Self> {
        let mut child_environment = environment.clone();
        if let Some(git_dir) = git_dir {
            child_environment.set("GIT_DIR", git_dir.as_os_str());
        }
        let program = git_program(&mut child_environment);
        let mut helper = b"remote-".to_vec();
        helper.extend_from_slice(name);
        let arguments = vec![
            program,
            OsStr::from_bytes(&helper).to_os_string(),
            OsStr::from_bytes(remote_name).to_os_string(),
            OsStr::from_bytes(url).to_os_string(),
        ];
        let class = String::from_utf8_lossy(&helper).into_owned();
        let (running, output, input) = run_helper(&child_environment, arguments, &class)?;
        let output = output
            .ok_or_else(|| Error::fatal(format!("remote-{}: no standard input", String::from_utf8_lossy(name))))?;
        Ok(Self { name: name.to_vec(), output: Some(output), input, running })
    }

    pub(crate) fn name(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.name)
    }

    pub(crate) fn write_line(&mut self, line: &[u8]) -> Result<()> {
        let Some(output) = self.output.as_mut() else {
            return Err(Error::fatal(format!("remote-{}: write to closed helper", self.name())));
        };
        let mut bytes = line.to_vec();
        bytes.push(b'\n');
        output
            .write_all(&bytes)
            .and_then(|()| output.flush())
            .map_err(|error| {
                Error::fatal(format!("write failure on remote helper: {}", crate::error::errno_text(&error)))
            })
    }

    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(output) = self.output.as_mut() else {
            return Err(Error::fatal(format!("remote-{}: write to closed helper", self.name())));
        };
        output
            .write_all(bytes)
            .and_then(|()| output.flush())
            .map_err(|error| {
                Error::fatal(format!("write failure on remote helper: {}", crate::error::errno_text(&error)))
            })
    }

    pub(crate) fn read_line(&mut self) -> Result<Option<Vec<u8>>> {
        let mut buffer = Vec::new();
        let count = self.input.read_until(b'\n', &mut buffer).map_err(|error| {
            Error::fatal(format!("read error: {}", crate::error::errno_text(&error)))
        })?;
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

    pub(crate) fn capabilities(&mut self) -> Result<Vec<Vec<u8>>> {
        self.write_line(b"capabilities")?;
        let mut capabilities = Vec::new();
        loop {
            let Some(line) = self.read_line()? else {
                return Err(Error::fatal(format!("remote helper '{}' aborted session", self.name())));
            };
            if line.is_empty() {
                break;
            }
            capabilities.push(line);
        }
        Ok(capabilities)
    }

    pub(crate) fn set_option(&mut self, name: &str, value: &[u8]) -> Result<()> {
        let mut line = b"option ".to_vec();
        line.extend_from_slice(name.as_bytes());
        line.push(b' ');
        line.extend_from_slice(value);
        self.write_line(&line)?;
        let Some(response) = self.read_line()? else {
            return Err(Error::fatal(format!("remote helper '{}' aborted session", self.name())));
        };
        match response.as_slice() {
            b"ok" => Ok(()),
            b"unsupported" => Ok(()),
            response if response.starts_with(b"error") => {
                let prefix = format!("remote helper '{}' rejected option '", self.name()).into_bytes();
                Err(Error::fatal(message([
                    &prefix as _,
                    &name.as_bytes() as _,
                    &"': " as _,
                    &response as _,
                ])))
            }
            response => {
                let prefix = format!("{} unexpectedly said: '", self.name()).into_bytes();
                warning(&message([
                    &prefix as _,
                    &response as _,
                    &"'" as _,
                ]));
                Ok(())
            }
        }
    }

    pub(crate) fn close_write(&mut self) {
        self.output.take();
    }

    pub(crate) fn finish(mut self) -> i32 {
        self.output.take();
        let Self { input, running, .. } = self;
        drop(input);
        running.finish()
    }
}

fn run_helper(
    environment: &Environment,
    arguments: Vec<OsString>,
    class: &str,
) -> Result<(Running, Option<ChildStdin>, BufReader<ChildStdout>)> {
    let mut process = ChildProcess::new(environment, arguments);
    process.stdin = Stream::Pipe;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Inherit;
    process.silent_exec_failure = true;
    process.class = Some(class);
    let notices = Notices::default();
    let mut running = process.start(&notices).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            let name = class.strip_prefix("remote-").unwrap_or(class);
            return Error::fatal(format!("unable to find remote helper for '{name}'"));
        }
        let _ = notices.write_to(&mut std::io::stderr().lock());
        Error::fatal(format!("unable to run {class}: {}", crate::error::errno_text(&error)))
    })?;
    let output = running.stdin.take();
    let input = running
        .stdout
        .take()
        .ok_or_else(|| Error::fatal(format!("{class}: no standard output")))?;
    Ok((running, output, BufReader::new(input)))
}

fn start_helper(
    environment: &Environment,
    arguments: Vec<OsString>,
    class: &str,
) -> Result<(Running, ChildStdin, BufReader<ChildStdout>)> {
    let (running, output, input) = run_helper(environment, arguments, class)?;
    let output = output.ok_or_else(|| Error::fatal(format!("{class}: no standard input")))?;
    Ok((running, output, input))
}

pub(crate) fn http_scheme(url: &[u8]) -> Option<&'static str> {
    if url.starts_with(b"http://") {
        Some("http")
    } else if url.starts_with(b"https://") {
        Some("https")
    } else {
        None
    }
}

pub(crate) fn is_http_url(url: &[u8]) -> bool {
    http_scheme(url).is_some()
}

/// Splits a `<name>::<command>` remote-helper address into the helper's name and the
/// command after `::`, as upstream `transport_get` splits one. `None` when the URL has no
/// `<name>::` prefix.
pub(crate) fn helper_scheme(url: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut at = 0;
    while at < url.len() && is_urlschemechar(at == 0, url[at]) {
        at += 1;
    }
    let command = url.get(at..)?.strip_prefix(b"::")?;
    Some((&url[..at], command))
}

/// The remote helper that upstream `transport_get` picks for `url` and `remote.<name>.vcs`.
pub(crate) fn helper_for_url(url: &[u8], foreign_vcs: Option<&[u8]>) -> Option<Vec<u8>> {
    if let Some((scheme, _)) = helper_scheme(url) {
        return Some(scheme.to_vec());
    }
    if let Some(vcs) = foreign_vcs {
        return Some(vcs.to_vec());
    }
    if http_scheme(url).is_some()
        || !url::is_url(url)
        || url.starts_with(b"file://")
        || url.starts_with(b"git://")
        || url.starts_with(b"ssh://")
        || url.starts_with(b"git+ssh://")
        || url.starts_with(b"ssh+git://")
    {
        return None;
    }
    let colon = url.iter().position(|&byte| byte == b':')?;
    Some(url[..colon].to_vec())
}

/// The heads upstream `transport_fetch_refs` hands to the transport: those whose peer is not
/// already at the same id, or all of them when none are left.
pub(crate) fn fetch_heads(refs: &[crate::remote::FetchRef]) -> Vec<usize> {
    let mut heads: Vec<usize> = refs
        .iter()
        .enumerate()
        .filter(|(_, reference)| {
            !(reference.peer_ref.is_some()
                && !reference.old_oid.is_null()
                && reference.peer_ref.as_ref().is_some_and(|peer| peer.old_oid == reference.old_oid))
        })
        .map(|(index, _)| index)
        .collect();
    if heads.is_empty() {
        heads.extend(0..refs.len());
    }
    heads
}

/// The service names of a remote helper: upstream `connect_service_cmd` gives `git-` prefixed
/// names, and `%s` strips it.
fn service_names(service: &[u8]) -> (&[u8], &[u8]) {
    (service, service.strip_prefix(b"git-").unwrap_or(service))
}

/// What an `ext::` command expands to: the program's arguments and, from `%G` and `%V`, the
/// repository and virtual host of a git://-style request.
#[derive(Debug, Default, PartialEq, Eq)]
struct ExtCommand {
    arguments: Vec<Vec<u8>>,
    git_req: Option<Vec<u8>>,
    git_req_vhost: Option<Vec<u8>>,
}

/// Upstream `strip_escapes` of `builtin/remote-ext.c`: expands the placeholders of one
/// argument of an `ext::` command at the start of `text` and returns it with the bytes it
/// took, or `None` for the `%G` and `%V` arguments that name a git://-style request instead.
fn ext_argument(text: &[u8], service: &[u8], request: &mut ExtCommand) -> Result<(Option<Vec<u8>>, usize)> {
    let mut at = 0;
    let mut escape = false;
    let mut special = None;
    while at < text.len() && (escape || text[at] != b' ') {
        if escape {
            match text[at] {
                b' ' | b'%' | b's' | b'S' => {}
                byte @ (b'G' | b'V') if at == 1 => special = Some(byte),
                byte => {
                    let mut shown = b"Bad remote-ext placeholder '%".to_vec();
                    shown.push(byte);
                    shown.extend_from_slice(b"'.");
                    return Err(Error::fatal(shown));
                }
            }
            escape = false;
        } else {
            escape = text[at] == b'%';
        }
        at += 1;
    }
    if escape {
        return Err(Error::fatal("remote-ext command has incomplete placeholder"));
    }
    let argument = &text[..at];
    let (full, short) = service_names(service);
    let mut expanded = Vec::new();
    let mut at = if special.is_some() { 2 } else { 0 };
    let mut escape = false;
    while at < argument.len() && (escape || argument[at] != b' ') {
        if escape {
            match argument[at] {
                b' ' | b'%' => expanded.push(argument[at]),
                b's' => expanded.extend_from_slice(short),
                b'S' => expanded.extend_from_slice(full),
                _ => {}
            }
            escape = false;
        } else if argument[at] == b'%' {
            escape = true;
        } else {
            expanded.push(argument[at]);
        }
        at += 1;
    }
    let consumed = at + usize::from(text.get(at) == Some(&b' '));
    match special {
        Some(b'G') => {
            request.git_req = Some(expanded);
            Ok((None, consumed))
        }
        Some(b'V') => {
            request.git_req_vhost = Some(expanded);
            Ok((None, consumed))
        }
        _ => Ok((Some(expanded), consumed)),
    }
}

/// Expands the command of an `ext::` URL into its arguments, as upstream `parse_argv` of
/// `builtin/remote-ext.c` does. The `%G` and `%V` arguments become a git://-style request.
fn ext_arguments(command: &[u8], service: &[u8]) -> Result<ExtCommand> {
    let mut rest = command;
    let mut expanded = ExtCommand::default();
    while !rest.is_empty() {
        let (argument, consumed) = ext_argument(rest, service, &mut expanded)?;
        rest = &rest[consumed..];
        if let Some(argument) = argument {
            expanded.arguments.push(argument);
        }
    }
    Ok(expanded)
}

/// Spawns an `ext::` URL's upload-pack for listing and fetching. A custom upload-pack program
/// has no place in the helper's own command, which names its service with `%s`.
fn spawn_ext_upload(environment: &Environment, command: &[u8], program: &[u8]) -> Result<connect::Tunnel> {
    if program != b"git-upload-pack" {
        return Err(Error::unsupported(message([
            &"an upload-pack program with the ext transport: " as _,
            &program as _,
        ])));
    }
    spawn_ext(environment, command, b"git-upload-pack")
}

/// Starts the command of an `ext::` URL, which carries the connection to the service in
/// place of a remote helper, as upstream `builtin/remote-ext.c` does for `connect`.
pub(crate) fn spawn_ext(environment: &Environment, command: &[u8], service: &[u8]) -> Result<connect::Tunnel> {
    let ExtCommand { arguments, git_req, git_req_vhost } = ext_arguments(command, service)?;
    if arguments.is_empty() {
        return Err(Error::fatal("Can't run specified command"));
    }
    let (full, short) = service_names(service);
    let mut child_environment = environment.clone();
    child_environment.set("GIT_EXT_SERVICE", OsStr::from_bytes(full));
    child_environment.set("GIT_EXT_SERVICE_NOPREFIX", OsStr::from_bytes(short));
    let mut tunnel = connect::spawn_ext(&child_environment, arguments)?;
    if let Some(repo) = git_req {
        let mut request = Vec::new();
        request.extend_from_slice(full);
        request.push(b' ');
        request.extend_from_slice(&repo);
        request.push(0);
        if let Some(vhost) = git_req_vhost {
            request.extend_from_slice(b"host=");
            request.extend_from_slice(&vhost);
            request.push(0);
        }
        pktline::write(&mut tunnel, &request).map_err(|error| Error::fatal(error.message()))?;
    }
    Ok(tunnel)
}

#[derive(Debug)]
pub(crate) struct StdioStream;

impl std::io::Read for StdioStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let mut input = std::io::stdin().lock();
        input.read(buffer)
    }
}

impl std::io::Write for StdioStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let mut output = std::io::stdout().lock();
        output.write_all(bytes)?;
        output.flush()?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stdout().lock().flush()
    }
}

impl std::io::Read for RemoteHelper {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.input.read(buffer)
    }
}

impl std::io::Write for RemoteHelper {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self.output.as_mut() {
            Some(output) => output.write(bytes),
            None => Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "remote helper closed")),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.output.as_mut() {
            Some(output) => output.flush(),
            None => Ok(()),
        }
    }
}

pub(crate) struct HttpStreaming {
    pub(crate) caps_lines: Vec<Vec<u8>>,
    pub(crate) advertisement: RefsAdvertisement,
}

pub(crate) struct HttpSession {
    pub(crate) url: Vec<u8>,
    pub(crate) helper: RemoteHelper,
    pub(crate) streaming: Option<HttpStreaming>,
    pub(crate) dumb: bool,
}

thread_local! {
    static HTTP_SESSION: std::cell::RefCell<Option<HttpSession>> = const { std::cell::RefCell::new(None) };
}

fn replace_http_session(session: Option<HttpSession>) {
    HTTP_SESSION.with(|slot| {
        *slot.borrow_mut() = session;
    });
}

pub(crate) fn take_http_session(url: &[u8]) -> Option<HttpSession> {
    HTTP_SESSION.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|session| session.url == url) {
            slot.take()
        } else {
            None
        }
    })
}

#[derive(Clone, Debug, Default)]
struct Rewrite {
    base: Vec<u8>,
    instead_of: Vec<Vec<u8>>,
}

/// A remote's settings. The part of upstream `struct remote` that choosing and listing uses.
#[derive(Clone, Debug)]
pub struct Remote {
    pub name: Vec<u8>,
    pub url: Vec<Vec<u8>>,
    pub pushurl: Vec<Vec<u8>>,
    pub uploadpack: Option<Vec<u8>>,
    pub server_options: Vec<Vec<u8>>,
    pub fetch: Refspec,
    pub push: Refspec,
    /// `remote.<name>.vcs`: a remote helper that serves this remote whatever the URL says.
    pub foreign_vcs: Option<Vec<u8>>,
}

fn remote_named<'a>(remotes: &'a mut Vec<Remote>, name: &[u8], hash: HashKind) -> &'a mut Remote {
    if let Some(at) = remotes.iter().position(|remote| remote.name == name) {
        return &mut remotes[at];
    }
    remotes.push(Remote {
        name: name.to_vec(),
        url: Vec::new(),
        pushurl: Vec::new(),
        uploadpack: None,
        server_options: Vec::new(),
        fetch: Refspec::new_fetch(hash),
        push: Refspec::new_push(hash),
        foreign_vcs: None,
    });
    let at = remotes.len() - 1;
    &mut remotes[at]
}

fn rewrite_named<'a>(rewrites: &'a mut Vec<Rewrite>, base: &[u8]) -> &'a mut Rewrite {
    if let Some(at) = rewrites.iter().position(|rewrite| rewrite.base == base) {
        return &mut rewrites[at];
    }
    rewrites.push(Rewrite { base: base.to_vec(), instead_of: Vec::new() });
    let at = rewrites.len() - 1;
    &mut rewrites[at]
}

fn alias_url(url: &[u8], rewrites: &[Rewrite]) -> Option<Vec<u8>> {
    let mut longest: Option<(&Rewrite, &[u8])> = None;
    for rewrite in rewrites {
        for instead_of in &rewrite.instead_of {
            if url.starts_with(instead_of)
                && longest.is_none_or(|(_, best)| best.len() < instead_of.len())
            {
                longest = Some((rewrite, instead_of));
            }
        }
    }
    let (rewrite, instead_of) = longest?;
    let mut result = rewrite.base.clone();
    result.extend_from_slice(&url[instead_of.len()..]);
    Some(result)
}

fn add_url(remote: &mut Remote, url: &[u8]) {
    if url.is_empty() {
        remote.url.clear();
    } else {
        remote.url.push(url.to_vec());
    }
}

fn add_pushurl(remote: &mut Remote, url: &[u8]) {
    if url.is_empty() {
        remote.pushurl.clear();
    } else {
        remote.pushurl.push(url.to_vec());
    }
}

fn add_url_alias(remote: &mut Remote, url: &[u8], rewrites: &[Rewrite], push_rewrites: &[Rewrite]) {
    let alias = alias_url(url, rewrites);
    add_url(remote, alias.as_deref().unwrap_or(url));
    if let Some(push) = alias_url(url, push_rewrites) {
        add_pushurl(remote, &push);
    }
}

fn parse_transport_option(remote: &mut Remote, value: Option<&[u8]>, key: &str) -> Result<()> {
    let Some(value) = value else {
        return Err(Error::failed(message([&"missing value for '" as _, &key as _, &"'" as _])));
    };
    if value.is_empty() {
        remote.server_options.clear();
    } else {
        remote.server_options.push(value.to_vec());
    }
    Ok(())
}

fn string_value(entry: &crate::config::Entry) -> Result<Vec<u8>> {
    Ok(entry.string()?.to_vec())
}

struct RemoteReader {
    remotes: Vec<Remote>,
    branch_remotes: Vec<(Vec<u8>, Vec<u8>)>,
    rewrites: Vec<Rewrite>,
    push_rewrites: Vec<Rewrite>,
}

impl RemoteReader {
    fn read(&mut self, config: &Config, hash: HashKind) -> Result<()> {
        for entry in config.entries() {
            let key = entry.key.as_slice();
            if let Some((Some(name), sub)) = split_key(key, "branch") {
                if name.is_empty() {
                    continue;
                }
                if sub == b"remote" {
                    let value = string_value(entry)?;
                    self.branch_remotes.retain(|(branch, _)| branch != name);
                    self.branch_remotes.push((name.to_vec(), value));
                }
                continue;
            }
            if let Some((Some(base), sub)) = split_key(key, "url") {
                if base.is_empty() {
                    continue;
                }
                if sub == b"insteadof" || sub == b"pushinsteadof" {
                    let value = string_value(entry)?;
                    let rewrites = if sub == b"insteadof" { &mut self.rewrites } else { &mut self.push_rewrites };
                    rewrite_named(rewrites, base).instead_of.push(value);
                }
                continue;
            }
            let Some((Some(name), sub)) = split_key(key, "remote") else { continue };
            if name.is_empty() || name.first() == Some(&b'/') {
                continue;
            }
            let remote = remote_named(&mut self.remotes, name, hash);
            match sub {
                b"url" => {
                    let value = string_value(entry)?;
                    add_url(remote, &value);
                }
                b"pushurl" => {
                    let value = string_value(entry)?;
                    add_pushurl(remote, &value);
                }
                b"fetch" => {
                    let value = string_value(entry)?;
                    remote.fetch.append(&value)?;
                }
                b"push" => {
                    let value = string_value(entry)?;
                    remote.push.append(&value)?;
                }
                b"uploadpack" => {
                    let value = string_value(entry)?;
                    if remote.uploadpack.is_none() {
                        remote.uploadpack = Some(value);
                    }
                }
                b"serveroption" => {
                    let value = entry.value.as_deref();
                    parse_transport_option(remote, value, &String::from_utf8_lossy(key))?;
                }
                b"vcs" => {
                    remote.foreign_vcs = Some(string_value(entry)?);
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn alias_all_urls(&mut self) {
        for remote in &mut self.remotes {
            for index in 0..remote.pushurl.len() {
                if let Some(alias) = alias_url(&remote.pushurl[index], &self.rewrites) {
                    remote.pushurl[index] = alias;
                }
            }
            let add_pushurl_aliases = remote.pushurl.is_empty();
            for index in 0..remote.url.len() {
                if add_pushurl_aliases {
                    let url = remote.url[index].clone();
                    if let Some(alias) = alias_url(&url, &self.push_rewrites) {
                        remote.pushurl.push(alias);
                    }
                }
                if let Some(alias) = alias_url(&remote.url[index], &self.rewrites) {
                    remote.url[index] = alias;
                }
            }
        }
    }
}

fn current_branch(refs: &Refs) -> Result<Option<Vec<u8>>> {
    let Some(Target::Symbolic(mut name)) = refs.read(b"HEAD")? else { return Ok(None) };
    for _ in 0..5 {
        match refs.read(&name)? {
            Some(Target::Symbolic(next)) => name = next,
            _ => break,
        }
    }
    Ok(name.strip_prefix(b"refs/heads/").map(<[u8]>::to_vec))
}

fn valid_remote_nick(name: &[u8]) -> bool {
    !name.is_empty()
        && name != b"."
        && name != b".."
        && !name.contains(&b'/')
}

fn trim_end_ascii(text: &[u8]) -> &[u8] {
    let end = text.iter().rposition(|byte| !crate::ctype::is_space(*byte)).map_or(0, |at| at + 1);
    &text[..end]
}

fn trim_ascii(text: &[u8]) -> &[u8] {
    let start = text.iter().position(|byte| !crate::ctype::is_space(*byte)).unwrap_or(text.len());
    trim_end_ascii(&text[start..])
}

fn read_remotes_file(
    repository: &Repository,
    remote: &mut Remote,
    rewrites: &[Rewrite],
    push_rewrites: &[Rewrite],
) -> Result<()> {
    let path = repository.git_dir.join("remotes").join(std::ffi::OsStr::from_bytes(&remote.name));
    let Ok(content) = std::fs::read(&path) else { return Ok(()) };
    for line in content.split(|&byte| byte == b'\n') {
        let line = trim_end_ascii(line.strip_suffix(b"\r").unwrap_or(line));
        if let Some(rest) = line.strip_prefix(b"URL:") {
            let value = rest.iter().position(|byte| !crate::ctype::is_space(*byte)).map_or(rest, |at| &rest[at..]);
            add_url_alias(remote, value, rewrites, push_rewrites);
        } else if let Some(rest) = line.strip_prefix(b"Push:") {
            let value = rest.iter().position(|byte| !crate::ctype::is_space(*byte)).map_or(rest, |at| &rest[at..]);
            remote.push.append(value)?;
        } else if let Some(rest) = line.strip_prefix(b"Pull:") {
            let value = rest.iter().position(|byte| !crate::ctype::is_space(*byte)).map_or(rest, |at| &rest[at..]);
            remote.fetch.append(value)?;
        }
    }
    Ok(())
}

fn read_branches_file(
    environment: &Environment,
    config: &Config,
    repository: &Repository,
    remote: &mut Remote,
    rewrites: &[Rewrite],
    push_rewrites: &[Rewrite],
) -> Result<()> {
    let path = repository.git_dir.join("branches").join(std::ffi::OsStr::from_bytes(&remote.name));
    let Ok(content) = std::fs::read(&path) else { return Ok(()) };
    let first = content.split(|&byte| byte == b'\n').next().unwrap_or_default();
    let first = trim_ascii(first);
    if first.is_empty() {
        return Ok(());
    }
    let (url, branch) = match first.iter().position(|&byte| byte == b'#') {
        Some(at) => (first[..at].to_vec(), first[at + 1..].to_vec()),
        None => (first.to_vec(), crate::refname::default_branch(environment, config)?),
    };
    add_url_alias(remote, &url, rewrites, push_rewrites);
    remote.fetch.append(&[b"refs/heads/", &branch[..], b":refs/heads/", &remote.name[..]].concat())?;
    remote.push.append(&[b"HEAD:refs/heads/", &branch[..]].concat())?;
    Ok(())
}

fn validate_remote_url(config: &Config, remote: &Remote) -> Result<()> {
    let Some(mode) = config.string("transfer.credentialsinurl")? else { return Ok(()) };
    let warn = if mode == b"warn" {
        true
    } else if mode == b"die" {
        false
    } else if mode == b"allow" {
        return Ok(());
    } else {
        return Err(Error::fatal(message([
            &"unrecognized value transfer.credentialsInUrl: '" as _,
            &mode as _,
            &"'" as _,
        ])));
    };
    for url in &remote.url {
        let Ok(info) = url::url_normalize(url) else { continue };
        if info.passwd_off == 0 {
            continue;
        }
        let mut redacted = info.url[..info.passwd_off].to_vec();
        redacted.extend_from_slice(b"<redacted>");
        redacted.extend_from_slice(&info.url[info.passwd_off + info.passwd_len..]);
        let text = message([&"URL '" as _, &redacted as _, &"' uses plaintext credentials" as _]);
        if warn {
            let mut line = b"warning: ".to_vec();
            line.extend_from_slice(&text);
            line.push(b'\n');
            let _ = std::io::stderr().lock().write_all(&line);
        } else {
            return Err(Error::Fatal(text));
        }
    }
    Ok(())
}

/// Resolves a remote name or URL as upstream `remote_get`. `None` when nothing is one.
pub fn remote_get(
    environment: &Environment,
    config: &Config,
    repository: Option<&Repository>,
    hash: HashKind,
    name: Option<&[u8]>,
) -> Result<Option<Remote>> {
    let mut reader = RemoteReader {
        remotes: Vec::new(),
        branch_remotes: Vec::new(),
        rewrites: Vec::new(),
        push_rewrites: Vec::new(),
    };
    reader.read(config, hash)?;
    reader.alias_all_urls();
    let branch = match repository {
        Some(repository) => current_branch(&Refs::open(repository)?)?,
        None => None,
    };
    let (chosen, name_given) = match name {
        Some(name) => (name.to_vec(), true),
        None => {
            let branch_remote = branch.as_ref().and_then(|branch| {
                reader.branch_remotes.iter().find(|(candidate, _)| candidate == branch).map(|(_, value)| value.clone())
            });
            if let Some(remote) = branch_remote {
                (remote, true)
            } else if reader.remotes.len() == 1 {
                (reader.remotes[0].name.clone(), false)
            } else {
                (b"origin".to_vec(), false)
            }
        }
    };
    let mut remote = remote_named(&mut reader.remotes, &chosen, hash).clone();
    if !BREAKING_CHANGES
        && valid_remote_nick(&chosen)
        && let Some(repository) = repository
    {
        if remote.url.is_empty() {
            read_remotes_file(repository, &mut remote, &reader.rewrites, &reader.push_rewrites)?;
        }
        if remote.url.is_empty() {
            read_branches_file(
                environment,
                config,
                repository,
                &mut remote,
                &reader.rewrites,
                &reader.push_rewrites,
            )?;
        }
    }
    if name_given && remote.url.is_empty() {
        let mut alias = Remote { name: chosen.clone(), ..remote.clone() };
        add_url_alias(&mut alias, &chosen, &reader.rewrites, &reader.push_rewrites);
        remote = alias;
    }
    if remote.url.is_empty() {
        return Ok(None);
    }
    validate_remote_url(config, &remote)?;
    Ok(Some(remote))
}

/// What `ls-remote` asks a server for. Upstream `struct transport_ls_refs_options`.
#[derive(Clone, Debug, Default)]
pub struct LsRefsOptions {
    pub ref_prefixes: Vec<Vec<u8>>,
}

/// One advertised ref, as `ls-remote` prints it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteRef {
    pub name: Vec<u8>,
    pub oid: Oid,
    pub symref: Option<Vec<u8>>,
}

/// The refs a remote advertised, and the object format it uses.
#[derive(Clone, Debug)]
pub struct RefsAdvertisement {
    pub hash: HashKind,
    pub refs: Vec<RemoteRef>,
    pub unborn_head: Option<Vec<u8>>,
}

fn hide_rules(config: &Config) -> Result<Vec<Vec<u8>>> {
    let mut rules = Vec::new();
    for entry in config.entries() {
        if entry.key != b"transfer.hiderefs" && entry.key != b"uploadpack.hiderefs" {
            continue;
        }
        let value = entry.string()?;
        let mut end = value.len();
        while end > 0 && value[end - 1] == b'/' {
            end -= 1;
        }
        rules.push(value[..end].to_vec());
    }
    Ok(rules)
}

fn ref_is_hidden(name: &[u8], name_full: &[u8], rules: &[Vec<u8>]) -> bool {
    for rule in rules.iter().rev() {
        let (negative, rule) = match rule.strip_prefix(b"!") {
            Some(rest) => (true, rest),
            None => (false, rule.as_slice()),
        };
        let (full, rule) = match rule.strip_prefix(b"^") {
            Some(rest) => (true, rest),
            None => (false, rule),
        };
        let subject = if full { name_full } else { name };
        if subject.starts_with(rule)
            && (subject.len() == rule.len() || subject[rule.len()] == b'/')
        {
            return !negative;
        }
    }
    false
}

struct HeadInfo {
    oid: Oid,
    symref: Option<Vec<u8>>,
}

fn resolve_head(refs: &Refs, namespace: &Namespace) -> Result<Option<HeadInfo>> {
    let full = namespace.full(b"HEAD");
    match refs.read(&full)? {
        Some(Target::Oid(oid)) if !oid.is_null() => Ok(Some(HeadInfo { oid, symref: None })),
        Some(Target::Symbolic(_)) => match refs.resolve(&full)? {
            crate::refs::Resolution::Found { name, oid } if !oid.is_null() => Ok(Some(HeadInfo {
                oid,
                symref: stripped_namespaced(namespace, &name).map(<[u8]>::to_vec),
            })),
            _ => Ok(None),
        },
        _ => Ok(None),
    }
}

/// Upstream `strip_namespace`: the name a client sees for a ref stored under `namespace`, or
/// `None` when the ref is outside it.
fn stripped_namespaced<'a>(namespace: &Namespace, name: &'a [u8]) -> Option<&'a [u8]> {
    if namespace.prefix().is_empty() {
        return Some(name);
    }
    name.strip_prefix(namespace.prefix())
}

fn follow_ref_name(refs: &Refs, name: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut current = name.to_vec();
    for _ in 0..5 {
        match refs.read(&current)? {
            Some(Target::Symbolic(next)) => current = next,
            _ => return Ok(Some(current)),
        }
    }
    Ok(None)
}

fn peeled_oid(refs: &Refs, odb: &Odb, reference: &Reference) -> Option<Oid> {
    if reference.oid.is_null() {
        return None;
    }
    refs.peel(reference, odb).unwrap_or_default()
}

fn is_glob_special(byte: u8) -> bool {
    matches!(byte, b'*' | b'?' | b'[' | b'\\')
}

fn longest_prefixes(patterns: &[Vec<u8>]) -> Vec<Vec<u8>> {
    fn walk(out: &mut Vec<Vec<u8>>, prefix: &mut Vec<u8>, patterns: &[&[u8]]) {
        if patterns.iter().any(|pattern| {
            pattern.get(prefix.len()).is_none_or(|&byte| is_glob_special(byte))
        }) {
            out.push(prefix.clone());
            return;
        }
        let mut at = 0;
        while at < patterns.len() {
            let byte = patterns[at][prefix.len()];
            let mut end = at + 1;
            while end < patterns.len() && patterns[end][prefix.len()] == byte {
                end += 1;
            }
            prefix.push(byte);
            walk(out, prefix, &patterns[at..end]);
            prefix.pop();
            at = end;
        }
    }
    let mut sorted: Vec<&[u8]> = patterns.iter().map(Vec::as_slice).collect();
    sorted.sort_unstable();
    let mut out = Vec::new();
    let mut prefix = Vec::new();
    walk(&mut out, &mut prefix, &sorted);
    out
}

fn ref_matches(prefixes: &[Vec<u8>], name: &[u8]) -> bool {
    prefixes.is_empty() || prefixes.iter().any(|prefix| name.starts_with(prefix))
}

fn trace_local_v2_offer(
    service: &LocalService,
    options: &LsRefsOptions,
    server_options: Option<&[Vec<u8>]>,
) {
    if !trace::PACKET.want() {
        return;
    }
    let hash = service.repository.format.hash;
    let Ok(lines) = crate::fetch_pack::diag::v2_advertisement_lines(&service.repository, &service.environment, hash)
    else {
        return;
    };
    for line in &lines {
        trace::packet_trace(line, false);
    }
    trace::packet_trace(b"0000", false);
    let write = |data: &[u8]| trace::packet_trace(data, true);
    write(b"command=ls-refs\n");
    write(format!("agent=git/{}\n", crate::COMPATIBLE_WITH).as_bytes());
    write(format!("object-format={}\n", hash.name()).as_bytes());
    if let Some(server_options) = server_options {
        for option in server_options {
            write(&[b"server-option=" as &[u8], option, b"\n"].concat());
        }
    }
    write(b"0001");
    write(b"peel\n");
    write(b"symrefs\n");
    if lines.iter().any(|line| line.as_slice() == b"ls-refs=unborn") {
        write(b"unborn\n");
    }
    for prefix in &options.ref_prefixes {
        write(&[b"ref-prefix " as &[u8], prefix, b"\n"].concat());
    }
    write(b"0000");
}

fn trace_local_v2_refs(advertisement: &RefsAdvertisement) {
    if !trace::PACKET.want() {
        return;
    }
    for reference in &advertisement.refs {
        if reference.name.ends_with(b"^{}") {
            continue;
        }
        let mut line = format!("{} ", reference.oid).into_bytes();
        line.extend_from_slice(&reference.name);
        if let Some(target) = &reference.symref {
            line.extend_from_slice(b" symref-target:");
            line.extend_from_slice(target);
        }
        let peeled_name = [reference.name.as_slice(), b"^{}"].concat();
        if let Some(peeled) = advertisement.refs.iter().find(|entry| entry.name == peeled_name) {
            line.extend_from_slice(format!(" peeled:{}", peeled.oid).as_bytes());
        }
        trace::packet_trace(&line, false);
    }
    trace::packet_trace(b"0000", false);
}

fn local_refs(
    service: &LocalService,
    version: ProtocolVersion,
    options: &LsRefsOptions,
    server_options: Option<&[Vec<u8>]>,
) -> Result<RefsAdvertisement> {
    if version == ProtocolVersion::V2 {
        trace_local_v2_offer(service, options, server_options);
    }
    let repository = &service.repository;
    let refs = Refs::open(repository)?;
    let mut odb_environment = service.environment.clone();
    odb_environment.set("GIT_NO_REPLACE_OBJECTS", "1");
    let odb = Odb::open(repository, &odb_environment, &repository.git_dir, &refs)?;
    let rules = hide_rules(&repository.config)?;
    let namespace = Namespace::read(&service.environment)?;
    let head = resolve_head(&refs, &namespace)?;
    let head_full = namespace.full(b"HEAD");
    let ref_paranoia = service.environment.flag("GIT_REF_PARANOIA", true)?;
    let mut advertised = Vec::new();

    if version == ProtocolVersion::V2 {
        if let Some(head) = &head
            && !ref_is_hidden(b"HEAD", &head_full, &rules)
            && ref_matches(&options.ref_prefixes, b"HEAD")
        {
            advertised.push(RemoteRef {
                name: b"HEAD".to_vec(),
                oid: head.oid,
                symref: head.symref.clone(),
            });
            let reference = Reference {
                name: head_full.clone(),
                oid: head.oid,
                is_symbolic: head.symref.is_some(),
                peeled: Peeled::Unknown,
            };
            if let Some(peeled) = peeled_oid(&refs, &odb, &reference) {
                advertised.push(RemoteRef {
                    name: b"HEAD^{}".to_vec(),
                    oid: peeled,
                    symref: None,
                });
            }
        }
        let mut prefixes = options.ref_prefixes.clone();
        if prefixes.is_empty() {
            prefixes.push(Vec::new());
        }
        let prefixes = longest_prefixes(&prefixes);
        let all = refs.list_advertised(&namespace.list_prefix(), ref_paranoia)?;
        for prefix in &prefixes {
            for reference in &all {
                let Some(name) = stripped_namespaced(&namespace, &reference.name) else { continue };
                if !name.starts_with(prefix) || ref_is_hidden(name, &reference.name, &rules) {
                    continue;
                }
                let symref = if reference.is_symbolic {
                    follow_ref_name(&refs, &reference.name)?
                        .and_then(|target| stripped_namespaced(&namespace, &target).map(<[u8]>::to_vec))
                } else {
                    None
                };
                advertised.push(RemoteRef { name: name.to_vec(), oid: reference.oid, symref });
                if let Some(peeled) = peeled_oid(&refs, &odb, reference) {
                    advertised.push(RemoteRef {
                        name: [name, b"^{}" as &[u8]].concat(),
                        oid: peeled,
                        symref: None,
                    });
                }
            }
        }
    } else {
        if let Some(head) = &head
            && !ref_is_hidden(b"HEAD", &head_full, &rules)
        {
            advertised.push(RemoteRef {
                name: b"HEAD".to_vec(),
                oid: head.oid,
                symref: head.symref.clone(),
            });
            let reference = Reference {
                name: head_full.clone(),
                oid: head.oid,
                is_symbolic: head.symref.is_some(),
                peeled: Peeled::Unknown,
            };
            if let Some(peeled) = peeled_oid(&refs, &odb, &reference) {
                advertised.push(RemoteRef {
                    name: b"HEAD^{}".to_vec(),
                    oid: peeled,
                    symref: None,
                });
            }
        }
        for reference in refs.list_advertised(&namespace.list_prefix(), ref_paranoia)? {
            let Some(name) = stripped_namespaced(&namespace, &reference.name) else { continue };
            if ref_is_hidden(name, &reference.name, &rules) {
                continue;
            }
            advertised.push(RemoteRef { name: name.to_vec(), oid: reference.oid, symref: None });
            if let Some(peeled) = peeled_oid(&refs, &odb, &reference) {
                advertised.push(RemoteRef {
                    name: [name, b"^{}" as &[u8]].concat(),
                    oid: peeled,
                    symref: None,
                });
            }
        }
    }
    let advertisement = RefsAdvertisement { hash: repository.format.hash, refs: advertised, unborn_head: None };
    if version == ProtocolVersion::V2 {
        trace_local_v2_refs(&advertisement);
    } else if version == ProtocolVersion::V1 {
        trace_local_v1(service, &advertisement, head.as_ref().and_then(|head| head.symref.as_deref()));
    }
    Ok(advertisement)
}

fn trace_local_v1(
    service: &LocalService,
    advertisement: &RefsAdvertisement,
    head_symref: Option<&[u8]>,
) {
    if !trace::PACKET.want() {
        return;
    }
    let refs: Vec<(Vec<u8>, Oid)> = advertisement
        .refs
        .iter()
        .map(|reference| (reference.name.clone(), reference.oid))
        .collect();
    let Ok(lines) = crate::upload_pack::v1_advertisement_lines(
        &service.repository,
        &service.environment,
        &refs,
        head_symref,
    ) else {
        return;
    };
    trace::packet_trace(b"version 1", false);
    for line in &lines {
        trace::packet_trace(line, false);
    }
    trace::packet_trace(b"0000", false);
}

/// A chosen transport, ready to list a remote's refs. Upstream `struct transport`.
#[derive(Debug)]
pub struct Transport {
    environment: Environment,
    config: Config,
    url: Vec<u8>,
    program: Vec<u8>,
    cli_server_options: Option<Vec<Vec<u8>>>,
    remote_server_options: Vec<Vec<u8>>,
    version: ProtocolVersion,
    connection: Option<Connection>,
    is_http: bool,
    /// The command of an `ext::` URL, whose program carries the connection.
    ext: Option<Vec<u8>>,
    hash: HashKind,
    advertisement: Option<RefsAdvertisement>,
    family: connect::Family,
    bundle: bool,
    /// A generic `<name>::` or `remote.<name>.vcs` helper, spawned on first use.
    helper: Option<helper::Helper>,
    git_dir: Option<std::path::PathBuf>,
    /// The client repository whose config accepts advertised promisor remotes.
    client_repository: Option<Repository>,
    helper_verbose: i32,
    helper_progress: bool,
}

fn is_urlschemechar(first: bool, byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || (!first && matches!(byte, b'+' | b'-' | b'.'))
}

fn is_bundle_file(url: &[u8]) -> bool {
    let path = std::ffi::OsStr::from_bytes(url);
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let mut header = [0u8; 128];
    let count = std::io::Read::read(&mut file, &mut header).unwrap_or(0);
    let header = &header[..count];
    header.starts_with(b"# v2 git bundle\n") || header.starts_with(b"# v3 git bundle\n")
        || header.starts_with(b"# v2 git bundle\r\n") || header.starts_with(b"# v3 git bundle\r\n")
}

impl Transport {
    /// Upstream `transport_get` with the upload-pack and server-option overrides `ls-remote`
    /// sets. Refuses what xgit does not drive yet.
    pub fn get(
        environment: &Environment,
        config: &Config,
        remote: &Remote,
        uploadpack: Option<&[u8]>,
        server_options: Option<Vec<Vec<u8>>>,
    ) -> Result<Self> {
        let url = remote.url[0].clone();
        let is_http = http_scheme(&url);
        let program = match uploadpack {
            Some(program) => program.to_vec(),
            None => remote.uploadpack.clone().unwrap_or_else(|| b"git-upload-pack".to_vec()),
        };
        let program = crate::fetch_pack::local_upload_program(&program, &url)?;
        if let Some(name) = helper_for_url(&url, remote.foreign_vcs.as_deref()) {
            if name.as_slice() == b"ext"
                && let Some((_, command)) = helper_scheme(&url)
            {
                connect::check_transport_allowed(environment, config, "ext")?;
                crate::pktline::sideband::apply_url_config(config, &url);
                let ext = Some(command.to_vec());
                return Ok(Self {
                    environment: environment.clone(),
                    config: config.clone(),
                    url,
                    program,
                    cli_server_options: server_options,
                    remote_server_options: remote.server_options.clone(),
                    version: ProtocolVersion::V0,
                    connection: None,
                    is_http: false,
                    ext,
                    bundle: false,
                    hash: HashKind::Sha1,
                    advertisement: None,
                    family: connect::Family::Auto,
                    helper: None,
                    git_dir: None,
                    client_repository: None,
                    helper_verbose: 0,
                    helper_progress: std::io::stderr().is_terminal(),
                });
            }
            let kind = std::str::from_utf8(&name)
                .map_err(|_| Error::unsupported("a remote helper name that is not UTF-8"))?;
            connect::check_transport_allowed(environment, config, kind)?;
            crate::pktline::sideband::apply_url_config(config, &url);
            let helper = helper::Helper::new(name, remote.name.clone(), &url);
            return Ok(Self {
                environment: environment.clone(),
                config: config.clone(),
                url,
                program,
                cli_server_options: server_options,
                remote_server_options: remote.server_options.clone(),
                version: ProtocolVersion::V0,
                connection: None,
                is_http: false,
                ext: None,
                bundle: false,
                hash: HashKind::Sha1,
                advertisement: None,
                family: connect::Family::Auto,
                helper: Some(helper),
                git_dir: None,
                client_repository: None,
                helper_verbose: 0,
                helper_progress: std::io::stderr().is_terminal(),
            });
        }
        if let Some(scheme) = is_http {
            connect::check_transport_allowed(environment, config, scheme)?;
        }
        if url.starts_with(b"rsync:") {
            return Err(Error::fatal("git-over-rsync is no longer supported"));
        }
        let bundle = url::url_is_local_not_ssh(&url) && is_bundle_file(&url);
        if bundle {
            connect::check_transport_allowed(environment, config, "file")?;
        }
        let builtin = is_http.is_some()
            || !url::is_url(&url)
            || url.starts_with(b"file://")
            || url.starts_with(b"git://")
            || url.starts_with(b"ssh://")
            || url.starts_with(b"git+ssh://")
            || url.starts_with(b"ssh+git://");
        if !builtin {
            let scheme = match url.iter().position(|&byte| byte == b':') {
                Some(colon) => &url[..colon],
                None => &url[..],
            };
            return Err(Error::unsupported(message([
                &"the " as _,
                &scheme as _,
                &" transport" as _,
            ])));
        }
        crate::pktline::sideband::apply_url_config(config, &url);
        Ok(Self {
            environment: environment.clone(),
            config: config.clone(),
            url,
            program,
            cli_server_options: server_options,
            remote_server_options: remote.server_options.clone(),
            version: ProtocolVersion::V0,
            connection: None,
            is_http: is_http.is_some(),
            ext: None,
            hash: HashKind::Sha1,
            advertisement: None,
            family: connect::Family::Auto,
            bundle,
            helper: None,
            git_dir: None,
            client_repository: None,
            helper_verbose: 0,
            helper_progress: std::io::stderr().is_terminal(),
        })
    }

    pub fn hash(&self) -> HashKind {
        self.hash
    }

    /// Whether this transport reads a bundle file rather than a server, as upstream `bundle_vtable`.
    pub fn is_bundle(&self) -> bool {
        self.bundle
    }

    /// The address family option passed to `git_connect`.
    pub fn set_family(&mut self, family: connect::Family) {
        self.family = family;
    }

    /// Whether this transport talks to a generic remote helper.
    pub(crate) fn is_helper(&self) -> bool {
        self.helper.is_some()
    }

    /// The directory the helper sees as `GIT_DIR`.
    pub(crate) fn set_git_dir(&mut self, git_dir: std::path::PathBuf) {
        self.git_dir = Some(git_dir);
    }

    /// The client repository whose configuration accepts server-advertised promisor remotes.
    pub(crate) fn set_client_repository(&mut self, repository: &Repository) {
        self.client_repository = Some(Repository {
            git_dir: repository.git_dir.clone(),
            common_dir: repository.common_dir.clone(),
            work_tree: repository.work_tree.clone(),
            worktree_config_is_bogus: repository.worktree_config_is_bogus,
            format: repository.format.clone(),
            config: repository.config.clone(),
            setup: repository.setup.clone(),
        });
    }

    fn accept_promisor_advertisement(&self, caps: &V2Caps) -> Result<Option<Vec<u8>>> {
        let Some(repository) = &self.client_repository else { return Ok(None) };
        let Some(info) = caps.feature_value(b"promisor-remote") else { return Ok(None) };
        crate::promisor::promisor_remote_reply(&self.environment, repository, info)
    }

    /// Upstream `transport_set_verbosity`: an option only, so the helper sees what was asked.
    pub(crate) fn set_verbosity(&mut self, verbosity: i32, progress: bool) {
        self.helper_verbose = if verbosity >= 1 {
            verbosity.min(3)
        } else if verbosity < 0 {
            -1
        } else {
            0
        };
        self.helper_progress = progress;
    }

    fn helper_session(&mut self) -> Result<&mut helper::Helper> {
        let git_dir = match self.git_dir.clone() {
            Some(path) => Some(path),
            None => std::env::current_dir().ok().and_then(|directory| {
                match crate::repository::Repository::discover(&self.environment, &directory) {
                    Ok(crate::repository::Discovery::Found(repository)) => Some(repository.git_dir),
                    _ => None,
                }
            }),
        };
        let (environment, family) = (&self.environment, self.family);
        let (verbose, progress) = (self.helper_verbose, self.helper_progress);
        let helper = self.helper.as_mut().ok_or_else(|| Error::fatal("BUG: not a remote helper transport"))?;
        helper.spawn(environment, git_dir.as_deref(), verbose, progress, family)?;
        Ok(helper)
    }

    /// Drives the helper's fetch or import command for the selected `heads`.
    pub(crate) fn helper_fetch_refs(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        directory: &std::path::Path,
        refs: &mut [crate::remote::FetchRef],
        heads: &[usize],
        options: &helper::FetchOptions,
    ) -> Result<Vec<Vec<u8>>> {
        self.helper_session()?.fetch_refs(repository, environment, directory, refs, heads, options)
    }

    /// Drives the helper's push or export command over `refs`.
    pub(crate) fn helper_push_refs(
        &mut self,
        repository: &Repository,
        environment: &Environment,
        directory: &std::path::Path,
        refs: &mut [crate::send_pack::Ref],
        options: &helper::PushOptions,
    ) -> Result<i32> {
        self.helper_session()?.push_refs(repository, environment, directory, refs, options)
    }

    /// Lists the remote's refs for a push, as upstream `get_refs_list(transport, 1, ...)`.
    pub(crate) fn helper_refs_for_push(&mut self) -> Result<RefsAdvertisement> {
        let advertisement = self.helper_session()?.list(true)?;
        self.hash = advertisement.hash;
        Ok(advertisement)
    }

    /// Lists the remote's refs, connecting on first use. Upstream
    /// `transport_get_remote_refs`.
    pub fn get_remote_refs(&mut self, options: &LsRefsOptions) -> Result<RefsAdvertisement> {
        if let Some(advertisement) = &self.advertisement {
            return Ok(advertisement.clone());
        }
        if self.helper.is_some() {
            let advertisement = self.helper_session()?.list(false)?;
            self.hash = advertisement.hash;
            self.advertisement = Some(advertisement.clone());
            return Ok(advertisement);
        }
        if self.bundle {
            let path = std::path::Path::new(OsStr::from_bytes(&self.url));
            let (header, _file) = crate::bundle::read_bundle_header(path).map_err(|_| {
                Error::fatal(message([&"could not read bundle '" as _, &self.url as _, &"'" as _]))
            })?;
            let refs = header
                .references
                .iter()
                .rev()
                .map(|(oid, name)| RemoteRef {
                    name: name.clone(),
                    oid: *oid,
                    symref: None,
                })
                .collect();
            let advertisement = RefsAdvertisement { hash: header.hash, refs, unborn_head: None };
            self.hash = advertisement.hash;
            self.advertisement = Some(advertisement.clone());
            return Ok(advertisement);
        }
        let version = connect::client_protocol_version(&self.environment, &self.config)?;
        self.version = version;
        let advertisement = if self.is_http {
            self.http_refs(options)?
        } else {
            if self.connection.is_none() {
                let connection = if let Some(command) = &self.ext {
                    Connection::Tunnel(spawn_ext_upload(&self.environment, command, &self.program)?)
                } else {
                    let local = self.program == b"git-upload-pack"
                        && matches!(
                            connect::parse_connect_url(&self.url).map(|parsed| parsed.scheme),
                            Ok(url::UrlScheme::Local | url::UrlScheme::File)
                        );
                    let clean;
                    let environment = if local {
                        clean = local_repository_environment(&self.environment);
                        &clean
                    } else {
                        &self.environment
                    };
                    connect::connect(
                        environment,
                        &self.config,
                        &self.url,
                        &self.program,
                        version,
                        self.family.flags(),
                    )?
                };
                self.connection = Some(connection);
            }
            match self.connection.as_mut() {
                Some(Connection::Local(service)) => {
                    if version != ProtocolVersion::V2 {
                        die_if_server_options(self.cli_server_options.as_deref())?;
                    }
                    let server_options = match self.cli_server_options.as_deref().filter(|options| !options.is_empty()) {
                        Some(options) => Some(options),
                        None if !self.remote_server_options.is_empty() => Some(self.remote_server_options.as_slice()),
                        None => None,
                    };
                    if version == ProtocolVersion::V2
                        && let Some(repository) = &self.client_repository
                        && let Some(info) =
                            crate::promisor::promisor_remote_info(&service.repository)?
                    {
                        let _ = crate::promisor::promisor_remote_reply(
                            &self.environment,
                            repository,
                            &info,
                        )?;
                    }
                    local_refs(service, version, options, server_options)?
                }
                Some(Connection::Tunnel(tunnel)) => {
                    let cli = self.cli_server_options.as_deref();
                    let remote = &self.remote_server_options;
                    handshake(tunnel, version, options, cli, remote, None)?
                }
                None => return Err(Error::fatal("transport is not connected")),
            }
        };
        self.hash = advertisement.hash;
        self.advertisement = Some(advertisement.clone());
        Ok(advertisement)
    }

    fn http_refs(&mut self, options: &LsRefsOptions) -> Result<RefsAdvertisement> {
        replace_http_session(None);
        let mut helper = RemoteHelper::spawn(&self.environment, None, &self.url)?;
        let capabilities = helper.capabilities()?;
        if capabilities.iter().any(|capability| capability == b"object-format" || capability.starts_with(b"object-format=")) {
            helper.set_option("object-format", b"true")?;
        }
        let version = self.version;
        let has_stateless_connect = capabilities.iter().any(|capability| capability == b"stateless-connect");
        if version == ProtocolVersion::V2 && has_stateless_connect {
            helper.write_line(b"stateless-connect git-upload-pack")?;
            let Some(response) = helper.read_line()? else {
                return Err(Error::fatal(format!("remote helper '{}' aborted session", helper.name())));
            };
            if response.is_empty() {
                let server_options = match self.cli_server_options.as_deref().filter(|options| !options.is_empty()) {
                    Some(options) => Some(options.to_vec()),
                    None if !self.remote_server_options.is_empty() => Some(self.remote_server_options.clone()),
                    None => None,
                };
                let (advertisement, caps_lines) = {
                    let mut reader = pktline::Reader::new(&mut helper, HashKind::Sha1);
                    reader.die_on_err = true;
                    let (server_version, capabilities) = discover_version(&mut reader)?;
                    if server_version != ProtocolVersion::V2 {
                        return Err(Error::fatal("stateless-connect did not select protocol v2"));
                    }
                    let caps = capabilities.unwrap_or(V2Caps { lines: Vec::new() });
                    emit_server_sid(caps.feature_value(b"session-id"));
                    let reply = self.accept_promisor_advertisement(&caps)?;
                    let advertisement = handshake_v2(&caps, &mut reader, options, server_options.as_deref(), reply.as_deref(), true)?;
                    (advertisement, caps.lines.clone())
                };
                replace_http_session(Some(HttpSession {
                    url: self.url.clone(),
                    helper,
                    streaming: Some(HttpStreaming {
                        caps_lines,
                        advertisement: advertisement.clone(),
                    }),
                    dumb: false,
                }));
                return Ok(advertisement);
            }
            if response != b"fallback" {
                return Err(Error::fatal(message([
                    &"unknown response to connect: " as _,
                    &response as _,
                ])));
            }
        }
        helper.write_line(b"list")?;
        let mut hash = HashKind::Sha1;
        let mut dumb = false;
        let mut refs: Vec<RemoteRef> = Vec::new();
        loop {
            let Some(line) = helper.read_line()? else {
                return Err(Error::fatal(format!("remote helper '{}' aborted session", helper.name())));
            };
            if line.is_empty() {
                break;
            }
            if line == b":dumb" {
                dumb = true;
                continue;
            }
            if let Some(value) = line.strip_prefix(b":object-format ") {
                let Some(kind) = HashKind::from_name(value) else {
                    return Err(Error::fatal(message([
                        &"unsupported object format '" as _,
                        &value as _,
                        &"'" as _,
                    ])));
                };
                hash = kind;
                continue;
            }
            let Some(space) = line.iter().position(|&byte| byte == b' ') else {
                return Err(Error::fatal(message([
                    &"malformed response in ref list: " as _,
                    &line as _,
                ])));
            };
            let first = &line[..space];
            let rest = &line[space + 1..];
            let name = match rest.iter().position(|&byte| byte == b' ') {
                Some(at) => &rest[..at],
                None => rest,
            };
            if let Some(target) = first.strip_prefix(b"@") {
                refs.push(RemoteRef {
                    name: name.to_vec(),
                    oid: Oid::null(hash),
                    symref: Some(target.to_vec()),
                });
            } else {
                let Some(oid) = Oid::from_hex(hash, first) else {
                    return Err(Error::fatal(message([
                        &"malformed response in ref list: " as _,
                        &line as _,
                    ])));
                };
                refs.push(RemoteRef { name: name.to_vec(), oid, symref: None });
            }
        }
        for index in 0..refs.len() {
            if let Some(target) = refs[index].symref.clone()
                && let Some(found) = refs.iter().find(|reference| reference.name == target)
            {
                refs[index].oid = found.oid;
            }
        }
        let advertisement = RefsAdvertisement { hash, refs, unborn_head: None };
        replace_http_session(Some(HttpSession {
            url: self.url.clone(),
            helper,
            streaming: None,
            dumb,
        }));
        Ok(advertisement)
    }

    /// Asks the server for its advertised bundle list when `transfer.bundleURI` is true.
    /// Reports failures without stopping the clone, as upstream `transport_get_remote_bundle_uri`.
    pub(crate) fn get_remote_bundle_uri(&mut self) -> Option<crate::clone::uri::BundleList> {
        if self.bundle {
            return None;
        }
        let enabled = self
            .config
            .get("transfer.bundleuri")
            .and_then(|entry| entry.flag().ok())
            .unwrap_or(false);
        if !enabled {
            return None;
        }
        let mut list = crate::clone::uri::BundleList::new();
        list.base_uri = Some(self.url.clone());
        let mut err = std::io::stderr().lock();
        if self.is_http {
            let mut session = take_http_session(&self.url)?;
            let caps_lines = session.streaming.as_ref().map(|streaming| streaming.caps_lines.clone());
            let Some(caps_lines) = caps_lines else {
                replace_http_session(Some(session));
                return None;
            };
            let caps = V2Caps { lines: caps_lines };
            if !caps.supports(b"bundle-uri") {
                replace_http_session(Some(session));
                return None;
            }
            let hash = match caps.feature_value(b"object-format") {
                Some(name) => match HashKind::from_name(name) {
                    Some(kind) => kind,
                    None => {
                        let _ = err.write_all(b"error: unknown object format '");
                        let _ = err.write_all(name);
                        let _ = err.write_all(b"' specified by server\n");
                        replace_http_session(Some(session));
                        return None;
                    }
                },
                None => HashKind::Sha1,
            };
            let mut request = Vec::new();
            if caps.supports(b"agent") {
                let _ = pktline::write(&mut request, format!("agent=git/{}\n", crate::COMPATIBLE_WITH).as_bytes());
            }
            if caps.feature_value(b"object-format").is_some() {
                let _ = pktline::write(&mut request, format!("object-format={}\n", hash.name()).as_bytes());
            }
            let _ = pktline::write(&mut request, b"command=bundle-uri\n");
            let _ = pktline::write_delim(&mut request);
            let _ = pktline::write_flush(&mut request);
            if session.helper.write_all(&request).and_then(|()| session.helper.flush()).is_err() {
                return None;
            }
            let mut failed = false;
            {
                let mut reader = pktline::Reader::new(&mut session.helper, hash);
                reader.die_on_err = true;
                let mut line_nr = 1u32;
                let outcome = (|| -> Result<()> {
                    loop {
                        match reader.read()? {
                            pktline::ReadStatus::Normal(line) => {
                                line_nr += 1;
                                if !failed
                                    && crate::clone::uri::parse_line(&mut list, &line, &mut err).is_err()
                                {
                                    let _ = err.write_all(b"error: error on bundle-uri response line ");
                                    let _ = err.write_all(line_nr.to_string().as_bytes());
                                    let _ = err.write_all(b": ");
                                    let _ = err.write_all(&line);
                                    let _ = err.write_all(b"\n");
                                    failed = true;
                                }
                            }
                            pktline::ReadStatus::Flush => break,
                            _ => {
                                let _ = err.write_all(b"error: expected flush after bundle-uri listing\n");
                                failed = true;
                                break;
                            }
                        }
                    }
                    if !failed {
                        match reader.read()? {
                            pktline::ReadStatus::ResponseEnd => {}
                            _ => {
                                let _ = err
                                    .write_all(b"error: expected response end packet after ref listing\n");
                                failed = true;
                            }
                        }
                    }
                    Ok(())
                })();
                if outcome.is_err() {
                    failed = true;
                }
            }
            if failed {
                let _ = err.write_all(b"error: could not retrieve server-advertised bundle-uri list\n");
                return None;
            }
            replace_http_session(Some(session));
            return Some(list);
        }
        let response = match self.connection.as_ref() {
            Some(Connection::Local(service)) => {
                let advertise = service
                    .repository
                    .config
                    .get("uploadpack.advertisebundleuris")
                    .and_then(|entry| entry.flag().ok())
                    .unwrap_or(false);
                if self.version != ProtocolVersion::V2 || !advertise {
                    return None;
                }
                let mut response = Vec::new();
                crate::serve::bundle_uri_response(&service.repository.config, &mut response).ok()?;
                response
            }
            _ => return None,
        };
        let mut cursor = std::io::Cursor::new(response);
        let mut reader = pktline::Reader::new(&mut cursor, self.hash);
        loop {
            match reader.read().ok()? {
                pktline::ReadStatus::Normal(line) => {
                    if crate::clone::uri::parse_line(&mut list, &line, &mut err).is_err() {
                        return None;
                    }
                }
                pktline::ReadStatus::Flush => break,
                _ => return None,
            }
        }
        Some(list)
    }

    /// Upstream `transport_disconnect`: sends the final flush, waits for the child and
    /// reports whether disconnecting failed.
    pub fn disconnect(&mut self) -> bool {
        if let Some(mut helper) = self.helper.take() {
            return helper.disconnect() != 0;
        }
        if self.is_http {
            return false;
        }
        match self.connection.take() {
            Some(Connection::Tunnel(mut tunnel)) => {
                let _ = pktline::write_flush(&mut tunnel);
                tunnel.close_read();
                tunnel.close_write();
                tunnel.finish();
            }
            Some(Connection::Local(_)) => trace::packet_trace(b"0000", true),
            None => {}
        }
        false
    }
}

fn warning(text: &[u8]) {
    let mut line = b"warning: ".to_vec();
    line.extend_from_slice(text);
    line.push(b'\n');
    let _ = std::io::stderr().lock().write_all(&line);
}

/// Upstream `next_server_feature_value`: the next value of `feature` in a space-separated
/// feature list, advancing `offset`.
fn next_feature_value<'a>(list: &'a [u8], feature: &[u8], offset: &mut usize) -> Option<&'a [u8]> {
    let mut scan = *offset;
    loop {
        if scan >= list.len() {
            return None;
        }
        let rest = &list[scan..];
        let found = rest.windows(feature.len()).position(|window| window == feature)? + scan;
        let boundary = found == scan || (found > 0 && crate::ctype::is_space(list[found - 1]));
        if boundary {
            let after = found + feature.len();
            if after == list.len() || crate::ctype::is_space(list[after]) {
                *offset = after;
                return Some(&list[after..after]);
            }
            if list[after] == b'=' {
                let start = after + 1;
                let end = start
                    + list[start..]
                        .iter()
                        .position(|&byte| matches!(byte, b' ' | b'\t' | b'\n'))
                        .unwrap_or(list.len() - start);
                *offset = end;
                return Some(&list[start..end]);
            }
        }
        scan = found + 1;
    }
}

fn feature_request(list: &[u8], feature: &[u8]) -> bool {
    let mut offset = 0;
    next_feature_value(list, feature, &mut offset).is_some()
}

fn initial_contact(unexpected: bool) -> Error {
    if unexpected {
        return Error::fatal("the remote end hung up upon initial contact");
    }
    Error::fatal("Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.")
}

fn die_unexpected(line: &[u8]) -> Error {
    Error::fatal(message([
        &"protocol error: unexpected '" as _,
        &line as _,
        &"'" as _,
    ]))
}

fn process_dummy_ref(line: &[u8], hash: HashKind) -> bool {
    let hex_len = hash.hex_len();
    if line.len() < hex_len || line.get(hex_len) != Some(&b' ') {
        return false;
    }
    let Some(oid) = Oid::from_hex(hash, &line[..hex_len]) else { return false };
    if !oid.is_null() {
        return false;
    }
    let tail = &line[hex_len + 1..];
    let name = match tail.iter().position(|&byte| byte == 0) {
        Some(nul) => &tail[..nul],
        None => tail,
    };
    name == b"capabilities^{}"
}

fn check_no_capabilities(line: &[u8]) {
    if let Some(nul) = line.iter().position(|&byte| byte == 0)
        && nul + 1 < line.len()
    {
        warning(&message([
            &"ignoring capabilities after first line '" as _,
            &&line[nul + 1..] as _,
            &"'" as _,
        ]));
    }
}

fn process_v0_ref(line: &[u8], hash: HashKind, refs: &mut Vec<RemoteRef>) -> Result<bool> {
    let hex_len = hash.hex_len();
    if line.len() < hex_len {
        return Ok(false);
    }
    let Some(oid) = Oid::from_hex(hash, &line[..hex_len]) else { return Ok(false) };
    if line.get(hex_len) != Some(&b' ') {
        return Ok(false);
    }
    let rest = &line[hex_len + 1..];
    let (name, _) = match rest.iter().position(|&byte| byte == 0) {
        Some(nul) => (&rest[..nul], &rest[nul + 1..]),
        None => (rest, &rest[rest.len()..]),
    };
    if name == b".have" {
    } else if name == b"capabilities^{}" {
        return Err(Error::fatal("protocol error: unexpected capabilities^{}"));
    } else {
        refs.push(RemoteRef { name: name.to_vec(), oid, symref: None });
    }
    if line.contains(&0) {
        check_no_capabilities(line);
    }
    Ok(true)
}

fn process_shallow(line: &[u8], hash: HashKind) -> Result<bool> {
    let Some(rest) = line.strip_prefix(b"shallow ") else { return Ok(false) };
    let (arg, _) = match rest.iter().position(|&byte| byte == 0) {
        Some(nul) => (&rest[..nul], &rest[nul + 1..]),
        None => (rest, &rest[rest.len()..]),
    };
    let hex_len = hash.hex_len();
    if arg.len() < hex_len || Oid::from_hex(hash, &arg[..hex_len]).is_none() {
        return Err(Error::fatal(message([
            &"protocol error: expected shallow sha-1, got '" as _,
            &arg as _,
            &"'" as _,
        ])));
    }
    if line.contains(&0) {
        check_no_capabilities(line);
    }
    Ok(true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum V0State {
    First,
    Ref,
    Shallow,
}

fn update_hash_from_caps(caps: &[u8], hash: &mut HashKind) {
    let mut offset = 0;
    if let Some(value) = next_feature_value(caps, b"object-format", &mut offset) {
        if let Some(kind) = HashKind::from_name(value) {
            *hash = kind;
        }
    } else {
        *hash = HashKind::Sha1;
    }
}

fn annotate_symrefs(caps: &[u8], refs: &mut [RemoteRef]) {
    let mut found: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut offset = 0;
    while let Some(value) = next_feature_value(caps, b"symref", &mut offset) {
        if value.is_empty() {
            continue;
        }
        let Some(colon) = value.iter().position(|&byte| byte == b':') else { continue };
        let (name, target) = (&value[..colon], &value[colon + 1..]);
        let options = RefNameOptions { allow_onelevel: true, refspec_pattern: false };
        if !check_refname_format(name, options) || !check_refname_format(target, options) {
            continue;
        }
        found.push((name.to_vec(), target.to_vec()));
    }
    found.sort_by(|left, right| left.0.cmp(&right.0));
    let mut mapping = std::collections::BTreeMap::new();
    for (name, target) in found {
        mapping.entry(name).or_insert(target);
    }
    for reference in refs.iter_mut() {
        if let Some(target) = mapping.get(&reference.name) {
            reference.symref = Some(target.clone());
        }
    }
}

fn get_remote_heads<R: Read>(
    reader: &mut pktline::Reader<R>,
    hash: &mut HashKind,
    caps: &mut Option<Vec<u8>>,
) -> Result<Vec<RemoteRef>> {
    let mut refs = Vec::new();
    let mut state = V0State::First;
    loop {
        let data = match reader.read()? {
            pktline::ReadStatus::Normal(data) => data,
            pktline::ReadStatus::Flush => break,
            pktline::ReadStatus::Delim | pktline::ReadStatus::ResponseEnd => {
                return Err(Error::fatal("invalid packet"));
            }
            pktline::ReadStatus::Eof => return Err(initial_contact(true)),
        };
        let mut line = data.as_slice();
        if state == V0State::First {
            if let Some(nul) = line.iter().position(|&byte| byte == 0) {
                let capabilities = line[nul + 1..].to_vec();
                let mut current = *hash;
                update_hash_from_caps(&capabilities, &mut current);
                *hash = current;
                reader.hash = current;
                *caps = Some(capabilities);
                line = &line[..nul];
            } else {
                *hash = HashKind::Sha1;
                reader.hash = HashKind::Sha1;
            }
            if process_dummy_ref(line, *hash) {
                state = V0State::Shallow;
                continue;
            }
            state = V0State::Ref;
        }
        if state == V0State::Ref && process_v0_ref(line, *hash, &mut refs)? {
            continue;
        }
        state = V0State::Shallow;
        if process_shallow(line, *hash)? {
            continue;
        }
        let shown = match line.iter().position(|&byte| byte == 0) {
            Some(nul) => &line[..nul],
            None => line,
        };
        return Err(die_unexpected(shown));
    }
    Ok(refs)
}

struct V2Caps {
    lines: Vec<Vec<u8>>,
}

impl V2Caps {
    fn supports(&self, capability: &[u8]) -> bool {
        self.lines.iter().any(|line| {
            line.strip_prefix(capability).is_some_and(|rest| rest.is_empty() || rest.first() == Some(&b'='))
        })
    }

    fn feature_value(&self, capability: &[u8]) -> Option<&[u8]> {
        self.lines.iter().find_map(|line| {
            line.strip_prefix(capability).and_then(|rest| rest.strip_prefix(b"="))
        })
    }

    fn has_feature(&self, capability: &[u8], feature: &[u8]) -> bool {
        for line in &self.lines {
            if let Some(rest) = line.strip_prefix(capability)
                && (rest.is_empty() || rest.first() == Some(&b'='))
            {
                let value = rest.strip_prefix(b"=").unwrap_or(rest);
                return feature_request(value, feature);
            }
        }
        false
    }
}

fn determine_client_version(line: &[u8]) -> Result<ProtocolVersion> {
    let Some(rest) = line.strip_prefix(b"version ") else { return Ok(ProtocolVersion::V0) };
    match rest {
        b"1" => Ok(ProtocolVersion::V1),
        b"2" => Ok(ProtocolVersion::V2),
        b"0" => Err(Error::fatal("protocol error: server explicitly said version 0")),
        _ => Err(Error::fatal("server is speaking an unknown protocol")),
    }
}

fn discover_version<R: Read>(
    reader: &mut pktline::Reader<R>,
) -> Result<(ProtocolVersion, Option<V2Caps>)> {
    let version = match reader.peek()? {
        pktline::ReadStatus::Eof => return Err(initial_contact(false)),
        pktline::ReadStatus::Flush | pktline::ReadStatus::Delim | pktline::ReadStatus::ResponseEnd => {
            ProtocolVersion::V0
        }
        pktline::ReadStatus::Normal(line) => determine_client_version(&line)?,
    };
    let caps = match version {
        ProtocolVersion::V2 => {
            let mut lines = Vec::new();
            loop {
                match reader.read()? {
                    pktline::ReadStatus::Normal(line) => lines.push(line),
                    pktline::ReadStatus::Flush => break,
                    _ => return Err(Error::fatal("expected flush after capabilities")),
                }
            }
            Some(V2Caps { lines })
        }
        ProtocolVersion::V1 => {
            let _ = reader.read()?;
            None
        }
        ProtocolVersion::V0 => None,
    };
    crate::trace2::data_integer("transfer", None, "negotiated-version", i64::from(version.number()));
    Ok((version, caps))
}

fn emit_server_sid(sid: Option<&[u8]>) {
    if let Some(sid) = sid {
        crate::trace2::data("transfer", None, "server-sid", sid);
    }
}

fn die_if_server_options(server_options: Option<&[Vec<u8>]>) -> Result<()> {
    if server_options.is_none_or(<[Vec<u8>]>::is_empty) {
        return Ok(());
    }
    let _ = std::io::stderr().lock().write_all(
        b"hint: see protocol.version in 'git help config' for more details\n",
    );
    Err(Error::fatal("server options require protocol version 2 or later"))
}

fn process_ref_v2(
    line: &[u8],
    hash: HashKind,
    refs: &mut Vec<RemoteRef>,
    unborn_head: &mut Option<Vec<u8>>,
) -> Result<bool> {
    let sections: Vec<&[u8]> = line.split(|&byte| byte == b' ').collect();
    if sections.len() < 2 {
        return Ok(false);
    }
    let mut at = 0;
    if sections[at] == b"unborn" {
        at += 1;
        if sections.get(at).copied() == Some(&b"HEAD"[..]) {
            at += 1;
            for argument in &sections[at..] {
                if let Some(target) = argument.strip_prefix(b"symref-target:") {
                    if check_refname_format(target, RefNameOptions::default()) {
                        *unborn_head = Some(target.to_vec());
                    } else {
                        warning(&message([
                            &"remote advertised invalid symref-target '" as _,
                            &target as _,
                            &"', ignoring" as _,
                        ]));
                    }
                    break;
                }
            }
        }
        return Ok(true);
    }
    let Some(oid) = Oid::from_hex(hash, sections[at]) else { return Ok(false) };
    at += 1;
    let name = sections[at];
    at += 1;
    let options = RefNameOptions { allow_onelevel: true, refspec_pattern: false };
    if !check_refname_format(name, options) {
        warning(&message([
            &"remote advertised invalid ref name '" as _,
            &name as _,
            &"', ignoring" as _,
        ]));
        return Ok(true);
    }
    let index = refs.len();
    refs.push(RemoteRef { name: name.to_vec(), oid, symref: None });
    for argument in &sections[at..] {
        if let Some(target) = argument.strip_prefix(b"symref-target:") {
            if check_refname_format(target, RefNameOptions::default()) {
                refs[index].symref = Some(target.to_vec());
            } else {
                warning(&message([
                    &"remote advertised invalid symref-target '" as _,
                    &target as _,
                    &"', ignoring" as _,
                ]));
            }
        }
        if let Some(peeled) = argument.strip_prefix(b"peeled:") {
            let Some(peeled_oid) = Oid::from_hex(hash, peeled) else { return Ok(false) };
            let peeled_name = [name, b"^{}"].concat();
            refs.push(RemoteRef { name: peeled_name, oid: peeled_oid, symref: None });
        }
    }
    Ok(true)
}

fn write_to<R: Read + Write>(reader: &mut pktline::Reader<R>, data: &[u8]) -> Result<()> {
    pktline::write(reader.input_mut(), data).map_err(|error| Error::fatal(error.message()))
}

fn flush_to<R: Read + Write>(reader: &mut pktline::Reader<R>) -> Result<()> {
    pktline::write_flush(reader.input_mut()).map_err(|error| Error::fatal(format!("packet write failed: {error}")))
}

fn delim_to<R: Read + Write>(reader: &mut pktline::Reader<R>) -> Result<()> {
    pktline::write_delim(reader.input_mut()).map_err(|error| Error::fatal(format!("packet write failed: {error}")))
}

fn handshake_v2<R: Read + Write>(
    caps: &V2Caps,
    reader: &mut pktline::Reader<R>,
    options: &LsRefsOptions,
    server_options: Option<&[Vec<u8>]>,
    promisor_reply: Option<&[u8]>,
    stateless: bool,
) -> Result<RefsAdvertisement> {
    if !caps.supports(b"ls-refs") {
        return Err(Error::fatal("server doesn't support 'ls-refs'"));
    }
    write_to(reader, b"command=ls-refs\n")?;
    if caps.supports(b"agent") {
        write_to(reader, format!("agent=git/{}\n", crate::COMPATIBLE_WITH).as_bytes())?;
    }
    if let Some(name) = caps.feature_value(b"object-format") {
        let Some(kind) = HashKind::from_name(name) else {
            return Err(Error::fatal(message([
                &"unknown object format '" as _,
                &name as _,
                &"' specified by server" as _,
            ])));
        };
        reader.hash = kind;
        write_to(reader, format!("object-format={}\n", kind.name()).as_bytes())?;
    } else {
        reader.hash = HashKind::Sha1;
    }
    if let Some(server_options) = server_options.filter(|options| !options.is_empty()) {
        if !caps.supports(b"server-option") {
            return Err(Error::fatal("server doesn't support 'server-option'"));
        }
        for option in server_options {
            write_to(reader, &[b"server-option=" as &[u8], option, b"\n"].concat())?;
        }
    }
    if let Some(reply) = promisor_reply {
        write_to(reader, &[b"promisor-remote=" as &[u8], reply, b"\n"].concat())?;
    }
    delim_to(reader)?;
    write_to(reader, b"peel\n")?;
    write_to(reader, b"symrefs\n")?;
    if caps.has_feature(b"ls-refs", b"unborn") {
        write_to(reader, b"unborn\n")?;
    }
    for prefix in &options.ref_prefixes {
        write_to(reader, &[b"ref-prefix " as &[u8], prefix, b"\n"].concat())?;
    }
    flush_to(reader)?;

    let mut refs = Vec::new();
    let mut unborn_head = None;
    loop {
        match reader.read()? {
            pktline::ReadStatus::Normal(line) => {
                if !process_ref_v2(&line, reader.hash, &mut refs, &mut unborn_head)? {
                    return Err(Error::fatal(message([
                        &"invalid ls-refs response: " as _,
                        &line as _,
                    ])));
                }
            }
            pktline::ReadStatus::Flush => break,
            _ => return Err(Error::fatal("expected flush after ref listing")),
        }
    }
    if stateless {
        match reader.read()? {
            pktline::ReadStatus::ResponseEnd => {}
            _ => return Err(Error::fatal("expected response end packet after ref listing")),
        }
    }
    Ok(RefsAdvertisement { hash: reader.hash, refs, unborn_head })
}

fn handshake<R: Read + Write>(
    tunnel: &mut R,
    requested_version: ProtocolVersion,
    options: &LsRefsOptions,
    cli_server_options: Option<&[Vec<u8>]>,
    remote_server_options: &[Vec<u8>],
    promisor_reply: Option<&[u8]>,
) -> Result<RefsAdvertisement> {
    let _ = requested_version;
    let mut reader = pktline::Reader::new(tunnel, HashKind::Sha1);
    reader.die_on_err = true;
    let (version, caps) = discover_version(&mut reader)?;
    match version {
        ProtocolVersion::V2 => {
            let server_options = match cli_server_options.filter(|options| !options.is_empty()) {
                Some(options) => Some(options),
                None if !remote_server_options.is_empty() => Some(remote_server_options),
                None => None,
            };
            let caps = caps.unwrap_or(V2Caps { lines: Vec::new() });
            emit_server_sid(caps.feature_value(b"session-id"));
            handshake_v2(&caps, &mut reader, options, server_options, promisor_reply, false)
        }
        ProtocolVersion::V0 | ProtocolVersion::V1 => {
            die_if_server_options(cli_server_options)?;
            let mut hash = HashKind::Sha1;
            let mut captured_caps = None;
            let mut refs = get_remote_heads(&mut reader, &mut hash, &mut captured_caps)?;
            if let Some(caps) = &captured_caps {
                let mut offset = 0;
                emit_server_sid(next_feature_value(caps, b"session-id", &mut offset));
                annotate_symrefs(caps, &mut refs);
            }
            Ok(RefsAdvertisement { hash, refs, unborn_head: None })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_refs_follow_the_last_matching_rule() {
        let rules = vec![
            b"refs/tags".to_vec(),
            b"!refs/tags/magic".to_vec(),
            b"refs/tags/magic/one".to_vec(),
        ];
        assert!(ref_is_hidden(b"refs/tags/mark", b"refs/tags/mark", &rules));
        assert!(!ref_is_hidden(b"refs/tags/magic/two", b"refs/tags/magic/two", &rules));
        assert!(ref_is_hidden(b"refs/tags/magic/one", b"refs/tags/magic/one", &rules));
        assert!(!ref_is_hidden(b"refs/heads/main", b"refs/heads/main", &rules));
        let caret = vec![b"^refs/heads/foo".to_vec()];
        assert!(ref_is_hidden(b"other", b"refs/heads/foo", &caret));
        assert!(!ref_is_hidden(b"refs/heads/foo", b"other", &caret));
    }

    #[test]
    fn prefixes_are_collapsed_and_ordered() {
        assert_eq!(longest_prefixes(&[b"refs/tags/".to_vec(), b"refs/heads/".to_vec()]), vec![
            b"refs/heads/".to_vec(),
            b"refs/tags/".to_vec(),
        ]);
        assert_eq!(longest_prefixes(&[b"refs/heads/".to_vec(), b"refs/".to_vec()]), vec![b"refs/".to_vec()]);
        assert_eq!(longest_prefixes(&[Vec::new()]), vec![Vec::new()]);
    }

    #[test]
    fn v2_capabilities_match_whole_features() {
        let caps = V2Caps {
            lines: vec![
                b"version 2".to_vec(),
                b"agent=git/2.98.0".to_vec(),
                b"ls-refs=unborn".to_vec(),
                b"object-format=sha256".to_vec(),
                b"server-option".to_vec(),
            ],
        };
        assert!(caps.supports(b"ls-refs"));
        assert!(caps.supports(b"server-option"));
        assert!(!caps.supports(b"fetch"));
        assert!(caps.has_feature(b"ls-refs", b"unborn"));
        assert!(!caps.has_feature(b"ls-refs", b"peel"));
        assert_eq!(caps.feature_value(b"object-format"), Some(b"sha256".as_slice()));
        assert_eq!(caps.feature_value(b"agent"), Some(b"git/2.98.0".as_slice()));
    }

    #[test]
    fn feature_values_stop_at_word_boundaries() {
        let caps = b"some other caps including a-fake-symref-cap symref=HEAD:refs/heads/main symref=refs/remotes/o/HEAD:refs/remotes/o/main";
        let mut offset = 0;
        assert_eq!(next_feature_value(caps, b"symref", &mut offset), Some(b"HEAD:refs/heads/main".as_slice()));
        assert_eq!(
            next_feature_value(caps, b"symref", &mut offset),
            Some(b"refs/remotes/o/HEAD:refs/remotes/o/main".as_slice())
        );
        assert_eq!(next_feature_value(caps, b"symref", &mut offset), None);
    }

    #[test]
    fn helper_scheme_splits_a_remote_helpers_name() {
        assert_eq!(helper_scheme(b"ext::sh -c %S% ."), Some((b"ext".as_slice(), b"sh -c %S% .".as_slice())));
        assert_eq!(helper_scheme(b"ssh://host/repo"), None);
        assert_eq!(helper_scheme(b"user@host:repo"), None);
        assert_eq!(helper_scheme(b"file:///repo"), None);
        assert_eq!(helper_scheme(b"::nothing"), Some((b"".as_slice(), b"nothing".as_slice())));
    }

    #[test]
    fn ext_arguments_expand_the_service_and_escapes() {
        let command = ext_arguments(b"git --namespace=namespace %s ../pushee", b"git-upload-pack").unwrap();
        assert_eq!(command.arguments, vec![
            b"git".to_vec(),
            b"--namespace=namespace".to_vec(),
            b"upload-pack".to_vec(),
            b"../pushee".to_vec(),
        ]);
        assert_eq!(command.git_req, None);
        assert_eq!(command.git_req_vhost, None);

        let command = ext_arguments(b"sh -c %S% .", b"git-upload-pack").unwrap();
        assert_eq!(command.arguments, vec![b"sh".to_vec(), b"-c".to_vec(), b"git-upload-pack .".to_vec()]);

        let command = ext_arguments(b"cmd 100%%% x% y", b"git-receive-pack").unwrap();
        assert_eq!(command.arguments, vec![b"cmd".to_vec(), b"100% x y".to_vec()]);

        let command = ext_arguments(b"daemon %G/two.git %Vhost", b"git-upload-pack").unwrap();
        assert_eq!(command.arguments, vec![b"daemon".to_vec()]);
        assert_eq!(command.git_req, Some(b"/two.git".to_vec()));
        assert_eq!(command.git_req_vhost, Some(b"host".to_vec()));
    }

    #[test]
    fn ext_arguments_refuse_unknown_and_incomplete_placeholders() {
        assert_eq!(
            ext_arguments(b"cmd %z", b"git-upload-pack").unwrap_err(),
            Error::Fatal(b"Bad remote-ext placeholder '%z'.".to_vec())
        );
        assert_eq!(
            ext_arguments(b"cmd abc%", b"git-upload-pack").unwrap_err(),
            Error::Fatal(b"remote-ext command has incomplete placeholder".to_vec())
        );
        assert!(ext_arguments(b"cmd x%G", b"git-upload-pack").is_err());
        assert_eq!(ext_arguments(b"", b"git-upload-pack").unwrap().arguments, Vec::<Vec<u8>>::new());
    }

    #[test]
    fn namespaced_names_strip_only_inside_the_namespace() {
        let environment = Environment::new([(OsString::from("GIT_NAMESPACE"), OsString::from("ns/deep"))]);
        let namespace = Namespace::read(&environment).unwrap();
        assert_eq!(namespace.prefix(), b"refs/namespaces/ns/refs/namespaces/deep/");
        assert_eq!(
            stripped_namespaced(
                &namespace,
                b"refs/namespaces/ns/refs/namespaces/deep/refs/heads/main"
            ),
            Some(b"refs/heads/main".as_slice())
        );
        assert_eq!(stripped_namespaced(&namespace, b"refs/heads/main"), None);
        let plain = Namespace::read(&Environment::new(Vec::new())).unwrap();
        assert_eq!(stripped_namespaced(&plain, b"refs/heads/main"), Some(b"refs/heads/main".as_slice()));
    }
}
