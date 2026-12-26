//! Adding trailers to a message and appending a sign-off.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use crate::config::Config;
use crate::ctype;
use crate::environment::Environment;
use crate::tempfile;
use crate::{Error, Result};

use super::lists;
use super::parse::{self, TrailerItem, find_separator};
use super::{Place, Settings, last_non_space_char};

/// What the trailer functions may change about their output. Upstream
/// `struct process_trailer_options`.
#[derive(Clone, Debug, Default)]
pub struct ProcessOptions {
    pub trim_empty: bool,
    pub only_trailers: bool,
    pub only_input: bool,
    pub unfold: bool,
    pub no_divider: bool,
    pub key_only: bool,
    pub value_only: bool,
    pub separator: Option<Vec<u8>>,
    pub key_value_separator: Option<Vec<u8>>,
}

fn format_trailers(settings: &Settings, opts: &ProcessOptions, head: &[TrailerItem], out: &mut Vec<u8>) {
    let origin = out.len();
    for item in head {
        if let Some(token) = &item.token {
            if opts.trim_empty && item.value.is_empty() {
                continue;
            }
            if let Some(separator) = &opts.separator
                && out.len() != origin
            {
                out.extend_from_slice(separator);
            }
            if !opts.value_only {
                out.extend_from_slice(token);
            }
            if !opts.key_only && !opts.value_only {
                if let Some(separator) = &opts.key_value_separator {
                    out.extend_from_slice(separator);
                } else if let Some(last) = last_non_space_char(token)
                    && !settings.separators.contains(&last)
                {
                    out.push(settings.separators[0]);
                    out.push(b' ');
                }
            }
            if !opts.key_only {
                out.extend_from_slice(&item.value);
            }
            if opts.separator.is_none() {
                out.push(b'\n');
            }
        } else if !opts.only_trailers {
            if let Some(separator) = &opts.separator
                && out.len() != origin
            {
                out.extend_from_slice(separator);
            }
            out.extend_from_slice(&item.value);
            if opts.separator.is_some() {
                while out.last().is_some_and(|&byte| ctype::is_space(byte)) {
                    out.pop();
                }
            } else {
                out.push(b'\n');
            }
        }
    }
}

fn process_trailers(settings: &Settings, place: &Place<'_>, opts: &ProcessOptions, input: &[u8], args: &[Vec<u8>]) -> Result<Vec<u8>> {
    let (block, mut head) = parse::parse_trailers(settings, opts, input);
    let mut out = Vec::new();
    if !opts.only_trailers {
        out.extend_from_slice(&input[..block.start]);
    }
    if !opts.only_trailers && !block.blank_before {
        out.push(b'\n');
    }
    if !opts.only_input {
        let mut all_args = lists::parse_trailers_from_config(settings);
        for text in args {
            if text.is_empty() {
                return Err(Error::Failed { message: b"empty --trailer argument".to_vec(), status: 1 });
            }
            if let Some(item) = lists::parse_trailers_from_command_line_args(settings, text) {
                all_args.push(item);
            }
        }
        lists::process_trailers_lists(&mut head, all_args, settings, place);
    }
    format_trailers(settings, opts, &head, &mut out);
    if !opts.only_trailers {
        out.extend_from_slice(&input[block.end..]);
    }
    Ok(out)
}

/// Upstream `amend_strbuf_with_trailers`.
pub fn amend_strbuf_with_trailers(
    input: &mut Vec<u8>,
    config: &Config,
    environment: &Environment,
    comment_line: &[u8],
    args: &[Vec<u8>],
) -> Result<()> {
    if args.is_empty() {
        return Ok(());
    }
    validate_trailer_args(config, environment, comment_line, args)?;
    let settings = Settings::load(config, comment_line)?;
    let place = Place { environment };
    let opts = ProcessOptions { no_divider: true, ..ProcessOptions::default() };
    let out = process_trailers(&settings, &place, &opts, input, args)?;
    *input = out;
    Ok(())
}

/// Updates `path` in place with the trailers of `args`. Upstream `amend_file_with_trailers`.
pub fn amend_file_with_trailers(
    path: &Path,
    config: &Config,
    environment: &Environment,
    comment_line: &[u8],
    args: &[Vec<u8>],
) -> Result<()> {
    if args.is_empty() {
        return Ok(());
    }
    let mut buf = std::fs::read(path).map_err(|error| Error::io("could not read", path, &error))?;
    amend_strbuf_with_trailers(&mut buf, config, environment, comment_line, args)?;
    write_file_in_place(path, &buf)
}

