//! `git mailsplit`: split a mbox or Maildir into numbered message files.
//!
//! Ported from upstream Git `builtin/mailsplit.c`.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, IsTerminal as _, Read, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use xgit_core::error::errno_text;
use xgit_core::number;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options;

const USAGE: &str =
    "git mailsplit [-d<prec>] [-f<n>] [-b] [--keep-cr] -o<directory> [(<mbox>|<Maildir>)...]";

struct Settings<'a> {
    dir: &'a [u8],
    nr_prec: i32,
    allow_bare: bool,
    keep_cr: bool,
    mboxrd: bool,
}

/// Whether `split_mbox` or `split_maildir` produced a count or reported an error and asked
/// the caller to add its own error line.
enum Outcome {
    Count(i32),
    Failed,
}

/// Bytes of one input stream, read in lines with the semantics of `strbuf_getwholeline`.
struct Input {
    reader: BufReader<Box<dyn Read>>,
    terminal: bool,
    pushback: Option<u8>,
    eof: bool,
}

impl Input {
    fn new(reader: Box<dyn Read>, terminal: bool) -> Self {
        Self { reader: BufReader::new(reader), terminal, pushback: None, eof: false }
    }

    fn is_terminal(&self) -> bool {
        self.terminal
    }

    /// Upstream `fgetc`.
    fn getc(&mut self) -> Option<u8> {
        if let Some(byte) = self.pushback.take() {
            return Some(byte);
        }
        if self.eof {
            return None;
        }
        let mut byte = [0u8; 1];
        match self.reader.read(&mut byte) {
            Ok(0) | Err(_) => {
                self.eof = true;
                None
            }
            Ok(_) => Some(byte[0]),
        }
    }

    /// Upstream `ungetc`, which also clears the end-of-file indicator.
    fn ungetc(&mut self, byte: u8) {
        self.pushback = Some(byte);
        self.eof = false;
    }

    /// Upstream `strbuf_getwholeline(..., '\n')`: `None` is EOF, `Some` includes the newline
    /// when the line has one.
    fn get_whole_line(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.eof {
            return Ok(None);
        }
        let mut line = Vec::new();
        loop {
            if let Some(byte) = self.pushback.take() {
                line.push(byte);
                if byte == b'\n' {
                    return Ok(Some(line));
                }
                continue;
            }
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                self.eof = true;
                return if line.is_empty() { Ok(None) } else { Ok(Some(line)) };
            }
            if let Some(end) = available.iter().position(|&byte| byte == b'\n') {
                line.extend_from_slice(&available[..=end]);
                self.reader.consume(end + 1);
                return Ok(Some(line));
            }
            let len = available.len();
            line.extend_from_slice(available);
            self.reader.consume(len);
        }
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    options::usage_if_asked(arguments, USAGE)?;

    let mut nr_prec: i32 = 4;
    let mut nr: i32 = 0;
    let mut allow_bare = false;
    let mut keep_cr = false;
    let mut mboxrd = false;
    let mut dir_option: Option<&[u8]> = None;

    let mut at = 0usize;
    while at < arguments.len() {
        let bytes = arguments[at].as_bytes();
        if bytes.first() != Some(&b'-') {
            break;
        }
        let second = bytes.get(1).copied().unwrap_or(0);
        if second == b'd' {
            nr_prec = leading_number(&bytes[2..]);
            if !(3..10).contains(&nr_prec) {
                return Err(options::usage(USAGE));
            }
        } else if second == b'f' {
            nr = leading_number(&bytes[2..]);
        } else if second == b'b' && bytes.len() == 2 {
            allow_bare = true;
        } else if bytes == b"--keep-cr" {
            keep_cr = true;
        } else if second == b'o' && bytes.len() >= 3 {
            dir_option = Some(&bytes[2..]);
        } else if bytes == b"--mboxrd" {
            mboxrd = true;
        } else if bytes == b"--" {
            at += 1;
            break;
        } else {
            return Err(Error::fatal(concat(&[b"unknown option: ", bytes])));
        }
        at += 1;
    }

