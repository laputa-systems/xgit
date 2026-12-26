//! `git upload-archive`: the server side of `git archive --remote`, ported from upstream
//! `builtin/upload-archive.c` and the remote half of `archive.c`.

use std::io::{self, Read, Write};

use crate::archive::{self, ExtraOption, Request};
use crate::config::Config;
use crate::ctype;
use crate::environment::Environment;
use crate::error::{errno_text, message};
use crate::pktline::{self, Packet, WriteError};
use crate::repository::Repository;
use crate::{Error, Result};

const MAX_ARGS: usize = 64;
const DEAD_CHILD: &[u8] = b"git upload-archive: archiver died with error";

/// The arguments the client sent, folded before the checks of `parse_archive_args`.
#[derive(Default)]
pub struct Options {
    pub format: Option<Vec<u8>>,
    pub prefix: Option<Vec<u8>>,
    pub extras: Vec<ExtraOption>,
    pub output: bool,
    pub worktree_attributes: bool,
    pub verbose: bool,
    pub mtime: Option<Vec<u8>>,
    pub compression_level: Option<i32>,
    pub list: bool,
    pub remote: bool,
    pub exec: bool,
    pub positional: Vec<Vec<u8>>,
}

pub enum Action {
    List,
    Archive(Request),
}

impl Options {
    /// Applies the checks `parse_archive_args` makes for a remote archive and builds the
    /// archive request. A missing treeish is left to the caller, whose usage text differs.
    pub fn action(self) -> Result<Action> {
        if self.remote {
            return Err(Error::fatal("Unexpected option --remote"));
        }
        if self.exec {
            return Err(Error::fatal("the option '--exec' requires '--remote'"));
        }
        if self.output {
            return Err(Error::fatal("Unexpected option --output"));
        }
        if self.extras.iter().any(|extra| matches!(extra, ExtraOption::File { .. })) {
            return Err(Error::fatal("options '--add-file' and '--remote' cannot be used together"));
        }
        if self.list {
            if let Some(first) = self.positional.first() {
                return Err(Error::Fatal(message([
                    &"extra command line parameter '" as _,
                    first as _,
                    &"'" as _,
                ])));
            }
            return Ok(Action::List);
        }
        if self.verbose {
            return Err(Error::unsupported("relaying --verbose output over the archive protocol"));
        }
        let treeish = self.positional.first().cloned();
        let paths = self.positional.get(1..).map_or_else(Vec::new, <[Vec<u8>]>::to_vec);
        Ok(Action::Archive(Request {
            format: self.format,
            prefix: self.prefix,
            name_hint: None,
            worktree_attributes: self.worktree_attributes,
            verbose: false,
            mtime: self.mtime,
            compression_level: self.compression_level,
            treeish,
            paths,
            extras: self.extras,
            list: false,
            is_remote: true,
        }))
    }
}

fn packet(out: &mut dyn Write, data: &[u8]) -> Result<()> {
    pktline::write(&mut &mut *out, data).map_err(|error| match error {
        WriteError::Io(error) if error.kind() == io::ErrorKind::BrokenPipe => Error::ClosedOutput,
        other => Error::fatal(other.message()),
    })
}

fn flush_packet(out: &mut dyn Write) -> Result<()> {
    pktline::write_flush(&mut &mut *out).map_err(|error| match error.kind() {
        io::ErrorKind::BrokenPipe => Error::ClosedOutput,
        _ => Error::fatal(format!("write failure: {}", errno_text(&error))),
    })
}

fn flush_write(out: &mut dyn Write) -> Result<()> {
    out.flush().map_err(|error| match error.kind() {
        io::ErrorKind::BrokenPipe => Error::ClosedOutput,
        _ => Error::fatal(format!("write failure: {}", errno_text(&error))),
    })
}

/// The parent's `ACK` and flush, written before the writer's arguments are read.
pub fn write_ack(out: &mut dyn Write) -> Result<()> {
    packet(out, b"ACK\n")?;
    flush_packet(out)?;
    flush_write(out)
}

