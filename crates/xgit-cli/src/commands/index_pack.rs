//! `git index-pack`: build pack indexes, fix thin packs and run pack checks.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;

use xgit_core::config::{Config, Entry};
use xgit_core::index_pack::Options;
use xgit_core::oid::HashKind;
use xgit_core::permissions::Sharing;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str =
    "git index-pack [-v] [-o <index-file>] [--keep | --keep=<msg>] [--[no-]rev-index] [--verify] [--strict[=<msg-id>=<severity>...]] [--fsck-objects[=<msg-id>=<severity>...]] (<pack-file> | --stdin [--fix-thin] [<pack-file>])";

fn optional_value<'a>(arg: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    if arg == prefix {
        return Some(&[]);
    }
    let rest = arg.strip_prefix(prefix)?;
    rest.strip_prefix(b"=")
}

fn digit_value(byte: u8, base: u64) -> Option<u64> {
    let value = match byte {
        b'0'..=b'9' => u64::from(byte - b'0'),
        b'a'..=b'f' => u64::from(byte - b'a' + 10),
        b'A'..=b'F' => u64::from(byte - b'A' + 10),
        _ => return None,
    };
    (value < base).then_some(value)
}

/// `strtoul(text, &end, base)` for base 0 or 10, returning the value and the rest.
fn parse_unsigned(text: &[u8], base: u64) -> (u64, usize) {
    let mut index = 0;
    while index < text.len() && matches!(text[index], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
        index += 1;
    }
    let mut negative = false;
    if index < text.len() && (text[index] == b'+' || text[index] == b'-') {
        negative = text[index] == b'-';
        index += 1;
    }
    let mut current_base = base;
    if base == 0 {
        if text.get(index) == Some(&b'0') {
            if matches!(text.get(index + 1), Some(b'x' | b'X')) {
                current_base = 16;
                index += 2;
            } else {
                current_base = 8;
            }
        } else {
            current_base = 10;
        }
    } else if base == 16 && text.get(index) == Some(&b'0') && matches!(text.get(index + 1), Some(b'x' | b'X')) {
        index += 2;
    }
    let digits_start = index;
    let mut value: u64 = 0;
    while index < text.len() {
        let Some(digit) = digit_value(text[index], current_base) else { break };
        value = value.saturating_mul(current_base).saturating_add(digit);
        index += 1;
    }
    if index == digits_start {
        return (0, 0);
    }
    if negative {
        value = value.wrapping_neg();
    }
    (value, index)
}

fn usage_error() -> Error {
    usage(USAGE)
}

