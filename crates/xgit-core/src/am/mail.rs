//! Splitting mailboxes and converting foreign patch formats for `git am`. Ported from upstream
//! `builtin/mailsplit.c` and `builtin/am.c`.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::ctype::is_space;
use crate::date;
use crate::error::errno_text;
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchFormat {
    Unknown,
    Mbox,
    Stgit,
    StgitSeries,
    Hg,
    Mboxrd,
}

fn path_of(bytes: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(bytes))
}

fn fatal_open(bytes: &[u8], error: &std::io::Error) -> Error {
    Error::io("could not open", path_of(bytes), error)
}

/// Upstream `strbuf_getline`: one line without its LF and an optional CR.
struct Lines<'a> {
    rest: &'a [u8],
}

impl<'a> Lines<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { rest: data }
    }

    fn read_line(&mut self) -> Option<&'a [u8]> {
        if self.rest.is_empty() {
            return None;
        }
        let end = self.rest.iter().position(|&byte| byte == b'\n').unwrap_or(self.rest.len());
        let mut line = &self.rest[..end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        self.rest = if end < self.rest.len() { &self.rest[end + 1..] } else { &[] };
        Some(line)
    }
}

impl<'a> Iterator for Lines<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        self.read_line()
    }
}

fn header_name_line(line: &[u8]) -> bool {
    let Some(colon) = line.iter().position(|&byte| byte == b':') else { return false };
    if colon == 0 {
        return false;
    }
    line[..colon].iter().all(|&byte| (0x21..=0x39).contains(&byte) || (0x3b..=0x7e).contains(&byte))
}

pub fn is_mail(data: &[u8]) -> bool {
    for line in Lines::new(data) {
        if line.is_empty() {
            break;
        }
        if line[0] == b' ' || line[0] == b'\t' {
            continue;
        }
        if !header_name_line(line) {
            return false;
        }
    }
    true
}

pub fn detect(paths: &[Vec<u8>], stdin_is_tty: bool) -> Result<PatchFormat> {
    let _ = stdin_is_tty;
    let Some(first) = paths.first() else { return Ok(PatchFormat::Mbox) };
    if first == b"-" {
        return Ok(PatchFormat::Mbox);
    }
    if fs::metadata(path_of(first)).is_ok_and(|meta| meta.is_dir()) {
        return Ok(PatchFormat::Mbox);
    }
    let data = fs::read(path_of(first)).map_err(|error| fatal_open(first, &error))?;
    let mut lines = Lines::new(&data);
    let mut l1 = Vec::new();
    while let Some(line) = lines.read_line() {
        if !line.is_empty() {
            l1 = line.to_vec();
            break;
        }
    }
    if l1.starts_with(b"From ") || l1.starts_with(b"From: ") {
        return Ok(PatchFormat::Mbox);
    }
    if l1.starts_with(b"# This series applies on GIT commit") {
        return Ok(PatchFormat::StgitSeries);
    }
    if l1 == b"# HG changeset patch" {
        return Ok(PatchFormat::Hg);
    }
    let l2 = lines.read_line().unwrap_or(&[]);
    let l3 = lines.read_line().unwrap_or(&[]);
    if !l1.is_empty()
        && l2.is_empty()
        && (l3.starts_with(b"From:") || l3.starts_with(b"Author:") || l3.starts_with(b"Date:"))
    {
        return Ok(PatchFormat::Stgit);
    }
    if !l1.is_empty() && is_mail(&data) {
        return Ok(PatchFormat::Mbox);
    }
    Ok(PatchFormat::Unknown)
}

fn is_from_line(line: &[u8]) -> bool {
    if line.len() < 20 || !line.starts_with(b"From ") {
        return false;
    }
    let mut colon = line.len() as isize - 2;
    loop {
        if colon < 5 {
            return false;
        }
        colon -= 1;
        if line[colon as usize] == b':' {
            break;
        }
    }
    let c = colon as usize;
    let digit = |index: usize| line.get(index).is_some_and(u8::is_ascii_digit);
    if !(c >= 4 && digit(c - 4) && digit(c - 2) && digit(c - 1) && digit(c + 1) && digit(c + 2)) {
        return false;
    }
    let mut rest = &line[(c + 3).min(line.len())..];
    while rest.first().is_some_and(|&byte| is_space(byte)) {
        rest = &rest[1..];
    }
    let Some(year) = parse_decimal(rest).map(|(value, _)| value) else { return false };
    year > 90
}

