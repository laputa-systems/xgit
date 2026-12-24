//! Typed configuration values for `git config --type`: parsing on write and formatting
//! on read, with upstream's canonical spellings and diagnostics.

use crate::color;
use crate::config::{Entry, Origin};
use crate::date;
use crate::environment::Environment;
use crate::error::message;
use crate::{Error, Result, system};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValueType {
    None,
    Bool,
    Int,
    BoolOrInt,
    Path,
    ExpiryDate,
    Color,
    BoolOrStr,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NumberError {
    InvalidUnit,
    OutOfRange,
}

impl NumberError {
    fn text(self) -> &'static str {
        match self {
            Self::InvalidUnit => "invalid unit",
            Self::OutOfRange => "out of range",
        }
    }
}

/// Upstream `git_parse_maybe_bool_text`: only the names, not numbers.
pub fn parse_maybe_bool_text(value: Option<&[u8]>) -> Option<bool> {
    let Some(value) = value else { return Some(true) };
    if value.is_empty() {
        return Some(false);
    }
    if ["true", "yes", "on"].iter().any(|word| value.eq_ignore_ascii_case(word.as_bytes())) {
        return Some(true);
    }
    if ["false", "no", "off"].iter().any(|word| value.eq_ignore_ascii_case(word.as_bytes())) {
        return Some(false);
    }
    None
}

fn parse_signed(value: &[u8]) -> Result<i64, NumberError> {
    if value.is_empty() {
        return Err(NumberError::InvalidUnit);
    }
    let mut at = 0;
    while at < value.len() && value[at].is_ascii_whitespace() {
        at += 1;
    }
    let mut negative = false;
    if at < value.len() && matches!(value[at], b'+' | b'-') {
        negative = value[at] == b'-';
        at += 1;
    }
    if at == value.len() {
        return Err(NumberError::InvalidUnit);
    }
    let (radix, start_digits) = if value.get(at) == Some(&b'0')
        && matches!(value.get(at + 1), Some(b'x' | b'X'))
    {
        (16u32, at + 2)
    } else if value.get(at) == Some(&b'0') {
        (8u32, at)
    } else {
        (10u32, at)
    };
    let mut cursor = start_digits;
    let mut magnitude: i128 = 0;
    let mut digits = 0usize;
    while cursor < value.len() {
        let byte = value[cursor];
        let digit = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'a'..=b'f' => u32::from(byte - b'a') + 10,
            b'A'..=b'F' => u32::from(byte - b'A') + 10,
            _ => break,
        };
        if digit >= radix {
            break;
        }
        magnitude = magnitude
            .checked_mul(i128::from(radix))
            .and_then(|value| value.checked_add(i128::from(digit)))
            .ok_or(NumberError::OutOfRange)?;
        digits += 1;
        cursor += 1;
    }
    if digits == 0 {
        return Err(NumberError::InvalidUnit);
    }
    let factor: i128 = match &value[cursor..] {
        b"" => 1,
        b"k" | b"K" => 1 << 10,
        b"m" | b"M" => 1 << 20,
        b"g" | b"G" => 1 << 30,
        _ => return Err(NumberError::InvalidUnit),
    };
    let magnitude = magnitude.checked_mul(factor).ok_or(NumberError::OutOfRange)?;
    let signed = if negative { -magnitude } else { magnitude };
    i64::try_from(signed).map_err(|_| NumberError::OutOfRange)
}

fn parse_maybe_bool(value: Option<&[u8]>) -> Option<bool> {
    if let Some(text) = parse_maybe_bool_text(value) {
        return Some(text);
    }
    let value = value?;
    parse_signed(value).ok().map(|number| number != 0)
}

