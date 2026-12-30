//! The byte stream between fetch-pack and upload-pack: a spawned tunnel or the in-process
//! local service.

use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread::JoinHandle;

use crate::config::Config;
use crate::connect::{self, Connection, LocalService, ProtocolVersion, Tunnel};
use crate::environment::Environment;
use crate::error::message;
use crate::repository::Repository;
use crate::transport::{HttpSession, RefsAdvertisement, RemoteHelper, StdioStream};
use crate::{Error, Result};

/// A local upload-pack served by this process on a thread, the way a spawned
/// `git-upload-pack` would be, so its protocol behavior is the same as the command's.
pub struct LocalLink {
    input: Option<io::PipeReader>,
    output: Option<io::PipeWriter>,
    thread: Option<JoinHandle<()>>,
    outcome: Receiver<Result<(), Error>>,
}

impl LocalLink {
    fn new(service: LocalService) -> Result<Self> {
        let (client_read, server_write) = io::pipe()
            .map_err(|error| Error::fatal(format!("cannot create local upload-pack pipe: {}", crate::error::errno_text(&error))))?;
        let (server_read, client_write) = io::pipe()
            .map_err(|error| Error::fatal(format!("cannot create local upload-pack pipe: {}", crate::error::errno_text(&error))))?;
        let environment = service.environment;
        let directory = service.repository.git_dir.clone();
        let path = service.repository.git_dir.as_os_str().as_bytes().to_vec();
        let (sender, outcome) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("upload-pack".into())
            .spawn(move || {
                crate::trace::packet_trace_identity("upload-pack");
                let mut input = server_read;
                let mut out = server_write;
                let result = (|| -> Result<()> {
                    let repository = connect::open_local_repository(&environment, &path)?;
                    crate::upload_pack::run(
                        repository,
                        &environment,
                        &directory,
                        &mut input,
                        &mut out,
                        &crate::upload_pack::Options::default(),
                    )
                })();
                let result = match result {
                    Err(Error::ClosedOutput) => Ok(()),
                    other => other,
                };
                // Publish the failure before the pipe closes, so a reader woken by EOF
                // still finds it.
                let _ = sender.send(result);
                drop(out);
                drop(input);
            })
            .map_err(|error| Error::fatal(format!("cannot start local upload-pack: {}", crate::error::errno_text(&error))))?;
        Ok(Self {
            input: Some(client_read),
            output: Some(client_write),
            thread: Some(thread),
            outcome,
        })
    }

    fn join(&mut self) -> bool {
        match self.thread.take() {
            Some(thread) => thread.join().is_err(),
            None => false,
        }
    }

    fn take_outcome(&mut self, panicked: bool) -> Option<Error> {
        match self.outcome.try_recv() {
            Ok(Ok(())) | Err(TryRecvError::Empty) if !panicked => None,
            Ok(Err(error)) => Some(error),
            _ if panicked => Some(Error::fatal("local upload-pack thread panicked")),
            _ => Some(Error::fatal("local upload-pack ended without reporting")),
        }
    }

    /// Closes both ends, waits for the service, and reports a recorded failure where the
    /// spawned `git-upload-pack` would have printed it.
    fn terminate(&mut self) -> i32 {
        // Closing both ends unblocks the server whether it waits for input or writes into a
        // full pipe, so the join cannot hang.
        self.output.take();
        self.input.take();
        let panicked = self.join();
        match self.take_outcome(panicked) {
            Some(error) => {
                report_service_error(&error);
                i32::from(error.status())
            }
            None => 0,
        }
    }
}

/// Prints an error the in-process service returned, in the form the command prints it.
fn report_service_error(error: &Error) {
    let (prefix, text): (&[u8], &[u8]) = match error {
        Error::Fatal(text) => (b"fatal: ", text),
        Error::Failed { message, .. } => (b"error: ", message),
        Error::Unsupported(what) => (b"xgit: unsupported: ", what),
        Error::Usage { text, requested: false } => (b"", text),
        Error::Usage { requested: true, .. } | Error::Status(_) | Error::ClosedOutput => return,
    };
    let Some(mut stderr) = crate::system::stderr_file() else { return };
    let mut line = prefix.to_vec();
    line.extend_from_slice(&crate::ctype::without_controls(text));
    line.push(b'\n');
    let _ = stderr.write_all(&line);
}

impl Drop for LocalLink {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.terminate();
        }
    }
}

impl Read for LocalLink {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.input.as_mut() {
            Some(input) => input.read(buffer),
            None => Ok(0),
        }
    }
}

impl Write for LocalLink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let Some(output) = self.output.as_mut() else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "connection closed"));
        };
        output.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.output.as_mut() {
            Some(output) => output.flush(),
            None => Ok(()),
        }
    }
}

pub trait Transport: Read + Write {
    fn half_close(&mut self) {}
    fn stateless(&self) -> bool {
        false
    }
}

impl<T: Transport + ?Sized> Transport for &mut T {
    fn half_close(&mut self) {
        (**self).half_close();
    }

    fn stateless(&self) -> bool {
        (**self).stateless()
    }
}