fn is_gtfrom(line: &[u8]) -> bool {
    let min = b">From ".len();
    if line.len() < min {
        return false;
    }
    let ngt = line.iter().take_while(|&&byte| byte == b'>').count();
    ngt > 0 && line[ngt..].starts_with(b"From ")
}

fn strip_cr(line: &mut Vec<u8>) {
    if line.last() == Some(&b'\n') && line.len() > 1 && line[line.len() - 2] == b'\r' {
        line.truncate(line.len() - 2);
        line.push(b'\n');
    }
}

/// One message of a mbox: writes the lines starting at `at`, consuming through the line before
/// the next message. Returns true when the input ended inside this message.
fn split_one(
    lines: &[&[u8]],
    at: &mut usize,
    dir: &Path,
    name: &str,
    allow_bare: bool,
    keep_cr: bool,
    mboxrd: bool,
) -> Result<bool> {
    let first = lines[*at];
    let is_bare = !is_from_line(first);
    if is_bare && !allow_bare {
        return Err(Error::Failed { message: b"corrupt mailbox".to_vec(), status: 1 });
    }
    let target = dir.join(name);
    let mut file = fs::File::create(&target).map_err(|error| Error::io("cannot write output", &target, &error))?;
    let mut current = first.to_vec();
    *at += 1;
    loop {
        if !keep_cr {
            strip_cr(&mut current);
        }
        if mboxrd && is_gtfrom(&current) {
            current.remove(0);
        }
        file.write_all(&current).map_err(|error| Error::io("cannot write output", &target, &error))?;
        if *at >= lines.len() {
            return Ok(true);
        }
        if !is_bare && is_from_line(lines[*at]) {
            return Ok(false);
        }
        current = lines[*at].to_vec();
        *at += 1;
    }
}

fn line_slices(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let end = rest.iter().position(|&byte| byte == b'\n').map_or(rest.len(), |at| at + 1);
        lines.push(&rest[..end]);
        rest = &rest[end..];
    }
    lines
}

fn message_name(prec: usize, number: usize) -> String {
    format!("{:0width$}", number, width = prec)
}

fn split_mbox_data(
    data: &[u8],
    dir: &Path,
    prec: usize,
    skip: &mut usize,
    allow_bare: bool,
    keep_cr: bool,
    mboxrd: bool,
    empty_is_ok: bool,
    display: &[u8],
) -> Result<()> {
    let Some(start) = data.iter().position(|&byte| !is_space(byte)) else {
        if empty_is_ok {
            return Ok(());
        }
        return Err(Error::Failed {
            message: [b"empty mbox: '", display, b"'"].concat(),
            status: 1,
        });
    };
    let lines = line_slices(&data[start..]);
    let mut at = 0usize;
    while at < lines.len() {
        *skip += 1;
        let name = message_name(prec, *skip);
        split_one(&lines, &mut at, dir, &name, allow_bare, keep_cr, mboxrd)?;
    }
    Ok(())
}

fn maildir_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let start_a = i;
            let start_b = j;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let na = parse_decimal(&a[start_a..i]).map_or(0, |(value, _)| value);
            let nb = parse_decimal(&b[start_b..j]).map_or(0, |(value, _)| value);
            if na != nb {
                return na.cmp(&nb);
            }
        } else {
            if a[i] != b[j] {
                return a[i].cmp(&b[j]);
            }
            i += 1;
            j += 1;
        }
    }
    (a.len() - i).cmp(&(b.len() - j))
}

