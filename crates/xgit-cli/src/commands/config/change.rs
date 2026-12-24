//! Setting and removing values and sections.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config::{
    self, Change, NOTHING_SET, Pattern, ValueType, WriteOptions, canonical_key, normalize_value, prepare_comment,
};
use xgit_core::error::message;
use xgit_core::odb::Notices;
use xgit_core::{Error, Result, quote};

use super::location::{File, Location, Purpose};
use super::options::misuse;
use crate::context::Context;

/// The file to change and the way to change it.
pub struct Changer<'a, 'c> {
    context: &'a Context<'c>,
    notices: &'a Notices,
    location: &'a Location,
    file: File,
}

impl<'a, 'c> Changer<'a, 'c> {
    pub fn new(context: &'a Context<'c>, notices: &'a Notices, location: &'a Location) -> Result<Self> {
        Ok(Self { context, notices, location, file: location.file(Purpose::Write)? })
    }

    fn options(&self) -> Result<WriteOptions> {
        let environment = &self.context.environment;
        WriteOptions::new(environment, &self.location.effective_config(environment)?)
    }

    pub fn apply(&self, change: &Change<'_>) -> Result<u8> {
        let options = self.options()?;
        config::set_multivar(&self.file.path, &self.file.name, change, options, self.notices)?;
        Ok(0)
    }

    /// Replaces the only value of a key. `advice` says what to use when there are several.
    pub fn set_only(&self, change: &Change<'_>, advice: &str) -> Result<u8> {
        match self.apply(change) {
            Err(Error::Status(NOTHING_SET)) => Err(Error::Failed {
                message: message([
                    &"cannot overwrite multiple values with a single value\n       Use " as _,
                    &advice as _,
                    &" to change " as _,
                    &change.key as _,
                    &"." as _,
                ]),
                status: NOTHING_SET,
            }),
            result => result,
        }
    }

    /// Renames a section, or removes it without a `new_name`.
    pub fn rename_section(&self, old_name: &OsStr, new_name: Option<&OsStr>) -> Result<u8> {
        let options = self.options()?;
        let File { path, name } = &self.file;
        let new_name = new_name.map(OsStr::as_bytes);
        match config::rename_section(path, name, old_name.as_bytes(), new_name, options, self.notices)? {
            0 => Err(Error::Fatal(message([&"no such section: " as _, &old_name as _]))),
            _ => Ok(0),
        }
    }
}

/// How `--fixed-value` makes a value pattern compare.
pub fn pattern(value: Option<&OsStr>, fixed_value: bool) -> Pattern<'_> {
    match value.map(OsStr::as_bytes) {
        None => Pattern::Any,
        Some(value) if fixed_value => Pattern::Fixed(value),
        Some(value) => Pattern::Regex(value),
    }
}

pub fn comment(comment: Option<&OsStr>) -> Result<Option<Vec<u8>>> {
    comment.map(|comment| prepare_comment(comment.as_bytes())).transpose()
}

pub fn normalized(name: &OsStr, value: &OsStr, value_type: Option<ValueType>) -> Result<Vec<u8>> {
    normalize_value(name.as_bytes(), value.as_bytes(), value_type)
}

/// Upstream `die_missing_set_value`.
pub fn missing_value(notices: &Notices, argument: &OsStr) -> Error {
    let argument = argument.as_bytes();
    let dot = argument.iter().rposition(|&byte| byte == b'.');
    let equals = dot.and_then(|dot| Some(dot + argument[dot..].iter().position(|&byte| byte == b'=')?));
    let split = equals.map(|equals| (&argument[..equals], &argument[equals + 1..]));
    let split = split.filter(|(name, _)| canonical_key(name).is_ok());
    let problem = if split.is_some() || canonical_key(argument).is_ok() {
        "missing value to set to the variable '"
    } else {
        "missing value to set to a variable with an invalid name '"
    };
    let problem = message([&problem as _, &argument as _, &"'" as _]);
    let Some((name, value)) = split else { return misuse(problem) };
    notices.error(problem);
    let mut hint = b"did you mean:\n\n\tgit config set ".to_vec();
    quote_if_needed(name, &mut hint);
    hint.push(b' ');
    quote_if_needed(value, &mut hint);
    notices.hint(hint);
    Error::Status(129)
}

/// Upstream `sq_quote_buf_pretty`.
fn quote_if_needed(text: &[u8], out: &mut Vec<u8>) {
    let is_plain = |&byte: &u8| byte.is_ascii_alphanumeric() || b"+,-./:=@_^".contains(&byte);
    if !text.is_empty() && text.iter().all(is_plain) {
        out.extend_from_slice(text);
    } else {
        quote::shell(text, out);
    }
}
