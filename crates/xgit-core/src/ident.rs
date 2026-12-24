//! Author and committer identity lines: `Name <email> <timestamp> <tz>`.
//!
//! Resolution order and error cases follow upstream `ident.c`. The hostname and passwd
//! lookups read the system databases directly; the platform's NSS/Directory Services
//! sources are not available without unsafe code, so an unlisted user is reported as the
//! upstream fallback with auto-detection marked bogus.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::config::Config;
use crate::date;
use crate::environment::Environment;
use crate::{Error, Result};

pub const IDENT_STRICT: u32 = 1;
pub const IDENT_NO_DATE: u32 = 2;
pub const IDENT_NO_NAME: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Author,
    Committer,
}

/// Identity settings gathered from config, as `git_ident_config` records them.
#[derive(Clone, Debug, Default)]
pub struct IdentSettings {
    default_name: Option<Vec<u8>>,
    default_email: Option<Vec<u8>>,
    author_name: Option<Vec<u8>>,
    author_email: Option<Vec<u8>>,
    committer_name: Option<Vec<u8>>,
    committer_email: Option<Vec<u8>>,
    name_from_config: bool,
    email_from_config: bool,
    use_config_only: bool,
}

impl IdentSettings {
    pub fn from_config(config: &Config) -> Result<Self> {
        let mut settings = Self::default();
        for entry in config.entries() {
            match entry.key.as_slice() {
                b"user.name" => {
                    settings.default_name = Some(entry.string()?.to_vec());
                    settings.name_from_config = true;
                }
                b"user.email" => {
                    settings.default_email = Some(entry.string()?.to_vec());
                    settings.email_from_config = true;
                }
                b"author.name" => {
                    settings.author_name = Some(entry.string()?.to_vec());
                    settings.name_from_config = true;
                }
                b"author.email" => {
                    settings.author_email = Some(entry.string()?.to_vec());
                    settings.email_from_config = true;
                }
                b"committer.name" => {
                    settings.committer_name = Some(entry.string()?.to_vec());
                    settings.name_from_config = true;
                }
                b"committer.email" => {
                    settings.committer_email = Some(entry.string()?.to_vec());
                    settings.email_from_config = true;
                }
                b"user.useconfigonly" => settings.use_config_only = entry.flag()?,
                _ => {}
            }
        }
        Ok(settings)
    }
}

/// The pieces of one identity line, split as upstream `split_ident_line`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentSplit<'a> {
    pub name: &'a [u8],
    pub mail: &'a [u8],
    pub date: Option<&'a [u8]>,
    pub tz: Option<&'a [u8]>,
    /// `date_begin..tz_end`, the text `git var` reports as the date component.
    pub date_time: Option<&'a [u8]>,
}

/// The author's identity line as `git_author_info(flags)` formats it.
pub fn author_info(
    environment: &Environment,
    settings: &IdentSettings,
    flags: u32,
) -> Result<Vec<u8>> {
    fmt_ident(
        environment,
        settings,
        environment.get("GIT_AUTHOR_NAME").map(OsStr::as_bytes),
        environment.get("GIT_AUTHOR_EMAIL").map(OsStr::as_bytes),
        Role::Author,
        environment.get("GIT_AUTHOR_DATE").map(OsStr::as_bytes),
        flags,
    )
}

/// The committer's identity line as `git_committer_info(flags)` formats it.
pub fn committer_info(
    environment: &Environment,
    settings: &IdentSettings,
    flags: u32,
) -> Result<Vec<u8>> {
    fmt_ident(
        environment,
        settings,
        environment.get("GIT_COMMITTER_NAME").map(OsStr::as_bytes),
        environment.get("GIT_COMMITTER_EMAIL").map(OsStr::as_bytes),
        Role::Committer,
        environment.get("GIT_COMMITTER_DATE").map(OsStr::as_bytes),
        flags,
    )
}

