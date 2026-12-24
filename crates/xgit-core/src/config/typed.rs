//! Settings of a type: reading them, and the canonical spelling that `git config --type`
//! writes and prints. Ported from upstream `config.c` and `builtin/config.c`.

use std::os::unix::ffi::OsStringExt as _;

use super::number::{self, NumberError, parse_bool, parse_bool_word};
use super::paths::setting_path;
use super::{Entry, Origin};
use crate::environment::Environment;
use crate::error::message;
use crate::{Error, Result, color, date};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueType {
    Bool,
    Int,
    BoolOrInt,
    BoolOrStr,
    Path,
    ExpiryDate,
    Color,
}

impl ValueType {
    pub fn from_name(name: &[u8]) -> Option<Self> {
        Some(match name {
            b"bool" => Self::Bool,
            b"int" => Self::Int,
            b"bool-or-int" => Self::BoolOrInt,
            b"bool-or-str" => Self::BoolOrStr,
            b"path" => Self::Path,
            b"expiry-date" => Self::ExpiryDate,
            b"color" => Self::Color,
            _ => return None,
        })
    }
}

/// What [`format_value`] does with a value that is not of the type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnInvalid {
    Fail,
    Skip,
}

/// Upstream `git_config_bool`. A setting without a value is true.
pub(super) fn boolean(key: &[u8], value: Option<&[u8]>) -> Result<bool> {
    let Some(value) = value else { return Ok(true) };
    parse_bool(value).ok_or_else(|| {
        Error::Fatal(message([
            &"bad boolean config value '" as _,
            &value as _,
            &"' for '" as _,
            &key as _,
            &"'" as _,
        ]))
    })
}

/// Upstream `git_config_int` and `git_config_int64`, which differ in `max`.
pub(super) fn integer(key: &[u8], value: &[u8], origin: Option<&Origin>, max: i64) -> Result<i64> {
    number::parse_signed(value, max).map_err(|reason| bad_number(key, value, origin, reason))
}

/// Upstream `git_config_ulong`.
pub(super) fn size(key: &[u8], value: &[u8], origin: &Origin) -> Result<u64> {
    number::parse_unsigned(value).map_err(|reason| bad_number(key, value, Some(origin), reason))
}

/// Upstream `die_bad_number`.
fn bad_number(key: &[u8], value: &[u8], origin: Option<&Origin>, reason: NumberError) -> Error {
    let place = match origin {
        Some(Origin::File { path, .. }) => message([&" in file " as _, &&**path as _]),
        Some(Origin::Stdin { .. }) => b" in standard input".to_vec(),
        Some(Origin::Blob { name, .. }) => message([&" in blob " as _, &&**name as _]),
        Some(Origin::CommandLine) | None => Vec::new(),
    };
    Error::Fatal(message([
        &"bad numeric config value '" as _,
        &value as _,
        &"' for '" as _,
        &key as _,
        &"'" as _,
        &place as _,
        &": " as _,
        &reason.text() as _,
    ]))
}

/// Upstream `git_config_bool_or_int`, as text.
fn boolean_or_integer(key: &[u8], value: Option<&[u8]>, origin: Option<&Origin>) -> Result<String> {
    let Some(value) = value else { return Ok(true.to_string()) };
    match parse_bool_word(value) {
        Some(truth) => Ok(truth.to_string()),
        None => Ok(integer(key, value, origin, i64::from(i32::MAX))?.to_string()),
    }
}

/// The message of upstream `config_error_nonbool`.
pub(super) fn missing_value(key: &[u8]) -> Vec<u8> {
    message([&"missing value for '" as _, &key as _, &"'" as _])
}

/// The spelling of `value` to store in a file: numbers and truth values become canonical, a
/// path keeps its `~`, and a color is only checked.
pub fn normalize_value(key: &[u8], value: &[u8], value_type: Option<ValueType>) -> Result<Vec<u8>> {
    Ok(match value_type {
        None | Some(ValueType::Path | ValueType::ExpiryDate) => value.to_vec(),
        Some(ValueType::Int) => integer(key, value, None, i64::MAX)?.to_string().into_bytes(),
        Some(ValueType::Bool) => boolean(key, Some(value))?.to_string().into_bytes(),
        Some(ValueType::BoolOrInt) => boolean_or_integer(key, Some(value), None)?.into_bytes(),
        Some(ValueType::BoolOrStr) => {
            parse_bool(value).map_or_else(|| value.to_vec(), |truth| truth.to_string().into_bytes())
        }
        Some(ValueType::Color) => match color::parse(value) {
            Some(_) => value.to_vec(),
            None => {
                let message = message([
                    &"invalid color value: " as _,
                    &value as _,
                    &"\nfatal: cannot parse color '" as _,
                    &value as _,
                    &"'" as _,
                ]);
                return Err(Error::Failed { message, status: 128 });
            }
        },
    })
}