fn bad_option(arg: &[u8]) -> Error {
    let mut text = b"bad ".to_vec();
    text.extend_from_slice(arg);
    Error::Fatal(text)
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;

    let mut stdin = false;
    let mut fix_thin = false;
    let mut verify = false;
    let mut show_stat = false;
    let mut stat_only = false;
    let mut verbose = false;
    let mut progress_title: Option<Vec<u8>> = None;
    let mut show_resolving_progress = false;
    let mut report_end_of_input = false;
    let mut keep_msg: Option<Vec<u8>> = None;
    let mut promisor_msg: Option<Vec<u8>> = None;
    let mut pack_header: Option<(u32, u32)> = None;
    let mut pack: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut index_version_cli: Option<(u32, Option<u64>)> = None;
    let mut max_input_size: u64 = 0;
    let mut object_format: Option<HashKind> = None;
    let mut rev_cli: Option<bool> = None;
    let mut strict = false;
    let mut do_fsck_object = false;
    let mut check_self = false;
    let mut fsck_rules: Vec<Vec<u8>> = Vec::new();

    let mut index = 0;
    while index < arguments.len() {
        let arg = arguments[index].as_bytes();
        index += 1;
        if !arg.starts_with(b"-") {
            if pack.is_some() {
                return Err(usage_error());
            }
            pack = Some(PathBuf::from(OsString::from_vec(arg.to_vec())));
            continue;
        }
        if arg == b"--stdin" {
            stdin = true;
        } else if arg == b"--fix-thin" {
            fix_thin = true;
        } else if let Some(value) = optional_value(arg, b"--strict") {
            strict = true;
            do_fsck_object = true;
            fsck_rules.push(value.to_vec());
        } else if arg == b"--check-self-contained-and-connected" {
            strict = true;
            check_self = true;
        } else if let Some(value) = optional_value(arg, b"--fsck-objects") {
            do_fsck_object = true;
            fsck_rules.push(value.to_vec());
        } else if arg == b"--verify" {
            verify = true;
        } else if arg == b"--verify-stat" {
            verify = true;
            show_stat = true;
        } else if arg == b"--verify-stat-only" {
            verify = true;
            show_stat = true;
            stat_only = true;
        } else if let Some(value) = optional_value(arg, b"--keep") {
            keep_msg = Some(value.to_vec());
        } else if let Some(value) = optional_value(arg, b"--promisor") {
            promisor_msg = Some(value.to_vec());
        } else if let Some(value) = arg.strip_prefix(b"--threads=") {
            if value.is_empty() {
                return Err(usage_error());
            }
            let (threads, rest) = parse_unsigned(value, 0);
            if rest != value.len() || threads > u64::from(i32::MAX as u32) {
                return Err(usage_error());
            }
        } else if let Some(value) = arg.strip_prefix(b"--pack_header=") {
            let (version, rest) = parse_unsigned(value, 10);
            let tail = value.get(rest..).unwrap_or(&[]);
            let Some(after_comma) = tail.strip_prefix(b",") else {
                return Err(bad_option(arg));
            };
            let (count, used) = parse_unsigned(after_comma, 10);
            if used == 0 || used != after_comma.len() {
                return Err(bad_option(arg));
            }
            pack_header = Some((version as u32, count as u32));
        } else if arg == b"-v" {
            verbose = true;
        } else if arg == b"--progress-title" {
            if progress_title.is_some() || index >= arguments.len() {
                return Err(usage_error());
            }
            progress_title = Some(arguments[index].as_bytes().to_vec());
            index += 1;
        } else if arg == b"--show-resolving-progress" {
            show_resolving_progress = true;
        } else if arg == b"--report-end-of-input" {
            report_end_of_input = true;
        } else if arg == b"-o" {
            if output.is_some() || index >= arguments.len() {
                return Err(usage_error());
            }
            output = Some(PathBuf::from(arguments[index].clone()));
            index += 1;
        } else if let Some(value) = arg.strip_prefix(b"--index-version=") {
            let (version, rest) = parse_unsigned(value, 10);
            if version > 2 {
                return Err(bad_option(arg));
            }
            let tail = value.get(rest..).unwrap_or(&[]);
            let limit = if let Some(after_comma) = tail.strip_prefix(b",") {
                let (limit, used) = parse_unsigned(after_comma, 0);
                if used == 0 || used != after_comma.len() || limit & 0x8000_0000 != 0 {
                    return Err(bad_option(arg));
                }
                Some(limit)
            } else {
                if !tail.is_empty() || (rest == 0 && !value.is_empty()) {
                    return Err(bad_option(arg));
                }
                None
            };
            index_version_cli = Some((version as u32, limit));
        } else if let Some(value) = arg.strip_prefix(b"--max-input-size=") {
            let (limit, _) = parse_unsigned(value, 10);
            max_input_size = limit;
        } else if let Some(value) = arg.strip_prefix(b"--object-format=") {
            let Some(kind) = HashKind::from_name(value) else {
                let mut text = b"unknown hash algorithm '".to_vec();
                text.extend_from_slice(value);
                text.push(b'\'');
                return Err(Error::Fatal(text));
            };
            object_format = Some(kind);
        } else if arg == b"--rev-index" {
            rev_cli = Some(true);
        } else if arg == b"--no-rev-index" {
            rev_cli = Some(false);
        } else {
            return Err(usage_error());
        }
    }

    if pack.is_none() && !stdin {
        return Err(usage_error());
    }
    if fix_thin && !stdin {
        return Err(Error::fatal("the option '--fix-thin' requires '--stdin'"));
    }
    if promisor_msg.is_some() && pack.is_some() {
        return Err(Error::fatal("--promisor cannot be used with a pack name"));
    }

    let repository = context.repository_if_any()?;
    if stdin && repository.is_none() {
        return Err(Error::fatal("--stdin requires a git repository"));
    }
    if stdin && object_format.is_some() {
        return Err(Error::fatal(
            "options '--object-format' and '--stdin' cannot be used together",
        ));
    }
    let config = match &repository {
        Some(repo) => repo.config.clone(),
        None => Config::load(&context.environment, None)?,
    };
    let hash = object_format.unwrap_or_else(|| {
        repository
            .as_ref()
            .map_or(HashKind::Sha1, |repo| repo.format.hash)
    });
    let mut index_version = 2_u32;
    if let Some(value) = config.integer("pack.indexversion")? {
        if !(0..=2).contains(&value) {
            return Err(Error::fatal(format!("bad pack.indexVersion={value}")));
        }
        index_version = value as u32;
    }
    let mut off32_limit = 0x7fff_ffff_u64;
    if let Some((version, limit)) = index_version_cli {
        index_version = version;
        if let Some(limit) = limit {
            off32_limit = limit;
        }
    }
    let mut rev_index = if context.environment.flag("GIT_TEST_NO_WRITE_REV_INDEX", false)? {
        false
    } else {
        config.flag("pack.writereverseindex")?.unwrap_or(true)
    };
    if let Some(flag) = rev_cli {
        rev_index = flag;
    }
    let sharing = Sharing::from_config(&config)?;
    let compression_level = compression_level(&config)?;

    let options = Options {
        stdin,
        fix_thin,
        verify,
        show_stat,
        stat_only,
        verbose,
        progress_title,
        show_resolving_progress,
        report_end_of_input,
        keep_msg,
        promisor_msg,
        pack_header,
        pack,
        output,
        index_version,
        off32_limit,
        max_input_size,
        hash,
        rev_index,
        strict,
        do_fsck_object,
        check_self_contained_and_connected: check_self,
        fsck_rules,
        sharing,
        compression_level,
    };

    let stdin_handle = std::io::stdin();
    let mut input = stdin_handle.lock();
    let stderr = std::io::stderr();
    let mut diagnostics = stderr.lock();
    let directory = context.directory()?.to_path_buf();
    let (status, bytes) = xgit_core::index_pack::run(
        &options,
        repository.as_ref(),
        &context.environment,
        &directory,
        &mut input,
        &mut diagnostics,
    )?;
    context.write(&bytes)?;
    Ok(status)
}

fn compression_level(config: &Config) -> Result<i32> {
    let mut level = 1;
    let mut loose_seen = false;
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"core.loosecompression" => {
                level = parse_level(entry)?;
                loose_seen = true;
            }
            b"core.compression" if !loose_seen => {
                level = parse_level(entry)?;
            }
            _ => {}
        }
    }
    Ok(level)
}

fn parse_level(entry: &Entry) -> Result<i32> {
    let level = entry.integer()?;
    if level == -1 {
        Ok(-1)
    } else if (0..=9).contains(&level) {
        Ok(level as i32)
    } else {
        Err(Error::fatal(format!("bad zlib compression level {level}")))
    }
}