    let remaining = &arguments[at..];
    let mut stdin_only = [OsString::from("-")];
    let inputs: &[OsString];
    let dir: &[u8];
    match dir_option {
        None => match remaining.len() {
            1 => {
                dir = remaining[0].as_bytes();
                inputs = &stdin_only[..];
            }
            2 => {
                stdin_only[0] = remaining[0].clone();
                dir = remaining[1].as_bytes();
                inputs = &stdin_only[..];
            }
            _ => return Err(options::usage(USAGE)),
        },
        Some(value) => {
            dir = value;
            inputs = if remaining.is_empty() { &stdin_only[..] } else { remaining };
        }
    }

    let settings = Settings { dir, nr_prec, allow_bare, keep_cr, mboxrd };
    let mut num: i32 = 0;
    let mut stdin_input: Option<Input> = None;

    for argument in inputs {
        let bytes = argument.as_bytes();
        let ret = if bytes == b"-" {
            let input = stdin_input.get_or_insert_with(|| {
                Input::new(Box::new(io::stdin()), io::stdin().is_terminal())
            });
            match split_mbox(input, true, bytes, &settings, nr)? {
                Outcome::Count(ret) => ret,
                Outcome::Failed => return Err(Error::failed("cannot split patches from stdin")),
            }
        } else {
            let path = Path::new(OsStr::from_bytes(bytes));
            let metadata = match fs::metadata(path) {
                Ok(metadata) => metadata,
                Err(error) => {
                    return Err(Error::failed(concat(&[
                        b"cannot stat ",
                        bytes,
                        b": ",
                        errno_text(&error).as_bytes(),
                    ])));
                }
            };
            let outcome = if metadata.is_dir() {
                split_maildir(bytes, &settings, nr)?
            } else {
                let file = match File::open(path) {
                    Ok(file) => file,
                    Err(error) => {
                        print_error(&concat(&[
                            b"cannot open mbox ",
                            bytes,
                            b": ",
                            errno_text(&error).as_bytes(),
                        ]));
                        return Err(Error::failed(concat(&[b"cannot split patches from ", bytes])));
                    }
                };
                let terminal = file.is_terminal();
                let mut input = Input::new(Box::new(file), terminal);
                split_mbox(&mut input, false, bytes, &settings, nr)?
            };
            match outcome {
                Outcome::Count(ret) => ret,
                Outcome::Failed => {
                    return Err(Error::failed(concat(&[b"cannot split patches from ", bytes])));
                }
            }
        };
        num = num.wrapping_add(ret.wrapping_sub(nr));
        nr = ret;
    }

    let count = format!("{num}\n");
    context.write(count.as_bytes())?;
    Ok(0)
}

fn leading_number(text: &[u8]) -> i32 {
    number::leading_decimal(text).map_or(0, |(value, _)| value as i32)
}

fn split_mbox(
    input: &mut Input,
    is_stdin: bool,
    file: &[u8],
    settings: &Settings<'_>,
    skip_start: i32,
) -> Result<Outcome> {
    if input.is_terminal() {
        print_stderr(b"warning: reading patches from stdin/tty...\n");
    }

    let mut skip = skip_start;
    loop {
        match input.getc() {
            Some(byte) if is_space(byte) => {}
            Some(byte) => {
                input.ungetc(byte);
                break;
            }
            None => {
                if is_stdin {
                    return Ok(Outcome::Count(skip));
                }
                print_error(&concat(&[b"empty mbox: '", file, b"'"]));
                return Ok(Outcome::Failed);
            }
        }
    }

    let mut buf = Vec::new();
    let mut file_done = false;
    match input.get_whole_line() {
        Ok(Some(line)) => buf = line,
        Ok(None) | Err(_) => {
            if !is_stdin {
                print_error(&concat(&[b"cannot read mbox ", file]));
                return Ok(Outcome::Failed);
            }
            file_done = true;
        }
    }

    while !file_done {
        skip = skip.wrapping_add(1);
        let name = format!("{:0width$}", skip, width = settings.nr_prec as usize);
        let path = join_bytes(settings.dir, name.as_bytes());
        file_done = split_one(input, &mut buf, &path, settings, settings.allow_bare)?;
    }
    Ok(Outcome::Count(skip))
}

