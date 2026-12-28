//! The byte stream between fetch-pack and upload-pack: a spawned tunnel or the in-process
//! local service.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::rc::Rc;

use crate::config::Config;
use crate::connect::{self, Connection, ProtocolVersion, Tunnel};
use crate::environment::Environment;
use crate::error::message;
use crate::repository::Repository;
use crate::transport::{HttpSession, RefsAdvertisement, RemoteHelper, StdioStream};
use crate::{Error, Result};

use super::server::LocalServer;

fn server_version(environment: &Environment) -> ProtocolVersion {
    match environment.get("GIT_PROTOCOL").map(|value| value.as_encoded_bytes()) {
        Some(b"version=2") => ProtocolVersion::V2,
        Some(b"version=1") => ProtocolVersion::V1,
        _ => ProtocolVersion::V0,
    }
}

pub struct LocalLink {
    server: LocalServer,
    error: Rc<RefCell<Option<Error>>>,
}

impl LocalLink {
    fn read_failed(&self) -> io::Error {
        io::Error::other("local upload-pack failed")
    }
}

impl Read for LocalLink {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            if self.server.has_output() {
                let count = self.server.take_output(buffer);
                if count > 0 {
                    return Ok(count);
                }
            }
            if self.server.is_finished() {
                return Ok(0);
            }
            let progressed = match self.server.pump() {
                Ok(progressed) => progressed,
                Err(error) => {
                    *self.error.borrow_mut() = Some(error);
                    return Err(self.read_failed());
                }
            };
            if self.server.has_output() || self.server.is_finished() {
                continue;
            }
            if !progressed {
                *self.error.borrow_mut() = Some(Error::fatal("local upload-pack: waiting for client input"));
                return Err(self.read_failed());
            }
        }
    }
}

impl Write for LocalLink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.server.feed(bytes);
        if let Err(error) = self.server.pump() {
            *self.error.borrow_mut() = Some(error);
            return Err(io::Error::other("local upload-pack failed"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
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
                Self::Http(Box::new(helper)),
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
                    return Ok(Self::Http(Box::new(helper)));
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
        match connect::connect(environment, config, url, program, version, flags)? {
            Connection::Local(service) => {
                let server_version = server_version(&service.environment);
                let server = LocalServer::new(service.repository, service.environment, server_version)?;
                Ok(Self::Local(Box::new(LocalLink { server, error: Rc::new(RefCell::new(None)) })))
            }
            Connection::Tunnel(tunnel) => Ok(Self::Tunnel(tunnel)),
        }
    }

    pub fn is_stateless(&self) -> bool {
        matches!(self, Self::Http(_) | Self::Stdio(_))
    }

    /// Closes our writing end, as upstream does before reading a protocol v2 pack.
    pub fn close_write(&mut self) {
        match self {
            Self::Local(local) => local.server.close_input(),
            Self::Tunnel(tunnel) => tunnel.close_write(),
            Self::Http(helper) => helper.close_write(),
            Self::Stdio(_) => {}
        }
    }

    /// Waits for the service to end and returns the status upstream `finish_connect` reports
    /// as a failure when nonzero.
    pub fn finish(self) -> i32 {
        match self {
            Self::Local(_) => 0,
            Self::Tunnel(tunnel) => tunnel.finish(),
            Self::Http(helper) => helper.finish(),
            Self::Stdio(_) => 0,
        }
    }

    /// The service's own error when a read or write failed because of it.
    pub fn take_error(&mut self) -> Option<Error> {
        match self {
            Self::Local(local) => local.error.borrow_mut().take(),
            Self::Tunnel(_) | Self::Http(_) | Self::Stdio(_) => None,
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
            Self::Http(helper) => helper.read(buffer),
            Self::Stdio(stdio) => stdio.read(buffer),
        }
    }
}

impl Write for Link {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Local(local) => local.write(bytes),
            Self::Tunnel(tunnel) => tunnel.write(bytes),
            Self::Http(helper) => helper.write(bytes),
            Self::Stdio(stdio) => stdio.write(bytes),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Local(local) => local.flush(),
            Self::Tunnel(tunnel) => tunnel.flush(),
            Self::Http(helper) => helper.flush(),
            Self::Stdio(stdio) => stdio.flush(),
        }
    }
}