/// The value of `entry` as `git config --type` prints it. `None` is a value to leave out: an
/// optional path that does not exist, or an invalid value with [`OnInvalid::Skip`]. A path
/// setting without a value is [`Error::Failed`] in either case.
pub fn format_value(
    environment: &Environment,
    entry: &Entry,
    value_type: ValueType,
    on_invalid: OnInvalid,
) -> Result<Option<Vec<u8>>> {
    if value_type == ValueType::Path {
        let value = entry.value.as_deref().ok_or_else(|| Error::failed(missing_value(&entry.key)))?;
        return Ok(setting_path(environment, value)?.map(|path| path.into_os_string().into_vec()));
    }
    match formatted(environment, entry, value_type) {
        Err(_) if on_invalid == OnInvalid::Skip => Ok(None),
        result => result.map(Some),
    }
}

fn formatted(environment: &Environment, entry: &Entry, value_type: ValueType) -> Result<Vec<u8>> {
    let (key, value, origin) = (&entry.key[..], entry.value.as_deref(), Some(&entry.origin));
    let present = || value.ok_or_else(|| Error::failed(missing_value(key)));
    Ok(match value_type {
        ValueType::Bool => boolean(key, value)?.to_string().into_bytes(),
        ValueType::Int => integer(key, value.unwrap_or_default(), origin, i64::MAX)?.to_string().into_bytes(),
        ValueType::BoolOrInt => boolean_or_integer(key, value, origin)?.into_bytes(),
        ValueType::BoolOrStr => {
            let value = value.unwrap_or(b"true");
            parse_bool(value).map_or_else(|| value.to_vec(), |truth| truth.to_string().into_bytes())
        }
        ValueType::Path => present()?.to_vec(),
        ValueType::ExpiryDate => {
            let value = present()?;
            let invalid = || {
                Error::failed(message([
                    &"'" as _,
                    &value as _,
                    &"' for '" as _,
                    &key as _,
                    &"' is not a valid timestamp" as _,
                ]))
            };
            date::parse_expiry_date(value, date::now(environment)).ok_or_else(invalid)?.to_string().into_bytes()
        }
        ValueType::Color => {
            let value = present()?;
            color::parse(value)
                .ok_or_else(|| Error::failed(message([&"invalid color value: " as _, &value as _])))?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Scope;

    fn entry(value: Option<&str>) -> Entry {
        Entry {
            key: b"a.b".to_vec(),
            value: value.map(|value| value.as_bytes().to_vec()),
            scope: Scope::Local,
            origin: Origin::File { path: std::path::Path::new("f").into(), line: 1 },
        }
    }

    fn format(value: Option<&str>, value_type: ValueType, on_invalid: OnInvalid) -> Result<Option<String>> {
        let text = format_value(&Environment::default(), &entry(value), value_type, on_invalid)?;
        Ok(text.map(|text| String::from_utf8(text).unwrap()))
    }

    #[test]
    fn values_print_in_their_canonical_spelling() {
        let print = |value, value_type| format(value, value_type, OnInvalid::Fail).unwrap().unwrap();
        assert_eq!(print(Some("yes"), ValueType::Bool), "true");
        assert_eq!(print(None, ValueType::Bool), "true");
        assert_eq!(print(Some("3g"), ValueType::Int), "3221225472");
        assert_eq!(print(Some("off"), ValueType::BoolOrInt), "false");
        assert_eq!(print(Some("1k"), ValueType::BoolOrInt), "1024");
        assert_eq!(print(Some("1"), ValueType::BoolOrStr), "true");
        assert_eq!(print(Some("x"), ValueType::BoolOrStr), "x");
        assert_eq!(print(None, ValueType::BoolOrStr), "true");
        assert_eq!(print(Some("red"), ValueType::Color), "\x1b[31m");
    }

    #[test]
    fn invalid_values_fail_with_their_place_or_are_left_out() {
        let fail = |value, value_type| format(value, value_type, OnInvalid::Fail).unwrap_err();
        let number = "bad numeric config value '3g' for 'a.b' in file f: out of range";
        assert_eq!(fail(Some("3g"), ValueType::BoolOrInt), Error::fatal(number));
        assert_eq!(fail(None, ValueType::Color), Error::failed("missing value for 'a.b'"));
        assert_eq!(fail(None, ValueType::Path), Error::failed("missing value for 'a.b'"));
        assert_eq!(format(Some("3g"), ValueType::BoolOrInt, OnInvalid::Skip), Ok(None));
        assert_eq!(format(None, ValueType::Int, OnInvalid::Skip), Ok(None));
    }

    #[test]
    fn stored_values_are_checked_and_normalized() {
        let store = |value: &str, value_type| normalize_value(b"a.b", value.as_bytes(), Some(value_type));
        assert_eq!(store("1M", ValueType::Int).unwrap(), b"1048576");
        assert_eq!(store("~/x", ValueType::Path).unwrap(), b"~/x");
        assert_eq!(store("red", ValueType::Color).unwrap(), b"red");
        assert_eq!(store("x", ValueType::Bool), Err(Error::fatal("bad boolean config value 'x' for 'a.b'")));
        assert_eq!(store("x", ValueType::Color).unwrap_err().status(), 128);
    }
}
