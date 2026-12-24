//! Finding and printing settings.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::IsTerminal as _;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::color::{self, ColorBool};
use xgit_core::config::{Entry, OnInvalid, Origin, Outcome, Scope, ValueType, canonical_key, format_value};
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::odb::Notices;
use xgit_core::regex::{Flags, Regex, Syntax, uses_utf8};
use xgit_core::url::{UrlMatchItem, compare_matches, match_urls, url_normalize, url_normalize_pattern};
use xgit_core::{Error, Result, quote};

use super::location::Location;
use super::options::Settings;
use crate::context::{Context, write_error};

const INVALID_KEY: u8 = 1;
const INVALID_PATTERN: u8 = 6;

/// How to print a setting. Upstream `struct config_display_options`.
#[derive(Clone, Copy)]
pub struct Display {
    null: bool,
    name_only: bool,
    show_origin: bool,
    show_scope: bool,
    pub show_names: bool,
    value_type: Option<ValueType>,
    /// What stands between a name and its value.
    delimiter: u8,
}

impl Display {
    pub fn new(settings: &Settings) -> Self {
        Self {
            null: settings.null,
            name_only: settings.name_only,
            show_origin: settings.show_origin,
            show_scope: settings.show_scope,
            show_names: settings.show_names,
            value_type: settings.value_type,
            delimiter: if settings.null { b'\n' } else { b' ' },
        }
    }

    fn for_list(self) -> Self {
        Self { show_names: true, delimiter: if self.null { b'\n' } else { b'=' }, ..self }
    }

    /// One line, or `None` for a value to leave out. Upstream `format_config`.
    fn format(&self, environment: &Environment, entry: &Entry, on_invalid: OnInvalid) -> Result<Option<Vec<u8>>> {
        let mut line = Vec::new();
        let column_end = if self.null { 0 } else { b'\t' };
        if self.show_scope {
            line.extend_from_slice(entry.scope.name().as_bytes());
            line.push(column_end);
        }
        if self.show_origin {
            self.format_origin(&entry.origin, &mut line);
            line.push(column_end);
        }
        if self.show_names {
            line.extend_from_slice(&entry.key);
        }
        if !self.name_only {
            let value = match self.value_type {
                Some(value_type) => match format_value(environment, entry, value_type, on_invalid)? {
                    Some(value) => Some(value),
                    None => return Ok(None),
                },
                None => entry.value.clone(),
            };
            if let Some(value) = value {
                if self.show_names {
                    line.push(self.delimiter);
                }
                line.extend_from_slice(&value);
            }
        }
        line.push(if self.null { 0 } else { b'\n' });
        Ok(Some(line))
    }

    fn format_origin(&self, origin: &Origin, line: &mut Vec<u8>) {
        let (kind, name): (&str, &[u8]) = match origin {
            Origin::File { path, .. } => ("file:", path.as_os_str().as_bytes()),
            Origin::Stdin { .. } => ("standard input:", b""),
            Origin::Blob { name, .. } => ("blob:", name),
            Origin::CommandLine => ("command line:", b""),
        };
        line.extend_from_slice(kind.as_bytes());
        if self.null {
            line.extend_from_slice(name);
        } else {
            quote::quote_c_style(name, true, line);
        }
    }
}

pub fn list(context: &mut Context<'_>, notices: &Notices, location: &Location, display: Display) -> Result<u8> {
    let display = display.for_list();
    let environment = &context.environment;
    let outcome = location.reader(environment).read(notices, &mut |entry| {
        match display.format(environment, entry, OnInvalid::Skip) {
            Ok(Some(line)) => context.out.write_all(&line).map_err(|error| write_error(&error)),
            Ok(None) => Ok(()),
            Err(Error::Failed { message, .. }) => {
                notices.error(message);
                Ok(())
            }
            Err(error) => Err(error),
        }
    })?;
    let Outcome::Failed(error) = outcome else { return Ok(0) };
    let Some(name) = location.file_name() else { return Err(Error::fatal("error processing config file(s)")) };
    let reason = error.map_or_else(String::new, |error| format!(": {}", errno_text(&error)));
    Err(Error::Fatal(message([&"unable to read config file '" as _, &name as _, &"'" as _, &reason as _])))
}

