//! Starting and talking to the services behind a URL: a local repository, an upload-pack
//! program, ssh, or the `git://` daemon.
//!
//! Ported from upstream `connect.c`.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::process::ChildStdin;
use std::process::ChildStdout;

use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::odb::Notices;
use crate::quote;
use crate::repository::{Discovery, Repository};
use crate::run_command::{ChildProcess, Running, Stream};
use crate::url::{self, UrlScheme};
use crate::{Error, Result};

/// Which protocol version the client asks for. Upstream `enum protocol_version`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProtocolVersion {
    V0,
    V1,
    V2,
}

impl ProtocolVersion {
    pub fn number(self) -> u8 {
        match self {
            Self::V0 => 0,
            Self::V1 => 1,
            Self::V2 => 2,
        }
    }
}

fn parse_protocol_version(value: &[u8]) -> Option<ProtocolVersion> {
    match value {
        b"0" => Some(ProtocolVersion::V0),
        b"1" => Some(ProtocolVersion::V1),
        b"2" => Some(ProtocolVersion::V2),
        _ => None,
    }
}

/// Upstream `CONNECT_IPV4` / `CONNECT_IPV6` bits for `git_connect`.
pub const CONNECT_IPV4: u8 = 1 << 0;
pub const CONNECT_IPV6: u8 = 1 << 1;

/// An address family option for a transport connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Family {
    #[default]
    Auto,
    Ipv4,
    Ipv6,
}

impl Family {
    /// The `git_connect` flags that ask for this family.
    pub fn flags(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Ipv4 => CONNECT_IPV4,
            Self::Ipv6 => CONNECT_IPV6,
        }
    }
}

/// Upstream `get_protocol_version_config`.
pub fn client_protocol_version(environment: &Environment, config: &Config) -> Result<ProtocolVersion> {
    if let Some(value) = config.string("protocol.version")? {
        return parse_protocol_version(value).ok_or_else(|| {
            Error::fatal(message([
                &"unknown value for config 'protocol.version': " as _,
                &value as _,
            ]))
        });
    }
    if let Some(value) = environment.get("GIT_TEST_PROTOCOL_VERSION").filter(|value| !value.is_empty()) {
        return parse_protocol_version(value.as_bytes()).ok_or_else(|| {
            Error::fatal(message([
                &"unknown value for GIT_TEST_PROTOCOL_VERSION: " as _,
                &value as _,
            ]))
        });
    }
    Ok(ProtocolVersion::V2)
}

fn protocol_config(value: &[u8], key: &str) -> Result<bool> {
    if value.eq_ignore_ascii_case(b"always") {
        return Ok(true);
    }
    if value.eq_ignore_ascii_case(b"never") {
        return Ok(false);
    }
    if value.eq_ignore_ascii_case(b"user") {
        return Ok(true);
    }
    Err(Error::fatal(message([
        &"unknown value for config '" as _,
        &key as _,
        &"': " as _,
        &value as _,
    ])))
}

/// Whether the transport named `kind` is allowed. Upstream `is_transport_allowed`.
pub fn transport_allowed(environment: &Environment, config: &Config, kind: &str) -> Result<bool> {
    if let Some(list) = environment.get("GIT_ALLOW_PROTOCOL") {
        return Ok(list.as_bytes().split(|&byte| byte == b':').any(|entry| entry == kind.as_bytes()));
    }
    let specific = format!("protocol.{kind}.allow");
    if let Some(value) = config.string(&specific)? {
        if value.eq_ignore_ascii_case(b"user") {
            return environment.flag("GIT_PROTOCOL_FROM_USER", true);
        }
        return protocol_config(value, &specific);
    }
    if let Some(value) = config.string("protocol.allow")? {
        if value.eq_ignore_ascii_case(b"user") {
            return environment.flag("GIT_PROTOCOL_FROM_USER", true);
        }
        return protocol_config(value, "protocol.allow");
    }
    match kind {
        "http" | "https" | "git" | "ssh" => Ok(true),
        "ext" => Ok(false),
        _ => environment.flag("GIT_PROTOCOL_FROM_USER", true),
    }
}

/// Upstream `transport_check_allowed`.
pub fn check_transport_allowed(environment: &Environment, config: &Config, kind: &str) -> Result<()> {
    if transport_allowed(environment, config, kind)? {
        return Ok(());
    }
    Err(Error::fatal(message([
        &"transport '" as _,
        &kind as _,
        &"' not allowed" as _,
    ])))
}

/// A URL split the way upstream `parse_connect_url` splits it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedUrl {
    pub scheme: UrlScheme,
    pub host: Vec<u8>,
    pub path: Vec<u8>,
}

fn host_end(host: &[u8]) -> usize {
    let mut start = 0;
    if let Some(at) = host.windows(2).position(|window| window == b"@[") {
        start = at + 1;
    }
    if host.get(start) == Some(&b'[')
        && let Some(end) = host[start + 1..].iter().position(|&byte| byte == b']')
    {
        return start + 1 + end;
    }
    start
}

