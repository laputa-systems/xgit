//! The file, directory, descriptor or socket that a target writes to. Ported from upstream
//! `trace2/tr2_dst.c`.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::mem::offset_of;
use std::os::fd::AsFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::net::{UnixDatagram, UnixStream};
use std::path::{Path, PathBuf};

use super::session_id::SessionId;
use super::settings::{Setting, Settings};
use super::warn;
use crate::error::{errno_text, message};

/// Attempts to find an unused file name in a directory.
const MAX_ATTEMPTS: usize = 10;

/// While this file exists in a target directory, new traces are discarded.
const DISCARD_SENTINEL: &str = "git-trace2-discard";

/// The longest socket path, with its terminating NUL.
const SOCKET_PATH_SIZE: usize = size_of::<libc::sockaddr_un>() - offset_of!(libc::sockaddr_un, sun_path);

enum Writer {
    File(File),
    Stream(UnixStream),
    Datagram(UnixDatagram),
}

pub(super) struct Destination {
    writer: Writer,
    /// The directory was full: this is the sentinel, which gets the last trace.
    pub(super) discarding: bool,
}

impl From<Writer> for Destination {
    fn from(writer: Writer) -> Self {
        Self { writer, discarding: false }
    }
}

impl Destination {
    /// `None` when the target is off or cannot be opened. Only a value that means nothing is
    /// always reported; other problems are when the user asked to hear about them.
    pub(super) fn open(target: Setting, settings: &Settings, id: &SessionId) -> Option<Self> {
        let value = settings.get(target)?;
        let is = |word: &str| value.eq_ignore_ascii_case(word.as_bytes());
        let name = target.variable();
        let complain = |text: Vec<u8>| {
            if settings.warns() {
                warn(&message([&"trace2: " as _, &text as _]));
            }
        };
        if value.is_empty() || is("0") || is("false") {
            return None;
        }
        if is("1") || is("true") {
            return descriptor(2).ok().map(Self::from);
        }
        if let [digit @ b'0'..=b'9'] = value {
            let opened = descriptor(digit - b'0');
            if let (Err(error), true) = (&opened, settings.warns()) {
                warn(format!("unable to write trace to '{name}': {}", errno_text(error)).as_bytes());
            }
            return opened.ok().map(Self::from);
        }
        let path = Path::new(OsStr::from_bytes(value));
        if path.is_absolute() {
            if path.is_dir() {
                return Self::in_directory(target, path, settings, id, &complain);
            }
            let opened = OpenOptions::new().append(true).create(true).open(path);
            return opened.map(|file| Writer::File(file).into()).map_err(|e| complain(not_opened(value, name, &e))).ok();
        }
        if let Some(address) = value.strip_prefix(b"af_unix:") {
            return socket(value, address, name).map(Self::from).map_err(complain).ok();
        }
        warn(&message([&"trace2: unknown value for '" as _, &name as _, &"': '" as _, &value as _, &"'" as _]));
        None
    }

    /// Creates a file named after this process.
    fn in_directory(
        target: Setting,
        directory: &Path,
        settings: &Settings,
        id: &SessionId,
        complain: &dyn Fn(Vec<u8>),
    ) -> Option<Self> {
        let create = |path: &Path| OpenOptions::new().write(true).create_new(true).open(path);
        let path = directory.join(OsStr::from_bytes(id.own()));
        let name = target.variable();
        let limit = settings.number(Setting::MaxFiles).unwrap_or(0);
        let sentinel = directory.join(DISCARD_SENTINEL);
        let discarding = limit > 0 && {
            if sentinel.exists() {
                complain(message([
                    &"not opening " as _,
                    &name as _,
                    &" trace file due to too many files in target directory " as _,
                    &directory as _,
                ]));
                return None;
            }
            // Upstream counts what `readdir` returns, which includes `.` and `..`.
            std::fs::read_dir(directory).is_ok_and(|entries| entries.take(limit).count() + 2 >= limit)
        };
        let opened = if discarding {
            create(&sentinel)
        } else {
            (1..MAX_ATTEMPTS).fold(create(&path), |opened, attempt| {
                opened.or_else(|_| {
                    let mut numbered = path.clone().into_os_string();
                    numbered.push(format!(".{attempt}"));
                    create(&PathBuf::from(numbered))
                })
            })
        };
        match opened {
            Ok(file) => Some(Self { writer: Writer::File(file), discarding }),
            Err(error) => {
                complain(not_opened(path.as_os_str().as_bytes(), name, &error));
                None
            }
        }
    }

    #[cfg(test)]
    pub(super) fn for_test(file: File) -> Self {
        Writer::File(file).into()
    }

    /// Writes one line with one system call, so that lines of several processes do not mix.
    /// A short write is not completed for the same reason.
    pub(super) fn write_line(&mut self, mut line: Vec<u8>) -> io::Result<()> {
        if !line.ends_with(b"\n") {
            line.push(b'\n');
        }
        match &mut self.writer {
            Writer::File(file) => file.write(&line),
            Writer::Stream(stream) => stream.write(&line),
            Writer::Datagram(socket) => socket.send(&line),
        }
        .map(drop)
    }
}

fn not_opened(path: &[u8], name: &str, error: &io::Error) -> Vec<u8> {
    message([
        &"could not open '" as _,
        &path as _,
        &format!("' for '{name}' tracing: {}", errno_text(error)) as _,
    ])
}

/// A descriptor this process inherited. `/dev/fd` duplicates it on macOS; Linux opens the same
/// file again, where appending keeps the lines in order.
fn descriptor(number: u8) -> io::Result<Writer> {
    if number == 2 {
        return io::stderr().as_fd().try_clone_to_owned().map(|owned| Writer::File(owned.into()));
    }
    OpenOptions::new().append(true).open(format!("/dev/fd/{number}")).map(Writer::File)
}

/// `af_unix:[stream:|dgram:]<absolute path>`. Without a type, both are tried. The error says why
/// the socket cannot be used.
fn socket(value: &[u8], address: &[u8], name: &str) -> Result<Writer, Vec<u8>> {
    let (path, stream, datagram) = if let Some(path) = address.strip_prefix(b"stream:") {
        (path, true, false)
    } else if let Some(path) = address.strip_prefix(b"dgram:") {
        (path, false, true)
    } else {
        (address, true, true)
    };
    let invalid = |what: &str, text: &[u8]| {
        message([
            &format!("invalid AF_UNIX {what} '") as _,
            &text as _,
            &format!("' for '{name}' tracing") as _,
        ])
    };
    if path.is_empty() {
        return Err(invalid("value", value));
    }
    if !path.starts_with(b"/") || path.len() >= SOCKET_PATH_SIZE {
        return Err(invalid("path", path));
    }
    let file = Path::new(OsStr::from_bytes(path));
    let mut result = Err(io::Error::from_raw_os_error(libc::EPROTOTYPE));
    if stream {
        result = UnixStream::connect(file).map(Writer::Stream);
    }
    let wrong_type = matches!(&result, Err(error) if error.raw_os_error() == Some(libc::EPROTOTYPE));
    if datagram && wrong_type {
        result = UnixDatagram::unbound().and_then(|socket| {
            socket.connect(file)?;
            Ok(Writer::Datagram(socket))
        });
    }
    result.map_err(|error| {
        message([
            &"could not connect to socket '" as _,
            &path as _,
            &format!("' for '{name}' tracing: {}", errno_text(&error)) as _,
        ])
    })
}
