//! `git unpack-objects`: expand a pack read from standard input into loose objects.

use std::ffi::OsString;
use std::io::{self, IsTerminal as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config;
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::fsck_object;
use xgit_core::loose;
use xgit_core::number::{Radix, strtoul};
use xgit_core::odb::Odb;
use xgit_core::pack::unpack::{self, UnpackOptions};
use xgit_core::pack;
use xgit_core::refs::Refs;
use xgit_core::shallow::Grafts;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str = "git unpack-objects [-n] [-q] [-r] [--strict]";

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    let repository = context.repository()?;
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
                    start = pack::header_from_option(value)
                        .ok_or_else(|| Error::fatal(message([&"bad --pack_header: " as _, &value as _])))?;
                } else if let Some(value) = arg.strip_prefix(b"--max-input-size=") {
                    let (limit, _) = strtoul(value, Radix::Decimal);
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
        grafts: Grafts::new(&repository, &environment, &directory),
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

    writer.begin_transaction()?;
    let mut stdin = io::stdin().lock();
    let mut stderr = io::stderr().lock();
    let mut out = |bytes: &[u8]| context.write(bytes);
    let result = unpack::run(&options, &odb, &writer, &mut stdin, &environment, &mut out, &mut stderr);
    let status = match result {
        Ok(status) => status,
        Err(error) => {
            writer.abort_transaction();
            return Err(error);
        }
    };
    writer.commit_transaction()?;
    Ok(status)
}

fn alloc_limit(environment: &Environment) -> Result<Option<u64>> {
    let Some(text) = environment.get("GIT_ALLOC_LIMIT") else { return Ok(None) };
    let text = text.as_encoded_bytes();
    let value = config::parse_integer(text)
        .filter(|value| *value >= 0)
        .ok_or_else(|| Error::fatal("failed to parse GIT_ALLOC_LIMIT"))?;
    Ok((value != 0).then_some(value as u64))
}