fn write_file_in_place(path: &Path, buf: &[u8]) -> Result<()> {
    let meta = std::fs::metadata(path).map_err(|error| Error::io("could not stat", path, &error))?;
    if !meta.is_file() {
        let text = crate::error::message([&"file " as _, &path.as_os_str().as_bytes() as _, &" is not a regular file" as _]);
        return Err(Error::Failed { message: text, status: 1 });
    }
    let mut prefix = path.as_os_str().as_bytes().to_vec();
    prefix.extend_from_slice(b".tmp-");
    let (name, mut file) = tempfile::create(&prefix).map_err(|error| Error::io("could not create temporary file", path, &error))?;
    use std::io::Write as _;
    file.write_all(buf).map_err(|error| Error::io("could not write to", path, &error))?;
    drop(file);
    let _ = std::fs::set_permissions(OsStr::from_bytes(&name), std::fs::Permissions::from_mode(meta.permissions().mode()));
    let temp = std::path::PathBuf::from(OsString::from_vec(name));
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        Error::io("could not rename temporary file to", path, &error)
    })
}

/// Upstream `validate_trailer_args`.
pub fn validate_trailer_args(
    config: &Config,
    _environment: &Environment,
    comment_line: &[u8],
    args: &[Vec<u8>],
) -> Result<()> {
    let settings = Settings::load(config, comment_line)?;
    let mut separators = b"=".to_vec();
    separators.extend_from_slice(&settings.separators);
    for text in args {
        if text.is_empty() {
            return Err(Error::Failed { message: b"empty --trailer argument".to_vec(), status: 1 });
        }
        if find_separator(text, &separators) == 0 {
            let message = [b"invalid trailer '".as_slice(), text, b"': missing key before separator"].concat();
            return Err(Error::Failed { message, status: 1 });
        }
    }
    Ok(())
}

fn has_conforming_footer(settings: &Settings, input: &[u8], sob: Option<&[u8]>) -> i32 {
    let opts = ProcessOptions { no_divider: true, ..ProcessOptions::default() };
    let lines = parse::raw_trailer_lines(settings, &opts, input);
    let mut found = 0i32;
    let mut count = 0i32;
    for line in &lines {
        count += 1;
        if let Some(sob) = sob
            && line.len() >= sob.len()
            && &line[..sob.len()] == sob
        {
            found = count;
        }
    }
    if count == 0 {
        return 0;
    }
    if found == count {
        3
    } else if found != 0 {
        2
    } else {
        1
    }
}

/// Upstream `append_signoff`: adds a `Signed-off-by:` trailer after the message, before
/// `ignore_footer` trailing bytes. `dedup` is `APPEND_SIGNOFF_DEDUP`.
pub fn append_signoff(
    message: &mut Vec<u8>,
    ignore_footer: usize,
    dedup: bool,
    config: &Config,
    _environment: &Environment,
    comment_line: &[u8],
    ident: &[u8],
) -> Result<()> {
    let settings = Settings::load(config, comment_line)?;
    let mut sob = b"Signed-off-by: ".to_vec();
    sob.extend_from_slice(ident);
    sob.push(b'\n');
    if ignore_footer == 0 && message.last().is_some_and(|&byte| byte != b'\n') && !message.is_empty() {
        message.push(b'\n');
    }
    let body_end = message.len() - ignore_footer;
    let has_footer = if body_end == sob.len() && message[..body_end] == sob[..] {
        3
    } else {
        has_conforming_footer(&settings, &message[..body_end], Some(&sob))
    };
    if has_footer == 0 {
        let len = body_end;
        let extra: &[u8] = if len == 0 {
            b"\n\n"
        } else if len == 1 || message[len - 2] != b'\n' {
            b"\n"
        } else {
            b""
        };
        if !extra.is_empty() {
            let at = message.len() - ignore_footer;
            message.splice(at..at, extra.iter().copied());
        }
    }
    if has_footer != 3 && (!dedup || has_footer != 2) {
        let at = message.len() - ignore_footer;
        message.splice(at..at, sob.iter().copied());
    }
    Ok(())
}

/// Upstream `format_trailers_from_commit`.
pub fn format_trailers_from_commit(
    config: &Config,
    comment_line: &[u8],
    opts: &ProcessOptions,
    message: &[u8],
) -> Result<Vec<u8>> {
    let settings = Settings::load(config, comment_line)?;
    let (block, head) = parse::parse_trailers(&settings, opts, message);
    let mut out = Vec::new();
    if !opts.only_trailers
        && !opts.unfold
        && !opts.key_only
        && !opts.value_only
        && opts.separator.is_none()
        && opts.key_value_separator.is_none()
    {
        out.extend_from_slice(&message[block.start..block.end]);
    } else {
        format_trailers(&settings, opts, &head, &mut out);
    }
    Ok(out)
}

/// A snapshot of the trailer block of `message`, for later callers.
pub struct TrailerBlock {
    pub start: usize,
    pub end: usize,
    pub blank_before: bool,
    pub lines: Vec<Vec<u8>>,
}

/// Upstream `parse_trailers` / `trailer_block_get`.
pub fn parse_trailer_block(
    config: &Config,
    comment_line: &[u8],
    opts: &ProcessOptions,
    message: &[u8],
) -> Result<TrailerBlock> {
    let settings = Settings::load(config, comment_line)?;
    let (block, _) = parse::parse_trailers(&settings, opts, message);
    Ok(TrailerBlock { start: block.start, end: block.end, blank_before: block.blank_before, lines: block.trailers })
}