fn split_maildir(
    root: &Path,
    dir: &Path,
    prec: usize,
    skip: &mut usize,
    keep_cr: bool,
) -> Result<()> {
    let mut names: Vec<Vec<u8>> = Vec::new();
    for sub in ["cur", "new"] {
        let subdir = root.join(sub);
        let entries = match fs::read_dir(&subdir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(Error::Failed {
                    message: format!("cannot opendir {}: {}", subdir.display(), errno_text(&error)).into_bytes(),
                    status: 1,
                });
            }
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let bytes = name.as_bytes();
            if bytes.first() == Some(&b'.') {
                continue;
            }
            let mut joined = sub.as_bytes().to_vec();
            joined.push(b'/');
            joined.extend_from_slice(bytes);
            names.push(joined);
        }
    }
    names.sort_by(|a, b| maildir_cmp(a, b));
    for name in names {
        let file = root.join(OsStr::from_bytes(&name));
        let data = fs::read(&file).map_err(|error| {
            let mut message = b"cannot open mail ".to_vec();
            message.extend_from_slice(file.as_os_str().as_bytes());
            message.push(b':');
            message.push(b' ');
            message.extend_from_slice(errno_text(&error).as_bytes());
            Error::Failed { message, status: 1 }
        })?;
        *skip += 1;
        let target = dir.join(message_name(prec, *skip));
        let mut out = fs::File::create(&target)
            .map_err(|error| Error::io("could not open", &target, &error))?;
        let lines = line_slices(&data);
        if lines.is_empty() {
            continue;
        }
        let is_bare = !is_from_line(lines[0]);
        for (at, line) in lines.iter().enumerate() {
            if at > 0 && !is_bare && is_from_line(line) {
                break;
            }
            let mut copy = line.to_vec();
            if !keep_cr {
                strip_cr(&mut copy);
            }
            out.write_all(&copy)
                .map_err(|error| Error::io("cannot write output", &target, &error))?;
        }
    }
    Ok(())
}

fn next_lf<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    if rest.is_empty() {
        return None;
    }
    let end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
    let line = &rest[..end];
    *rest = if end < rest.len() { &rest[end + 1..] } else { &[] };
    Some(line)
}

fn all_space(text: &[u8]) -> bool {
    text.iter().all(|&byte| is_space(byte))
}

fn stgit_patch_to_mail(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = input;
    let mut subject_printed = false;
    while let Some(line) = next_lf(&mut rest) {
        if all_space(line) {
            continue;
        }
        if let Some(value) = line.strip_prefix(b"Author:") {
            out.extend_from_slice(b"From:");
            out.extend_from_slice(value);
            out.push(b'\n');
        } else if line.starts_with(b"From") || line.starts_with(b"Date") {
            out.extend_from_slice(line);
            out.push(b'\n');
        } else if !subject_printed {
            out.extend_from_slice(b"Subject: ");
            out.extend_from_slice(line);
            out.push(b'\n');
            subject_printed = true;
        } else {
            out.push(b'\n');
            out.extend_from_slice(line);
            out.push(b'\n');
            break;
        }
    }
    out.extend_from_slice(rest);
    Ok(out)
}

fn parse_decimal(text: &[u8]) -> Option<(i64, &[u8])> {
    let len = text.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if len == 0 {
        return None;
    }
    let mut value: i64 = 0;
    for &byte in &text[..len] {
        value = value.saturating_mul(10).saturating_add(i64::from(byte - b'0'));
    }
    Some((value, &text[len..]))
}

fn hg_patch_to_mail(input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = input;
    while let Some(line) = next_lf(&mut rest) {
        if let Some(value) = line.strip_prefix(b"# User ") {
            out.extend_from_slice(b"From: ");
            out.extend_from_slice(value);
            out.push(b'\n');
        } else if let Some(value) = line.strip_prefix(b"# Date ") {
            let Some((timestamp, after)) = parse_decimal(value) else {
                return Err(Error::Failed { message: b"invalid timestamp".to_vec(), status: 1 });
            };
            let Some(after) = after.strip_prefix(b" ") else {
                return Err(Error::Failed { message: b"invalid Date line".to_vec(), status: 1 });
            };
            let (negative, digits) = match after.first() {
                Some(b'-') => (true, &after[1..]),
                Some(b'+') => (false, &after[1..]),
                _ => (false, after),
            };
            let Some((magnitude, tail)) = parse_decimal(digits) else {
                return Err(Error::Failed { message: b"invalid timezone offset".to_vec(), status: 1 });
            };
            if !tail.is_empty() {
                return Err(Error::Failed { message: b"invalid Date line".to_vec(), status: 1 });
            }
            let tz = if negative { -magnitude } else { magnitude };
            let mut tz2 = magnitude / 3600 * 100 + magnitude % 3600 / 60;
            if tz > 0 {
                tz2 = -tz2;
            }
            out.extend_from_slice(b"Date: ");
            out.extend_from_slice(date::show_rfc2822(timestamp, tz2 as i32).as_bytes());
            out.push(b'\n');
        } else if line.starts_with(b"# ") {
            continue;
        } else {
            out.push(b'\n');
            out.extend_from_slice(line);
            out.push(b'\n');
            break;
        }
    }
    out.extend_from_slice(rest);
    Ok(out)
}