fn split_one(
    input: &mut Input,
    buf: &mut Vec<u8>,
    path: &Path,
    settings: &Settings<'_>,
    allow_bare: bool,
) -> Result<bool> {
    let is_bare = !is_from_line(buf);
    if is_bare && !allow_bare {
        print_stderr(b"corrupt mailbox\n");
        return Err(Error::Status(1));
    }
    let mut output = create_exclusive(path)?;

    loop {
        if !settings.keep_cr
            && buf.len() > 1
            && buf[buf.len() - 1] == b'\n'
            && buf[buf.len() - 2] == b'\r'
        {
            buf.truncate(buf.len() - 2);
            buf.push(b'\n');
        }
        if settings.mboxrd && is_gtfrom(buf) {
            buf.remove(0);
        }
        output.write_all(buf).map_err(|error| {
            Error::fatal(concat(&[b"cannot write output: ", errno_text(&error).as_bytes()]))
        })?;
        match input.get_whole_line() {
            Ok(Some(line)) => *buf = line,
            Ok(None) => {
                buf.clear();
                return Ok(true);
            }
            Err(error) => {
                return Err(Error::fatal(concat(&[
                    b"cannot read mbox: ",
                    errno_text(&error).as_bytes(),
                ])));
            }
        }
        if !is_bare && is_from_line(buf) {
            return Ok(false);
        }
    }
}

fn create_exclusive(path: &Path) -> Result<File> {
    loop {
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(file) => return Ok(file),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(Error::io("unable to create", path, &error)),
        }
    }
}

fn split_maildir(maildir: &[u8], settings: &Settings<'_>, skip_start: i32) -> Result<Outcome> {
    let mut list: Vec<Vec<u8>> = Vec::new();
    if !populate_maildir_list(&mut list, maildir) {
        return Ok(Outcome::Failed);
    }

    let mut skip = skip_start;
    for item in list {
        let path = join_bytes(maildir, &item);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) => {
                print_error(&concat(&[
                    b"cannot open mail ",
                    path.as_os_str().as_bytes(),
                    b": ",
                    errno_text(&error).as_bytes(),
                ]));
                return Ok(Outcome::Failed);
            }
        };
        let terminal = file.is_terminal();
        let mut input = Input::new(Box::new(file), terminal);
        let mut buf = match input.get_whole_line() {
            Ok(Some(line)) => line,
            Ok(None) => {
                print_error(&concat(&[
                    b"cannot read mail ",
                    path.as_os_str().as_bytes(),
                    b": Success",
                ]));
                return Ok(Outcome::Failed);
            }
            Err(error) => {
                print_error(&concat(&[
                    b"cannot read mail ",
                    path.as_os_str().as_bytes(),
                    b": ",
                    errno_text(&error).as_bytes(),
                ]));
                return Ok(Outcome::Failed);
            }
        };
        skip = skip.wrapping_add(1);
        let name = format!("{:0width$}", skip, width = settings.nr_prec as usize);
        let output = join_bytes(settings.dir, name.as_bytes());
        split_one(&mut input, &mut buf, &output, settings, true)?;
    }
    Ok(Outcome::Count(skip))
}

fn populate_maildir_list(list: &mut Vec<Vec<u8>>, path: &[u8]) -> bool {
    for sub in [&b"cur"[..], &b"new"[..]] {
        let mut directory = path.to_vec();
        directory.push(b'/');
        directory.extend_from_slice(sub);
        let dir_path = Path::new(OsStr::from_bytes(&directory));
        let entries = match fs::read_dir(dir_path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                print_error(&concat(&[
                    b"cannot opendir ",
                    &directory,
                    b": ",
                    errno_text(&error).as_bytes(),
                ]));
                return false;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else { break };
            let name = entry.file_name();
            let name = name.as_bytes();
            if name.first() == Some(&b'.') {
                continue;
            }
            let mut relative = sub.to_vec();
            relative.push(b'/');
            relative.extend_from_slice(name);
            insert_sorted(list, relative);
        }
    }
    true
}