/// Upstream `fmt_ident`.
pub fn fmt_ident(
    environment: &Environment,
    settings: &IdentSettings,
    name: Option<&[u8]>,
    email: Option<&[u8]>,
    role: Role,
    date_value: Option<&[u8]>,
    flags: u32,
) -> Result<Vec<u8>> {
    let strict = flags & IDENT_STRICT != 0;
    let want_date = flags & IDENT_NO_DATE == 0;
    let want_name = flags & IDENT_NO_NAME == 0;
    let role_email = match role {
        Role::Author => settings.author_email.as_deref(),
        Role::Committer => settings.committer_email.as_deref(),
    };

    let chosen_email = if let Some(email) = email {
        email.to_vec()
    } else if let Some(configured) = role_email.filter(|value| !value.is_empty()) {
        configured.to_vec()
    } else {
        if strict && settings.use_config_only && !settings.email_from_config {
            return Err(Error::fatal("no email was given and auto-detection is disabled"));
        }
        let passwd = current_passwd();
        let mut bogus = false;
        let detected = default_email(environment, settings, &passwd, &mut bogus);
        if strict && bogus {
            return Err(Error::fatal(format!(
                "unable to auto-detect email address (got '{}')",
                String::from_utf8_lossy(&detected)
            )));
        }
        detected
    };

    let name_value = if want_name {
        let role_name = match role {
            Role::Author => settings.author_name.as_deref(),
            Role::Committer => settings.committer_name.as_deref(),
        };
        let mut name_value = if let Some(name) = name {
            name.to_vec()
        } else if let Some(configured) = role_name.filter(|value| !value.is_empty()) {
            configured.to_vec()
        } else {
            if strict && settings.use_config_only && !settings.name_from_config {
                return Err(Error::fatal("no name was given and auto-detection is disabled"));
            }
            let passwd = current_passwd();
            let mut bogus = false;
            let name = default_name(&passwd, settings, &mut bogus);
            if strict && bogus {
                return Err(Error::fatal(format!(
                    "unable to auto-detect name (got '{}')",
                    String::from_utf8_lossy(&name)
                )));
            }
            name
        };
        if name_value.is_empty() {
            if strict {
                return Err(Error::fatal(format!(
                    "empty ident name (for <{}>) not allowed",
                    String::from_utf8_lossy(&chosen_email)
                )));
            }
            name_value = current_passwd().name;
        }
        if strict && !has_non_crud(&name_value) {
            return Err(Error::fatal(format!(
                "name consists only of disallowed characters: {}",
                String::from_utf8_lossy(&name_value)
            )));
        }
        Some(name_value)
    } else {
        None
    };

    let mut out = Vec::new();
    if let Some(name) = &name_value {
        out.extend_from_slice(&without_crud(name));
        out.extend_from_slice(b" <");
    }
    out.extend_from_slice(&without_crud(&chosen_email));
    if name_value.is_some() {
        out.push(b'>');
    }
    if want_date {
        out.push(b' ');
        if let Some(date_value) = date_value.filter(|value| !value.is_empty()) {
            let formatted = date::parse_date(environment, date_value).ok_or_else(|| {
                Error::fatal(format!(
                    "invalid date format: {}",
                    String::from_utf8_lossy(date_value)
                ))
            })?;
            out.extend_from_slice(&formatted);
        } else {
            out.extend_from_slice(&date::datestamp(environment, date::current_time()));
        }
    }
    Ok(out)
}

/// Upstream `split_ident_line`; `None` when the line has no `<...>` pair.
pub fn split_ident_line(line: &[u8]) -> Option<IdentSplit<'_>> {
    let mail_open = line.iter().position(|&byte| byte == b'<')?;
    let mail_begin = mail_open + 1;
    let mut name_end = 0;
    if mail_open > 0 {
        for index in (0..mail_open).rev() {
            if !is_space(line[index]) {
                name_end = index + 1;
                break;
            }
        }
    }
    let mail_end = line[mail_begin..].iter().position(|&byte| byte == b'>')? + mail_begin;
    let last_close = line.iter().rposition(|&byte| byte == b'>')?;
    let mut position = last_close + 1;
    while position < line.len() && is_space(line[position]) {
        position += 1;
    }
    let person = IdentSplit {
        name: &line[..name_end],
        mail: &line[mail_begin..mail_end],
        date: None,
        tz: None,
        date_time: None,
    };
    if position >= line.len() {
        return Some(person);
    }
    let date_begin = position;
    while position < line.len() && line[position].is_ascii_digit() {
        position += 1;
    }
    if position == date_begin {
        return Some(person);
    }
    let date_end = position;
    while position < line.len() && is_space(line[position]) {
        position += 1;
    }
    if position >= line.len() || (line[position] != b'+' && line[position] != b'-') {
        return Some(person);
    }
    let tz_begin = position;
    position += 1;
    let digits_start = position;
    while position < line.len() && line[position].is_ascii_digit() {
        position += 1;
    }
    if position == digits_start {
        return Some(person);
    }
    let tz_end = position;
    Some(IdentSplit {
        name: &line[..name_end],
        mail: &line[mail_begin..mail_end],
        date: Some(&line[date_begin..date_end]),
        tz: Some(&line[tz_begin..tz_end]),
        date_time: Some(&line[date_begin..tz_end]),
    })
}

