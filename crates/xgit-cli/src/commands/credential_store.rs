//! `git credential-store`: keep credentials in a plaintext file.
//! Ported from upstream `builtin/credential-store.c`.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead as _, Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use xgit_core::config::{Config, xdg_config_home};
use xgit_core::credential::{self, Credential, OpType};
use xgit_core::error::{errno_text, message};
use xgit_core::lockfile::{Lock, LockOptions};
use xgit_core::odb::Notices;
use xgit_core::url::is_rfc3986_unreserved;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    File,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git credential-store [<options>] <action>"],
    options: &[Opt::new(Id::File, "", "file", "fetch and store credentials in <path>").takes("path")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut file = None;
    for event in &parsed.events {
        if event.id == Id::File {
            file = if event.negated { None } else { event.value.as_ref().map(PathBuf::from) };
        }
    }
    if parsed.arguments.len() != 1 {
        return Err(SYNTAX.misuse(None));
    }
    let operation = parsed.arguments[0].as_bytes();

    let mut files = Vec::new();
    if let Some(path) = file {
        files.push(path);
    } else {
        if let Some(home) = context.environment.get("HOME") {
            let mut path = home.as_bytes().to_vec();
            path.extend_from_slice(b"/.git-credentials");
            files.push(PathBuf::from(OsString::from_vec(path)));
        }
        if let Some(path) = xdg_config_home(&context.environment, b"credentials") {
            files.push(path);
        }
    }
    if files.is_empty() {
        return Err(Error::fatal("unable to set up default path; use --file"));
    }

    let input = read_record()?;
    let notices = Notices::default();
    let mut credential = Credential::new();
    let outcome = (|| -> Result<()> {
        if !credential::read(&mut credential, &input, OpType::Helper, &notices)? {
            return Err(Error::fatal("unable to read credential"));
        }
        match operation {
            b"get" => {
                let mut output = Vec::new();
                lookup_credential(&files, &credential, &mut output)?;
                context.write(&output)
            }
            b"erase" => {
                let config = Config::load(&context.environment, None)?;
                remove_credential(&files, &credential, &config)
            }
            b"store" => {
                let config = Config::load(&context.environment, None)?;
                store_credential(&files, &credential, &config)
            }
            _ => Ok(()),
        }
    })();
    let _ = notices.write_to(&mut io::stderr().lock());
    outcome.map(|()| 0)
}

fn read_record() -> Result<Vec<u8>> {
    let mut input = Vec::new();
    let mut stdin = io::stdin().lock();
    loop {
        let start = input.len();
        stdin.read_until(b'\n', &mut input).map_err(|error| {
            Error::fatal(format!("could not read the credential input: {}", errno_text(&error)))
        })?;
        if matches!(&input[start..], b"" | b"\n" | b"\r\n") {
            break;
        }
    }
    Ok(input)
}

type MatchCallback<'a> = &'a mut dyn FnMut(&Credential) -> Result<()>;
type LineCallback<'a> = &'a mut dyn FnMut(&[u8]) -> Result<()>;

fn parse_credential_file<'a>(
    path: &Path,
    want: &Credential,
    match_password: bool,
    mut on_match: Option<MatchCallback<'a>>,
    mut on_other: Option<LineCallback<'a>>,
) -> Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error)
            if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied) =>
        {
            return Ok(false);
        }
        Err(error) => {
            return Err(Error::fatal(message([
                &"unable to open " as _,
                &path as _,
                &": " as _,
                &errno_text(&error) as _,
            ])));
        }
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|error| {
        Error::fatal(message([&"unable to read " as _, &path as _, &": " as _, &errno_text(&error) as _]))
    })?;
    let notices = Notices::default();
    let mut found = false;
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        let (line, next) = match rest.iter().position(|&byte| byte == b'\n') {
            Some(end) => (&rest[..end], &rest[end + 1..]),
            None => (rest, &[][..]),
        };
        rest = next;
        let mut entry = Credential::new();
        let usable = credential::from_url_gently(&mut entry, line, true, &notices)
            && entry.username.is_some()
            && entry.password.is_some()
            && credential::matches(want, &entry, match_password);
        if usable {
            found = true;
            if let Some(callback) = on_match.as_mut() {
                callback(&entry)?;
                break;
            }
        } else if let Some(callback) = on_other.as_mut() {
            callback(line)?;
        }
    }
    Ok(found)
}