/// Upstream `string_list_insert` under `maildir_filename_cmp`.
fn insert_sorted(list: &mut Vec<Vec<u8>>, item: Vec<u8>) {
    let mut left = 0;
    let mut right = list.len();
    while left < right {
        let middle = left + (right - left) / 2;
        match maildir_filename_cmp(&item, &list[middle]) {
            std::cmp::Ordering::Less => right = middle,
            std::cmp::Ordering::Greater => left = middle + 1,
            std::cmp::Ordering::Equal => return,
        }
    }
    list.insert(left, item);
}

fn maildir_filename_cmp(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let mut i = 0;
    let mut j = 0;
    while i < a.len() && j < b.len() {
        if a[i].is_ascii_digit() && b[j].is_ascii_digit() {
            let (na, la) = number::leading_decimal(&a[i..]).unwrap_or((0, 0));
            let (nb, lb) = number::leading_decimal(&b[j..]).unwrap_or((0, 0));
            i += la;
            j += lb;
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
    let ac = a.get(i).copied().unwrap_or(0);
    let bc = b.get(j).copied().unwrap_or(0);
    ac.cmp(&bc)
}

fn is_from_line(line: &[u8]) -> bool {
    let len = line.len();
    if len < 20 || !line.starts_with(b"From ") {
        return false;
    }
    let mut colon = len - 2;
    loop {
        if colon < 5 {
            return false;
        }
        colon -= 1;
        if line[colon] == b':' {
            break;
        }
    }
    let digit = |index: usize| line[index].is_ascii_digit();
    if !digit(colon - 4)
        || !digit(colon - 2)
        || !digit(colon - 1)
        || !digit(colon + 1)
        || !digit(colon + 2)
    {
        return false;
    }
    let year = number::leading_decimal(&line[colon + 3..]).map_or(0, |(value, _)| value);
    year > 90
}

fn is_gtfrom(buf: &[u8]) -> bool {
    if buf.len() < 6 {
        return false;
    }
    let ngt = buf.iter().take_while(|&&byte| byte == b'>').count();
    ngt > 0 && buf[ngt..].starts_with(b"From ")
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn join_bytes(dir: &[u8], name: &[u8]) -> PathBuf {
    let mut bytes = dir.to_vec();
    bytes.push(b'/');
    bytes.extend_from_slice(name);
    PathBuf::from(OsString::from_vec(bytes))
}

fn concat(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

fn print_stderr(bytes: &[u8]) {
    let _ = io::stderr().lock().write_all(bytes);
}

fn print_error(message: &[u8]) {
    let mut line = b"error: ".to_vec();
    line.extend_from_slice(message);
    line.push(b'\n');
    print_stderr(&line);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_lines_need_a_plausible_date() {
        assert!(is_from_line(b"From 38be10072e45dd6b08ce40851e3fca60a31a340b Mon Sep 17 00:00:00 2001\n"));
        assert!(is_from_line(b"From nobody Mon Sep 17 00:00:00 2001\r\n"));
        assert!(is_from_line(b"From nobody Mon Sep 17 00:00:00 1990\n"));
        assert!(!is_from_line(b"From nobody Mon Sep 17 00:00:00 90\n"));
        assert!(!is_from_line(b"From nobody Mon Sep 17 00:0x:00 2001\n"));
        assert!(!is_from_line(b"From: nobody Mon Sep 17 00:00:00 2001\n"));
        assert!(!is_from_line(b"From 00:00:00 2001\n"));
    }

    #[test]
    fn maildir_names_sort_numbers_numerically() {
        let ordered = ["cur/1", "cur/2", "cur/10", "cur/09", "new/1"];
        let mut list = Vec::new();
        for name in ordered {
            insert_sorted(&mut list, name.as_bytes().to_vec());
        }
        assert_eq!(
            list,
            [
                b"cur/1".to_vec(),
                b"cur/2".to_vec(),
                b"cur/09".to_vec(),
                b"cur/10".to_vec(),
                b"new/1".to_vec()
            ]
        );
    }

    #[test]
    fn quoted_from_counts_as_quoted() {
        assert!(is_gtfrom(b">From x\n"));
        assert!(is_gtfrom(b">>From x\n"));
        assert!(!is_gtfrom(b"From x\n"));
        assert!(!is_gtfrom(b">From\n"));
    }
}
