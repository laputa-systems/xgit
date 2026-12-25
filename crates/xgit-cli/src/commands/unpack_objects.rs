//! `git unpack-objects`: expand a pack read from standard input into loose objects.

use std::ffi::OsString;
use std::io::{self, IsTerminal as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config;
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::fsck_object;
use xgit_core::loose;
use xgit_core::odb::Odb;
use xgit_core::pack::unpack::{self, UnpackOptions};
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str = "git unpack-objects [-n] [-q] [-r] [--strict]";

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let repository = context.repository()?;
    usage_if_asked(arguments, USAGE)?;
    let directory = context.directory()?.to_path_buf();
    let hash = repository.format.hash;
    let mut dry_run = false;
    let mut quiet = !io::stderr().is_terminal();
    let mut recover = false;
    let mut strict = false;
    let mut fsck = fsck_object::Options::new(hash, true);
    let mut start = Vec::new();
    let mut max_input_size = None;
    for word in arguments {
        let arg = word.as_bytes();
        if !arg.starts_with(b"-") {
            return Err(usage(USAGE));
        }
        match arg {
            b"-n" => dry_run = true,
            b"-q" => quiet = true,
            b"-r" => recover = true,
            b"--strict" => strict = true,
            _ => {
                if let Some(list) = arg.strip_prefix(b"--strict=") {
                    strict = true;
                    fsck.set_msg_types(list)?;
                } else if let Some(value) = arg.strip_prefix(b"--pack_header=") {
                    start = pack_header(value)
                        .ok_or_else(|| Error::fatal(message([&"bad --pack_header: " as _, &value as _])))?;
                } else if let Some(value) = arg.strip_prefix(b"--max-input-size=") {
                    let (limit, _) = decimal_strtoul(value);
                    max_input_size = (limit != 0).then_some(limit);
                } else {
                    return Err(usage(USAGE));
                }
            }
        }
    }

    let big_file_threshold = repository.config.big_file_threshold()?;
    let alloc_limit = alloc_limit(&context.environment)?;
    let environment = context.environment.clone();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &environment, &directory, &refs)?.without_replacements();
    let writer = loose::Writer::open(&odb, &repository.config, &environment)?;
    let options = UnpackOptions {
        hash,
        dry_run,
        recover,
        strict,
        fsck,
        max_input_size,
        start,
        big_file_threshold,
        alloc_limit,
        quiet,
        progress_title: "Unpacking objects",
    };

    let mut stdin = io::stdin().lock();
    let mut stderr = io::stderr().lock();
    let mut out = |bytes: &[u8]| context.write(bytes);
    unpack::run(&options, &odb, &writer, &mut stdin, &environment, &mut out, &mut stderr)
}

fn alloc_limit(environment: &Environment) -> Result<Option<u64>> {
    let Some(text) = environment.get("GIT_ALLOC_LIMIT") else { return Ok(None) };
    let text = text.as_encoded_bytes();
    let value = config::parse_integer(text)
        .filter(|value| *value >= 0)
        .ok_or_else(|| Error::fatal("failed to parse GIT_ALLOC_LIMIT"))?;
    Ok((value != 0).then_some(value as u64))
}

/// Upstream `parse_pack_header_option`: `PACK`, then two decimal numbers separated by a comma.
fn pack_header(value: &[u8]) -> Option<Vec<u8>> {
    let (version, rest) = decimal_strtoul(value);
    let (count, rest) = decimal_strtoul(rest.strip_prefix(b",")?);
    if !rest.is_empty() {
        return None;
    }
    let numbers = [(version as u32).to_be_bytes(), (count as u32).to_be_bytes()].concat();
    Some([&b"PACK"[..], &numbers].concat())
}

/// C `strtoul` in base 10: the value, and the text from where parsing stopped.
fn decimal_strtoul(text: &[u8]) -> (u64, &[u8]) {
    let blank = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r');
    let start = text.iter().position(|byte| !blank(byte)).unwrap_or(text.len());
    let (negative, unsigned) = match &text[start..] {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        rest => (false, rest),
    };
    let digits = unsigned.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digits == 0 {
        return (0, text);
    }
    let (digits, rest) = unsigned.split_at(digits);
    let value = digits.iter().try_fold(0_u64, |value, byte| {
        value.checked_mul(10)?.checked_add(u64::from(byte - b'0'))
    });
    let value = value.map_or(u64::MAX, |value| if negative { value.wrapping_neg() } else { value });
    (value, rest)
}
