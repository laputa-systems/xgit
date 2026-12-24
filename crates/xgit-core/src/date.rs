//! Parsing and printing dates: the exact parser behind `parse_date`, the native
//! `<timestamp> <tz>` format and local timezone lookup.
//!
//! Exact parsing and printing follow upstream `date.c`. Approximate parsing (`approxidate`)
//! is refused until it has its own faithful implementation.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::environment::Environment;
use crate::{Error, Result};

const TIMESTAMP_MAX: i64 = ((2100 - 1970) * 365 + 32) * 24 * 60 * 60 - 1;

const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

const WEEKDAY_NAMES: [&str; 7] = [
    "Sundays",
    "Mondays",
    "Tuesdays",
    "Wednesdays",
    "Thursdays",
    "Fridays",
    "Saturdays",
];

const TIMEZONE_NAMES: [(&str, i32, i32); 44] = [
    ("IDLW", -12, 0),
    ("NT", -11, 0),
    ("CAT", -10, 0),
    ("HST", -10, 0),
    ("HDT", -10, 1),
    ("YST", -9, 0),
    ("YDT", -9, 1),
    ("PST", -8, 0),
    ("PDT", -8, 1),
    ("MST", -7, 0),
    ("MDT", -7, 1),
    ("CST", -6, 0),
    ("CDT", -6, 1),
    ("EST", -5, 0),
    ("EDT", -5, 1),
    ("AST", -3, 0),
    ("ADT", -3, 1),
    ("WAT", -1, 0),
    ("GMT", 0, 0),
    ("UTC", 0, 0),
    ("Z", 0, 0),
    ("WET", 0, 0),
    ("BST", 0, 1),
    ("CET", 1, 0),
    ("MET", 1, 0),
    ("MEWT", 1, 0),
    ("MEST", 1, 1),
    ("CEST", 1, 1),
    ("MESZ", 1, 1),
    ("FWT", 1, 0),
    ("FST", 1, 1),
    ("EET", 2, 0),
    ("EEST", 2, 1),
    ("WAST", 7, 0),
    ("WADT", 7, 1),
    ("CCT", 8, 0),
    ("JST", 9, 0),
    ("EAST", 10, 0),
    ("EADT", 10, 1),
    ("GST", 10, 0),
    ("NZT", 12, 0),
    ("NZST", 12, 0),
    ("NZDT", 12, 1),
    ("IDLE", 12, 0),
];

/// The `[+-]HHMM` timezone number converted to minutes east of UTC.
pub fn tz_to_minutes(tz: i32) -> i32 {
    let minutes = if tz < 0 { -tz } else { tz };
    let minutes = (minutes / 100) * 60 + (minutes % 100);
    if tz < 0 { -minutes } else { minutes }
}

/// Minutes east of UTC converted to the `[+-]HHMM` timezone number.
pub fn minutes_to_tz(minutes: i32) -> i32 {
    let tz = if minutes < 0 { -minutes } else { minutes };
    let tz = (tz / 60) * 100 + (tz % 60);
    if minutes < 0 { -tz } else { tz }
}

/// Seconds since the epoch for the broken-down UTC fields, as upstream `tm_to_time_t`.
fn tm_to_epoch(tm: &Tm) -> i64 {
    const MDAYS: [i64; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let year = i64::from(tm.year) - 70;
    let month = i64::from(tm.mon);
    let mut day = i64::from(tm.mday);
    if !(0..=129).contains(&year) || !(0..=11).contains(&month) {
        return -1;
    }
    if (tm.hour < 0) || (tm.min < 0) || (tm.sec < 0) {
        return -1;
    }
    if month < 2 || (year + 2) % 4 != 0 {
        day -= 1;
    }
    (year * 365 + (year + 1) / 4 + MDAYS[month as usize] + day) * 24 * 60 * 60
        + i64::from(tm.hour) * 60 * 60
        + i64::from(tm.min) * 60
        + i64::from(tm.sec)
}

#[derive(Clone, Copy, Debug)]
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
    fn empty() -> Self {
        Self { year: -1, mon: -1, mday: -1, hour: -1, min: -1, sec: -1, wday: 0 }
    }

    fn from_epoch_utc(epoch: i64) -> Option<Self> {
        let days = epoch.div_euclid(86_400);
        let secs = epoch.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        let year = i32::try_from(year).ok()?;
        Some(Self {
            year: year - 1900,
            mon: month - 1,
            mday: day,
            hour: (secs / 3600) as i32,
            min: ((secs % 3600) / 60) as i32,
            sec: (secs % 60) as i32,
            wday: (days + 4).rem_euclid(7) as i32,
        })
    }
}