fn format_number_error(key: &[u8], value: &[u8], origin: Option<&Origin>, reason: NumberError) -> Error {
    let mut text = b"bad numeric config value '".to_vec();
    text.extend_from_slice(value);
    text.extend_from_slice(b"' for '");
    text.extend_from_slice(key);
    text.push(b'\'');
    if let Some(origin) = origin {
        match origin {
            Origin::File { path, .. } => {
                text.extend_from_slice(b" in file ");
                text.extend_from_slice(path.as_os_str().as_encoded_bytes());
            }
            Origin::Stdin { .. } => text.extend_from_slice(b" in standard input"),
            Origin::Blob { name, .. } => {
                text.extend_from_slice(b" in blob ");
                text.extend_from_slice(name);
            }
            Origin::CommandLine => text.extend_from_slice(b" in command line"),
        }
    }
    text.extend_from_slice(b": ");
    text.extend_from_slice(reason.text().as_bytes());
    Error::Fatal(text)
}

fn bool_error(key: &[u8], value: &[u8]) -> Error {
    let mut text = b"bad boolean config value '".to_vec();
    text.extend_from_slice(value);
    text.extend_from_slice(b"' for '");
    text.extend_from_slice(key);
    text.push(b'\'');
    Error::Fatal(text)
}

/// Upstream `normalize_value`: canonicalizes a value being written.
pub fn normalize_value(
    _environment: &Environment,
    key: &[u8],
    value: &[u8],
    value_type: Option<ValueType>,
) -> Result<Vec<u8>> {
    let Some(value_type) = value_type.filter(|ty| *ty != ValueType::None) else {
        return Ok(value.to_vec());
    };
    match value_type {
        ValueType::None | ValueType::Path | ValueType::ExpiryDate => Ok(value.to_vec()),
        ValueType::Int => parse_signed(value)
            .map(|number| number.to_string().into_bytes())
            .map_err(|reason| format_number_error(key, value, None, reason)),
        ValueType::Bool => parse_maybe_bool(Some(value))
            .map(|truth| if truth { b"true".to_vec() } else { b"false".to_vec() })
            .ok_or_else(|| bool_error(key, value)),
        ValueType::BoolOrInt => {
            if let Some(truth) = parse_maybe_bool_text(Some(value)) {
                return Ok(if truth { b"true".to_vec() } else { b"false".to_vec() });
            }
            parse_signed(value)
                .map(|number| number.to_string().into_bytes())
                .map_err(|reason| format_number_error(key, value, None, reason))
        }
        ValueType::BoolOrStr => {
            if let Some(truth) = parse_maybe_bool(Some(value)) {
                Ok(if truth { b"true".to_vec() } else { b"false".to_vec() })
            } else {
                Ok(value.to_vec())
            }
        }
        ValueType::Color => match color::parse(value) {
            Some(_) => Ok(value.to_vec()),
            None => {
                let mut text = b"cannot parse color '".to_vec();
                text.extend_from_slice(value);
                text.push(b'\'');
                Err(Error::Fatal(text))
            }
        },
    }
}

/// Upstream `config_error_nonbool` followed by the parser's error for the failed callback.
fn missing_nonbool(key: &[u8], origin: &Origin) -> Error {
    let mut text = b"missing value for '".to_vec();
    text.extend_from_slice(key);
    text.push(b'\'');
    match origin {
        Origin::File { path, line } => {
            text.extend_from_slice(format!("\nfatal: bad config line {line} in file ").as_bytes());
            text.extend_from_slice(path.as_os_str().as_encoded_bytes());
        }
        Origin::Stdin { line } => {
            text.extend_from_slice(
                format!("\nfatal: bad config line {line} in standard input").as_bytes(),
            );
        }
        Origin::Blob { name, line } => {
            text.extend_from_slice(format!("\nfatal: bad config line {line} in blob ").as_bytes());
            text.extend_from_slice(name);
        }
        Origin::CommandLine => {}
    }
    Error::Failed { message: text, status: 128 }
}

/// The result of formatting one value under `--type`.
pub enum Formatted {
    Value(Vec<u8>),
    Skip,
}