fn split_conv(
    convert: fn(&[u8]) -> Result<Vec<u8>>,
    dir: &Path,
    prec: usize,
    paths: &[Vec<u8>],
    stdin: &mut dyn Read,
) -> Result<i32> {
    let stdin_only = [b"-".to_vec()];
    let inputs: &[Vec<u8>] = if paths.is_empty() { &stdin_only } else { paths };
    let mut count = 0i32;
    for path in inputs {
        let data = if path == b"-" {
            let mut data = Vec::new();
            stdin
                .read_to_end(&mut data)
                .map_err(|error| Error::fatal(format!("could not read stdin: {}", errno_text(&error))))?;
            data
        } else {
            fs::read(path_of(path)).map_err(|error| fatal_open(path, &error))?
        };
        let converted = convert(&data).map_err(|error| {
            let mut text = b"could not parse patch '".to_vec();
            text.extend_from_slice(path);
            text.push(b'\'');
            let _ = error;
            Error::Failed { message: text, status: 1 }
        })?;
        count += 1;
        let name = message_name(prec, count as usize);
        let target = dir.join(&name);
        fs::write(&target, converted).map_err(|error| Error::io("could not open", &target, &error))?;
    }
    Ok(count)
}

fn stgit_series(
    dir: &Path,
    prec: usize,
    paths: &[Vec<u8>],
    stdin: &mut dyn Read,
) -> Result<i32> {
    if paths.len() != 1 {
        return Err(Error::Failed {
            message: b"Only one StGIT patch series can be applied at once".to_vec(),
            status: 1,
        });
    }
    let series = path_of(&paths[0]);
    let data = fs::read(series).map_err(|error| fatal_open(&paths[0], &error))?;
    let base = series.parent().map(|path| path.to_path_buf()).unwrap_or_default();
    let mut patches: Vec<Vec<u8>> = Vec::new();
    let mut lines = Lines::new(&data);
    while let Some(line) = lines.read_line() {
        if line.first() == Some(&b'#') {
            continue;
        }
        let mut joined = base.as_os_str().as_bytes().to_vec();
        if !joined.is_empty() {
            joined.push(b'/');
        }
        joined.extend_from_slice(line);
        patches.push(joined);
    }
    split_conv(stgit_patch_to_mail, dir, prec, &patches, stdin)
}

pub fn split_mail(
    format: PatchFormat,
    dir: &Path,
    prec: usize,
    keep_cr: bool,
    paths: &[Vec<u8>],
    stdin: &mut dyn Read,
) -> Result<i32> {
    let mboxrd = format == PatchFormat::Mboxrd;
    match format {
        PatchFormat::Mbox | PatchFormat::Mboxrd => {
            let stdin_only = [b"-".to_vec()];
            let inputs: &[Vec<u8>] = if paths.is_empty() { &stdin_only } else { paths };
            let mut skip = 0usize;
            for path in inputs {
                if path == b"-" {
                    let mut data = Vec::new();
                    stdin.read_to_end(&mut data).map_err(|error| {
                        Error::fatal(format!("could not read stdin: {}", errno_text(&error)))
                    })?;
                    split_mbox_data(&data, dir, prec, &mut skip, true, keep_cr, mboxrd, true, path)?;
                    continue;
                }
                let target = path_of(path);
                let meta = fs::metadata(target).map_err(|error| {
                    let mut message = b"cannot stat ".to_vec();
                    message.extend_from_slice(path);
                    let _ = error;
                    Error::Failed { message, status: 1 }
                })?;
                if meta.is_dir() {
                    split_maildir(target, dir, prec, &mut skip, keep_cr)?;
                    continue;
                }
                let data = fs::read(target).map_err(|error| fatal_open(path, &error))?;
                split_mbox_data(&data, dir, prec, &mut skip, true, keep_cr, mboxrd, false, path)?;
            }
            Ok(skip as i32)
        }
        PatchFormat::Stgit => split_conv(stgit_patch_to_mail, dir, prec, paths, stdin),
        PatchFormat::StgitSeries => stgit_series(dir, prec, paths, stdin),
        PatchFormat::Hg => split_conv(hg_patch_to_mail, dir, prec, paths, stdin),
        PatchFormat::Unknown => Err(Error::Fatal(b"invalid patch format".to_vec())),
    }
}

