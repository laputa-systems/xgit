//! Parsing and printing dates: the exact parser behind `parse_date`, the native
//! `<timestamp> <tz>` format and local timezone lookup.
//!
//! Exact parsing and printing follow upstream `date.c`. Local time conversion and
//! `mktime` come from `system`, which asks the C library. Approximate parsing
//! (`approxidate`) is refused until it has its own faithful implementation.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::system;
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

    /// The time to print and its zone. Like upstream, a time outside the calendar prints as the
    /// epoch in UTC.
    fn shown(timestamp: i64, tz: i32) -> (Self, i32) {
        let local = timestamp.checked_add(i64::from(tz_to_minutes(tz)) * 60);
        match local.and_then(Self::from_epoch_utc) {
            Some(tm) => (tm, tz),
            None => (Self { year: 70, mon: 0, mday: 1, hour: 0, min: 0, sec: 0, wday: 4 }, 0),
        }
    }

    fn from_epoch_utc(epoch: i64) -> Option<Self> {
        let days = epoch.div_euclid(86_400);
        let secs = epoch.rem_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        let year = i32::try_from(year - 1900).ok().filter(|year| *year <= i32::MAX - 1900)?;
        Some(Self {
            year,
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

/// Formats `<timestamp> <[+-]HHMM>`, as upstream `date_string`.
pub fn date_string(timestamp: i64, offset_minutes: i32) -> Vec<u8> {
    let (sign, offset) = if offset_minutes < 0 {
        ('-', -i64::from(offset_minutes))
    } else {
        ('+', i64::from(offset_minutes))
    };
    format!("{timestamp} {sign}{:02}{:02}", offset / 60, offset % 60).into_bytes()
}

/// `2005-04-07`, upstream `DATE_SHORT`. `tz` is a `[+-]HHMM` number, as in objects.
pub fn show_short(timestamp: i64, tz: i32) -> String {
    let (tm, _) = Tm::shown(timestamp, tz);
    format!("{:04}-{:02}-{:02}", tm.year + 1900, tm.mon + 1, tm.mday)
}

/// `Thu, 7 Apr 2005 15:13:13 -0700`, upstream `DATE_RFC2822`.
pub fn show_rfc2822(timestamp: i64, tz: i32) -> String {
    let (tm, tz) = Tm::shown(timestamp, tz);
    let weekday = &WEEKDAY_NAMES[tm.wday as usize][..3];
    let month = &MONTH_NAMES[tm.mon as usize][..3];
    let (year, day) = (tm.year + 1900, tm.mday);
    format!("{weekday}, {day} {month} {year} {:02}:{:02}:{:02} {tz:+05}", tm.hour, tm.min, tm.sec)
}

/// The current time in seconds since the epoch.
pub fn current_time() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

/// Today's timestamp and local timezone offset, as upstream `datestamp`.
pub fn datestamp(now: i64) -> Vec<u8> {
    let offset = tz_to_minutes(local_time_tzoffset(now));
    date_string(now, offset)
}

/// Upstream `local_time_tzoffset`: the local timezone at `epoch`, in `[+-]HHMM` form.
fn local_time_tzoffset(epoch: i64) -> i32 {
    let Some(tm) = local_tm(epoch) else {
        return 0;
    };
    let local_epoch = tm_to_epoch(&tm);
    if local_epoch == -1 {
        return 0;
    }
    let (eastwest, offset) = if local_epoch < epoch {
        (-1, epoch - local_epoch)
    } else {
        (1, local_epoch - epoch)
    };
    minutes_to_tz((offset / 60) as i32) * eastwest
}

fn local_tm(epoch: i64) -> Option<Tm> {
    let local = system::to_local_time(epoch)?;
    Some(Tm {
        year: local.year.checked_sub(1900)?,
        mon: local.month.checked_sub(1)?,
        mday: local.day,
        hour: local.hour,
        min: local.minute,
        sec: local.second,
        wday: local.weekday,
    })
}

/// Upstream `parse_date_basic`: returns the UTC timestamp and offset in minutes.
pub fn parse_date_basic(date: &[u8]) -> Option<(i64, i32)> {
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
        let temp_time = mktime_local(&tm)?;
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
pub fn parse_date(date: &[u8]) -> Option<Vec<u8>> {
    let (timestamp, offset) = parse_date_basic(date)?;
    Some(date_string(timestamp, offset))
}

/// Approximate date parsing is not implemented yet.
pub fn parse_approxidate(_date: &[u8]) -> Result<i64> {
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

fn mktime_local(tm: &Tm) -> Option<i64> {
    let time = system::LocalTime {
        year: tm.year.checked_add(1900)?,
        month: tm.mon.checked_add(1)?,
        day: tm.mday,
        hour: tm.hour,
        minute: tm.min,
        second: tm.sec,
        weekday: 0,
    };
    system::from_local_time(&time)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_dates_match_upstream() {
        assert_eq!(show_rfc2822(1_112_911_993, -700), "Thu, 7 Apr 2005 15:13:13 -0700");
        assert_eq!(show_rfc2822(0, 0), "Thu, 1 Jan 1970 00:00:00 +0000");
        assert_eq!(show_rfc2822(i64::MAX, 200), "Thu, 1 Jan 1970 00:00:00 +0000");
        assert_eq!(show_short(1_112_911_993, 200), "2005-04-08");
        assert_eq!(show_short(951_782_400, 0), "2000-02-29");
    }

    #[test]
    fn raw_timestamps_and_offsets_round_trip() {
        let parsed = parse_date(b"1112354055 +0200").unwrap();
        assert_eq!(parsed, b"1112354055 +0200");
        assert_eq!(parse_date(b"@1234567890 -0700").unwrap(), b"1234567890 -0700");
        assert_eq!(parse_date_basic(b"2005-04-07T22:13:13 +0200").unwrap(), (1_112_904_793, 120));
        assert!(parse_date(b"not a date").is_none());
    }

    #[test]
    fn date_string_uses_explicit_offsets() {
        assert_eq!(date_string(1_700_000_000, 0), b"1700000000 +0000");
        assert_eq!(date_string(1_700_000_000, -480), b"1700000000 -0800");
        assert_eq!(date_string(1_700_000_000, 330), b"1700000000 +0530");
    }

    #[test]
    fn timezone_numbers_convert_both_ways() {
        assert_eq!(tz_to_minutes(-100), -60);
        assert_eq!(tz_to_minutes(530), 330);
        assert_eq!(minutes_to_tz(-60), -100);
        assert_eq!(minutes_to_tz(330), 530);
    }

    #[test]
    fn explicit_offsets_answer_known_dates() {
        let timestamp = parse_date_basic(b"2026-01-15 12:00:00 -0800").unwrap();
        assert_eq!(date_string(timestamp.0, timestamp.1), b"1768507200 -0800");
    }
}