/// Formats one config entry's value as upstream `format_config` does for a type.
pub fn format_value(
    environment: &Environment,
    entry: &Entry,
    value_type: ValueType,
    gently: bool,
) -> Result<Formatted> {
    let value = entry.value.as_deref();
    match value_type {
        ValueType::None => Ok(value.map_or(Formatted::Skip, |value| Formatted::Value(value.to_vec()))),
        ValueType::Int => {
            let Some(value) = value else {
                if gently {
                    return Ok(Formatted::Skip);
                }
                return Err(format_number_error(
                    &entry.key,
                    b"",
                    Some(&entry.origin),
                    NumberError::InvalidUnit,
                ));
            };
            if gently {
                match parse_signed(value) {
                    Ok(number) => Ok(Formatted::Value(number.to_string().into_bytes())),
                    Err(_) => Ok(Formatted::Skip),
                }
            } else {
                parse_signed(value)
                    .map(|number| Formatted::Value(number.to_string().into_bytes()))
                    .map_err(|reason| format_number_error(&entry.key, value, Some(&entry.origin), reason))
            }
        }
        ValueType::Bool => {
            if gently {
                match parse_maybe_bool(value) {
                    Some(truth) => Ok(Formatted::Value(
                        if truth { b"true".to_vec() } else { b"false".to_vec() },
                    )),
                    None => Ok(Formatted::Skip),
                }
            } else {
                match parse_maybe_bool(value) {
                    Some(truth) => Ok(Formatted::Value(
                        if truth { b"true".to_vec() } else { b"false".to_vec() },
                    )),
                    None => Err(bool_error(&entry.key, value.unwrap_or(b""))),
                }
            }
        }
        ValueType::BoolOrInt => {
            let text = if let Some(truth) = parse_maybe_bool_text(value) {
                Some(if truth { b"true".to_vec() } else { b"false".to_vec() })
            } else {
                let Some(value) = value else {
                    return if gently {
                        Ok(Formatted::Skip)
                    } else {
                        Err(format_number_error(
                            &entry.key,
                            b"",
                            Some(&entry.origin),
                            NumberError::InvalidUnit,
                        ))
                    };
                };
                match parse_signed(value) {
                    Ok(number) => Some(number.to_string().into_bytes()),
                    Err(reason) => {
                        if gently {
                            None
                        } else {
                            return Err(format_number_error(
                                &entry.key,
                                value,
                                Some(&entry.origin),
                                reason,
                            ));
                        }
                    }
                }
            };
            Ok(text.map_or(Formatted::Skip, Formatted::Value))
        }
        ValueType::BoolOrStr => {
            if let Some(truth) = parse_maybe_bool(value) {
                Ok(Formatted::Value(if truth { b"true".to_vec() } else { b"false".to_vec() }))
            } else {
                Ok(Formatted::Value(value.unwrap_or(b"").to_vec()))
            }
        }
        ValueType::Path => {
            let Some(value) = value else {
                if gently {
                    return Ok(Formatted::Skip);
                }
                return Err(missing_nonbool(&entry.key, &entry.origin));
            };
            let (optional, rest) = match value.strip_prefix(b":(optional)") {
                Some(rest) => (true, rest),
                None => (false, value),
            };
            match crate::config::read::expand_config_path(environment, rest, optional) {
                Ok(Some(path)) => Ok(Formatted::Value(path)),
                Ok(None) => Ok(Formatted::Skip),
                Err(error) => Err(error),
            }
        }
        ValueType::ExpiryDate => {
            let Some(value) = value else {
                if gently {
                    return Ok(Formatted::Skip);
                }
                return Err(Error::Failed {
                    message: message([&"missing value for '" as _, &entry.key as _, &"'" as _]),
                    status: 1,
                });
            };
            match parse_expiry_date(value) {
                Some(timestamp) => Ok(Formatted::Value(timestamp.to_string().into_bytes())),
                None => {
                    if gently {
                        Ok(Formatted::Skip)
                    } else {
                        Err(Error::Failed {
                            message: message([
                                &"'" as _,
                                &value as _,
                                &"' for '" as _,
                                &entry.key as _,
                                &"' is not a valid timestamp" as _,
                            ]),
                            status: 1,
                        })
                    }
                }
            }
        }
        ValueType::Color => {
            if gently {
                let Some(value) = value else { return Ok(Formatted::Skip) };
                return match color::parse(value) {
                    Some(parsed) => Ok(Formatted::Value(parsed)),
                    None => Ok(Formatted::Skip),
                };
            }
            let Some(value) = value else {
                return Err(Error::Failed {
                    message: message([&"missing value for '" as _, &entry.key as _, &"'" as _]),
                    status: 1,
                });
            };
            match color::parse(value) {
                Some(parsed) => Ok(Formatted::Value(parsed)),
                None => Err(Error::Failed {
                    message: message([&"invalid color value: " as _, &value as _]),
                    status: 1,
                }),
            }
        }
    }
}

