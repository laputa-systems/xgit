//! Trailers: reading the trailer block of a message and adding trailers to it.
//!
//! Ported from upstream `trailer.c` and the trailer parts of `sequencer.c`.

mod config;
mod lists;
pub(crate) mod parse;
mod process;
#[cfg(test)]
mod tests;

use crate::ctype;
use crate::environment::Environment;
use crate::odb::Notices;
use crate::run_command::ChildProcess;
use crate::Error;

pub use process::{
    ProcessOptions, TrailerBlock, amend_file_with_trailers, amend_strbuf_with_trailers, append_signoff,
    format_trailers_from_commit, parse_trailer_block, validate_trailer_args,
};
pub(crate) use config::token_from_item;
pub(crate) use parse::{find_separator, parse_trailer};

/// Where a new trailer goes relative to one it matches, or to the block.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Where {
    #[default]
    Default,
    End,
    After,
    Before,
    Start,
}



impl Where {
    fn middle(self) -> bool {
        matches!(self, Self::After | Self::Before)
    }
}

/// What happens when a trailer with the same token exists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IfExists {
    #[default]
    Default,
    AddIfDifferentNeighbor,
    AddIfDifferent,
    Add,
    Replace,
    DoNothing,
}

/// What happens when no trailer with the same token exists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IfMissing {
    #[default]
    Default,
    Add,
    DoNothing,
}

#[derive(Clone, Debug)]
pub(crate) struct Conf {
    pub name: Vec<u8>,
    pub key: Option<Vec<u8>>,
    pub command: Option<Vec<u8>>,
    pub cmd: Option<Vec<u8>>,
    pub where_: Where,
    pub if_exists: IfExists,
    pub if_missing: IfMissing,
}

impl Conf {
    fn default_conf() -> Self {
        Self {
            name: Vec::new(),
            key: None,
            command: None,
            cmd: None,
            where_: Where::End,
            if_exists: IfExists::AddIfDifferentNeighbor,
            if_missing: IfMissing::Add,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub default_conf: Conf,
    pub items: Vec<Conf>,
    pub separators: Vec<u8>,
    pub comment_line: Vec<u8>,
}

pub(crate) fn parse_where(value: &[u8]) -> Option<Where> {
    if value.eq_ignore_ascii_case(b"after") {
        Some(Where::After)
    } else if value.eq_ignore_ascii_case(b"before") {
        Some(Where::Before)
    } else if value.eq_ignore_ascii_case(b"end") {
        Some(Where::End)
    } else if value.eq_ignore_ascii_case(b"start") {
        Some(Where::Start)
    } else {
        None
    }
}

pub(crate) fn parse_if_exists(value: &[u8]) -> Option<IfExists> {
    if value.eq_ignore_ascii_case(b"addIfDifferent") {
        Some(IfExists::AddIfDifferent)
    } else if value.eq_ignore_ascii_case(b"addIfDifferentNeighbor") {
        Some(IfExists::AddIfDifferentNeighbor)
    } else if value.eq_ignore_ascii_case(b"add") {
        Some(IfExists::Add)
    } else if value.eq_ignore_ascii_case(b"replace") {
        Some(IfExists::Replace)
    } else if value.eq_ignore_ascii_case(b"doNothing") {
        Some(IfExists::DoNothing)
    } else {
        None
    }
}

pub(crate) fn parse_if_missing(value: &[u8]) -> Option<IfMissing> {
    if value.eq_ignore_ascii_case(b"doNothing") {
        Some(IfMissing::DoNothing)
    } else if value.eq_ignore_ascii_case(b"add") {
        Some(IfMissing::Add)
    } else {
        None
    }
}

pub(crate) fn config_error_nonbool(key: &[u8]) -> Error {
    Error::Failed {
        message: crate::error::message([&"missing value for '" as _, &key as _, &"'" as _]),
        status: 1,
    }
}

pub(crate) fn warn(text: &[u8]) {
    let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), &[b"warning: ", text, b"\n"].concat());
}

pub(crate) fn error_line(text: &[u8]) {
    let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), &[b"error: ", text, b"\n"].concat());
}

pub(crate) struct Place<'a> {
    pub environment: &'a Environment,
}

pub(crate) fn run_command_capture(
    place: &Place<'_>,
    command: Vec<u8>,
    arguments: Vec<std::ffi::OsString>,
) -> Vec<u8> {
    use std::os::unix::ffi::OsStringExt as _;
    let mut words = arguments;
    let shell_command = std::ffi::OsString::from_vec(command.clone());
    let mut all = vec![shell_command];
    all.append(&mut words);
    let process = ChildProcess {
        shell: true,
        stdin: crate::run_command::Stream::Null,
        stdout: crate::run_command::Stream::Pipe,
        ..ChildProcess::new(place.environment, all)
    };
    let notices = Notices::default();
    let mut running = match process.start(&notices) {
        Ok(running) => running,
        Err(_) => {
            error_line(&[b"running trailer command '".as_slice(), &command, b"' failed"].concat());
            return Vec::new();
        }
    };
    let exchange = running.exchange(b"");
    let status = running.finish();
    let _ = notices.write_to(&mut std::io::stderr().lock());
    if status != 0 {
        error_line(&[b"running trailer command '".as_slice(), &command, b"' failed"].concat());
        return Vec::new();
    }
    exchange.output
}

pub(crate) fn token_len_without_separator(token: &[u8]) -> usize {
    let mut len = token.len();
    while len > 0 && !token[len - 1].is_ascii_alphanumeric() {
        len -= 1;
    }
    len
}

pub(crate) fn last_non_space_char(text: &[u8]) -> Option<u8> {
    text.iter().rev().find(|byte| !ctype::is_space(**byte)).copied()
}
