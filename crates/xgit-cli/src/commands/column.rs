//! `git column`: format lines from standard input into columns. Upstream `builtin/column.c`.

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::column::{self, Colopts, Options};
use xgit_core::error::{errno_text, message};
use xgit_core::{Error, Result, number};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax, small_integer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Command,
    Mode,
    RawMode,
    Width,
    Indent,
    Nl,
    Padding,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git column [<options>]"],
    options: &[
        Opt::new(Id::Command, "", "command", "lookup config vars").takes("name"),
        Opt::new(Id::Mode, "", "mode", "layout to use").may_take("style"),
        Opt::new(Id::RawMode, "", "raw-mode", "layout to use").takes("n").no_negation(),
        Opt::new(Id::Width, "", "width", "maximum width").takes("n"),
        Opt::new(Id::Indent, "", "indent", "padding space on left border").takes("string"),
        Opt::new(Id::Nl, "", "nl", "padding space on right border").takes("string"),
        Opt::new(Id::Padding, "", "padding", "padding space between columns").takes("n"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let first_command = arguments
        .first()
        .and_then(|word| word.as_bytes().strip_prefix(b"--command="))
        .map(<[u8]>::to_vec);
    let config = context.config()?;
    let mut colopts = Colopts::from_config(&config, first_command.as_deref())?;

    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }

    let mut width = 0_i32;
    let mut padding = 1_i32;
    let mut indent = Vec::new();
    let mut nl = b"\n".to_vec();
    let mut real_command: Option<Vec<u8>> = None;
    for event in parsed.events {
        match event.id {
            Id::Command => {
                real_command = if event.negated {
                    None
                } else {
                    event.value.map(|value| value.as_bytes().to_vec())
                };
            }
            Id::Mode => {
                let value = event.value.as_ref().map(|value| value.as_bytes());
                colopts.parseopt(value, event.negated)?;
            }
            Id::RawMode => {
                let value = event.value.as_deref().unwrap_or(OsStr::new(""));
                colopts.set_raw(unsigned_option("option `raw-mode'", value)?);
            }
            Id::Width => {
                width = small_integer("option `width'", event.value.as_deref())?;
            }
            Id::Indent => {
                indent = if event.negated {
                    Vec::new()
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default()
                };
            }
            Id::Nl => {
                nl = if event.negated {
                    b"\n".to_vec()
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default()
                };
            }
            Id::Padding => {
                padding = small_integer("option `padding'", event.value.as_deref())?;
            }
        }
    }
    if padding < 0 {
        return Err(Error::fatal("--padding must be non-negative"));
    }
    if real_command != first_command {
        return Err(Error::fatal("--command must be the first argument"));
    }

    colopts.finalize(&context.environment, None)?;

    let mut input = Vec::new();
    std::io::stdin()
        .read_to_end(&mut input)
        .map_err(|error| Error::fatal(format!("could not read the input: {}", errno_text(&error))))?;
    let items = lines(&input);
    let options = Options { width, padding: padding as u32, indent: &indent, nl: &nl };
    let output = column::print_columns(&context.environment, &items, colopts, &options)?;
    context.write(&output)?;
    Ok(0)
}

fn lines(input: &[u8]) -> Vec<Vec<u8>> {
    let mut items = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        let (mut line, tail) = match rest.iter().position(|&byte| byte == b'\n') {
            Some(end) => {
                let line = &rest[..end];
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                (line, &rest[end + 1..])
            }
            None => (rest, &rest[rest.len()..]),
        };
        if let Some(at) = line.iter().position(|&byte| byte == 0) {
            line = &line[..at];
        }
        items.push(line.to_vec());
        rest = tail;
    }
    items
}

fn unsigned_option(name: &str, value: &OsStr) -> Result<u32> {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return Err(option_error(message([&format!("{name} expects a numerical value") as _])));
    }
    let invalid = || {
        option_error(message([&format!(
            "{name} expects a non-negative integer value with an optional k/m/g suffix"
        ) as _]))
    };
    if bytes.contains(&b'-') {
        return Err(invalid());
    }
    let (number, tail) = number::strtoul(bytes, number::Radix::Detect);
    if tail.len() == bytes.len() {
        return Err(invalid());
    }
    let factor = match tail {
        b"" => 1_u64,
        b"k" | b"K" => 1 << 10,
        b"m" | b"M" => 1 << 20,
        b"g" | b"G" => 1 << 30,
        _ => return Err(invalid()),
    };
    if number > u64::from(u32::MAX) / factor {
        return Err(option_error(message([
            &"value " as _,
            &value.as_bytes() as _,
            &format!(" for {name} not in range [0,{}]", u32::MAX) as _,
        ])));
    }
    Ok((number * factor) as u32)
}

fn option_error(text: Vec<u8>) -> Error {
    Error::Failed { message: text, status: 129 }
}