fn civil_from_days(days: i64) -> (i64, i32, i32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as i32, d as i32)
}

fn days_from_civil(year: i64, month: i32, day: i32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (i64::from(month) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: i32) -> i32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn epoch_year(epoch: i64) -> i64 {
    civil_from_days(epoch.div_euclid(86_400)).0
}

/// Formats `<timestamp> <[+-]HHMM>`, as upstream `date_string`.
pub fn date_string(timestamp: i64, offset_minutes: i32) -> Vec<u8> {
    let (sign, offset) = if offset_minutes < 0 {
        ('-', -i64::from(offset_minutes))
    } else {
        ('+', i64::from(offset_minutes))
    };
    format!("{timestamp} {sign}{:02}{:02}", offset / 60, offset % 60).into_bytes()
}

/// The current time in seconds since the epoch.
pub fn current_time() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

/// Today's timestamp and local timezone offset, as upstream `datestamp`.
pub fn datestamp(environment: &Environment, now: i64) -> Vec<u8> {
    let seconds = local_offset_seconds(environment, now).unwrap_or(0);
    let minutes = (seconds / 60) as i32;
    date_string(now, minutes)
}

/// Upstream `parse_date_basic`: returns the UTC timestamp and offset in minutes.
pub fn parse_date_basic(environment: &Environment, date: &[u8]) -> Option<(i64, i32)> {
    let mut tm = Tm::empty();
    let mut offset: i32 = -1;
    let mut tm_gmt = false;

    if let Some(rest) = date.strip_prefix(b"@")
        && let Some(parsed) = match_object_header_date(rest)
    {
        return Some(parsed);
    }

    let mut at_index = 0;
    while at_index < date.len() {
        let c = date[at_index];
        if c == 0 || c == b'\n' {
            break;
        }
        let matched = if c.is_ascii_alphabetic() {
            match_alpha(&date[at_index..], &mut tm, &mut offset)
        } else if c.is_ascii_digit() {
            match_digit(date, at_index, &mut tm, &mut offset, &mut tm_gmt)
        } else if (c == b'-' || c == b'+') && at(date, at_index + 1).is_ascii_digit() {
            match_tz(date, at_index, &mut offset)
        } else {
            0
        };
        at_index += if matched == 0 { 1 } else { matched };
    }

    let mut timestamp = tm_to_epoch(&tm);
    if timestamp == -1 {
        return None;
    }

    if offset == -1 {
        let temp_time = mktime_local(environment, &tm)?;
        if timestamp > temp_time {
            offset = ((timestamp - temp_time) / 60) as i32;
        } else {
            offset = -((temp_time - timestamp) / 60) as i32;
        }
    }

    if !tm_gmt {
        let offset_seconds = i64::from(offset) * 60;
        if offset_seconds > 0 && offset_seconds > timestamp {
            return None;
        }
        if offset_seconds < 0 && -offset_seconds > TIMESTAMP_MAX - timestamp {
            return None;
        }
        timestamp -= offset_seconds;
    }

    Some((timestamp, offset))
}

/// Upstream `parse_date`: the result is the native `<timestamp> <tz>` text.
pub fn parse_date(environment: &Environment, date: &[u8]) -> Option<Vec<u8>> {
    let (timestamp, offset) = parse_date_basic(environment, date)?;
    Some(date_string(timestamp, offset))
}

/// Approximate date parsing is not implemented yet.
pub fn parse_approxidate(_environment: &Environment, _date: &[u8]) -> Result<i64> {
    Err(Error::unsupported("approximate date parsing"))
}

fn at(bytes: &[u8], index: usize) -> u8 {
    bytes.get(index).copied().unwrap_or(0)
}

fn parse_unsigned(bytes: &[u8], start: usize) -> (u64, usize) {
    let mut index = start;
    let mut value: u64 = 0;
    let mut overflow = false;
    while let Some(&byte) = bytes.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        let digit = u64::from(byte - b'0');
        match value.checked_mul(10).and_then(|v| v.checked_add(digit)) {
            Some(next) => value = next,
            None => overflow = true,
        }
        index += 1;
    }
    (if overflow { u64::MAX } else { value }, index)
}