pub enum Link {
    Local(Box<LocalLink>),
    Tunnel(Tunnel),
    /// Protocol v2 over a smart HTTP helper's `stateless-connect` session.
    HttpV2(Box<RemoteHelper>),
    /// Protocol v0/v1 over a smart HTTP helper's `stateless-rpc` session.
    Http(Box<RemoteHelper>),
    Stdio(StdioStream),
}

pub struct HttpResume {
    pub caps_lines: Vec<Vec<u8>>,
    pub advertisement: RefsAdvertisement,
}

impl Link {
    pub fn stdio() -> Self {
        Self::Stdio(StdioStream)
    }

    pub fn resume_http(session: HttpSession) -> Result<(Self, Option<HttpResume>)> {
        let mut helper = session.helper;
        if let Some(streaming) = session.streaming {
            return Ok((
                Self::HttpV2(Box::new(helper)),
                Some(HttpResume {
                    caps_lines: streaming.caps_lines,
                    advertisement: streaming.advertisement,
                }),
            ));
        }
        helper.write_line(b"stateless-rpc git-upload-pack")?;
        Ok((Self::Http(Box::new(helper)), None))
    }

    pub fn connect(
        environment: &Environment,
        config: &Config,
        repository: &Repository,
        url: &[u8],
        program: &[u8],
        version: ProtocolVersion,
        flags: u8,
    ) -> Result<Self> {
        if let Some(scheme) = crate::transport::http_scheme(url) {
            connect::check_transport_allowed(environment, config, scheme)?;
            let mut helper = RemoteHelper::spawn(environment, Some(repository), url)?;
            if version == ProtocolVersion::V2 {
                helper.write_line(b"stateless-connect git-upload-pack")?;
                let Some(response) = helper.read_line()? else {
                    return Err(Error::fatal(format!("remote helper '{}' aborted session", helper.name())));
                };
                if response.is_empty() {
                    return Ok(Self::HttpV2(Box::new(helper)));
                }
                if response != b"fallback" {
                    return Err(Error::fatal(message([
                        &"unknown response to connect: " as _,
                        &response as _,
                    ])));
                }
            }
            helper.write_line(b"stateless-rpc git-upload-pack")?;
            return Ok(Self::Http(Box::new(helper)));
        }
        if let Some((helper, command)) = crate::transport::helper_scheme(url) {
            if helper != b"ext" {
                return Err(Error::unsupported(message([
                    &"remote helper '" as _,
                    &helper as _,
                    &"'" as _,
                ])));
            }
            connect::check_transport_allowed(environment, config, "ext")?;
            if program != b"git-upload-pack" {
                return Err(Error::unsupported(message([
                    &"an upload-pack program with the ext transport: " as _,
                    &program as _,
                ])));
            }
            return Ok(Self::Tunnel(crate::transport::spawn_ext(environment, command, b"git-upload-pack")?));
        }
        let program = super::local_upload_program(program, url)?;
        match connect::connect(environment, config, url, &program, version, flags)? {
            Connection::Local(service) => Ok(Self::Local(Box::new(LocalLink::new(service)?))),
            Connection::Tunnel(tunnel) => Ok(Self::Tunnel(tunnel)),
        }
    }

    pub fn is_stateless(&self) -> bool {
        matches!(self, Self::Http(_) | Self::HttpV2(_) | Self::Stdio(_))
    }

    /// Closes our writing end, as upstream does before reading a protocol v2 pack.
    pub fn close_write(&mut self) {
        match self {
            Self::Local(local) => {
                local.output.take();
            }
            Self::Tunnel(tunnel) => tunnel.close_write(),
            Self::Http(helper) | Self::HttpV2(helper) => helper.close_write(),
            Self::Stdio(_) => {}
        }
    }

    /// Waits for the service to end and returns the status upstream `finish_connect` reports
    /// as a failure when nonzero.
    pub fn finish(self) -> i32 {
        match self {
            Self::Local(mut local) => local.terminate(),
            Self::Tunnel(tunnel) => tunnel.finish(),
            Self::Http(helper) | Self::HttpV2(helper) => helper.finish(),
            Self::Stdio(_) => 0,
        }
    }

    /// The service's own error when a read or write failed because of it.
    pub fn take_error(&mut self) -> Option<Error> {
        match self {
            Self::Local(local) => local.take_outcome(false),
            Self::Tunnel(_) | Self::Http(_) | Self::HttpV2(_) | Self::Stdio(_) => None,
        }
    }
}

impl Transport for Link {
    fn half_close(&mut self) {
        Link::close_write(self);
    }

    fn stateless(&self) -> bool {
        self.is_stateless()
    }
}

impl Read for Link {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Local(local) => local.read(buffer),
            Self::Tunnel(tunnel) => tunnel.read(buffer),
            Self::Http(helper) | Self::HttpV2(helper) => helper.read(buffer),
            Self::Stdio(stdio) => stdio.read(buffer),
        }
    }
}

impl Write for Link {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Local(local) => local.write(bytes),
            Self::Tunnel(tunnel) => tunnel.write(bytes),
            Self::Http(helper) | Self::HttpV2(helper) => helper.write(bytes),
            Self::Stdio(stdio) => stdio.write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Local(local) => local.flush(),
            Self::Tunnel(tunnel) => tunnel.flush(),
            Self::Http(helper) | Self::HttpV2(helper) => helper.flush(),
            Self::Stdio(stdio) => stdio.flush(),
        }
    }
}