/// Upstream `parse_expiry_date`: a timestamp, `never`, `all`/`now`, or an approximate date.
pub fn parse_expiry_date(value: &[u8]) -> Option<i64> {
    if value == b"never" || value == b"false" {
        return Some(0);
    }
    if value == b"all" || value == b"now" {
        return Some(i64::MAX);
    }
    if let Some((timestamp, _)) = date::parse_date_basic(value) {
        return Some(timestamp);
    }
    approxidate(value)
}

fn is_alpha(byte: u8) -> bool {
    byte.is_ascii_alphabetic()
}

fn match_string(date: &[u8], word: &[u8]) -> usize {
    let mut index = 0usize;
    while index < date.len() {
        let left = date[index];
        let right = word.get(index).copied().unwrap_or(0);
        if left == right || left.eq_ignore_ascii_case(&right) {
            index += 1;
            continue;
        }
        if !left.is_ascii_alphanumeric() {
            break;
        }
        return 0;
    }
    if index < word.len() && word[index] != 0 && index < date.len() {
        return 0;
    }
    index
}

#[derive(Clone, Copy)]
struct Tm {
    year: i32,
    mon: i32,
    mday: i32,
    hour: i32,
    min: i32,
    sec: i32,
    wday: i32,
}

impl Tm {
    fn from_local(local: system::LocalTime) -> Self {
        Self {
            year: local.year,
            mon: local.month - 1,
            mday: local.day,
            hour: local.hour,
            min: local.minute,
            sec: local.second,
            wday: local.weekday,
        }
    }

    fn to_local(self) -> system::LocalTime {
        system::LocalTime {
            year: self.year,
            month: self.mon + 1,
            day: self.mday,
            hour: self.hour,
            minute: self.min,
            second: self.sec,
            weekday: self.wday,
        }
    }
}

fn update_tm(tm: &mut Tm, now: &Tm, mut sec: i64) -> i64 {
    if tm.mday < 0 {
        let offset = tm.mday + 1;
        if sec == 0 && offset < 0 {
            sec = i64::from(-offset) * 24 * 60 * 60;
        }
        tm.mday = now.mday;
    }
    if tm.mon < 0 {
        tm.mon = now.mon;
    }
    if tm.year < 0 {
        tm.year = now.year;
        if tm.mon > now.mon {
            tm.year -= 1;
        }
    }
    let epoch = system::from_local_time(&tm.to_local()).unwrap_or(0) - sec;
    if let Some(local) = system::to_local_time(epoch) {
        *tm = Tm::from_local(local);
    }
    epoch
}

fn pending_number(tm: &mut Tm, number: &mut i32) {
    let value = *number;
    if value != 0 {
        *number = 0;
        if tm.mday < 0 && value < 32 {
            tm.mday = value;
        } else if tm.mon < 0 && value < 13 {
            tm.mon = value - 1;
        } else if tm.year < 0 {
            if value > 1969 && value < 2100 {
                tm.year = value;
            } else if value > 69 && value < 100 {
                tm.year = 1900 + value;
            } else if value < 38 {
                tm.year = 2000 + value;
            }
        }
    }
}

fn set_time(hour: i64, minute: i64, second: i64, tm: &mut Tm) -> bool {
    if (0..=24).contains(&hour) && (0..60).contains(&minute) && (0..=60).contains(&second) {
        tm.hour = hour as i32;
        tm.min = minute as i32;
        tm.sec = second as i32;
        true
    } else {
        false
    }
}

fn parse_decimal(bytes: &[u8], at: &mut usize) -> i64 {
    let mut value: i64 = 0;
    while *at < bytes.len() && bytes[*at].is_ascii_digit() {
        value = value
            .saturating_mul(10)
            .saturating_add(i64::from(bytes[*at] - b'0'));
        *at += 1;
    }
    value
}