/// What `get` looks for.
pub struct Query<'a> {
    /// A name, or with `name_is_pattern` an extended regular expression.
    pub name: &'a [u8],
    pub name_is_pattern: bool,
    pub value: Option<&'a OsStr>,
    pub fixed_value: bool,
    /// Print every match, not only the last.
    pub all: bool,
    pub default: Option<&'a OsStr>,
}

enum NameFilter {
    Is(Vec<u8>),
    Matches(Regex),
}

enum ValueFilter<'a> {
    Any,
    Is(&'a [u8]),
    Matches { negate: bool, regex: Regex },
}

impl NameFilter {
    fn new(query: &Query<'_>, flags: Flags) -> Result<Self> {
        if !query.name_is_pattern {
            return match canonical_key(query.name) {
                Err(Error::Failed { message, .. }) => Err(Error::Failed { message, status: INVALID_KEY }),
                result => result.map(Self::Is),
            };
        }
        let mut pattern = query.name.to_vec();
        let end = pattern.len();
        let first = pattern.iter().position(|&byte| byte == b'.').unwrap_or(end);
        let last = pattern.iter().rposition(|&byte| byte == b'.').unwrap_or(0);
        pattern[..first].make_ascii_lowercase();
        pattern[last..].make_ascii_lowercase();
        let regex = Regex::compile(&pattern, Syntax::Extended, flags)
            .map_err(|error| error.into_failure("invalid key pattern: ", query.name, INVALID_PATTERN))?;
        Ok(Self::Matches(regex))
    }

    fn accepts(&self, key: &[u8]) -> Result<bool> {
        match self {
            Self::Is(name) => Ok(key == name),
            Self::Matches(regex) => regex.is_match(key),
        }
    }
}

impl<'a> ValueFilter<'a> {
    fn new(query: &Query<'a>, flags: Flags) -> Result<Self> {
        let Some(pattern) = query.value.map(OsStr::as_bytes) else { return Ok(Self::Any) };
        if query.fixed_value {
            return Ok(Self::Is(pattern));
        }
        let (negate, pattern) = match pattern.strip_prefix(b"!") {
            Some(rest) => (true, rest),
            None => (false, pattern),
        };
        let regex = Regex::compile(pattern, Syntax::Extended, flags)
            .map_err(|error| error.into_failure("invalid pattern: ", pattern, INVALID_PATTERN))?;
        Ok(Self::Matches { negate, regex })
    }

    fn accepts(&self, value: Option<&[u8]>) -> Result<bool> {
        let value = value.unwrap_or_default();
        Ok(match self {
            Self::Any => true,
            Self::Is(wanted) => value == *wanted,
            Self::Matches { negate, regex } => regex.is_match(value)? != *negate,
        })
    }
}

pub fn get(
    context: &mut Context<'_>,
    notices: &Notices,
    location: &Location,
    display: Display,
    query: &Query<'_>,
) -> Result<u8> {
    let environment = &context.environment;
    let flags = Flags { utf8: uses_utf8(environment), ..Flags::default() };
    let names = NameFilter::new(query, flags)?;
    let values = ValueFilter::new(query, flags)?;
    let mut lines = Vec::new();
    location.reader(environment).read(notices, &mut |entry| {
        if names.accepts(&entry.key)? && values.accepts(entry.value.as_deref())? {
            lines.extend(display.format(environment, entry, OnInvalid::Fail)?);
        }
        Ok(())
    })?;
    if let Some(default) = query.default.filter(|_| lines.is_empty()) {
        let entry = command_line_entry(query.name, default.as_bytes());
        match display.format(environment, &entry, OnInvalid::Fail) {
            Err(Error::Failed { message: problem, .. }) => {
                notices.error(problem);
                let what = "failed to format default config value: ";
                return Err(Error::Fatal(message([&what as _, &default as _])));
            }
            result => lines.extend(result?),
        }
    }
    let skipped = if query.all { 0 } else { lines.len().saturating_sub(1) };
    for line in &lines[skipped..] {
        context.write(line)?;
    }
    Ok(u8::from(lines.is_empty()))
}

fn command_line_entry(key: &[u8], value: &[u8]) -> Entry {
    Entry { key: key.to_vec(), value: Some(value.to_vec()), scope: Scope::Command, origin: Origin::CommandLine }
}