fn match_string(date: &[u8], word: &str) -> usize {
    let word = word.as_bytes();
    let mut index = 0;
    while index < date.len() {
        let d = date[index];
        let w = at(word, index);
        if d == w || d.eq_ignore_ascii_case(&w) {
            index += 1;
            continue;
        }
        if !d.is_ascii_alphanumeric() {
            break;
        }
        return 0;
    }
    index
}

fn skip_alpha(date: &[u8]) -> usize {
    let mut index = 0;
    loop {
        index += 1;
        if !at(date, index).is_ascii_alphabetic() {
            break;
        }
    }
    index
}

fn match_alpha(date: &[u8], tm: &mut Tm, offset: &mut i32) -> usize {
    for (index, name) in MONTH_NAMES.iter().enumerate() {
        let matched = match_string(date, name);
        if matched >= 3 {
            tm.mon = index as i32;
            return matched;
        }
    }
    for (index, name) in WEEKDAY_NAMES.iter().enumerate() {
        let matched = match_string(date, name);
        if matched >= 3 {
            tm.wday = index as i32;
            return matched;
        }
    }
    for &(name, zone_offset, dst) in &TIMEZONE_NAMES {
        let matched = match_string(date, name);
        if matched >= 3 || matched == name.len() {
            if *offset == -1 {
                *offset = 60 * (zone_offset + dst);
            }
            return matched;
        }
    }
    if match_string(date, "PM") == 2 {
        tm.hour = (tm.hour % 12) + 12;
        return 2;
    }
    if match_string(date, "AM") == 2 {
        tm.hour %= 12;
        return 2;
    }
    if at(date, 0) == b'T' && at(date, 1).is_ascii_digit() && tm.hour == -1 {
        tm.min = 0;
        tm.sec = 0;
        return 1;
    }
    skip_alpha(date)
}

