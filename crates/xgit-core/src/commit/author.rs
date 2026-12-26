//! Author and committer identity decisions that `git commit` makes.
//!
//! Ported from upstream `builtin/commit.c`, `ident.c`, `date.c` and `sequencer.c`.

use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::config::Config;
use crate::date::{self, DateMode, DateModeType};
use crate::environment::Environment;
use crate::ident::{self, IdentFlags, IdentSettings, IdentSplit, Role};
use crate::{Error, Result};

/// The outcome of `determine_author_info`.
#[derive(Clone, Debug)]
pub struct AuthorInfo {
    /// The formatted `author` header value, with its date.
    pub ident: Vec<u8>,
    /// What `GIT_AUTHOR_NAME` is exported as to hooks and the editor.
    pub name: Vec<u8>,
    pub email: Vec<u8>,
    /// What `GIT_AUTHOR_DATE` is exported as, including its leading `@`.
    pub date: Vec<u8>,
}

/// Upstream `parse_force_date`: the `@`-prefixed date text that `fmt_ident` parses.
pub fn parse_force_date(text: &[u8], now: i64) -> Option<Vec<u8>> {
    let mut out = b"@".to_vec();
    if let Some(parsed) = date::parse_date_at(text, now) {
        out.extend_from_slice(&parsed);
        return Some(out);
    }
    let mut errors = false;
    let timestamp = date::approxidate_careful(text, now, Some(&mut errors));
    if errors {
        return None;
    }
    out.extend_from_slice(timestamp.to_string().as_bytes());
    Some(out)
}

/// The `author` header payload of a raw commit object, and its length.
pub fn find_commit_header<'a>(buffer: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut line = buffer;
    loop {
        let eol = line.iter().position(|&byte| byte == b'\n').unwrap_or(line.len());
        if eol == 0 {
            return None;
        }
        let text = &line[..eol];
        if text.len() > key.len() && text.starts_with(key) && text[key.len()] == b' ' {
            return Some(&text[key.len() + 1..]);
        }
        if eol == line.len() {
            return None;
        }
        line = &line[eol + 1..];
    }
}

/// Upstream `determine_author_info`.
pub fn determine_author_info(
    environment: &Environment,
    settings: &IdentSettings,
    author_message: Option<(&[u8], &[u8])>,
    force_author: Option<&[u8]>,
    force_date: Option<&[u8]>,
) -> Result<AuthorInfo> {
    let mut name = environment.get("GIT_AUTHOR_NAME").map(|value| value.as_bytes().to_vec());
    let mut email = environment.get("GIT_AUTHOR_EMAIL").map(|value| value.as_bytes().to_vec());
    let mut date = environment.get("GIT_AUTHOR_DATE").map(|value| value.as_bytes().to_vec());

    if let Some((label, buffer)) = author_message {
        let Some(line) = find_commit_header(buffer, b"author") else {
            return Err(Error::Fatal([b"commit '".as_slice(), label, b"' lacks author header"].concat()));
        };
        let Some(split) = ident::split_ident_line(line) else {
            return Err(Error::Fatal([b"commit '".as_slice(), label, b"' has malformed author line"].concat()));
        };
        name = Some(split.name.to_vec());
        email = Some(split.mail.to_vec());
        if let Some(date_time) = split.date_time {
            let mut text = b"@".to_vec();
            text.extend_from_slice(date_time);
            date = Some(text);
        }
    }

    if let Some(force_author) = force_author {
        let Some(split) = ident::split_ident_line(force_author) else {
            return Err(Error::fatal("malformed --author parameter"));
        };
        name = Some(split.name.to_vec());
        email = Some(split.mail.to_vec());
    }

    if let Some(force_date) = force_date {
        let Some(parsed) = parse_force_date(force_date, date::now(environment)) else {
            return Err(Error::Fatal([b"invalid date format: ".as_slice(), force_date].concat()));
        };
        date = Some(parsed);
    }

    let ident = ident::fmt_ident(
        environment,
        settings,
        name.as_deref(),
        email.as_deref(),
        Role::Author,
        date.as_deref(),
        IdentFlags::STRICT,
    )
    .map_err(ident::report_failure)?;
    let split = ident::split_ident_line(&ident)
        .ok_or_else(|| Error::fatal("unable to parse our own ident"))?;
    let mut exported_date = b"@".to_vec();
    exported_date.extend_from_slice(split.date_time.unwrap_or_default());
    let name = split.name.to_vec();
    let email = split.mail.to_vec();
    Ok(AuthorInfo { ident, name, email, date: exported_date })
}

