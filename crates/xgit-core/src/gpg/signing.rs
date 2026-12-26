//! Choosing signing keys and producing signatures.
//!
//! Ported from upstream `gpg-interface.c` and `alias.c` (`split_cmdline`).

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::PathBuf;

use crate::config::{Config, Entry, Origin, Scope};
use crate::ctype;
use crate::environment::Environment;
use crate::ident::{self, IdentFlags, IdentSettings};
use crate::odb::Notices;
use crate::Error;
use crate::Result;

use super::openpgp;
use super::process::{capture, find};
use super::ssh;
use super::{Format, Settings};

/// Which key a signature uses. Upstream `signing_key` with
/// `SIGN_BUFFER_USE_DEFAULT_KEY`.
pub enum SigningKey<'a> {
    /// Sign with this key; an empty key is handed to the program as upstream does.
    Explicit(&'a [u8]),
    /// Sign with `user.signingkey`, the SSH default key command, or the committer identity.
    Default,
}

/// Signs `buffer` with the configured format, appending the signature to `signature`.
///
/// Returns `Ok(false)` after reporting why the signing program failed. Upstream
/// `sign_buffer`; returns true on success.
pub fn sign_buffer(
    buffer: &[u8],
    signature: &mut Vec<u8>,
    signing_key: SigningKey<'_>,
    settings: &Settings,
    environment: &Environment,
    config: &Config,
    notices: &Notices,
) -> Result<bool> {
    let default_key;
    let key: &[u8] = match signing_key {
        SigningKey::Default => {
            default_key = get_signing_key(settings, environment, config, notices)?;
            &default_key
        }
        SigningKey::Explicit(key) => key,
    };
    match settings.format() {
        Format::OpenPgp | Format::X509 => {
            Ok(openpgp::sign(buffer, signature, settings, environment, key, notices))
        }
        Format::Ssh => Ok(ssh::sign(buffer, signature, settings, environment, key, notices)),
    }
}

/// The key to sign with: `user.signingkey`, else the SSH default key command, else the
/// committer identity for OpenPGP. Upstream `get_signing_key`.
pub fn get_signing_key(
    settings: &Settings,
    environment: &Environment,
    config: &Config,
    notices: &Notices,
) -> Result<Vec<u8>> {
    if let Some(key) = settings.signing_key() {
        return Ok(key.to_vec());
    }
    if settings.format() == Format::Ssh {
        return default_ssh_signing_key(settings, environment, notices);
    }
    let ident_settings = IdentSettings::from_config(config)?;
    ident::committer_info(environment, &ident_settings, IdentFlags::STRICT.no_date())
        .map_err(ident::report_failure)
}

fn default_ssh_signing_key(
    settings: &Settings,
    environment: &Environment,
    notices: &Notices,
) -> Result<Vec<u8>> {
    let Some(command) = settings.ssh_default_key_command() else {
        return Err(Error::fatal(
            "either user.signingkey or gpg.ssh.defaultKeyCommand needs to be configured",
        ));
    };
    let arguments: Vec<OsString> = match split_cmdline(command) {
        Ok(words) => words.into_iter().map(OsString::from_vec).collect(),
        Err(problem) => {
            return Err(Error::fatal(crate::error::message([
                &"malformed build-time gpg.ssh.defaultKeyCommand: " as _,
                &problem.as_bytes() as _,
            ])));
        }
    };
    let out = capture(environment, arguments, None, notices);
    if out.status == 0 {
        let first = out.stdout.split(|&byte| byte == b'\n').next().unwrap_or_default().to_vec();
        if is_literal_ssh_key(&first).is_some() {
            return Ok(first);
        }
        let mut text = b"gpg.ssh.defaultKeyCommand succeeded but returned no keys: ".to_vec();
        text.extend_from_slice(&out.stderr);
        text.push(b' ');
        text.extend_from_slice(&out.stdout);
        notices.warning(text);
    } else {
        let mut text = b"gpg.ssh.defaultKeyCommand failed: ".to_vec();
        text.extend_from_slice(&out.stderr);
        text.push(b' ');
        text.extend_from_slice(&out.stdout);
        notices.warning(text);
    }
    Ok(Vec::new())
}