/// Whether a message declares `Content-Type: ...; format=flowed`.
pub fn is_format_flowed(input: &[u8]) -> bool {
    let mut header: Option<Vec<u8>> = None;
    let mut content_type: Option<Vec<u8>> = None;
    for line in Lines::new(input) {
        if line.is_empty() {
            break;
        }
        if line[0] == b' ' || line[0] == b'\t' {
            if let Some(value) = header.as_mut() {
                value.extend_from_slice(line);
            }
            continue;
        }
        if let Some(value) = header.take()
            && value.len() >= 13
            && value[..13].eq_ignore_ascii_case(b"content-type:")
        {
            content_type = Some(value[13..].to_vec());
        }
        header = Some(line.to_vec());
    }
    if let Some(value) = header.take()
        && value.len() >= 13
        && value[..13].eq_ignore_ascii_case(b"content-type:")
    {
        content_type = Some(value[13..].to_vec());
    }
    let Some(value) = content_type else { return false };
    let mut rest = &value[..];
    while let Some(at) = find_ignore_case(rest, b"format=") {
        let after = &rest[at + 7..];
        let start = after.iter().position(|&byte| !is_space(byte)).map_or(after.len(), |at| at);
        let after = &after[start..];
        let (text, tail) = if after.first() == Some(&b'"') {
            let end = after[1..].iter().position(|&byte| byte == b'"').map_or(after.len() - 1, |at| at);
            (&after[1..1 + end], after.get(1 + end + 1..).unwrap_or(&[]))
        } else {
            let end = after.iter().position(|&byte| byte == b';' || is_space(byte)).unwrap_or(after.len());
            (&after[..end], &after[end..])
        };
        if text.eq_ignore_ascii_case(b"flowed") {
            return true;
        }
        rest = tail;
    }
    false
}

fn find_ignore_case(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_lines_need_a_date() {
        assert!(is_from_line(b"From abc Mon Sep 17 00:00:00 2001\n"));
        assert!(is_from_line(b"From foo@example.com Fri May 23 10:43:49 2008\n"));
        assert!(!is_from_line(b"From \n"));
        assert!(!is_from_line(b"From abc Mon Sep\n"));
    }

    #[test]
    fn header_blocks_and_flowed_attributes() {
        assert!(is_mail(b"From: A <a@e>\nSubject: x\n\nbody\n"));
        assert!(!is_mail(b"From: A <a@e>\nnot a header\n\n"));
        assert!(is_format_flowed(b"Content-Type: text/plain; format=flowed\n\nbody\n"));
        assert!(!is_format_flowed(b"Content-Type: text/plain\n\nbody\n"));
    }

    #[test]
    fn stgit_and_hg_patches_become_mail() {
        let stgit = b"second\n\nFrom: A <a@e>\nDate: 1 +0000\n\nbody\n---\npatch\n";
        assert_eq!(
            stgit_patch_to_mail(stgit).unwrap(),
            b"Subject: second\nFrom: A <a@e>\nDate: 1 +0000\n\nbody\n---\npatch\n".to_vec()
        );
        let hg = b"# HG changeset patch\n# User A <a@e>\n# Date 1112912053 25200\n# Node ID x\n\nbody\n";
        let converted = hg_patch_to_mail(hg).unwrap();
        assert!(converted.starts_with(b"From: A <a@e>\nDate: "));
        assert!(converted.ends_with(b"\nbody\n"));
    }
}