fn approxidate(value: &[u8]) -> Option<i64> {
    let now_epoch = date::current_time();
    let now = Tm::from_local(system::to_local_time(now_epoch)?);
    let mut tm = now;
    tm.year = -1;
    tm.mon = -1;
    tm.mday = -1;
    let mut number = 0i32;
    let mut touched = false;
    let mut at = 0usize;
    let months = [
        "January", "February", "March", "April", "May", "June", "July", "August",
        "September", "October", "November", "December",
    ];
    let weekdays = [
        "Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday",
    ];
    let numbers = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
        "ten",
    ];
    let specials = [
        "yesterday", "noon", "midnight", "tea", "PM", "AM", "never", "now", "today",
    ];
    let units: [(&[u8], i64); 5] = [
        (b"seconds", 1),
        (b"minutes", 60),
        (b"hours", 60 * 60),
        (b"days", 24 * 60 * 60),
        (b"weeks", 7 * 24 * 60 * 60),
    ];
    while at < value.len() {
        let byte = value[at];
        if is_alpha(byte) {
            let start = at;
            while at < value.len() && is_alpha(value[at]) {
                at += 1;
            }
            let word = &value[start..at];
            let slice = &value[start..];
            let mut handled = false;
            for (index, month) in months.iter().enumerate() {
                if match_string(slice, month.as_bytes()) >= 3 {
                    tm.mon = index as i32;
                    touched = true;
                    handled = true;
                    break;
                }
            }
            if !handled {
                for special in specials {
                    if match_string(slice, special.as_bytes()) == special.len() {
                        touched = true;
                        handled = true;
                        match special {
                            "noon" => {
                                pending_number(&mut tm, &mut number);
                                if tm.mday < 0 && tm.hour < 12 {
                                    tm.mday = -2;
                                }
                                tm.hour = 12;
                                tm.min = 0;
                                tm.sec = 0;
                            }
                            "midnight" => {
                                pending_number(&mut tm, &mut number);
                                if tm.mday < 0 && tm.hour < 0 {
                                    tm.mday = -2;
                                }
                                tm.hour = 0;
                                tm.min = 0;
                                tm.sec = 0;
                            }
                            "tea" => {
                                pending_number(&mut tm, &mut number);
                                if tm.mday < 0 && tm.hour < 17 {
                                    tm.mday = -2;
                                }
                                tm.hour = 17;
                                tm.min = 0;
                                tm.sec = 0;
                            }
                            "PM" | "AM" => {
                                let n = number;
                                number = 0;
                                let mut hour = tm.hour;
                                if n != 0 {
                                    hour = n;
                                    tm.min = 0;
                                    tm.sec = 0;
                                }
                                tm.hour = if special == "PM" {
                                    (hour % 12) + 12
                                } else {
                                    hour % 12
                                };
                            }
                            "never" => {
                                number = 0;
                                tm.year = 1970;
                                tm.mon = 0;
                                tm.mday = 1;
                                tm.hour = 0;
                                tm.min = 0;
                                tm.sec = 0;
                            }
                            "now" => {
                                number = 0;
                                let _ = update_tm(&mut tm, &now, 0);
                            }
                            "today" => {
                                number = 0;
                                tm.mday = -1;
                                let _ = update_tm(&mut tm, &now, 0);
                            }
                            _ => {
                                number = 0;
                                tm.mday = -1;
                                let _ = update_tm(&mut tm, &now, 24 * 60 * 60);
                            }
                        }
                        break;
                    }
                }
            }
            if !handled && number == 0 {
                for (index, name) in numbers.iter().enumerate() {
                    if word.eq_ignore_ascii_case(name.as_bytes()) {
                        number = index as i32;
                        touched = true;
                        handled = true;
                        break;
                    }
                }
                if !handled && word.eq_ignore_ascii_case(b"last") {
                    number = 1;
                    touched = true;
                    handled = true;
                }
            }
            if !handled && number != 0 {
                for (unit, length) in units {
                    let len = unit.len();
                    if match_string(slice, unit) >= len - 1 {
                        let seconds = length.saturating_mul(i64::from(number));
                        let _ = update_tm(&mut tm, &now, seconds);
                        number = 0;
                        touched = true;
                        handled = true;
                        break;
                    }
                }
            }
            if !handled && number != 0 {
                if match_string(slice, b"months") >= 5 {
                    let _ = update_tm(&mut tm, &now, 0);
                    let mut month = tm.mon - number;
                    number = 0;
                    while month < 0 {
                        month += 12;
                        tm.year -= 1;
                    }
                    tm.mon = month;
                    touched = true;
                    handled = true;
                } else if match_string(slice, b"years") >= 4 {
                    let _ = update_tm(&mut tm, &now, 0);
                    tm.year -= number;
                    number = 0;
                    touched = true;
                    handled = true;
                }
            }
            if !handled && number != 0 {
                for (index, name) in weekdays.iter().enumerate() {
                    if match_string(slice, name.as_bytes()) >= 3 {
                        let n = number - 1;
                        number = 0;
                        let mut diff = tm.wday - index as i32;
                        let mut n = n;
                        if diff <= 0 {
                            n += 1;
                        }
                        diff += 7 * n;
                        let _ = update_tm(&mut tm, &now, i64::from(diff) * 24 * 60 * 60);
                        touched = true;
                        break;
                    }
                }
            }
            continue;
        }
        if byte.is_ascii_digit() {
            pending_number(&mut tm, &mut number);
            let mut cursor = at;
            let digit = parse_decimal(value, &mut cursor);
            if cursor < value.len()
                && matches!(value[cursor], b':' | b'.' | b'/' | b'-')
                && value.get(cursor + 1).is_some_and(u8::is_ascii_digit)
            {
                let separator = value[cursor];
                if separator == b':' {
                    let mut after = cursor + 1;
                    let minute = parse_decimal(value, &mut after);
                    let mut second = 0i64;
                    if value.get(after) == Some(&b':')
                        && value.get(after + 1).is_some_and(u8::is_ascii_digit)
                    {
                        after += 1;
                        second = parse_decimal(value, &mut after);
                    }
                    if set_time(digit, minute, second, &mut tm) {
                        touched = true;
                        at = after;
                        continue;
                    }
                }
                touched = true;
                at = cursor;
                continue;
            }
            if digit > i64::from(i32::MAX) {
                return None;
            }
            number = digit as i32;
            touched = true;
            at = cursor;
            continue;
        }
        at += 1;
    }
    pending_number(&mut tm, &mut number);
    if !touched {
        return None;
    }
    Some(update_tm(&mut tm, &now, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_accept_units_bases_and_report_reasons() {
        assert_eq!(parse_signed(b"1k"), Ok(1024));
        assert_eq!(parse_signed(b"01"), Ok(1));
        assert_eq!(parse_signed(b"000"), Ok(0));
        assert_eq!(parse_signed(b"0x10"), Ok(16));
        assert_eq!(parse_signed(b"-2G"), Ok(-(2 << 30)));
        assert_eq!(parse_signed(b"1auto"), Err(NumberError::InvalidUnit));
        assert_eq!(parse_signed(b"9223372036854775807k"), Err(NumberError::OutOfRange));
    }

    #[test]
    fn bool_text_excludes_numbers() {
        assert_eq!(parse_maybe_bool_text(Some(b"yes")), Some(true));
        assert_eq!(parse_maybe_bool_text(Some(b"0")), None);
        assert_eq!(parse_maybe_bool_text(None), Some(true));
        assert_eq!(parse_maybe_bool_text(Some(b"")), Some(false));
    }

    #[test]
    fn expiry_dates_handle_special_absolute_and_relative() {
        assert_eq!(parse_expiry_date(b"never"), Some(0));
        assert_eq!(parse_expiry_date(b"false"), Some(0));
        assert_eq!(parse_expiry_date(b"was-wednesday"), None);
        assert!(parse_expiry_date(b"Fri Jun 4 15:46:55 2010").is_some());
        assert!(parse_expiry_date(b"3.weeks.5.days 00:00").is_some());
        assert!(parse_expiry_date(b"1M").is_some());
        assert!(parse_expiry_date(b"10").is_some());
        assert_eq!(parse_expiry_date(b"abc"), None);
    }
}