fn set_date(
    year: i64,
    month: i64,
    day: i64,
    now_tm: Option<&Tm>,
    now: i64,
    tm: &mut Tm,
) -> i32 {
    if !((1..=12).contains(&month) && (1..=31).contains(&day)) {
        return -1;
    }
    let mut target = *tm;
    target.mon = (month - 1) as i32;
    target.mday = day as i32;
    if year == -1 {
        let Some(now_tm) = now_tm else {
            tm.mon = target.mon;
            tm.mday = target.mday;
            return 1;
        };
        target.year = now_tm.year;
    } else if (1970..2100).contains(&year) {
        target.year = (year - 1900) as i32;
    } else if year > 70 && year < 100 {
        target.year = year as i32;
    } else if year < 38 {
        target.year = (year + 100) as i32;
    } else {
        return -1;
    }
    if now_tm.is_none() {
        *tm = target;
        return 0;
    }
    let specified = tm_to_epoch(&target);
    if specified != -1 && now + 10 * 24 * 3600 < specified {
        return -1;
    }
    tm.mon = target.mon;
    tm.mday = target.mday;
    if year != -1 {
        tm.year = target.year;
    }
    0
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

fn is_date_known(tm: &Tm) -> bool {
    tm.year != -1 && tm.mon != -1 && tm.mday != -1
}

fn nodate(tm: &Tm) -> bool {
    tm.year < 0 && tm.mon < 0 && tm.mday < 0 && tm.hour < 0 && tm.min < 0 && tm.sec < 0
}

fn maybe_iso8601(tm: &Tm) -> bool {
    tm.hour == -1 && tm.min == 0 && tm.sec == 0
}

fn match_multi_number(
    num: i64,
    separator: u8,
    bytes: &[u8],
    start: usize,
    after_number: usize,
    tm: &mut Tm,
    now: i64,
) -> usize {
    let (num2, after_second) = parse_unsigned(bytes, after_number + 1);
    let num2 = i64::try_from(num2).unwrap_or(i64::MAX);
    let mut end = after_second;
    let mut num3: i64 = -1;
    if at(bytes, end) == separator && at(bytes, end + 1).is_ascii_digit() {
        let (parsed, after_third) = parse_unsigned(bytes, end + 1);
        num3 = i64::try_from(parsed).unwrap_or(i64::MAX);
        end = after_third;
    }
    match separator {
        b':' => {
            if num3 < 0 {
                num3 = 0;
            }
            if set_time(num, num2, num3, tm) {
                if at(bytes, end) == b'.' && at(bytes, end + 1).is_ascii_digit() && is_date_known(tm) {
                    let (_, after_fraction) = parse_unsigned(bytes, end + 1);
                    end = after_fraction;
                }
            } else {
                return 0;
            }
        }
        b'-' | b'/' | b'.' => {
            let now = if now == 0 { current_time() } else { now };
            let now_tm = Tm::from_epoch_utc(now);
            let now_tm = now_tm.as_ref();
            if num > 70
                && (set_date(num, num2, num3, None, now, tm) == 0
                    || set_date(num, num3, num2, None, now, tm) == 0)
            {
                return end - start;
            }
            if separator != b'.' && set_date(num3, num, num2, now_tm, now, tm) == 0 {
                return end - start;
            }
            if set_date(num3, num2, num, now_tm, now, tm) == 0 {
                return end - start;
            }
            if separator == b'.' && set_date(num3, num, num2, now_tm, now, tm) == 0 {
                return end - start;
            }
            return 0;
        }
        _ => return 0,
    }
    end - start
}

fn match_digit(
    bytes: &[u8],
    start: usize,
    tm: &mut Tm,
    offset: &mut i32,
    tm_gmt: &mut bool,
) -> usize {
    let (num, end) = parse_unsigned(bytes, start);
    if num >= 100_000_000
        && nodate(tm)
        && let Ok(epoch) = i64::try_from(num)
        && let Some(parsed) = Tm::from_epoch_utc(epoch)
    {
        *tm = parsed;
        *tm_gmt = true;
        return end - start;
    }

    let separator = at(bytes, end);
    if matches!(separator, b':' | b'.' | b'/' | b'-') && at(bytes, end + 1).is_ascii_digit() {
        let matched = match_multi_number(num as i64, separator, bytes, start, end, tm, 0);
        if matched != 0 {
            return matched;
        }
    }

    let mut digits = 0;
    while at(bytes, start + digits).is_ascii_digit() {
        digits += 1;
    }

    if digits == 8 || digits == 6 {
        let num1 = (num / 10_000) as i64;
        let num2 = ((num % 10_000) / 100) as i64;
        let num3 = (num % 100) as i64;
        if digits == 8 {
            let _ = set_date(num1, num2, num3, None, current_time(), tm);
            return end - start;
        }
        if set_time(num1, num2, num3, tm)
            && at(bytes, end) == b'.'
            && at(bytes, end + 1).is_ascii_digit()
        {
            let (_, after_fraction) = parse_unsigned(bytes, end + 1);
            return after_fraction - start;
        }
        return end - start;
    }

    if maybe_iso8601(tm) {
        let mut num1 = i64::from(num as u32);
        let mut num2 = 0;
        if digits == 4 {
            num1 = i64::from((num / 100) as u32);
            num2 = i64::from((num % 100) as u32);
        }
        if (digits == 4 || digits == 2) && !nodate(tm) && set_time(num1, num2, 0, tm) {
            return digits;
        }
        tm.min = -1;
        tm.sec = -1;
    }

    if digits == 4 {
        if num <= 1400 && *offset == -1 {
            let minutes = (num % 100) as i32;
            let hours = (num / 100) as i32;
            *offset = hours * 60 + minutes;
        } else if num > 1900 && num < 2100 {
            tm.year = (num - 1900) as i32;
        }
        return digits;
    }

    if digits > 2 {
        return digits;
    }

    if num > 0 && num < 32 && tm.mday < 0 {
        tm.mday = num as i32;
        return digits;
    }

    if digits == 2 && tm.year < 0 {
        if num < 10 && tm.mday >= 0 {
            tm.year = (num + 100) as i32;
            return digits;
        }
        if num >= 70 {
            tm.year = num as i32;
            return digits;
        }
    }

    if num > 0 && num < 13 && tm.mon < 0 {
        tm.mon = (num - 1) as i32;
    }

    digits
}

fn match_tz(bytes: &[u8], start: usize, offset: &mut i32) -> usize {
    let (mut hour, after) = parse_unsigned(bytes, start + 1);
    let mut end = after;
    let mut minutes: u64 = 0;
    if end - (start + 1) == 4 {
        minutes = hour % 100;
        hour /= 100;
    } else if end - (start + 1) != 2 {
        minutes = 99;
    } else if at(bytes, end) == b':' {
        let (parsed, after_minutes) = parse_unsigned(bytes, end + 1);
        end = after_minutes;
        minutes = parsed;
        if end - (start + 1) != 5 {
            minutes = 99;
        }
    }
    if minutes < 60 && hour < 24 {
        let mut value = (hour * 60 + minutes) as i32;
        if at(bytes, start) == b'-' {
            value = -value;
        }
        *offset = value;
    }
    end - start
}

fn match_object_header_date(date: &[u8]) -> Option<(i64, i32)> {
    if !at(date, 0).is_ascii_digit() {
        return None;
    }
    let (stamp, end) = parse_unsigned(date, 0);
    let sign = at(date, end + 1);
    if at(date, end) != b' ' || stamp == u64::MAX || (sign != b'+' && sign != b'-') {
        return None;
    }
    let digits_start = end + 2;
    let mut ofs: i64 = 0;
    for index in 0..4 {
        let byte = at(date, digits_start + index);
        if !byte.is_ascii_digit() {
            return None;
        }
        ofs = ofs * 10 + i64::from(byte - b'0');
    }
    let after = at(date, digits_start + 4);
    if after != 0 && after != b'\n' {
        return None;
    }
    let mut minutes = tz_to_minutes(ofs as i32);
    if sign == b'-' {
        minutes = -minutes;
    }
    Some((i64::try_from(stamp).ok()?, minutes))
}

fn mktime_local(environment: &Environment, tm: &Tm) -> Option<i64> {
    let fields = tm_to_epoch(tm);
    if fields < 0 {
        return None;
    }
    let mut guess = fields;
    for _ in 0..3 {
        let offset = local_offset_seconds(environment, guess).unwrap_or(0);
        let next = fields - offset;
        if next == guess {
            break;
        }
        guess = next;
    }
    // The returned value must correspond to local wall clock time; recompute once more.
    let offset = local_offset_seconds(environment, guess).unwrap_or(0);
    let result = fields - offset;
    let check = local_offset_seconds(environment, result).unwrap_or(0);
    Some(fields - check)
}

/// Seconds east of UTC at `epoch` for the process timezone.
fn local_offset_seconds(environment: &Environment, epoch: i64) -> Option<i64> {
    let tz = environment.get("TZ");
    match tz {
        Some(value) => {
            let mut bytes = value.as_bytes();
            if let Some(rest) = bytes.strip_prefix(b":") {
                bytes = rest;
            }
            if bytes.is_empty() {
                return Some(0);
            }
            if let Some(data) = zone_file(bytes)
                && let Some(zone) = parse_tzif(&data)
            {
                return zone.offset_at(epoch);
            }
            if let Some(posix) = PosixTz::parse(bytes) {
                return Some(posix.offset_at(epoch));
            }
            None
        }
        None => {
            let data = std::fs::read("/etc/localtime").ok()?;
            let zone = parse_tzif(&data)?;
            zone.offset_at(epoch)
        }
    }
}

fn zone_file(name: &[u8]) -> Option<Vec<u8>> {
    if name.starts_with(b"/") {
        let path = PathBuf::from(OsString::from_vec(name.to_vec()));
        return std::fs::read(path).ok();
    }
    for base in ["/usr/share/zoneinfo/", "/var/db/timezone/zoneinfo/"] {
        let mut path = OsString::from(base);
        path.push(OsStr::from_bytes(name));
        if let Ok(data) = std::fs::read(PathBuf::from(path)) {
            return Some(data);
        }
    }
    None
}

struct Zone {
    transitions: Vec<i64>,
    indices: Vec<u8>,
    offsets: Vec<(i32, bool)>,
    footer: Option<PosixTz>,
}

struct Block {
    end: usize,
    transitions: Vec<i64>,
    indices: Vec<u8>,
    offsets: Vec<(i32, bool)>,
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(at..at + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

fn parse_tzif_block(data: &[u8], header: usize, width: usize) -> Option<Block> {
    if data.get(header..header + 4)? != b"TZif" {
        return None;
    }
    let isut = be_u32(data, header + 20)? as usize;
    let isstd = be_u32(data, header + 24)? as usize;
    let leap = be_u32(data, header + 28)? as usize;
    let time_count = be_u32(data, header + 32)? as usize;
    let type_count = be_u32(data, header + 36)? as usize;
    let char_count = be_u32(data, header + 40)? as usize;
    if type_count == 0 {
        return None;
    }
    let mut position = header + 44;
    let mut transitions = Vec::with_capacity(time_count);
    for _ in 0..time_count {
        let bytes = data.get(position..position + width)?;
        let value = if width == 4 {
            i64::from(i32::from_be_bytes(bytes.try_into().ok()?))
        } else {
            i64::from_be_bytes(bytes.try_into().ok()?)
        };
        transitions.push(value);
        position += width;
    }
    let indices = data.get(position..position + time_count)?.to_vec();
    position += time_count;
    let mut offsets = Vec::with_capacity(type_count);
    for _ in 0..type_count {
        let bytes = data.get(position..position + 6)?;
        let offset = i32::from_be_bytes(bytes[..4].try_into().ok()?);
        let is_dst = bytes[4] != 0;
        offsets.push((offset, is_dst));
        position += 6;
    }
    position = position
        .checked_add(char_count)?
        .checked_add(leap.checked_mul(width + 4)?)?
        .checked_add(isstd)?
        .checked_add(isut)?;
    if position > data.len() {
        return None;
    }
    Some(Block { end: position, transitions, indices, offsets })
}

fn parse_tzif(data: &[u8]) -> Option<Zone> {
    if data.len() < 44 || data.get(..4)? != b"TZif" {
        return None;
    }
    let version = data[4];
    let first = parse_tzif_block(data, 0, 4)?;
    let (block, footer) = if version >= b'2' {
        let second = parse_tzif_block(data, first.end, 8)?;
        let mut position = second.end;
        let footer = if data.get(position) == Some(&b'\n') {
            position += 1;
            let end = data[position..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(data.len(), |relative| position + relative);
            PosixTz::parse(&data[position..end])
        } else {
            None
        };
        (second, footer)
    } else {
        (first, None)
    };
    Some(Zone {
        transitions: block.transitions,
        indices: block.indices,
        offsets: block.offsets,
        footer,
    })
}

impl Zone {
    fn offset_at(&self, epoch: i64) -> Option<i64> {
        if self.offsets.is_empty() {
            return None;
        }
        if self.transitions.is_empty() {
            if let Some(footer) = &self.footer {
                return Some(footer.offset_at(epoch));
            }
            let index = self.offsets.iter().position(|&(_, dst)| !dst).unwrap_or(0);
            return Some(i64::from(self.offsets[index].0));
        }
        let last = *self.transitions.last()?;
        if epoch > last
            && let Some(footer) = &self.footer
        {
            return Some(footer.offset_at(epoch));
        }
        let after = self.transitions.partition_point(|&transition| transition <= epoch);
        if after == 0 {
            let index = self.offsets.iter().position(|&(_, dst)| !dst).unwrap_or(0);
            return Some(i64::from(self.offsets[index].0));
        }
        let type_index = usize::from(*self.indices.get(after - 1)?);
        self.offsets.get(type_index).map(|&(offset, _)| i64::from(offset))
    }
}

struct PosixTz {
    std_offset: i64,
    dst: Option<DstRule>,
}

struct DstRule {
    dst_offset: i64,
    start: Rule,
    end: Rule,
}

enum Rule {
    MonthWeekDay { month: i32, week: i32, day: i32, time: i64 },
    Julian1 { day: i32, time: i64 },
    Julian0 { day: i32, time: i64 },
}

impl Rule {
    fn epoch(&self, year: i32, base_offset: i64) -> i64 {
        match self {
            Self::MonthWeekDay { month, week, day, time } => {
                let first_days = days_from_civil(i64::from(year), *month, 1);
                let first_wday = (first_days + 4).rem_euclid(7) as i32;
                let mut dom = 1 + (day - first_wday).rem_euclid(7) + (week - 1) * 7;
                let limit = days_in_month(year, *month);
                if *week == 5 && dom > limit {
                    dom -= 7;
                }
                days_from_civil(i64::from(year), *month, dom) * 86_400 + time - base_offset
            }
            Self::Julian1 { day, time } => {
                let offset = day - 1 + i32::from(is_leap(year) && *day >= 60);
                (days_from_civil(i64::from(year), 1, 1) + i64::from(offset)) * 86_400 + time
                    - base_offset
            }
            Self::Julian0 { day, time } => {
                (days_from_civil(i64::from(year), 1, 1) + i64::from(*day)) * 86_400 + time
                    - base_offset
            }
        }
    }
}

impl PosixTz {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let (_, mut position) = parse_tz_name(bytes, 0)?;
        let (west, next) = parse_offset(bytes, position)?;
        position = next;
        let std_offset = -west;
        if position >= bytes.len() {
            return Some(Self { std_offset, dst: None });
        }
        let (_, next) = parse_tz_name(bytes, position)?;
        position = next;
        let dst_offset = if matches!(at(bytes, position), b'0'..=b'9' | b'+' | b'-') {
            let (west, next) = parse_offset(bytes, position)?;
            position = next;
            -west
        } else {
            std_offset + 3600
        };
        if position >= bytes.len() {
            return Some(Self { std_offset, dst: None });
        }
        if at(bytes, position) != b',' {
            return None;
        }
        position += 1;
        let (start, next) = parse_rule(bytes, position)?;
        position = next;
        if at(bytes, position) != b',' {
            return None;
        }
        position += 1;
        let (end, next) = parse_rule(bytes, position)?;
        position = next;
        if position != bytes.len() {
            return None;
        }
        Some(Self {
            std_offset,
            dst: Some(DstRule { dst_offset, start, end }),
        })
    }

    fn offset_at(&self, epoch: i64) -> i64 {
        let Some(dst) = &self.dst else {
            return self.std_offset;
        };
        let year = i32::try_from(epoch_year(epoch)).unwrap_or(1970);
        let start = dst.start.epoch(year, self.std_offset);
        let end = dst.end.epoch(year, dst.dst_offset);
        let in_dst = if start <= end {
            epoch >= start && epoch < end
        } else {
            epoch >= start || epoch < end
        };
        if in_dst { dst.dst_offset } else { self.std_offset }
    }
}

fn parse_tz_name(bytes: &[u8], start: usize) -> Option<(&[u8], usize)> {
    if at(bytes, start) == b'<' {
        let end = bytes[start + 1..].iter().position(|&byte| byte == b'>')? + start + 1;
        if end == start + 1 {
            return None;
        }
        return Some((&bytes[start + 1..end], end + 1));
    }
    let mut end = start;
    while at(bytes, end).is_ascii_alphabetic() {
        end += 1;
    }
    if end == start {
        None
    } else {
        Some((&bytes[start..end], end))
    }
}

fn parse_offset(bytes: &[u8], start: usize) -> Option<(i64, usize)> {
    let mut position = start;
    let mut sign = 1i64;
    match at(bytes, position) {
        b'-' => {
            sign = -1;
            position += 1;
        }
        b'+' => position += 1,
        _ => {}
    }
    let (hours, next) = parse_unsigned(bytes, position);
    if next == position {
        return None;
    }
    position = next;
    let mut seconds = i64::try_from(hours).ok()? * 3600;
    if at(bytes, position) == b':' {
        let (minutes, next) = parse_unsigned(bytes, position + 1);
        if next == position + 1 {
            return None;
        }
        position = next;
        seconds += i64::try_from(minutes).ok()? * 60;
        if at(bytes, position) == b':' {
            let (secs, next) = parse_unsigned(bytes, position + 1);
            if next == position + 1 {
                return None;
            }
            position = next;
            seconds += i64::try_from(secs).ok()?;
        }
    }
    Some((sign * seconds, position))
}

fn parse_rule(bytes: &[u8], start: usize) -> Option<(Rule, usize)> {
    let mut position = start;
    let (mut rule, next) = if at(bytes, position) == b'M' {
        let (month, next) = parse_unsigned(bytes, position + 1);
        if at(bytes, next) != b'.' {
            return None;
        }
        let (week, next) = parse_unsigned(bytes, next + 1);
        if at(bytes, next) != b'.' {
            return None;
        }
        let (day, next) = parse_unsigned(bytes, next + 1);
        if !(1..=12).contains(&month) || !(1..=5).contains(&week) || day > 6 {
            return None;
        }
        (
            Rule::MonthWeekDay {
                month: month as i32,
                week: week as i32,
                day: day as i32,
                time: 2 * 3600,
            },
            next,
        )
    } else if at(bytes, position) == b'J' {
        let (day, next) = parse_unsigned(bytes, position + 1);
        if !(1..=365).contains(&day) || next == position + 1 {
            return None;
        }
        (Rule::Julian1 { day: day as i32, time: 2 * 3600 }, next)
    } else {
        let (day, next) = parse_unsigned(bytes, position);
        if day > 365 || next == position {
            return None;
        }
        (Rule::Julian0 { day: day as i32, time: 2 * 3600 }, next)
    };
    position = next;
    if at(bytes, position) == b'/' {
        let (time, next) = parse_offset(bytes, position + 1)?;
        if next == position + 1 {
            return None;
        }
        position = next;
        rule = match rule {
            Rule::MonthWeekDay { month, week, day, .. } => Rule::MonthWeekDay { month, week, day, time },
            Rule::Julian1 { day, .. } => Rule::Julian1 { day, time },
            Rule::Julian0 { day, .. } => Rule::Julian0 { day, time },
        };
    }
    Some((rule, position))
}
#[cfg(test)]
mod tests {
    use super::*;

    fn env_with_tz(tz: &str) -> Environment {
        let mut environment = Environment::default();
        environment.set("TZ", tz);
        environment
    }

    #[test]
    fn raw_timestamps_and_offsets_round_trip() {
        let environment = env_with_tz("UTC");
        let parsed = parse_date(&environment, b"1112354055 +0200").unwrap();
        assert_eq!(parsed, b"1112354055 +0200");
        assert_eq!(parse_date(&environment, b"@1234567890 -0700").unwrap(), b"1234567890 -0700");
        assert_eq!(parse_date_basic(&environment, b"2005-04-07T22:13:13 +0200").unwrap(), (1_112_904_793, 120));
        assert!(parse_date(&environment, b"not a date").is_none());
    }

    #[test]
    fn datestamp_uses_local_offset() {
        let environment = env_with_tz("UTC");
        assert_eq!(datestamp(&environment, 1_700_000_000), b"1700000000 +0000");
        let west = env_with_tz("PST8");
        assert_eq!(datestamp(&west, 1_700_000_000), b"1700000000 -0800");
    }

    #[test]
    fn timezone_numbers_convert_both_ways() {
        assert_eq!(tz_to_minutes(-100), -60);
        assert_eq!(tz_to_minutes(530), 330);
        assert_eq!(minutes_to_tz(-60), -100);
        assert_eq!(minutes_to_tz(330), 530);
    }

    #[test]
    fn local_zone_file_answers_known_transitions() {
        let zone = env_with_tz("America/Los_Angeles");
        let timestamp = parse_date_basic(&zone, b"2026-01-15 12:00:00 -0800").unwrap();
        assert_eq!(date_string(timestamp.0, timestamp.1), b"1768507200 -0800");
        // Without an explicit zone the wall clock is interpreted in the zone's offset.
        let local = parse_date_basic(&zone, b"2026-01-15 12:00:00").unwrap();
        assert_eq!(date_string(local.0, local.1), b"1768507200 -0800");
    }
}