/// Upstream `committer_ident_sufficiently_given`: whether the committer name and mail were
/// stated, rather than guessed.
pub fn committer_ident_sufficiently_given(environment: &Environment, config: &Config) -> bool {
    let mut name_given = environment.get("GIT_COMMITTER_NAME").is_some();
    let mut mail_given = environment.get("GIT_COMMITTER_EMAIL").is_some();
    if !mail_given && environment.get("EMAIL").is_some_and(|value| !value.is_empty()) {
        mail_given = true;
    }
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"user.name" | b"committer.name" => name_given = true,
            b"user.email" | b"committer.email" => mail_given = true,
            _ => {}
        }
    }
    name_given && mail_given
}

/// Upstream `ident_cmp`: mail first, then name.
pub fn ident_cmp(a: &IdentSplit<'_>, b: &IdentSplit<'_>) -> std::cmp::Ordering {
    a.mail.cmp(b.mail).then_with(|| a.name.cmp(b.name))
}

/// Upstream `show_ident_date` with `DATE_MODE(NORMAL)`.
pub fn show_ident_date(split: &IdentSplit<'_>) -> Vec<u8> {
    let time = split
        .date
        .and_then(|text| std::str::from_utf8(text).ok())
        .and_then(|text| text.parse::<i64>().ok())
        .unwrap_or(0);
    let tz = split
        .tz
        .and_then(|text| std::str::from_utf8(text).ok())
        .and_then(|text| text.parse::<i32>().ok())
        .unwrap_or(0);
    let mode = DateMode::from_type(DateModeType::Normal);
    date::show_date(time, tz, &mode, 0).unwrap_or_default()
}

/// The advice shown when the committer identity was guessed.
pub fn implicit_ident_advice(environment: &Environment) -> &'static [u8] {
    let home_config = environment
        .get("HOME")
        .map(|home| Path::new(home).join(".gitconfig"))
        .is_some_and(|path| path.exists());
    let xdg_config = match environment.get("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        Some(config) => Some(Path::new(config).join("git/config")),
        None => environment
            .get("HOME")
            .map(|home| Path::new(home).join(".config/git/config")),
    }
    .is_some_and(|path| path.exists());
    if home_config || xdg_config {
        b"Your name and email address were configured automatically based\n\
          on your username and hostname. Please check that they are accurate.\n\
          You can suppress this message by setting them explicitly:\n\
          \n\
          \x20   git config --global user.name \"Your Name\"\n\
          \x20   git config --global user.email you@example.com\n\
          \n\
          After doing this, you may fix the identity used for this commit with:\n\
          \n\
          \x20   git commit --amend --reset-author\n"
    } else {
        b"Your name and email address were configured automatically based\n\
          on your username and hostname. Please check that they are accurate.\n\
          You can suppress this message by setting them explicitly. Run the\n\
          following command and follow the instructions in your editor to edit\n\
          your configuration file:\n\
          \n\
          \x20   git config --global --edit\n\
          \n\
          After doing this, you may fix the identity used for this commit with:\n\
          \n\
          \x20   git commit --amend --reset-author\n"
    }
}

/// The committer identity without a date, for a sign-off line. Upstream `fmt_name`.
pub fn committer_name(
    environment: &Environment,
    settings: &IdentSettings,
) -> Result<Vec<u8>> {
    ident::committer_info(environment, settings, IdentFlags::STRICT.no_date()).map_err(ident::report_failure)
}
