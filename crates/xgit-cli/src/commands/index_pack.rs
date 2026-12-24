//! `git index-pack`: build pack indexes, fix thin packs and run pack checks.

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::AsFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use xgit_core::config::Config;
use xgit_core::error::{errno_text, message};
use xgit_core::fsck_object;
use xgit_core::index_pack::{self, Checks, Display, Listing, Options, Purpose, Settings, Source, Thin};
use xgit_core::oid::HashKind;
use xgit_core::packidx::{IndexOptions, Version};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str = "git index-pack [-v] [-o <index-file>] [--keep | --keep=<msg>] [--[no-]rev-index] [--verify] [--strict[=<msg-id>=<severity>...]] [--fsck-objects[=<msg-id>=<severity>...]] (<pack-file> | --stdin [--fix-thin] [<pack-file>])";

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    let repository = context.repository_if_any()?;
    let config = match &repository {
        Some(repository) => repository.config.clone(),
        None => Config::load(&context.environment, None)?,
    };
    let settings = Settings::from_config(&config)?;
    check_threads(&config)?;

    let hash = repository.as_ref().map_or(HashKind::Sha1, |repository| repository.format.hash);
    let mut request = Request::new(hash, &config, arguments)?;
    if context.environment.flag("GIT_TEST_NO_WRITE_REV_INDEX", false)? {
        request.reverse_index = false;
    }
    request.read(arguments)?;
    let options = request.into_options(repository.is_some())?;

    let directory = context.directory()?.to_path_buf();
    let environment = context.environment.clone();
    let mut out = |bytes: &[u8]| context.write(bytes);
    let mut stderr = io::stderr().lock();
    index_pack::run(&options, &settings, repository.as_ref(), &environment, &directory, &mut out, &mut stderr)
}

/// The command line so far. Options may contradict each other until all are read.
struct Request {
    hash: HashKind,
    foreign_hash: bool,
    stdin: bool,
    thin: Thin,
    pack: Option<PathBuf>,
    index: Option<PathBuf>,
    purpose: Purpose,
    format: IndexOptions,
    reverse_index: bool,
    connectivity: bool,
    self_contained: bool,
    check_content: bool,
    content: fsck_object::Options,
    keep: Option<Vec<u8>>,
    promisor: Option<Vec<u8>>,
    start: Vec<u8>,
    max_input_size: Option<u64>,
    display: Display,
}

impl Request {
    fn new(repository_hash: HashKind, config: &Config, arguments: &[OsString]) -> Result<Self> {
        let given = arguments.iter().rev().find_map(|word| word.as_bytes().strip_prefix(b"--object-format="));
        let given = given.and_then(HashKind::from_name);
        let hash = given.unwrap_or(repository_hash);
        let mut format = IndexOptions::default();
        for entry in config.get_all("pack.indexversion") {
            let number = entry.integer()? as u32;
            let refuse = || Error::fatal(format!("bad pack.indexVersion={number}"));
            format.version = index_version(number).ok_or_else(refuse)?;
        }
        Ok(Self {
            hash,
            foreign_hash: false,
            stdin: false,
            thin: Thin::Refuse,
            pack: None,
            index: None,
            purpose: Purpose::Write,
            format,
            reverse_index: config.flag("pack.writereverseindex")?.unwrap_or(true),
            connectivity: false,
            self_contained: false,
            check_content: false,
            content: fsck_object::Options::new(hash, true),
            keep: None,
            promisor: None,
            start: Vec::new(),
            max_input_size: None,
            display: Display::default(),
        })
    }

    fn read(&mut self, arguments: &[OsString]) -> Result<()> {
        let mut words = arguments.iter();
        while let Some(word) = words.next() {
            let arg = word.as_bytes();
            if !arg.starts_with(b"-") {
                if self.pack.replace(word.into()).is_some() {
                    return Err(usage(USAGE));
                }
                continue;
            }
            match arg {
                b"--stdin" => self.stdin = true,
                b"--fix-thin" => self.thin = Thin::Complete,
                b"--check-self-contained-and-connected" => {
                    self.connectivity = true;
                    self.self_contained = true;
                }
                b"--verify" => self.verify(Listing::Nothing),
                b"--verify-stat" => self.verify(Listing::Objects),
                b"--verify-stat-only" => self.verify(Listing::Summary),
                b"-v" => self.display.verbose = true,
                b"--show-resolving-progress" => self.display.resolving = true,
                b"--report-end-of-input" => self.display.report_end_of_input = true,
                b"--rev-index" => self.reverse_index = true,
                b"--no-rev-index" => self.reverse_index = false,
                b"--progress-title" => {
                    let title = words.next().filter(|_| self.display.title.is_none());
                    self.display.title = Some(title.ok_or_else(|| usage(USAGE))?.as_bytes().to_vec());
                }
                b"-o" => {
                    let index = words.next().filter(|_| self.index.is_none());
                    self.index = Some(index.ok_or_else(|| usage(USAGE))?.into());
                }
                _ => self.read_with_value(arg)?,
            }
        }
        Ok(())
    }

