//! Lines on standard output and standard error for the branch command.


use crate::advice::{Advice, Topic};
use crate::config::Config;
use crate::ctype;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::odb::Notices;
use crate::{Error, Result};

pub(crate) fn write_out(out: &mut dyn std::io::Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            return Error::ClosedOutput;
        }
        Error::fatal(format!("write failure on standard output: {}", errno_text(&error)))
    })
}

pub(crate) fn write_err(err: &mut dyn std::io::Write, bytes: &[u8]) {
    let _ = err.write_all(&ctype::without_controls(bytes));
}

pub(crate) fn error_line(err: &mut dyn std::io::Write, text: &[u8]) {
    write_err(err, &super::cat!([&"error: ", text, &"\n"]));
}

pub(crate) fn warning_line(err: &mut dyn std::io::Write, text: &[u8]) {
    write_err(err, &super::cat!([&"warning: ", text, &"\n"]));
}

pub(crate) fn fatal_line(err: &mut dyn std::io::Write, text: &[u8]) {
    write_err(err, &super::cat!([&"fatal: ", text, &"\n"]));
}

/// Upstream `advise`: hint lines without the instructions that turn the advice off.
pub(crate) fn advise_plain(err: &mut dyn std::io::Write, text: &[u8]) {
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    for line in text.split(|&byte| byte == b'\n') {
        write_err(err, b"hint:");
        if !line.is_empty() {
            write_err(err, b" ");
            write_err(err, line);
        }
        write_err(err, b"\n");
    }
}

pub(crate) fn advise_if_enabled(
    err: &mut dyn std::io::Write,
    environment: &Environment,
    config: &Config,
    topic: Topic,
    text: &[u8],
) -> Result<()> {
    let advice = Advice::load(environment, config)?;
    let notices = Notices::default();
    advice.give(topic, text, &notices);
    let _ = notices.write_to(err);
    Ok(())
}

/// Upstream `die_message` followed by advice and `exit(128)`.
pub(crate) fn fatal_with_advice(
    err: &mut dyn std::io::Write,
    environment: &Environment,
    config: &Config,
    text: &[u8],
    topic: Topic,
    advice: &[u8],
) -> Error {
    fatal_line(err, text);
    let _ = advise_if_enabled(err, environment, config, topic, advice);
    Error::Status(128)
}
