//! The simple IPC socket and packetized messages between fsmonitor clients and the daemon.
//!
//! Ported from upstream `fsmonitor-ipc.c`, `compat/simple-ipc/ipc-unix-socket.c` and
//! `unix-socket.c`.

use std::io::{self, Write as _};
use std::os::unix::fs::FileTypeExt as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use crate::pktline::{self, Packet};
use crate::repository::Repository;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActiveState {
    Listening,
    NotListening,
    PathNotFound,
    InvalidPath,
    OtherError,
}

pub fn socket_path(repository: &Repository) -> PathBuf {
    repository.git_dir.join("fsmonitor--daemon.ipc")
}

/// Runs a socket call with a relative path after stepping into the socket directory when the
/// absolute path does not fit in `sockaddr_un::sun_path`, as upstream `unix_sockaddr_init` does.
fn with_short_path<T>(path: &Path, act: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    #[cfg(target_os = "macos")]
    const LIMIT: usize = 103;
    #[cfg(not(target_os = "macos"))]
    const LIMIT: usize = 107;
    let bytes = path.as_os_str().as_bytes();
    let limit = LIMIT;
    if bytes.len() <= limit {
        return act(path);
    }
    let name = path.file_name().ok_or_else(|| io::Error::from_raw_os_error(libc::ENAMETOOLONG))?;
    if name.as_bytes().len() > limit {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    let directory = path.parent().ok_or_else(|| io::Error::from_raw_os_error(libc::ENAMETOOLONG))?;
    let original = std::env::current_dir()?;
    std::env::set_current_dir(directory)?;
    let result = act(Path::new(name));
    let restored = std::env::set_current_dir(&original);
    match (result, restored) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}

pub fn connect(path: &Path) -> io::Result<UnixStream> {
    with_short_path(path, |path| UnixStream::connect(path))
}

/// Upstream `ipc_get_active_state`.
pub fn active_state(path: &Path) -> ActiveState {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            return ActiveState::NotListening;
        }
        Err(_) => return ActiveState::InvalidPath,
    };
    if !meta.file_type().is_socket() {
        return ActiveState::InvalidPath;
    }
    match connect(path) {
        Ok(_stream) => ActiveState::Listening,
        Err(error) if error.kind() == io::ErrorKind::NotFound => ActiveState::PathNotFound,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            ActiveState::NotListening
        }
        Err(_) => ActiveState::OtherError,
    }
}

pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match active_state(path) {
        ActiveState::Listening => Err(io::Error::from_raw_os_error(libc::EADDRINUSE)),
        _ => {
            if path.exists() {
                let _ = std::fs::remove_file(path);
            }
            with_short_path(path, |path| UnixListener::bind(path))
        }
    }
}

/// Sends one command as packetized bytes followed by a flush packet.
pub fn send_command(stream: &mut UnixStream, command: &[u8]) -> io::Result<()> {
    if !command.is_empty() {
        pktline::write_data(stream, command).map_err(|error| match error {
            pktline::WriteError::Io(error) => error,
            pktline::WriteError::TooLong => io::Error::from_raw_os_error(libc::EINVAL),
        })?;
    }
    pktline::write_flush(stream)
}

/// Reads packetized reply data until a flush or a clean end of stream.
pub fn read_answer(stream: &mut UnixStream) -> io::Result<Vec<u8>> {
    let mut answer = Vec::new();
    loop {
        match pktline::read(stream) {
            Ok(Packet::Data(data)) => answer.extend_from_slice(&data),
            Ok(Packet::Flush) => return Ok(answer),
            Ok(Packet::Delim | Packet::ResponseEnd) => continue,
            Err(pktline::ReadError::Closed) => return Ok(answer),
            Err(pktline::ReadError::Io(error)) => return Err(error),
            Err(error) => {
                return Err(io::Error::other(String::from_utf8_lossy(&error.message()).into_owned()));
            }
        }
    }
}

/// Reads one request, returning `None` when a client connected only to probe the socket.
pub fn read_request(stream: &mut UnixStream) -> io::Result<Option<Vec<u8>>> {
    let mut command = Vec::new();
    loop {
        match pktline::read(stream) {
            Ok(Packet::Data(data)) => command.extend_from_slice(&data),
            Ok(Packet::Flush) => return Ok(Some(command)),
            Ok(Packet::Delim | Packet::ResponseEnd) => continue,
            Err(pktline::ReadError::Closed) if command.is_empty() => return Ok(None),
            Err(pktline::ReadError::Closed) => return Ok(Some(command)),
            Err(pktline::ReadError::Io(error)) => return Err(error),
            Err(error) => {
                return Err(io::Error::other(String::from_utf8_lossy(&error.message()).into_owned()));
            }
        }
    }
}

/// Writes one application reply chunk and its terminating flush.
pub fn write_answer(stream: &mut UnixStream, chunks: &[Vec<u8>]) -> io::Result<()> {
    for chunk in chunks {
        if chunk.is_empty() {
            continue;
        }
        pktline::write_data(stream, chunk).map_err(|error| match error {
            pktline::WriteError::Io(error) => error,
            pktline::WriteError::TooLong => io::Error::from_raw_os_error(libc::EINVAL),
        })?;
    }
    pktline::write_flush(stream)?;
    stream.flush()
}