    fn read_with_value(&mut self, arg: &[u8]) -> Result<()> {
        let bad = |what: &str, value: &[u8]| Error::Fatal(message([&"bad " as _, &what as _, &value as _]));
        if let Some(list) = optional_value(arg, b"--strict") {
            self.connectivity = true;
            self.check_content = true;
            self.content.set_msg_types(list)?;
        } else if let Some(list) = optional_value(arg, b"--fsck-objects") {
            self.check_content = true;
            self.content.set_msg_types(list)?;
        } else if let Some(text) = optional_value(arg, b"--keep") {
            self.keep = Some(text.to_vec());
        } else if let Some(text) = optional_value(arg, b"--promisor") {
            self.promisor = Some(text.to_vec());
        } else if let Some(value) = arg.strip_prefix(b"--threads=") {
            // One thread does all the work. The number is only checked, as an `int`.
            let (threads, rest) = strtoul(value, Radix::Detect);
            if value.is_empty() || !rest.is_empty() || (threads as i32) < 0 {
                return Err(usage(USAGE));
            }
        } else if let Some(value) = arg.strip_prefix(b"--pack_header=") {
            self.start = pack_header(value).ok_or_else(|| bad("--pack_header: ", value))?;
        } else if let Some(value) = arg.strip_prefix(b"--index-version=") {
            let (version, mut rest) = strtoul(value, Radix::Decimal);
            self.format.version = index_version(version as u32).ok_or_else(|| bad("", arg))?;
            if let Some(limit) = rest.strip_prefix(b",") {
                let limit = strtoul(limit, Radix::Detect);
                (self.format.small_limit, rest) = (limit.0 as u32, limit.1);
            }
            if !rest.is_empty() || self.format.small_limit > i32::MAX as u32 {
                return Err(bad("", arg));
            }
        } else if let Some(value) = arg.strip_prefix(b"--max-input-size=") {
            let (limit, _) = strtoul(value, Radix::Decimal);
            self.max_input_size = (limit != 0).then_some(limit);
        } else if let Some(name) = arg.strip_prefix(b"--object-format=") {
            if HashKind::from_name(name).is_none() {
                let text = message([&"unknown hash algorithm '" as _, &name as _, &"'" as _]);
                return Err(Error::Fatal(text));
            }
            self.foreign_hash = true;
        } else {
            return Err(usage(USAGE));
        }
        Ok(())
    }

    /// Options that list more are kept when one that lists less follows, except that the last
    /// request for a listing wins.
    fn verify(&mut self, listing: Listing) {
        let kept = match (self.purpose, listing) {
            (Purpose::Verify(before), Listing::Nothing) => before,
            (Purpose::Verify(Listing::Summary), Listing::Objects) => Listing::Summary,
            _ => listing,
        };
        self.purpose = Purpose::Verify(kept);
    }

    fn into_options(self, in_repository: bool) -> Result<Options> {
        if self.pack.is_none() && !self.stdin {
            return Err(usage(USAGE));
        }
        if self.thin == Thin::Complete && !self.stdin {
            return Err(Error::fatal("the option '--fix-thin' requires '--stdin'"));
        }
        if self.promisor.is_some() && self.pack.is_some() {
            return Err(Error::fatal("--promisor cannot be used with a pack name"));
        }
        if self.stdin && !in_repository {
            return Err(Error::fatal("--stdin requires a git repository"));
        }
        if self.stdin && self.foreign_hash {
            return Err(Error::fatal("options '--object-format' and '--stdin' cannot be used together"));
        }
        let source = match self.pack {
            Some(path) if !self.stdin => Source::File(path),
            name => Source::Stream { input: standard_input()?, name, thin: self.thin },
        };
        Ok(Options {
            source,
            index: self.index,
            purpose: self.purpose,
            hash: self.hash,
            format: self.format,
            reverse_index: self.reverse_index,
            checks: Checks {
                connectivity: self.connectivity,
                self_contained: self.self_contained,
                content: self.check_content.then_some(self.content),
            },
            keep: self.keep,
            promisor: self.promisor,
            start: self.start,
            max_input_size: self.max_input_size,
            display: self.display,
        })
    }
}