fn write_line(lock: &mut Lock, line: &[u8]) -> Result<()> {
    lock.write_all(line)
        .and_then(|()| lock.write_all(b"\n"))
        .map_err(|error| Error::fatal(format!("unable to write credential store: {}", errno_text(&error))))
}

fn rewrite_credential_file(
    path: &Path,
    want: &Credential,
    extra: Option<&[u8]>,
    match_password: bool,
    config: &Config,
) -> Result<()> {
    let setting = |key: &str| -> Result<Option<i64>> {
        config.get(key).map(|entry| entry.small_integer()).transpose()
    };
    let timeout_ms = match setting("credentialstore.locktimeout")? {
        Some(timeout) => timeout,
        None => setting("credentialstore.locktimeoutms")?.unwrap_or(1000),
    };
    let timeout = if timeout_ms < 0 { None } else { Some(Duration::from_millis(timeout_ms as u64)) };
    let options = LockOptions { mode: 0o600, timeout, ..LockOptions::default() };
    let mut lock = Lock::try_acquire(path, options).map_err(|error| {
        Error::fatal(format!(
            "unable to get credential storage lock in {timeout_ms} ms: {}",
            errno_text(&error)
        ))
    })?;
    if let Some(line) = extra {
        write_line(&mut lock, line)?;
    }
    {
        let mut keep = |line: &[u8]| write_line(&mut lock, line);
        parse_credential_file(path, want, match_password, None, Some(&mut keep))?;
    }
    lock.commit().map_err(|error| {
        Error::fatal(format!("unable to write credential store: {}", errno_text(&error)))
    })
}

fn is_reserved_or_unreserved(ch: u8) -> bool {
    is_rfc3986_unreserved(ch)
        || matches!(
            ch,
            b'!' | b'*' | b'\'' | b'(' | b')' | b';' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b','
                | b'/' | b'?' | b'#' | b'[' | b']'
        )
}

fn encode_component(out: &mut Vec<u8>, value: &[u8], allowed: fn(u8) -> bool) {
    for &byte in value {
        if allowed(byte) {
            out.push(byte);
        } else {
            out.extend_from_slice(format!("%{byte:02x}").as_bytes());
        }
    }
}

fn store_credential_file(path: &Path, c: &Credential, config: &Config) -> Result<()> {
    let (Some(protocol), Some(username), Some(password)) = (&c.protocol, &c.username, &c.password) else {
        return Ok(());
    };
    let mut line = Vec::new();
    line.extend_from_slice(protocol);
    line.extend_from_slice(b"://");
    encode_component(&mut line, username, is_rfc3986_unreserved);
    line.push(b':');
    encode_component(&mut line, password, is_rfc3986_unreserved);
    line.push(b'@');
    if let Some(host) = &c.host {
        encode_component(&mut line, host, is_rfc3986_unreserved);
    }
    if let Some(part) = &c.path {
        line.push(b'/');
        encode_component(&mut line, part, is_reserved_or_unreserved);
    }
    rewrite_credential_file(path, c, Some(&line), false, config)
}

fn store_credential(files: &[PathBuf], c: &Credential, config: &Config) -> Result<()> {
    if c.protocol.is_none() || (c.host.is_none() && c.path.is_none()) || c.username.is_none() || c.password.is_none() {
        return Ok(());
    }
    for path in files {
        if path.exists() {
            return store_credential_file(path, c, config);
        }
    }
    if let Some(path) = files.first() {
        store_credential_file(path, c, config)?;
    }
    Ok(())
}

fn remove_credential(files: &[PathBuf], c: &Credential, config: &Config) -> Result<()> {
    if c.protocol.is_none() && c.host.is_none() && c.path.is_none() && c.username.is_none() {
        return Ok(());
    }
    for path in files {
        if path.exists() {
            rewrite_credential_file(path, c, None, true, config)?;
        }
    }
    Ok(())
}

fn lookup_credential(files: &[PathBuf], want: &Credential, output: &mut Vec<u8>) -> Result<()> {
    for path in files {
        let mut print = |entry: &Credential| -> Result<()> {
            if let Some(username) = &entry.username {
                output.extend_from_slice(b"username=");
                output.extend_from_slice(username);
                output.push(b'\n');
            }
            if let Some(password) = &entry.password {
                output.extend_from_slice(b"password=");
                output.extend_from_slice(password);
                output.push(b'\n');
            }
            Ok(())
        };
        if parse_credential_file(path, want, false, Some(&mut print), None)? {
            return Ok(());
        }
    }
    Ok(())
}