/// Prints the settings of `name`, a section or `section.variable`, that fit a URL best.
pub fn get_url_match(
    context: &mut Context<'_>,
    notices: &Notices,
    location: &Location,
    display: Display,
    name: &OsStr,
    url: &OsStr,
) -> Result<u8> {
    let url = url_normalize(url.as_bytes()).map_err(Error::fatal)?;
    let name = name.as_bytes().to_ascii_lowercase();
    let (section, wanted) = match name.iter().position(|&byte| byte == b'.') {
        Some(dot) => (&name[..dot], Some(&name[dot + 1..])),
        None => (&name[..], None),
    };
    let mut found: BTreeMap<Vec<u8>, (UrlMatchItem, Entry)> = BTreeMap::new();
    let environment = &context.environment;
    location.reader(environment).read(notices, &mut |entry| {
        let rest = entry.key.strip_prefix(section).and_then(|rest| rest.strip_prefix(b"."));
        let Some(rest) = rest else { return Ok(()) };
        let (variable, matched) = match rest.iter().rposition(|&byte| byte == b'.') {
            None => (rest, UrlMatchItem::default()),
            Some(dot) => {
                let pattern = url_normalize_pattern(&rest[..dot]).ok();
                let Some(matched) = pattern.and_then(|pattern| match_urls(&url, &pattern)) else { return Ok(()) };
                (&rest[dot + 1..], matched)
            }
        };
        if wanted.is_some_and(|wanted| wanted != variable) {
            return Ok(());
        }
        if found.get(variable).is_none_or(|(best, _)| compare_matches(&matched, best).is_ge()) {
            let key = [section, b".", variable].concat();
            found.insert(variable.to_vec(), (matched, Entry { key, ..entry.clone() }));
        }
        Ok(())
    })?;
    let display = Display { show_names: wanted.is_none(), ..display };
    for (_, entry) in found.values() {
        match display.format(&context.environment, entry, OnInvalid::Fail) {
            Ok(Some(line)) => context.write(&line)?,
            Ok(None) => {}
            Err(Error::Failed { message, .. }) => notices.error(message),
            Err(error) => return Err(error),
        }
    }
    Ok(u8::from(found.is_empty()))
}

/// Prints the escape sequence of the color in `slot`, or of `default`.
pub fn get_color(
    context: &mut Context<'_>,
    notices: &Notices,
    location: &Location,
    slot: &OsStr,
    default: Option<&OsStr>,
) -> Result<u8> {
    let invalid = |value: &[u8]| message([&"invalid color value: " as _, &value as _]);
    let mut found = None;
    let environment = &context.environment;
    location.reader(environment).read(notices, &mut |entry| {
        if entry.key == slot.as_bytes() {
            let value = entry.string()?;
            found = Some(color::parse(value).ok_or_else(|| Error::failed(invalid(value)))?);
        }
        Ok(())
    })?;
    if let (None, Some(default)) = (&found, default) {
        let Some(parsed) = color::parse(default.as_bytes()) else {
            notices.error(invalid(default.as_bytes()));
            return Err(Error::Failed { message: b"unable to parse default color value".to_vec(), status: 255 });
        };
        found = Some(parsed);
    }
    context.write(&found.unwrap_or_default())?;
    Ok(0)
}

/// Answers whether to use color for `slot`: printed when the caller says whether standard
/// output is a terminal, otherwise as the status.
pub fn get_color_bool(
    context: &mut Context<'_>,
    notices: &Notices,
    location: &Location,
    slot: &OsStr,
    stdout_is_terminal: Option<&OsStr>,
) -> Result<u8> {
    let stated = stdout_is_terminal
        .map(|value| command_line_entry(b"command line", value.as_bytes()).flag())
        .transpose()?;
    let (mut found, mut diff, mut ui) = (None, None, None);
    let environment = &context.environment;
    location.reader(environment).read(notices, &mut |entry| {
        let setting = match &entry.key[..] {
            key if key == slot.as_bytes() => &mut found,
            b"diff.color" => &mut diff,
            b"color.ui" => &mut ui,
            _ => return Ok(()),
        };
        *setting = Some(ColorBool::from_entry(entry)?);
        Ok(())
    })?;
    let diff = diff.filter(|_| slot == "color.diff");
    let setting = found.or(diff).or(ui).unwrap_or(ColorBool::Auto);
    let is_terminal = stated.unwrap_or_else(|| std::io::stdout().is_terminal());
    let wanted = setting.wants_color(environment, is_terminal)?;
    if stated.is_none() {
        return Ok(u8::from(!wanted));
    }
    context.write(if wanted { b"true\n" } else { b"false\n" })?;
    Ok(0)
}