/// Standard input without a buffer of its own: whether a file goes on after the pack is
/// decided by its position.
fn standard_input() -> Result<File> {
    let input = io::stdin().as_fd().try_clone_to_owned();
    let input = input.map_err(|error| Error::fatal(format!("read error on input: {}", errno_text(&error))))?;
    Ok(input.into())
}

fn check_threads(config: &Config) -> Result<()> {
    for entry in config.get_all("pack.threads") {
        let threads = entry.integer()?;
        if threads < 0 {
            return Err(Error::fatal(format!("invalid number of threads specified ({threads})")));
        }
    }
    Ok(())
}

/// Upstream gives a version 0 index the layout of version 1.
fn index_version(number: u32) -> Option<Version> {
    match number {
        0 | 1 => Some(Version::One),
        2 => Some(Version::Two),
        _ => None,
    }
}

/// The value of `--name` or `--name=value`.
fn optional_value<'a>(arg: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    match arg.strip_prefix(name)? {
        [] => Some(b""),
        rest => rest.strip_prefix(b"="),
    }
}

/// The first bytes of a pack from `<version>,<objects>`.
fn pack_header(value: &[u8]) -> Option<Vec<u8>> {
    let (version, rest) = strtoul(value, Radix::Decimal);
    let (objects, rest) = strtoul(rest.strip_prefix(b",")?, Radix::Decimal);
    let numbers = [version as u32, objects as u32].map(u32::to_be_bytes).concat();
    rest.is_empty().then(|| [&b"PACK"[..], &numbers].concat())
}

#[derive(Clone, Copy)]
enum Radix {
    Decimal,
    /// By a prefix: `0x` or `0`.
    Detect,
}

/// C `strtoul`: the number and what follows it, or 0 and the whole text without a number.
fn strtoul(text: &[u8], radix: Radix) -> (u64, &[u8]) {
    let space = |byte: &u8| byte.is_ascii_whitespace() || *byte == 0x0b;
    let start = text.iter().position(|byte| !space(byte)).unwrap_or(text.len());
    let (negative, unsigned) = match &text[start..] {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        rest => (false, rest),
    };
    let (radix, digits) = match (radix, unsigned) {
        (Radix::Detect, [b'0', b'x' | b'X', digit, ..]) if digit.is_ascii_hexdigit() => (16, &unsigned[2..]),
        (Radix::Detect, [b'0', ..]) => (8, unsigned),
        _ => (10, unsigned),
    };
    let digit = |byte: &u8| char::from(*byte).to_digit(radix);
    let length = digits.iter().position(|byte| digit(byte).is_none()).unwrap_or(digits.len());
    if length == 0 {
        return (0, text);
    }
    let (digits, rest) = digits.split_at(length);
    let value = digits.iter().filter_map(digit).try_fold(0_u64, |value, digit| {
        value.checked_mul(radix.into())?.checked_add(digit.into())
    });
    let value = value.map_or(u64::MAX, |value| if negative { value.wrapping_neg() } else { value });
    (value, rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strtoul_reads_like_c() {
        let auto = |text: &'static str| strtoul(text.as_bytes(), Radix::Detect);
        assert_eq!(auto("12"), (12, &b""[..]));
        assert_eq!(auto(" +0x1Fg"), (31, &b"g"[..]));
        assert_eq!(auto("0x"), (0, &b"x"[..]));
        assert_eq!(auto("017"), (15, &b""[..]));
        assert_eq!(auto("-1"), (u64::MAX, &b""[..]));
        assert_eq!(auto("99999999999999999999"), (u64::MAX, &b""[..]));
        assert_eq!(auto("x"), (0, &b"x"[..]));
        assert_eq!(strtoul(b"0x10", Radix::Decimal), (0, &b"x10"[..]));
    }

    #[test]
    fn pack_headers_need_two_numbers() {
        assert_eq!(pack_header(b"2,3").unwrap(), b"PACK\0\0\0\x02\0\0\0\x03");
        for bad in ["2", "2,3x", "x,3", ""] {
            assert_eq!(pack_header(bad.as_bytes()), None, "{bad}");
        }
    }
}