/// A fingerprint or key id for the configured signing key. Upstream `get_signing_key_id`.
pub fn get_signing_key_id(
    settings: &Settings,
    environment: &Environment,
    config: &Config,
    notices: &Notices,
) -> Result<Vec<u8>> {
    let signing_key = get_signing_key(settings, environment, config, notices)?;
    if settings.format() != Format::Ssh {
        return Ok(signing_key);
    }
    get_ssh_key_fingerprint(&signing_key, environment, notices)
}

fn get_ssh_key_fingerprint(
    signing_key: &[u8],
    environment: &Environment,
    notices: &Notices,
) -> Result<Vec<u8>> {
    let literal = is_literal_ssh_key(signing_key);
    let arguments = match literal {
        Some(_) => vec![
            OsString::from("ssh-keygen"),
            "-lf".into(),
            "-".into(),
        ],
        None => vec![
            OsString::from("ssh-keygen"),
            "-lf".into(),
            OsString::from_vec(signing_key.to_vec()),
        ],
    };
    let out = capture(environment, arguments, literal, notices);
    if out.status != 0 {
        return Err(Error::fatal(crate::error::message([
            &"failed to get the ssh fingerprint for key '" as _,
            &signing_key as _,
            &"'" as _,
        ])));
    }
    let line = out.stdout.split(|&byte| byte == b'\n').next().unwrap_or_default();
    let first = find(line, b" ").ok_or_else(|| {
        Error::fatal(crate::error::message([
            &"failed to get the ssh fingerprint for key " as _,
            &signing_key as _,
        ]))
    })?;
    let rest = &line[first + 1..];
    let second = find(rest, b" ").ok_or_else(|| {
        Error::fatal(crate::error::message([
            &"failed to get the ssh fingerprint for key " as _,
            &signing_key as _,
        ]))
    })?;
    Ok(rest[..second].to_vec())
}

/// The literal key inside a `key::...` value, or the whole value when it starts `ssh-`.
pub(crate) fn is_literal_ssh_key(value: &[u8]) -> Option<&[u8]> {
    if let Some(key) = value.strip_prefix(b"key::") {
        Some(key)
    } else if value.starts_with(b"ssh-") {
        Some(value)
    } else {
        None
    }
}

/// Expands a configured path with `~` and `%(prefix)/`, as upstream `interpolate_path`.
pub(crate) fn expand_setting_path(
    environment: &Environment,
    value: &[u8],
) -> Result<Option<PathBuf>> {
    let entry = Entry {
        key: b"gpg.ssh.signingkey".to_vec(),
        value: Some(value.to_vec()),
        scope: Scope::Command,
        origin: Origin::CommandLine,
    };
    entry.path(environment)
}

/// Splits a command line the way upstream `split_cmdline` does.
fn split_cmdline(line: &[u8]) -> std::result::Result<Vec<Vec<u8>>, &'static str> {
    let mut buffer = line.to_vec();
    buffer.push(0);
    let mut starts = vec![0usize];
    let mut quoted: Option<u8> = None;
    let (mut src, mut dst) = (0usize, 0usize);
    while buffer[src] != 0 {
        let c = buffer[src];
        if quoted.is_none() && ctype::is_space(c) {
            buffer[dst] = 0;
            dst += 1;
            src += 1;
            while buffer[src] != 0 && ctype::is_space(buffer[src]) {
                src += 1;
            }
            starts.push(dst);
        } else if quoted.is_none() && (c == b'\'' || c == b'"') {
            quoted = Some(c);
            src += 1;
        } else if Some(c) == quoted {
            quoted = None;
            src += 1;
        } else {
            let mut byte = c;
            if byte == b'\\' && quoted != Some(b'\'') {
                src += 1;
                byte = buffer[src];
                if byte == 0 {
                    return Err("cmdline ends with \\");
                }
            }
            buffer[dst] = byte;
            dst += 1;
            src += 1;
        }
    }
    buffer[dst] = 0;
    if quoted.is_some() {
        return Err("unclosed quote");
    }
    let words = starts
        .into_iter()
        .map(|start| {
            let end = buffer[start..].iter().position(|&byte| byte == 0).unwrap_or(0);
            buffer[start..start + end].to_vec()
        })
        .collect();
    Ok(words)
}