/// Upstream `parse_connect_url`.
pub fn parse_connect_url(original: &[u8]) -> Result<ParsedUrl> {
    let decoded;
    let url = if url::is_url(original) {
        decoded = url::url_decode(original);
        decoded.as_slice()
    } else {
        original
    };
    let mut scheme = UrlScheme::Local;
    let mut separator = b'/';
    let host_start = if let Some(at) = url.windows(3).position(|window| window == b"://") {
        let name = &url[..at];
        scheme = url::url_get_scheme(name);
        if scheme == UrlScheme::Unknown {
            return Err(Error::fatal(message([
                &"protocol '" as _,
                &name as _,
                &"' is not supported" as _,
            ])));
        }
        at + 3
    } else {
        if !url::url_is_local_not_ssh(url) {
            scheme = UrlScheme::Ssh;
            separator = b':';
        }
        0
    };
    let host = &url[host_start..];
    let end = host_start + host_end(host);
    let path_at = if scheme == UrlScheme::Local {
        Some(end)
    } else if scheme == UrlScheme::File && host.first() != Some(&b'/') && offset_first_component(&url[host_start - 2..]) > 1 {
        Some(host_start - 2)
    } else {
        url[end..].iter().position(|&byte| byte == separator).map(|at| end + at)
    };
    let Some(path_at) = path_at.filter(|&at| at < url.len() && !url[at..].is_empty()) else {
        return Err(Error::fatal("no path specified; see 'git help pull' for valid url syntax"));
    };
    let mut path_start = path_at;
    if separator == b':' {
        path_start += 1;
    }
    let mut path = url.get(path_start..).unwrap_or_default().to_vec();
    if matches!(scheme, UrlScheme::Git | UrlScheme::Ssh) && path.get(1) == Some(&b'~') {
        path.remove(0);
    }
    let host = url[host_start..path_at].to_vec();
    if path.is_empty() {
        return Err(Error::fatal("no path specified; see 'git help pull' for valid url syntax"));
    }
    Ok(ParsedUrl { scheme, host, path })
}

/// Upstream `offset_1st_component` on Unix.
fn offset_first_component(path: &[u8]) -> usize {
    usize::from(path.first() == Some(&b'/'))
}

/// The variables upstream clears for a local service, so the child repository is the
/// one at the path and not the one this process is in.
const LOCAL_REPO_ENV: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

pub fn service_environment(environment: &Environment, version: ProtocolVersion) -> Environment {
    let mut clean = environment.clone();
    for name in LOCAL_REPO_ENV {
        clean.remove(name);
    }
    if version.number() > 0 {
        clean.set("GIT_PROTOCOL", format!("version={}", version.number()));
    }
    clean
}

/// A local repository serving the connection in place of a spawned `git-upload-pack`.
#[derive(Debug)]
pub struct LocalService {
    pub repository: Repository,
    pub environment: Environment,
}

/// One end of a connection to another process or socket.
#[derive(Debug)]
pub enum Connection {
    Local(LocalService),
    Tunnel(Tunnel),
}

/// A bidirectional pipe to a child or a socket.
pub struct Tunnel {
    read: Option<ReadEnd>,
    write: Option<WriteEnd>,
    child: Option<Running>,
}

impl fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tunnel").finish_non_exhaustive()
    }
}

enum ReadEnd {
    Child(ChildStdout),
    Socket(TcpStream),
}

enum WriteEnd {
    Child(ChildStdin),
    Socket(TcpStream),
}

impl Read for Tunnel {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match &mut self.read {
            Some(ReadEnd::Child(child)) => child.read(buffer),
            Some(ReadEnd::Socket(socket)) => socket.read(buffer),
            None => Ok(0),
        }
    }
}

impl Write for Tunnel {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match &mut self.write {
            Some(WriteEnd::Child(child)) => child.write(bytes),
            Some(WriteEnd::Socket(socket)) => socket.write(bytes),
            None => Err(io::Error::new(io::ErrorKind::BrokenPipe, "connection closed")),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.write {
            Some(WriteEnd::Child(child)) => child.flush(),
            Some(WriteEnd::Socket(socket)) => socket.flush(),
            None => Ok(()),
        }
    }
}

impl Tunnel {
    fn from_child(mut child: Running) -> Self {
        Self {
            read: child.stdout.take().map(ReadEnd::Child),
            write: child.stdin.take().map(WriteEnd::Child),
            child: Some(child),
        }
    }

    pub fn close_write(&mut self) {
        if let Some(write) = &mut self.write {
            let _ = match write {
                WriteEnd::Child(child) => child.flush(),
                WriteEnd::Socket(socket) => socket.flush(),
            };
        }
        self.write = None;
    }

    pub fn close_read(&mut self) {
        self.read = None;
    }

    /// Closes what is left and waits, returning the child's status (0 for a socket).
    pub fn finish(mut self) -> i32 {
        self.read = None;
        self.write = None;
        self.child.take().map_or(0, Running::finish)
    }
}

