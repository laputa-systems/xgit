//! `git fetch-pack`: download objects and refs from a remote (plumbing).

use std::ffi::OsString;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::fetch_pack::{self, Args, Filter};
use xgit_core::pktline;
use xgit_core::trace;
use xgit_core::Error;
use xgit_core::Result;

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str = "git fetch-pack [--all] [--stdin] [--quiet | -q] [--keep | -k] [--thin] [--include-tag] [--upload-pack=<git-upload-pack>] [--depth=<n>] [--no-progress] [--diag-url] [-v] [<host>:]<directory> [<refs>...]";

fn parse_c_long(text: &[u8]) -> i64 {
    let mut rest = text;
    let mut sign = 1i64;
    if let Some(first) = rest.first() {
        if *first == b'-' {
            sign = -1;
            rest = &rest[1..];
        } else if *first == b'+' {
            rest = &rest[1..];
        }
    }
    let (radix, digits) = if rest.starts_with(b"0x") || rest.starts_with(b"0X") {
        (16u32, &rest[2..])
    } else if rest.first() == Some(&b'0') && rest.len() > 1 {
        (8, &rest[1..])
    } else {
        (10, rest)
    };
    let mut value: i64 = 0;
    let mut seen = false;
    for &byte in digits {
        let digit = char::from(byte).to_digit(radix);
        let Some(digit) = digit else { break };
        seen = true;
        value = value.saturating_mul(i64::from(radix)).saturating_add(i64::from(digit));
    }
    if !seen { 0 } else { sign * value }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    trace::packet_trace_identity("fetch-pack");
    let repository = context.repository()?;
    let hash = repository.format.hash;
    let mut args = Args::default();
    let mut i = 0;
    while i < arguments.len() {
        let word = arguments[i].as_bytes();
        if !word.starts_with(b"-") {
            break;
        }
        i += 1;
        if let Some(value) = word.strip_prefix(b"--upload-pack=") {
            args.uploadpack = value.to_vec();
            continue;
        }
        if let Some(value) = word.strip_prefix(b"--exec=") {
            args.uploadpack = value.to_vec();
            continue;
        }
        match word {
            b"--quiet" | b"-q" => {
                args.quiet = true;
                continue;
            }
            b"--keep" | b"-k" => {
                args.lock_pack = args.keep_pack;
                args.keep_pack = true;
                continue;
            }
            b"--thin" => {
                args.use_thin_pack = true;
                continue;
            }
            b"--include-tag" => {
                args.include_tag = true;
                continue;
            }
            b"--all" => {
                args.fetch_all = true;
                continue;
            }
            b"--stdin" => {
                args.stdin_refs = true;
                continue;
            }
            b"--diag-url" => {
                args.diag_url = true;
                continue;
            }
            b"-v" => {
                args.verbose = true;
                continue;
            }
            b"--deepen-relative" => {
                args.deepen_relative = true;
                continue;
            }
            b"--no-progress" => {
                args.no_progress = true;
                continue;
            }
            b"--stateless-rpc" => {
                args.stateless_rpc = true;
                continue;
            }
            b"--lock-pack" => {
                args.lock_pack = true;
                args.pack_lockfiles = true;
                continue;
            }
            b"--check-self-contained-and-connected" => {
                args.check_self_contained_and_connected = true;
                continue;
            }
            b"--cloning" => {
                args.cloning = true;
                continue;
            }
            b"--update-shallow" => {
                args.update_shallow = true;
                continue;
            }
            b"--from-promisor" => {
                args.from_promisor = true;
                continue;
            }
            b"--refetch" => {
                args.refetch = true;
                continue;
            }
            b"--no-filter" => {
                args.filter = Filter::None;
                continue;
            }
            _ => {}
        }
        if let Some(value) = word.strip_prefix(b"--depth=") {
            args.depth = parse_c_long(value);
            continue;
        }
        if let Some(value) = word.strip_prefix(b"--shallow-since=") {
            args.deepen_since = Some(value.to_vec());
            continue;
        }
        if let Some(value) = word.strip_prefix(b"--shallow-exclude=") {
            args.deepen_not.push(value.to_vec());
            continue;
        }
        if let Some(value) = word.strip_prefix(b"--filter=") {
            if args.filter != Filter::None {
                return Err(Error::unsupported("combining filter specifications"));
            }
            args.filter = Filter::parse(value)?;
            continue;
        }
        return Err(usage(USAGE));
    }
    let Some(dest) = arguments.get(i) else { return Err(usage(USAGE)) };
    let dest_bytes = dest.as_bytes().to_vec();
    i += 1;
    let mut sought = Vec::new();
    for word in &arguments[i..] {
        fetch_pack::add_sought_entry(&mut sought, hash, word.as_bytes());
    }
    if args.stdin_refs {
        if args.stateless_rpc {
            let mut input = io::stdin().lock();
            loop {
                match pktline::read_line(&mut input) {
                    Ok(Some(line)) => fetch_pack::add_sought_entry(&mut sought, hash, &line),
                    Ok(None) => break,
                    Err(error) => return Err(Error::fatal(error.message())),
                }
            }
        } else {
            let mut input = Vec::new();
            io::stdin()
                .lock()
                .read_to_end(&mut input)
                .map_err(|error| Error::fatal(format!("read error on stdin: {}", xgit_core::error::errno_text(&error))))?;
            fetch_pack::parse_sought_lines(&mut sought, hash, &input);
        }
    }
    let directory = context.directory()?.to_path_buf();
    let environment = context.environment.clone();
    let mut out = |bytes: &[u8]| context.write(bytes);
    let mut err = io::stderr().lock();
    let status = fetch_pack::run(
        &args,
        &environment,
        &repository,
        &directory,
        &dest_bytes,
        sought,
        &mut out,
        &mut err,
    )?;
    Ok(status)
}