/// The machine hostname as upstream `xgethostname` reports it.
pub fn hostname() -> Option<Vec<u8>> {
    if let Ok(data) = std::fs::read("/proc/sys/kernel/hostname") {
        let value = trim_line(&data);
        if !value.is_empty() {
            return Some(value.to_vec());
        }
    }
    for path in [
        "/Library/Preferences/SystemConfiguration/preferences.plist",
        "/var/db/SystemConfiguration/preferences.plist",
    ] {
        if let Ok(data) = std::fs::read(path)
            && let Some(value) = plist_host_name(&data)
        {
            return Some(value);
        }
    }
    if let Ok(data) = std::fs::read("/etc/hostname") {
        let value = trim_line(&data);
        if !value.is_empty() {
            return Some(value.to_vec());
        }
    }
    None
}

fn plist_host_name(data: &[u8]) -> Option<Vec<u8>> {
    let key = b"<key>HostName</key>";
    let start = find_bytes(data, key)? + key.len();
    let rest = &data[start..];
    let open = find_bytes(rest, b"<string>")? + b"<string>".len();
    let tail = &rest[open..];
    let end = find_bytes(tail, b"</string>")?;
    let value = &tail[..end];
    if value.is_empty() {
        return None;
    }
    Some(value.to_vec())
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn trim_line(data: &[u8]) -> &[u8] {
    let mut end = data.len();
    while end > 0 && matches!(data[end - 1], b'\n' | b'\r' | 0) {
        end -= 1;
    }
    &data[..end]
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

fn is_crud(byte: u8) -> bool {
    byte <= 32
        || matches!(
            byte,
            b',' | b':' | b';' | b'<' | b'>' | b'"' | b'\\' | b'\''
        )
}

fn has_non_crud(name: &[u8]) -> bool {
    name.iter().any(|&byte| !is_crud(byte))
}

fn without_crud(source: &[u8]) -> Vec<u8> {
    let mut start = 0;
    while start < source.len() && is_crud(source[start]) {
        start += 1;
    }
    let mut end = source.len();
    while end > start && is_crud(source[end - 1]) {
        end -= 1;
    }
    source[start..end]
        .iter()
        .copied()
        .filter(|byte| !matches!(byte, b'\n' | b'<' | b'>'))
        .collect()
}

fn trim_space(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(|&byte| is_space(byte)) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(|&byte| is_space(byte)) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

struct Passwd {
    name: Vec<u8>,
    gecos: Vec<u8>,
    bogus: bool,
}

fn current_passwd() -> Passwd {
    let uid = rustix::process::geteuid().as_raw();
    if let Some(passwd) = passwd_entry(uid) {
        return passwd;
    }

    Passwd {
        name: b"unknown".to_vec(),
        gecos: b"Unknown".to_vec(),
        bogus: true,
    }
}

fn passwd_entry(uid: u32) -> Option<Passwd> {
    let text = std::fs::read("/etc/passwd").ok()?;
    for line in text.split(|&byte| byte == b'\n') {
        let fields: Vec<&[u8]> = line.split(|&byte| byte == b':').collect();
        if fields.len() < 7 {
            continue;
        }
        let parsed = std::str::from_utf8(fields[2]).ok().and_then(|text| text.parse::<u32>().ok());
        if parsed == Some(uid) {
            return Some(Passwd {
                name: fields[0].to_vec(),
                gecos: fields[4].to_vec(),
                bogus: false,
            });
        }
    }
    None
}

fn copy_gecos(passwd: &Passwd) -> Vec<u8> {
    let mut name = Vec::new();
    for &byte in passwd.gecos.iter().take_while(|&&byte| byte != b',') {
        if byte != b'&' {
            name.push(byte);
        } else if let Some((first, rest)) = passwd.name.split_first() {
            name.push(first.to_ascii_uppercase());
            name.extend_from_slice(rest);
        }
    }
    name
}

fn default_name(passwd: &Passwd, settings: &IdentSettings, bogus: &mut bool) -> Vec<u8> {
    let configured = settings.default_name.clone().unwrap_or_default();
    if !settings.name_from_config && configured.is_empty() {
        *bogus = passwd.bogus;
        let gecos = copy_gecos(passwd);
        return trim_space(&gecos).to_vec();
    }
    configured
}

fn default_email(
    environment: &Environment,
    settings: &IdentSettings,
    passwd: &Passwd,
    bogus: &mut bool,
) -> Vec<u8> {
    let configured = settings.default_email.clone().unwrap_or_default();
    if settings.email_from_config || !configured.is_empty() {
        return configured;
    }
    if let Some(email) = environment.get("EMAIL").map(OsStr::as_bytes).filter(|value| !value.is_empty()) {
        return trim_space(email).to_vec();
    }
    *bogus = passwd.bogus;
    let mut email = passwd.name.clone();
    email.push(b'@');
    if let Some(mailname) = mailname_host() {
        email.extend_from_slice(&mailname);
        return trim_space(&email).to_vec();
    }
    let mut domain_bogus = *bogus;
    match hostname() {
        None => {
            email.extend_from_slice(b"(none)");
            domain_bogus = true;
        }
        Some(host) => {
            email.extend_from_slice(&host);
            if !host.contains(&b'.') {
                email.extend_from_slice(b".(none)");
                domain_bogus = true;
            }
        }
    }
    *bogus = domain_bogus;
    trim_space(&email).to_vec()
}

fn mailname_host() -> Option<Vec<u8>> {
    let data = std::fs::read(Path::new("/etc/mailname")).ok()?;
    if data.is_empty() {
        return None;
    }
    let end = data.iter().position(|&byte| byte == b'\n').unwrap_or(data.len());
    let mut line = &data[..end];
    if line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    Some(line.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> IdentSettings {
        IdentSettings::default()
    }

    #[test]
    fn splits_name_mail_and_date() {
        let split = split_ident_line(b"A U Thor <author@example.com> 1112354055 +0200").unwrap();
        assert_eq!(split.name, b"A U Thor");
        assert_eq!(split.mail, b"author@example.com");
        assert_eq!(split.date_time, Some(&b"1112354055 +0200"[..]));
        let person = split_ident_line(b"A U Thor <author@example.com>").unwrap();
        assert_eq!(person.name, b"A U Thor");
        assert_eq!(person.date_time, None);
        assert!(split_ident_line(b"no brackets").is_none());
    }

    #[test]
    fn env_identity_is_cleaned_and_dated() {
        let mut environment = Environment::default();
        environment.set("GIT_AUTHOR_NAME", "A <b>");
        environment.set("GIT_AUTHOR_EMAIL", "e@x");
        environment.set("GIT_AUTHOR_DATE", "1112354055 +0200");
        environment.set("TZ", "UTC");
        let ident = fmt_ident(
            &environment,
            &settings(),
            environment.get("GIT_AUTHOR_NAME").map(OsStr::as_bytes),
            environment.get("GIT_AUTHOR_EMAIL").map(OsStr::as_bytes),
            Role::Author,
            environment.get("GIT_AUTHOR_DATE").map(OsStr::as_bytes),
            IDENT_STRICT,
        )
        .unwrap();
        assert_eq!(ident, b"A b <e@x> 1112354055 +0200");
    }

    #[test]
    fn strict_rejects_invalid_date() {
        let environment = Environment::default();
        assert!(
            fmt_ident(
                &environment,
                &settings(),
                Some(b"A"),
                Some(b"e@x"),
                Role::Author,
                Some(b"not a date"),
                IDENT_STRICT
            )
            .is_err()
        );
    }
}