fn local_missing(path: &[u8]) -> Error {
    Error::Fatal(message([
        &"'" as _,
        &path as _,
        &"' does not appear to be a git repository\nfatal: Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists." as _,
    ]))
}

fn interpolate(environment: &Environment, path: &[u8]) -> Option<Vec<u8>> {
    if path.first() != Some(&b'~') {
        return Some(path.to_vec());
    }
    let slash = path.iter().position(|&byte| byte == b'/').unwrap_or(path.len());
    let user = &path[1..slash];
    let home = if user.is_empty() {
        environment.get("HOME").map(|home| home.as_bytes().to_vec())
    } else {
        crate::system::home_directory(user)
    }?;
    let mut out = home;
    out.extend_from_slice(&path[slash..]);
    Some(out)
}

/// Whether `candidate` itself is a git directory, with no search through its parents.
fn repository_at(environment: &Environment, candidate: &Path) -> Result<Option<Repository>> {
    let Ok(canonical) = fs::canonicalize(candidate) else { return Ok(None) };
    let mut scoped = environment.clone();
    if let Some(parent) = canonical.parent() {
        scoped.set("GIT_CEILING_DIRECTORIES", parent.as_os_str());
    }
    // `enter_repo` names the repository it opens; upstream applies safe.bareRepository
    // only when it discovers a repository that no argument names.
    scoped.push_config(b"safe.bareRepository", Some(b"all"));
    match Repository::discover(&scoped, &canonical)? {
        Discovery::Found(repository) if repository.git_dir == canonical => Ok(Some(repository)),
        _ => Ok(None),
    }
}

/// Opens the repository at `path` as `enter_repo` does for a local service.
pub fn open_local_repository(environment: &Environment, path: &[u8]) -> Result<Repository> {
    let Some(expanded) = interpolate(environment, path) else { return Err(local_missing(path)) };
    let mut end = expanded.len();
    while end > 1 && expanded[end - 1] == b'/' {
        end -= 1;
    }
    let base = &expanded[..end];
    for suffix in [b"/.git" as &[u8], b"", b".git/.git", b".git"] {
        let mut candidate = base.to_vec();
        candidate.extend_from_slice(suffix);
        let path = PathBuf::from(OsString::from_vec(candidate));
        let Ok(metadata) = fs::metadata(&path) else { continue };
        if metadata.is_file() {
            if let Some(gitfile) = crate::repository::read_dot_git(environment, &path)?
                && let Some(repository) = repository_at(environment, &gitfile)?
            {
                return Ok(repository);
            }
        } else if metadata.is_dir() && let Some(repository) = repository_at(environment, &path)? {
            return Ok(repository);
        }
    }
    Err(local_missing(path))
}

/// Refuses to start another Git as a local upload-pack.
fn refuse_another_git(program: &[u8]) -> Result<()> {
    let first = program.split(|byte| byte.is_ascii_whitespace()).find(|word| !word.is_empty()).unwrap_or_default();
    let name = first.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
    if name == b"git" || name == b"git-upload-pack" || name == b"git-upload-pack.exe" {
        return Err(Error::unsupported(message([
            &"starting another Git as upload-pack: " as _,
            &program as _,
        ])));
    }
    Ok(())
}

fn start_child(environment: &Environment, arguments: Vec<OsString>, shell: bool, class: &str) -> Result<Tunnel> {
    let mut child = ChildProcess::new(environment, arguments);
    child.shell = shell;
    child.stdin = Stream::Pipe;
    child.stdout = Stream::Pipe;
    child.stderr = Stream::Inherit;
    child.class = Some(class);
    let notices = Notices::default();
    match child.start(&notices) {
        Ok(running) => Ok(Tunnel::from_child(running)),
        Err(_) => {
            let _ = notices.write_to(&mut io::stderr().lock());
            Err(Error::fatal("unable to fork"))
        }
    }
}

fn spawn_upload_pack(environment: &Environment, program: &[u8], path: &[u8], version: ProtocolVersion) -> Result<Tunnel> {
    refuse_another_git(program)?;
    let mut command = program.to_vec();
    command.push(b' ');
    quote::shell(path, &mut command);
    let clean = service_environment(environment, version);
    start_child(&clean, vec![OsString::from_vec(command)], true, "transport/file")
}