/// Reads the pkt-line `argument` requests of upstream `cmd_upload_archive_writer`.
pub fn read_arguments(mut input: &mut dyn Read) -> Result<Vec<Vec<u8>>> {
    let mut arguments = Vec::new();
    while let Packet::Data(data) =
        pktline::read(&mut input).map_err(|error| Error::fatal(error.message()))?
    {
        let mut line = data;
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.is_empty() {
            break;
        }
        if arguments.len() + 1 > MAX_ARGS {
            return Err(Error::fatal(format!("Too many options (>{})", MAX_ARGS - 1)));
        }
        let Some(argument) = line.strip_prefix(b"argument ") else {
            return Err(Error::fatal("'argument' token or flush expected"));
        };
        arguments.push(argument.to_vec());
    }
    Ok(arguments)
}

/// Sideband channel 1: the archive bytes, split as `send_sideband` does.
pub struct Sideband<'a> {
    out: &'a mut dyn Write,
}

impl<'a> Sideband<'a> {
    pub fn new(out: &'a mut dyn Write) -> Self {
        Self { out }
    }

    pub fn finish(self) -> Result<()> {
        flush_packet(self.out)?;
        flush_write(self.out)
    }
}

impl io::Write for Sideband<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        for chunk in buffer.chunks(pktline::MAX_DATA - 1) {
            let mut data = Vec::with_capacity(chunk.len() + 1);
            data.push(1);
            data.extend_from_slice(chunk);
            pktline::write(&mut self.out, &data).map_err(|error| match error {
                WriteError::Io(error) => error,
                WriteError::TooLong => io::Error::new(io::ErrorKind::InvalidData, "packet too long"),
            })?;
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

fn error_text(error: &Error) -> Option<Vec<u8>> {
    let (prefix, text): (&[u8], Vec<u8>) = match error {
        Error::Fatal(text) => (b"fatal: ", ctype::without_controls(text)),
        Error::Failed { message, .. } => (b"error: ", ctype::without_controls(message)),
        Error::Unsupported(what) => (b"xgit: unsupported: ", ctype::without_controls(what)),
        Error::Usage { text, requested: false } => return Some(text.clone()),
        Error::Usage { requested: true, .. } | Error::Status(_) | Error::ClosedOutput => return None,
    };
    let mut line = prefix.to_vec();
    line.extend_from_slice(&text);
    line.push(b'\n');
    Some(line)
}

pub fn serve_list(config: &Config, out: &mut dyn Write) -> Result<()> {
    let mut sideband = Sideband::new(out);
    archive::print_list(config, true, &mut sideband)?;
    sideband.finish()
}

pub fn serve_archive(
    environment: &Environment,
    repository: &Repository,
    request: &Request,
    out: &mut dyn Write,
) -> Result<()> {
    let directory = repository.work_tree.clone().unwrap_or_else(|| repository.git_dir.clone());
    let mut sideband = Sideband::new(out);
    archive::write_local(environment, repository, &directory, Vec::new(), request, &mut sideband)?;
    sideband.finish()
}

/// Ends the response of the parent process: a flush when the writer succeeded, or the
/// writer's error on band 2 and the dead-child notice on band 3 when it did not.
pub fn finish(out: &mut dyn Write, outcome: Result<()>) -> Result<u8> {
    match outcome {
        Ok(()) => {
            flush_write(out)?;
            Ok(0)
        }
        Err(Error::Usage { text, requested: true }) => {
            let mut sideband = Sideband::new(out);
            sideband.write_all(&text).map_err(|error| match error.kind() {
                io::ErrorKind::BrokenPipe => Error::ClosedOutput,
                _ => Error::fatal(format!("write failure: {}", errno_text(&error))),
            })?;
            sideband.finish()?;
            Ok(0)
        }
        Err(error) if error == Error::ClosedOutput => Err(error),
        Err(error) => {
            if let Some(text) = error_text(&error)
                && !text.is_empty()
            {
                let mut data = Vec::with_capacity(text.len() + 1);
                data.push(2);
                data.extend_from_slice(&text);
                packet(out, &data)?;
            }
            let mut data = Vec::with_capacity(DEAD_CHILD.len() + 1);
            data.push(3);
            data.extend_from_slice(DEAD_CHILD);
            packet(out, &data)?;
            let _ = out.flush();
            let mut text = b"sent error to the client: ".to_vec();
            text.extend_from_slice(DEAD_CHILD);
            Err(Error::Fatal(text))
        }
    }
}

#[cfg(test)]
mod tests;