/// Starts a local receive-pack command. Upstream runs the `--receive-pack` program through the
/// shell as written, so the child's command line begins with `git ...` or `git-receive-pack ...`.
/// xgit executes its own binary with that argv[0] so another Git is never started.
fn spawn_receive_pack(
    environment: &Environment,
    program: &[u8],
    path: &[u8],
    version: ProtocolVersion,
) -> Result<Tunnel> {
    let words = quote::split_cmdline(program)
        .map_err(|error| Error::failed(format!("invalid receive-pack program: {error}")))?;
    let Some(first) = words.first() else {
        return Err(Error::failed("empty receive-pack program"));
    };
    let name = first.rsplit(|&byte| byte == b'/').next().unwrap_or(first);
    if name != b"git" && name != b"git-receive-pack" {
        return spawn_upload_pack(environment, program, path, version);
    }
    let exe = crate::run_command::git_executable()
        .map_err(|error| Error::fatal(format!("cannot locate xgit: {error}")))?;
    let clean = service_environment(environment, version);
    let mut arguments: Vec<OsString> = vec![exe.into_os_string()];
    for word in &words[1..] {
        arguments.push(OsString::from_vec(word.clone()));
    }
    arguments.push(OsString::from_vec(path.to_vec()));
    let mut child = ChildProcess::new(&clean, arguments);
    child.arg0 = Some(OsString::from_vec(name.to_vec()));
    child.stdin = Stream::Pipe;
    child.stdout = Stream::Pipe;
    child.stderr = Stream::Inherit;
    child.class = Some("transport/file");
    let notices = Notices::default();
    match child.start(&notices) {
        Ok(running) => Ok(Tunnel::from_child(running)),
        Err(_) => {
            let _ = notices.write_to(&mut io::stderr().lock());
            Err(Error::fatal("unable to fork"))
        }
    }
}

/// Connects for a push. Local destinations start the receive-pack program with upstream's
/// command line; every other scheme behaves like [`connect`].
pub(crate) fn connect_receive_pack(
    environment: &Environment,
    config: &Config,
    url: &[u8],
    program: &[u8],
    version: ProtocolVersion,
) -> Result<Connection> {
    let parsed = parse_connect_url(url)?;
    if parsed.scheme != UrlScheme::Git && looks_like_option(&parsed.path) {
        return Err(Error::fatal(message([
            &"strange pathname '" as _,
            &parsed.path as _,
            &"' blocked" as _,
        ])));
    }
    match parsed.scheme {
        UrlScheme::Local | UrlScheme::File => {
            check_transport_allowed(environment, config, "file")?;
            Ok(Connection::Tunnel(spawn_receive_pack(environment, program, &parsed.path, version)?))
        }
        _ => connect(environment, config, url, program, version, 0),
    }
}

/// Starts the command of an `ext::` URL, as upstream `builtin/remote-ext.c` runs the program
/// a remote names for itself, with pipes on its standard input and output.
pub(crate) fn spawn_ext(environment: &Environment, arguments: Vec<Vec<u8>>) -> Result<Tunnel> {
    let arguments: Vec<OsString> = arguments.into_iter().map(OsString::from_vec).collect();
    start_child(environment, arguments, false, "remote-ext")
}

/// A port suffix that C `strtol` accepts as a whole number below 65536.
fn port_number(text: &[u8]) -> Option<u16> {
    let mut index = 0;
    while text.get(index).is_some_and(|&byte| crate::ctype::is_space(byte)) {
        index += 1;
    }
    let negative = match text.get(index) {
        Some(b'-') => {
            index += 1;
            true
        }
        Some(b'+') => {
            index += 1;
            false
        }
        _ => false,
    };
    let digits = &text[index..];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut value = 0i64;
    for &digit in digits {
        value = value.checked_mul(10)?.checked_add(i64::from(digit - b'0'))?;
    }
    if negative {
        value = -value;
    }
    u16::try_from(value).ok()
}

fn split_port(host: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    if let Some(colon) = host.iter().position(|&byte| byte == b':') {
        let after = &host[colon + 1..];
        if !after.is_empty() && port_number(after).is_some() {
            return (host[..colon].to_vec(), Some(after.to_vec()));
        }
        if after.is_empty() {
            return (host[..colon].to_vec(), None);
        }
    }
    (host.to_vec(), None)
}

fn strip_brackets(host: &[u8]) -> (Vec<u8>, Option<Vec<u8>>) {
    let at = host.windows(2).position(|window| window == b"@[").map_or(0, |at| at + 1);
    if host.get(at) == Some(&b'[')
        && let Some(close) = host[at + 1..].iter().position(|&byte| byte == b']')
    {
        let close = at + 1 + close;
        let mut inner = host[..at].to_vec();
        inner.extend_from_slice(&host[at + 1..close]);
        let rest = &host[close + 1..];
        if rest.first() == Some(&b':') {
            let port = &rest[1..];
            if !port.is_empty() && port_number(port).is_some() {
                return (inner, Some(port.to_vec()));
            }
        }
        return (inner, None);
    }
    split_port(host)
}

/// Upstream `looks_like_command_line_option`.
fn looks_like_option(value: &[u8]) -> bool {
    value.first() == Some(&b'-')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SshVariant {
    Auto,
    Simple,
    Ssh,
    Plink,
    Putty,
    TortoisePlink,
}

fn override_ssh_variant(environment: &Environment, config: &Config) -> Result<SshVariant> {
    let value = match environment.get("GIT_SSH_VARIANT") {
        Some(value) => Some(value.as_bytes().to_vec()),
        None => config.string("ssh.variant")?.map(<[u8]>::to_vec),
    };
    let Some(value) = value else { return Ok(SshVariant::Auto) };
    let variant = match value.as_slice() {
        b"auto" => SshVariant::Auto,
        b"plink" => SshVariant::Plink,
        b"putty" => SshVariant::Putty,
        b"tortoiseplink" => SshVariant::TortoisePlink,
        b"simple" => SshVariant::Simple,
        _ => SshVariant::Ssh,
    };
    Ok(variant)
}

fn first_command_word(command: &[u8]) -> Vec<u8> {
    match quote::split_cmdline(command) {
        Ok(words) => words.into_iter().next().unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

fn determine_ssh_variant(environment: &Environment, config: &Config, ssh: &[u8], is_cmdline: bool) -> Result<SshVariant> {
    let variant = override_ssh_variant(environment, config)?;
    if variant != SshVariant::Auto {
        return Ok(variant);
    }
    let first = if is_cmdline { first_command_word(ssh) } else { ssh.to_vec() };
    let name = first.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
    Ok(match name.to_ascii_lowercase().as_slice() {
        b"ssh" | b"ssh.exe" => SshVariant::Ssh,
        b"plink" | b"plink.exe" => SshVariant::Plink,
        b"tortoiseplink" | b"tortoiseplink.exe" => SshVariant::TortoisePlink,
        _ => SshVariant::Auto,
    })
}

fn push_ssh_options(
    arguments: &mut Vec<OsString>,
    environment: &mut Environment,
    variant: SshVariant,
    port: Option<&[u8]>,
    version: ProtocolVersion,
    flags: u8,
) -> Result<()> {
    if variant == SshVariant::Ssh && version.number() > 0 {
        arguments.push("-o".into());
        arguments.push("SendEnv=GIT_PROTOCOL".into());
        environment.set("GIT_PROTOCOL", format!("version={}", version.number()));
    }
    if flags & (CONNECT_IPV4 | CONNECT_IPV6) != 0 {
        let option = if flags & CONNECT_IPV4 != 0 { "-4" } else { "-6" };
        match variant {
            SshVariant::Auto => return Err(Error::fatal("ssh variant 'auto' cannot set the address family")),
            SshVariant::Simple => {
                return Err(Error::fatal(message([
                    &"ssh variant 'simple' does not support " as _,
                    &option as _,
                ])));
            }
            SshVariant::Ssh | SshVariant::Plink | SshVariant::Putty | SshVariant::TortoisePlink => {
                arguments.push(option.into());
            }
        }
    }
    if variant == SshVariant::TortoisePlink {
        arguments.push("-batch".into());
    }
    if let Some(port) = port {
        match variant {
            SshVariant::Simple => {
                return Err(Error::fatal("ssh variant 'simple' does not support setting port"));
            }
            SshVariant::Ssh => arguments.push("-p".into()),
            SshVariant::Plink | SshVariant::Putty | SshVariant::TortoisePlink => arguments.push("-P".into()),
            SshVariant::Auto => {
                return Err(Error::fatal("ssh variant 'auto' cannot set the port"));
            }
        }
        arguments.push(OsString::from_vec(port.to_vec()));
    }
    Ok(())
}

fn detect_ssh_variant(
    environment: &Environment,
    ssh: &[u8],
    port: Option<&[u8]>,
    version: ProtocolVersion,
    host: &[u8],
    use_shell: bool,
    flags: u8,
) -> SshVariant {
    let mut arguments = vec![OsString::from_vec(ssh.to_vec()), "-G".into()];
    let mut probe_environment = environment.clone();
    let _ = push_ssh_options(&mut arguments, &mut probe_environment, SshVariant::Ssh, port, version, flags);
    arguments.push(OsString::from_vec(host.to_vec()));
    let mut child = ChildProcess::new(&probe_environment, arguments);
    child.shell = use_shell;
    child.stdin = Stream::Null;
    child.stdout = Stream::Null;
    child.stderr = Stream::Null;
    let notices = Notices::default();
    if child.run(&notices) == 0 { SshVariant::Ssh } else { SshVariant::Simple }
}

fn spawn_ssh(
    environment: &Environment,
    config: &Config,
    host: &[u8],
    path: &[u8],
    program: &[u8],
    version: ProtocolVersion,
    flags: u8,
) -> Result<Tunnel> {
    let (mut host, mut port) = strip_brackets(host);
    if port.is_none() {
        let (stripped, split) = split_port(&host);
        host = stripped;
        port = split;
    }
    let mut clean = environment.clone();
    for name in LOCAL_REPO_ENV {
        clean.remove(name);
    }
    let ssh_command = match environment.get("GIT_SSH_COMMAND") {
        Some(command) => Some(command.as_bytes().to_vec()),
        None => config.string("core.sshcommand")?.map(<[u8]>::to_vec),
    };
    let ssh_is_command = ssh_command.is_some();
    let (ssh, use_shell) = match ssh_command {
        Some(command) => (command, true),
        None => (
            environment.get("GIT_SSH").map_or_else(|| b"ssh".to_vec(), |ssh| ssh.as_bytes().to_vec()),
            false,
        ),
    };
    let mut variant = determine_ssh_variant(environment, config, &ssh, ssh_is_command)?;
    if variant == SshVariant::Auto {
        variant = detect_ssh_variant(&clean, &ssh, port.as_deref(), version, &host, use_shell, flags);
    }
    if looks_like_option(&host) {
        return Err(Error::fatal(message([
            &"strange hostname '" as _,
            &host as _,
            &"' blocked" as _,
        ])));
    }
    let mut arguments = vec![OsString::from_vec(ssh)];
    push_ssh_options(&mut arguments, &mut clean, variant, port.as_deref(), version, flags)?;
    arguments.push(OsString::from_vec(host));
    let mut command = program.to_vec();
    command.push(b' ');
    quote::shell(path, &mut command);
    arguments.push(OsString::from_vec(command));
    start_child(&clean, arguments, use_shell, "transport/ssh")
}

/// The `core.gitproxy` command for `host`, if one is configured. Upstream `git_use_proxy`
/// and `git_proxy_command_options`.
fn git_use_proxy(environment: &Environment, config: &Config, host: &[u8]) -> Result<Option<Vec<u8>>> {
    if let Some(value) = environment.get("GIT_PROXY_COMMAND") {
        let value = value.as_bytes();
        return Ok((!value.is_empty()).then(|| value.to_vec()));
    }
    for entry in config.get_all("core.gitproxy") {
        let value = entry.string()?;
        let matchlen = match value.windows(5).position(|window| window == b" for ") {
            None => Some(value.len()),
            Some(for_pos) => {
                let suffix = &value[for_pos + 5..];
                if host.len() >= suffix.len()
                    && host.ends_with(suffix)
                    && (host.len() == suffix.len() || host[host.len() - suffix.len() - 1] == b'.')
                {
                    Some(for_pos)
                } else {
                    None
                }
            }
        };
        if let Some(matchlen) = matchlen {
            let selected = if matchlen == 4 && &value[..matchlen] == b"none" {
                b"" as &[u8]
            } else {
                &value[..matchlen]
            };
            return Ok((!selected.is_empty()).then(|| selected.to_vec()));
        }
    }
    Ok(None)
}

fn spawn_git_proxy(environment: &Environment, command: &[u8], host: &[u8]) -> Result<Tunnel> {
    let (host, port) = strip_brackets(host);
    let port = port.unwrap_or_else(|| b"9418".to_vec());
    if looks_like_option(&host) {
        return Err(Error::fatal(message([
            &"strange hostname '" as _,
            &host as _,
            &"' blocked" as _,
        ])));
    }
    if looks_like_option(&port) {
        return Err(Error::fatal(message([
            &"strange port '" as _,
            &port as _,
            &"' blocked" as _,
        ])));
    }
    let arguments = vec![
        OsString::from_vec(command.to_vec()),
        OsString::from_vec(host),
        OsString::from_vec(port),
    ];
    let mut child = ChildProcess::new(environment, arguments);
    child.shell = false;
    child.stdin = Stream::Pipe;
    child.stdout = Stream::Pipe;
    child.stderr = Stream::Inherit;
    child.class = Some("transport/git");
    let notices = Notices::default();
    match child.start(&notices) {
        Ok(running) => Ok(Tunnel::from_child(running)),
        Err(_) => {
            let _ = notices.write_to(&mut io::stderr().lock());
            Err(Error::fatal(message([&"cannot start proxy " as _, &command as _])))
        }
    }
}

fn spawn_git_daemon(
    environment: &Environment,
    config: &Config,
    host: &[u8],
    path: &[u8],
    program: &[u8],
    version: ProtocolVersion,
    flags: u8,
) -> Result<Tunnel> {
    let target_host = environment
        .get("GIT_OVERRIDE_VIRTUAL_HOST")
        .map_or_else(|| host.to_vec(), |host| host.as_bytes().to_vec());
    if target_host.contains(&b'\n') || path.contains(&b'\n') {
        return Err(Error::fatal("newline is forbidden in git:// hosts and repo paths"));
    }
    let mut tunnel = if let Some(command) = git_use_proxy(environment, config, host)? {
        spawn_git_proxy(environment, &command, host)?
    } else {
        let (name, port) = strip_brackets(host);
        let port = port.unwrap_or_else(|| b"9418".to_vec());
        let port = port_number(&port).ok_or_else(|| {
            Error::fatal(message([&"unknown port " as _, &port as _]))
        })?;
        let name = String::from_utf8(name).map_err(|_| {
            Error::fatal(message([&"unable to look up " as _, &host as _]))
        })?;
        let address = format!("{name}:{port}");
        let unable = || Error::fatal(message([&"unable to connect to " as _, &host as _]));
        let addresses = address.to_socket_addrs().map_err(|_| unable())?;
        let socket = addresses
            .filter(|address| {
                if flags & CONNECT_IPV4 != 0 {
                    address.is_ipv4()
                } else if flags & CONNECT_IPV6 != 0 {
                    address.is_ipv6()
                } else {
                    true
                }
            })
            .find_map(|address| TcpStream::connect(address).ok())
            .ok_or_else(unable)?;
        let writer = socket.try_clone().map_err(|_| Error::fatal("unable to connect"))?;
        Tunnel {
            read: Some(ReadEnd::Socket(socket)),
            write: Some(WriteEnd::Socket(writer)),
            child: None,
        }
    };
    let mut request = Vec::new();
    request.extend_from_slice(program);
    request.push(b' ');
    request.extend_from_slice(path);
    request.push(0);
    request.extend_from_slice(b"host=");
    request.extend_from_slice(&target_host);
    request.push(0);
    if version.number() > 0 {
        request.push(0);
        request.extend_from_slice(format!("version={}", version.number()).as_bytes());
        request.push(0);
    }
    if crate::pktline::write(&mut tunnel, &request).is_err() {
        return Err(Error::fatal("the remote end hung up unexpectedly"));
    }
    Ok(tunnel)
}

/// Starts the service behind `url`. Upstream `git_connect`.
pub fn connect(
    environment: &Environment,
    config: &Config,
    url: &[u8],
    program: &[u8],
    version: ProtocolVersion,
    flags: u8,
) -> Result<Connection> {
    let parsed = parse_connect_url(url)?;
    // Upstream `git_connect` guards every scheme except `git://` before it asks
    // whether the transport is allowed or starts anything.
    if parsed.scheme != UrlScheme::Git && looks_like_option(&parsed.path) {
        return Err(Error::fatal(message([
            &"strange pathname '" as _,
            &parsed.path as _,
            &"' blocked" as _,
        ])));
    }
    match parsed.scheme {
        UrlScheme::Local | UrlScheme::File => {
            check_transport_allowed(environment, config, "file")?;
            if program == b"git-upload-pack" {
                let clean = service_environment(environment, version);
                let repository = open_local_repository(&clean, &parsed.path)?;
                Ok(Connection::Local(LocalService { repository, environment: clean }))
            } else {
                Ok(Connection::Tunnel(spawn_upload_pack(environment, program, &parsed.path, version)?))
            }
        }
        UrlScheme::Ssh => {
            check_transport_allowed(environment, config, "ssh")?;
            Ok(Connection::Tunnel(spawn_ssh(
                environment, config, &parsed.host, &parsed.path, program, version, flags,
            )?))
        }
        UrlScheme::Git => {
            check_transport_allowed(environment, config, "git")?;
            Ok(Connection::Tunnel(spawn_git_daemon(
                environment, config, &parsed.host, &parsed.path, program, version, flags,
            )?))
        }
        UrlScheme::Unknown => Err(Error::fatal(message([
            &"protocol '" as _,
            &url as _,
            &"' is not supported" as _,
        ]))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_urls_parse() {
        let local = parse_connect_url(b"other.git").unwrap();
        assert_eq!(local.scheme, UrlScheme::Local);
        assert_eq!(local.path, b"other.git");
        assert_eq!(local.host, b"");

        let file = parse_connect_url(b"file:///tmp/repo").unwrap();
        assert_eq!(file.scheme, UrlScheme::File);
        assert_eq!(file.host, b"");
        assert_eq!(file.path, b"/tmp/repo");

        let ssh = parse_connect_url(b"ssh://user@host:2222/srv/repo").unwrap();
        assert_eq!(ssh.scheme, UrlScheme::Ssh);
        assert_eq!(ssh.host, b"user@host:2222");
        assert_eq!(ssh.path, b"/srv/repo");

        let scp = parse_connect_url(b"user@host:repo").unwrap();
        assert_eq!(scp.scheme, UrlScheme::Ssh);
        assert_eq!(scp.host, b"user@host");
        assert_eq!(scp.path, b"repo");

        let git = parse_connect_url(b"git://host.example/repo").unwrap();
        assert_eq!(git.scheme, UrlScheme::Git);
        assert_eq!(git.host, b"host.example");
        assert_eq!(git.path, b"/repo");
    }

    #[test]
    fn hosts_lose_only_a_numeric_port() {
        assert_eq!(split_port(b"host:22"), (b"host".to_vec(), Some(b"22".to_vec())));
        assert_eq!(split_port(b"host:000022"), (b"host".to_vec(), Some(b"000022".to_vec())));
        assert_eq!(split_port(b"host:"), (b"host".to_vec(), None));
        assert_eq!(split_port(b"host:abc"), (b"host:abc".to_vec(), None));
        assert_eq!(split_port(b"host:65536"), (b"host:65536".to_vec(), None));
        assert_eq!(strip_brackets(b"[::1]:22"), (b"::1".to_vec(), Some(b"22".to_vec())));
        assert_eq!(strip_brackets(b"[::1]:65536"), (b"::1".to_vec(), None));
        assert_eq!(strip_brackets(b"user@host"), (b"user@host".to_vec(), None));
    }

    fn config_with(name: &str, text: &[u8]) -> (PathBuf, Environment, Config) {
        let (root, environment) = bare_fixture(name);
        let path = root.join("settings");
        fs::write(&path, text).unwrap();
        let config = Config::from_file(&environment, &path, crate::config::Scope::Local).unwrap();
        (root, environment, config)
    }

    #[test]
    fn gitproxy_commands_match_hosts_by_domain_suffix() {
        let (root, environment, config) = config_with(
            "proxy-suffix",
            b"[core]\n\tgitproxy = first for kernel.org\n\tgitproxy = second for example.com\n\tgitproxy = fallback\n",
        );
        let select = |host: &[u8]| git_use_proxy(&environment, &config, host).unwrap();
        assert_eq!(select(b"www.kernel.org"), Some(b"first".to_vec()));
        assert_eq!(select(b"kernel.org"), Some(b"first".to_vec()));
        assert_eq!(select(b"sub.example.com"), Some(b"second".to_vec()));
        assert_eq!(select(b"notkernel.org"), Some(b"fallback".to_vec()));
        assert_eq!(select(b"example.com:9418"), Some(b"fallback".to_vec()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gitproxy_none_and_environment_win_over_later_entries() {
        let (root, environment, config) = config_with(
            "proxy-none",
            b"[core]\n\tgitproxy = none for example.com\n\tgitproxy = fallback\n",
        );
        assert_eq!(git_use_proxy(&environment, &config, b"example.com").unwrap(), None);
        assert_eq!(git_use_proxy(&environment, &config, b"example.net").unwrap(), Some(b"fallback".to_vec()));
        let mut with_env = environment.clone();
        with_env.set("GIT_PROXY_COMMAND", "from-env");
        assert_eq!(git_use_proxy(&with_env, &config, b"example.net").unwrap(), Some(b"from-env".to_vec()));
        with_env.set("GIT_PROXY_COMMAND", "");
        assert_eq!(git_use_proxy(&with_env, &config, b"example.net").unwrap(), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_proxy_does_not_start_for_a_dashed_host() {
        let (root, environment, config) = config_with("proxy-dash-host", b"[core]\n\tgitproxy = ./proxy\n");
        let error = connect(
            &environment,
            &config,
            b"git://-remote/repo.git",
            b"git-upload-pack",
            ProtocolVersion::V2,
            0,
        )
        .unwrap_err();
        assert_eq!(
            error,
            Error::Fatal(message([&"strange hostname '-remote' blocked" as _]))
        );
        let _ = fs::remove_dir_all(&root);
    }

    fn bare_fixture(name: &str) -> (PathBuf, Environment) {
        let root = std::env::temp_dir().join(format!("xgit-connect-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let repo = root.join("repo.git");
        fs::create_dir_all(repo.join("objects")).unwrap();
        fs::create_dir_all(repo.join("refs/heads")).unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::write(repo.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
        fs::write(repo.join("config"), b"[core]\n\trepositoryformatversion = 0\n\tbare = true\n").unwrap();
        let mut vars = vec![
            (OsString::from("HOME"), root.join("home").into_os_string()),
            (OsString::from("XDG_CONFIG_HOME"), root.join("xdg").into_os_string()),
            (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
            (OsString::from("GIT_CONFIG_GLOBAL"), root.join("home/gitconfig").into_os_string()),
        ];
        vars.push((OsString::from("PATH"), OsString::from("/usr/bin:/bin")));
        (root, Environment::new(vars))
    }

    #[test]
    fn a_path_that_looks_like_an_option_is_blocked_before_connecting() {
        let (root, environment) = bare_fixture("dash-path");
        let config = Config::default();
        let blocked = |url: &[u8], program: &[u8], path: &[u8]| {
            let error = connect(&environment, &config, url, program, ProtocolVersion::V2, 0).unwrap_err();
            assert_eq!(
                error,
                Error::Fatal(message([&"strange pathname '" as _, &path as _, &"' blocked" as _])),
                "{url:?}"
            );
        };
        blocked(b"-repo.git", b"git-upload-pack", b"-repo.git");
        blocked(b"-repo.git", b"git-receive-pack", b"-repo.git");
        blocked(b"host:-repo.git", b"git-upload-pack", b"-repo.git");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_named_bare_repository_is_opened_despite_explicit_bare_policy() {
        let (root, environment) = bare_fixture("bare");
        fs::write(root.join("home/gitconfig"), b"[safe]\n\tbareRepository = explicit\n").unwrap();
        let repo = root.join("repo.git");
        let opened = open_local_repository(&environment, repo.as_os_str().as_bytes()).unwrap();
        assert_eq!(opened.git_dir, fs::canonicalize(&repo).unwrap());
        assert!(opened.is_bare());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_named_repository_still_checks_dubious_ownership() {
        let (root, mut environment) = bare_fixture("owner");
        environment.set("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1");
        let repo = root.join("repo.git");
        assert!(open_local_repository(&environment, repo.as_os_str().as_bytes()).is_err());
        environment.push_config(b"safe.directory", Some(b"*"));
        assert!(open_local_repository(&environment, repo.as_os_str().as_bytes()).is_ok());
        let _ = fs::remove_dir_all(&root);
    }
}
