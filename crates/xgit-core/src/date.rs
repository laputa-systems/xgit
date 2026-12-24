//! Parsing and printing dates: the exact parser behind `parse_date`, the
//! approximate parser behind `approxidate_careful`, the date-mode formats and
//! the local-time display variants, ported from upstream `date.c`.
//!
//! Current time is an explicit parameter wherever upstream reads the clock (or
//! `GIT_TEST_DATE_NOW`); the `current_time` wrappers exist for callers that
//! pass the real clock. Local time conversion and `mktime` come from `system`,
//! which asks the C library.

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

const WEEKDAY_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const WEEKDAY_FULL: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTH_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTH_FULL: [&str; 12] = [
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

/// The date formats of upstream `enum date_mode_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateModeType {
    Normal,
    Human,
    Relative,
    Short,
    Iso8601,
    Iso8601Strict,
    Rfc2822,
    Strftime,
    Raw,
    Unix,
}

/// How `show_date` renders a timestamp, as upstream `struct date_mode`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DateMode {
    pub kind: DateModeType,
    pub local: bool,
    /// The `format:` bytes after the colon, present only for [`DateModeType::Strftime`].
    pub strftime_format: Option<Vec<u8>>,
}

impl Default for DateMode {
    fn default() -> Self {
        Self::from_type(DateModeType::Normal)
    }
}

impl DateMode {
    pub fn from_type(kind: DateModeType) -> Self {
        Self { kind, local: false, strftime_format: None }
    }
}

/// Upstream `date_overflows`: whether an instant cannot be passed to the C time functions.
pub fn date_overflows(timestamp: i64) -> bool {
    let unsigned = timestamp as u64;
    if unsigned == u64::MAX {
        return true;
    }
    let sys = timestamp;
    unsigned != sys as u64 || (unsigned < 1) != (sys < 1)
}

fn date_overflows_unsigned(timestamp: u64) -> bool {
    if timestamp == u64::MAX {
        return true;
    }
    let sys = timestamp as i64;
    timestamp != sys as u64 || (timestamp < 1) != (sys < 1)
}

/// The `[+-]HHMM` timezone number converted to minutes east of UTC.
pub fn tz_to_minutes(tz: i32) -> i32 {
    let tz = i64::from(tz);
    let minutes = if tz < 0 { -tz } else { tz };
    let minutes = (minutes / 100) * 60 + (minutes % 100);
    (if tz < 0 { -minutes } else { minutes }) as i32
}

/// Minutes east of UTC converted to the `[+-]HHMM` timezone number.
pub fn minutes_to_tz(minutes: i32) -> i32 {
    let minutes = i64::from(minutes);
    let tz = if minutes < 0 { -minutes } else { minutes };
    let tz = (tz / 60) * 100 + (tz % 60);
    (if minutes < 0 { -tz } else { tz }) as i32
}

/// Seconds since the epoch for the broken-down fields, as upstream `tm_to_time_t`.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

    fn zero() -> Self {
        Self { year: 0, mon: 0, mday: 0, hour: 0, min: 0, sec: 0, wday: 0 }
    }

    /// Broken-down UTC fields for an epoch, as `gmtime_r`. `None` when unrepresentable.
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

fn days_from_civil(year: i64, month: i32, day: i32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = i64::from(month) + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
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
    let mode = DateMode::from_type(DateModeType::Short);
    show_date(timestamp, tz, &mode, 0)
        .and_then(|bytes| String::from_utf8(bytes).map_err(|_| Error::fatal("short date")))
        .or_else(|_| {
            show_date(0, 0, &mode, 0).and_then(|bytes| {
                String::from_utf8(bytes).map_err(|_| Error::fatal("short date"))
            })
        })
        .unwrap_or_default()
}

/// `Thu, 7 Apr 2005 15:13:13 -0700`, upstream `DATE_RFC2822`.
pub fn show_rfc2822(timestamp: i64, tz: i32) -> String {
    let mode = DateMode::from_type(DateModeType::Rfc2822);
    show_date(timestamp, tz, &mode, 0)
        .and_then(|bytes| String::from_utf8(bytes).map_err(|_| Error::fatal("rfc2822 date")))
        .or_else(|_| {
            show_date(0, 0, &mode, 0).and_then(|bytes| {
                String::from_utf8(bytes).map_err(|_| Error::fatal("rfc2822 date"))
            })
        })
        .unwrap_or_default()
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
    let offset = match local_tm(now) {
        Some(tm) => {
            let local = tm_to_epoch(&tm);
            let difference = if local == -1 { -1 - now } else { local - now };
            (difference / 60) as i32
        }
        None => 0,
    };
    date_string(now, offset)
}

fn from_local_time(local: system::LocalTime) -> Option<Tm> {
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

fn local_tm(epoch: i64) -> Option<Tm> {
    from_local_time(system::to_local_time(epoch)?)
}

fn mktime_tm(tm: &Tm) -> Option<i64> {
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

/// Upstream `local_time_tzoffset`: fills `tm` with local fields and returns the
/// local zone at `epoch` in `[+-]HHMM` form.
fn local_time_tzoffset(epoch: i64, tm: &mut Tm) -> i32 {
    let Some(local) = local_tm(epoch) else {
        return 0;
    };
    *tm = local;
    let local_epoch = tm_to_epoch(tm);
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

/// Upstream `local_tzoffset`: the local zone at `epoch`, refusing overflow as upstream dies.
fn local_tzoffset(epoch: i64) -> Result<i32> {
    if date_overflows(epoch) {
        return Err(Error::fatal(format!("Timestamp too large for this system: {epoch}")));
    }
    let mut tm = Tm::zero();
    Ok(local_time_tzoffset(epoch, &mut tm))
}

fn gm_time_t(time: i64, tz: i32) -> Result<i64> {
    let minutes = i64::from(tz_to_minutes(tz));
    let unsigned = time as u64;
    let shifted = if minutes > 0 {
        let add = (minutes * 60) as u64;
        let Some(sum) = unsigned.checked_add(add) else {
            return Err(Error::fatal(format!("Timestamp+tz too large: {time} +{tz:04}")));
        };
        sum
    } else {
        let subtract = (-minutes * 60) as u64;
        if unsigned < subtract {
            return Err(Error::fatal(format!("Timestamp before Unix epoch: {time} {tz:04}")));
        }
        unsigned - subtract
    };
    if date_overflows_unsigned(shifted) {
        return Err(Error::fatal(format!("Timestamp too large for this system: {shifted}")));
    }
    Ok(shifted as i64)
}

fn time_to_tm(time: i64, tz: i32) -> Result<Option<Tm>> {
    let shifted = gm_time_t(time, tz)?;
    Ok(Tm::from_epoch_utc(shifted))
}

/// Upstream `show_date_relative`: `now` is the reference time.
pub fn show_date_relative(time: i64, now: i64) -> String {
    let now = i128::from(now);
    let time = i128::from(time);
    if now < time {
        return "in the future".to_owned();
    }
    let mut diff = now - time;
    if diff < 90 {
        return if diff == 1 {
            "1 second ago".to_owned()
        } else {
            format!("{diff} seconds ago")
        };
    }
    diff = (diff + 30) / 60;
    if diff < 90 {
        return if diff == 1 {
            "1 minute ago".to_owned()
        } else {
            format!("{diff} minutes ago")
        };
    }
    diff = (diff + 30) / 60;
    if diff < 36 {
        return if diff == 1 {
            "1 hour ago".to_owned()
        } else {
            format!("{diff} hours ago")
        };
    }
    diff = (diff + 12) / 24;
    if diff < 14 {
        return if diff == 1 {
            "1 day ago".to_owned()
        } else {
            format!("{diff} days ago")
        };
    }
    if diff < 70 {
        let weeks = (diff + 3) / 7;
        return if weeks == 1 {
            "1 week ago".to_owned()
        } else {
            format!("{weeks} weeks ago")
        };
    }
    if diff < 365 {
        let months = (diff + 15) / 30;
        return if months == 1 {
            "1 month ago".to_owned()
        } else {
            format!("{months} months ago")
        };
    }
    if diff < 1825 {
        let totalmonths = (diff * 12 * 2 + 365) / (365 * 2);
        let years = totalmonths / 12;
        let months = totalmonths % 12;
        if months != 0 {
            let years = if years == 1 {
                "1 year".to_owned()
            } else {
                format!("{years} years")
            };
            return if months == 1 {
                format!("{years}, 1 month ago")
            } else {
                format!("{years}, {months} months ago")
            };
        }
        return if years == 1 {
            "1 year ago".to_owned()
        } else {
            format!("{years} years ago")
        };
    }
    let years = (diff + 183) / 365;
    if years == 1 {
        "1 year ago".to_owned()
    } else {
        format!("{years} years ago")
    }
}

fn rtrim(mut text: Vec<u8>) -> Vec<u8> {
    while text.last().is_some_and(|byte| byte.is_ascii_whitespace()) {
        text.pop();
    }
    text
}

#[allow(clippy::too_many_arguments, reason = "mirrors upstream arguments")]
fn show_date_normal(
    buffer: &mut Vec<u8>,
    time: i64,
    tm: &Tm,
    tz: i32,
    human_tm: &Tm,
    human_tz: i32,
    local: bool,
    now: i64,
) {
    let mut hide_tz = local || tz == human_tz;
    let hide_year = tm.year == human_tm.year;
    let mut hide_date = false;
    let mut hide_wday = false;
    let mut hide_time = false;
    let mut hide_seconds = false;

    if hide_year && tm.mon == human_tm.mon {
        if tm.mday > human_tm.mday {
            // Future date in the same month: timezones may still matter.
        } else if tm.mday == human_tm.mday {
            hide_date = true;
            hide_wday = true;
        } else if tm.mday + 5 > human_tm.mday {
            hide_date = true;
        }
    }

    if hide_wday {
        buffer.extend_from_slice(show_date_relative(time, now).as_bytes());
        return;
    }

    if human_tm.year != 0 {
        hide_seconds = true;
        hide_tz |= !hide_date;
        hide_wday = !hide_year;
        hide_time = !hide_year;
    }

    if !hide_wday {
        let weekday = WEEKDAY_NAMES[tm.wday as usize].as_bytes();
        buffer.extend_from_slice(&weekday[..3]);
        buffer.push(b' ');
    }
    if !hide_date {
        let month = MONTH_NAMES[tm.mon as usize].as_bytes();
        buffer.extend_from_slice(&month[..3]);
        buffer.push(b' ');
        buffer.extend_from_slice(tm.mday.to_string().as_bytes());
        buffer.push(b' ');
    }
    if !hide_time {
        buffer.extend_from_slice(format!("{:02}:{:02}", tm.hour, tm.min).as_bytes());
        if !hide_seconds {
            buffer.extend_from_slice(format!(":{:02}", tm.sec).as_bytes());
        }
    } else {
        *buffer = rtrim(std::mem::take(buffer));
    }
    if !hide_year {
        buffer.extend_from_slice(format!(" {}", tm.year + 1900).as_bytes());
    }
    if !hide_tz {
        buffer.extend_from_slice(format!(" {:+05}", tz).as_bytes());
    }
}

fn local_zone_name(epoch: i64) -> Vec<u8> {
    // libc's localtime already reads TZ; LocalTime does not expose tm_zone, so
    // the abbreviation is resolved from the same TZ setting or the tzfile.
    let tz = std::env::var_os("TZ").map(|value| {
        use std::os::unix::ffi::OsStrExt as _;
        value.as_bytes().to_vec()
    });
    if let Some(mut tz) = tz {
        if tz.first() == Some(&b':') {
            tz.remove(0);
        }
        if !tz.is_empty() {
            if tz.first() == Some(&b'/') {
                if let Some(name) = tzfile_abbreviation(&tz, epoch) {
                    return name;
                }
            } else {
                if let Some(dir) = std::env::var_os("TZDIR") {
                    use std::os::unix::ffi::OsStrExt as _;
                    let mut path = dir.as_bytes().to_vec();
                    path.push(b'/');
                    path.extend_from_slice(&tz);
                    if let Some(name) = tzfile_abbreviation(&path, epoch) {
                        return name;
                    }
                }
                for directory in [
                    b"/usr/share/zoneinfo/".as_slice(),
                    b"/var/db/timezone/zoneinfo/".as_slice(),
                    b"/usr/share/lib/zoneinfo/".as_slice(),
                ] {
                    let mut path = directory.to_vec();
                    path.extend_from_slice(&tz);
                    if let Some(name) = tzfile_abbreviation(&path, epoch) {
                        return name;
                    }
                }
                if let Some(name) = posix_tz_abbreviation(&tz, epoch) {
                    return name;
                }
            }
        }
    }
    if let Some(name) = tzfile_abbreviation(b"/etc/localtime", epoch) {
        return name;
    }
    posix_tz_abbreviation(b"UTC", epoch).unwrap_or_default()
}

fn tzfile_abbreviation(path: &[u8], epoch: i64) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(path));
    let data = std::fs::read(path).ok()?;
    parse_tzif(&data, epoch)
}

#[derive(Clone, Copy)]
struct TzifCounts {
    isutcnt: usize,
    isstdcnt: usize,
    leapcnt: usize,
    timecnt: usize,
    typecnt: usize,
    charcnt: usize,
}

fn tzif_header(data: &[u8]) -> Option<TzifCounts> {
    if data.get(..4)? != b"TZif" {
        return None;
    }
    let count = |at: usize| -> Option<usize> {
        let bytes = data.get(at..at + 4)?;
        usize::try_from(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])).ok()
    };
    Some(TzifCounts {
        isutcnt: count(20)?,
        isstdcnt: count(24)?,
        leapcnt: count(28)?,
        timecnt: count(32)?,
        typecnt: count(36)?,
        charcnt: count(40)?,
    })
}

fn tzif_block_size(counts: &TzifCounts, time_size: usize, leap_size: usize) -> usize {
    counts
        .timecnt
        .saturating_mul(time_size + 1)
        .saturating_add(counts.typecnt.saturating_mul(6))
        .saturating_add(counts.charcnt)
        .saturating_add(counts.leapcnt.saturating_mul(leap_size))
        .saturating_add(counts.isstdcnt)
        .saturating_add(counts.isutcnt)
}

fn parse_tzif(data: &[u8], epoch: i64) -> Option<Vec<u8>> {
    let version = *data.get(4)?;
    let v1 = tzif_header(data)?;
    if version == b'2' || version == b'3' || version == b'4' {
        let second_header = 44usize.checked_add(tzif_block_size(&v1, 4, 8))?;
        let v2 = tzif_header(data.get(second_header..)?)?;
        let block = data.get(second_header.checked_add(44)?..)?;
        tzif_pick_abbreviation(block, &v2, epoch, 8)
    } else {
        let block = data.get(44..)?;
        tzif_pick_abbreviation(block, &v1, epoch, 4)
    }
}

fn read_be_signed(bytes: &[u8]) -> Option<i64> {
    match bytes.len() {
        4 => Some(i64::from(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))),
        8 => Some(i64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ])),
        _ => None,
    }
}

fn tzif_pick_abbreviation(
    block: &[u8],
    counts: &TzifCounts,
    epoch: i64,
    time_size: usize,
) -> Option<Vec<u8>> {
    if counts.typecnt == 0 {
        return None;
    }
    let indices_at = counts.timecnt.checked_mul(time_size)?;
    let types_at = indices_at.checked_add(counts.timecnt)?;
    let chars_at = types_at.checked_add(counts.typecnt.checked_mul(6)?)?;
    let mut chosen = 0usize;
    for index in 0..counts.timecnt {
        let start = index.checked_mul(time_size)?;
        let transition = read_be_signed(block.get(start..start.checked_add(time_size)?)?)?;
        if transition > epoch {
            break;
        }
        chosen = usize::from(*block.get(indices_at.checked_add(index)?)?);
    }
    if chosen >= counts.typecnt {
        chosen = 0;
    }
    let type_at = types_at.checked_add(chosen.checked_mul(6)?)?;
    let designation = usize::from(*block.get(type_at.checked_add(5)?)?);
    let chars = block.get(chars_at..chars_at.checked_add(counts.charcnt)?)?;
    let tail = chars.get(designation..)?;
    let end = tail.iter().position(|&byte| byte == 0).unwrap_or(tail.len());
    Some(tail[..end].to_vec())
}

fn posix_tz_abbreviation(tz: &[u8], epoch: i64) -> Option<Vec<u8>> {
    let mut at = 0usize;
    let std_name = posix_abbreviation(tz, &mut at)?;
    let std_west = posix_offset(tz, &mut at)?;
    if at >= tz.len() || matches!(tz[at], b',' | b';') {
        return Some(std_name);
    }
    let dst_name = posix_abbreviation(tz, &mut at)?;
    let dst_west = if at < tz.len() && !matches!(tz[at], b',' | b';') {
        posix_offset(tz, &mut at)?
    } else {
        std_west - 3600
    };
    let local = local_tm(epoch)?;
    let local_epoch = tm_to_epoch(&local);
    if local_epoch == -1 {
        return Some(std_name);
    }
    let local_utc_offset = local_epoch - epoch;
    if local_utc_offset == -dst_west && dst_west != std_west {
        Some(dst_name)
    } else {
        Some(std_name)
    }
}

fn posix_abbreviation(tz: &[u8], at: &mut usize) -> Option<Vec<u8>> {
    if tz.get(*at) == Some(&b'<') {
        let start = *at + 1;
        let end = tz.get(start..)?.iter().position(|&byte| byte == b'>')? + start;
        let name = tz.get(start..end)?.to_vec();
        *at = end + 1;
        return Some(name);
    }
    let start = *at;
    while *at < tz.len() && tz[*at].is_ascii_alphabetic() {
        *at += 1;
    }
    if *at == start {
        return None;
    }
    Some(tz[start..*at].to_vec())
}

fn posix_offset(tz: &[u8], at: &mut usize) -> Option<i64> {
    let mut sign: i64 = 1;
    if tz.get(*at) == Some(&b'+') {
        *at += 1;
    } else if tz.get(*at) == Some(&b'-') {
        sign = -1;
        *at += 1;
    }
    let hour_start = *at;
    let mut hours: i64 = 0;
    while *at < tz.len() && tz[*at].is_ascii_digit() {
        hours = hours.checked_mul(10)?.checked_add(i64::from(tz[*at] - b'0'))?;
        *at += 1;
    }
    if *at == hour_start {
        return None;
    }
    let mut minutes: i64 = 0;
    if tz.get(*at) == Some(&b':') {
        *at += 1;
        while *at < tz.len() && tz[*at].is_ascii_digit() {
            minutes = minutes.checked_mul(10)?.checked_add(i64::from(tz[*at] - b'0'))?;
            *at += 1;
        }
    }
    Some(sign * (hours * 3600 + minutes * 60))
}

fn strbuf_addftime(tm: &Tm, tz: i32, format: &[u8], suppress_tz_name: bool) -> Vec<u8> {
    let mut output = Vec::new();
    let mut index = 0usize;
    while index < format.len() {
        let byte = format[index];
        if byte != b'%' {
            output.push(byte);
            index += 1;
            continue;
        }
        let Some(&next) = format.get(index + 1) else {
            output.push(b'%');
            index += 1;
            continue;
        };
        match next {
            b'%' => {
                output.push(b'%');
                index += 2;
            }
            b's' => {
                let seconds = epoch_for_format(tm, tz);
                output.extend_from_slice(seconds.to_string().as_bytes());
                index += 2;
            }
            b'z' => {
                output.extend_from_slice(format!("{:+05}", tz).as_bytes());
                index += 2;
            }
            b'Z' => {
                if !suppress_tz_name {
                    let epoch = tm_to_epoch(tm) - 60 * i64::from(tz_to_minutes(tz));
                    output.extend_from_slice(&local_zone_name(epoch));
                }
                index += 2;
            }
            b'E' | b'O' => {
                let Some(&directive) = format.get(index + 2) else {
                    output.push(b'%');
                    output.push(next);
                    index += 2;
                    continue;
                };
                strftime_directive(
                    &mut output,
                    tm,
                    tz,
                    directive,
                    Pad::Default,
                    suppress_tz_name,
                );
                index += 3;
            }
            b'-' | b'_' | b'0' => {
                let pad = match next {
                    b'-' => Pad::None,
                    b'_' => Pad::Space,
                    _ => Pad::Zero,
                };
                let Some(&directive) = format.get(index + 2) else {
                    output.push(next);
                    index += 2;
                    continue;
                };
                strftime_directive(
                    &mut output,
                    tm,
                    tz,
                    directive,
                    pad,
                    suppress_tz_name,
                );
                index += 3;
            }
            _ => {
                strftime_directive(
                    &mut output,
                    tm,
                    tz,
                    next,
                    Pad::Default,
                    suppress_tz_name,
                );
                index += 2;
            }
        }
    }
    output
}

fn epoch_for_format(tm: &Tm, tz: i32) -> u64 {
    let wall = tm_to_epoch(tm) as u64;
    let subtract = (60i64 * i64::from(tz_to_minutes(tz))) as u64;
    wall.wrapping_sub(subtract)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pad {
    Default,
    None,
    Space,
    Zero,
}

fn push_number(output: &mut Vec<u8>, value: i64, width: usize, default: char, pad: Pad) {
    let effective = match pad {
        Pad::Default => Some(default),
        Pad::None => None,
        Pad::Space => Some(' '),
        Pad::Zero => Some('0'),
    };
    let text = match effective {
        None => value.to_string(),
        Some(' ') => format!("{value:width$}"),
        Some(_) => format!("{value:0width$}"),
    };
    output.extend_from_slice(text.as_bytes());
}

#[allow(clippy::too_many_lines, reason = "one arm per strftime directive")]
fn strftime_directive(
    output: &mut Vec<u8>,
    tm: &Tm,
    tz: i32,
    directive: u8,
    pad: Pad,
    suppress_tz_name: bool,
) {
    let year = i64::from(tm.year) + 1900;
    let wday = tm.wday.rem_euclid(7) as usize;
    let month = tm.mon.clamp(0, 11) as usize;
    let day_number = days_from_civil(year, tm.mon + 1, tm.mday);
    let jan1 = days_from_civil(year, 1, 1);
    let yday = day_number - jan1;
    let iso_wday = if tm.wday == 0 { 7 } else { tm.wday };
    let thursday = day_number + i64::from(4 - iso_wday);
    let (iso_year, _, _) = civil_from_days(thursday);
    let iso_week = (thursday - days_from_civil(iso_year, 1, 1)) / 7 + 1;
    let week_sunday = (yday + 7 - i64::from(tm.wday.rem_euclid(7))) / 7;
    let monday_wday = i64::from((tm.wday + 6).rem_euclid(7));
    let week_monday = (yday + 7 - monday_wday) / 7;
    let hour12 = {
        let hour = tm.hour % 12;
        if hour == 0 { 12 } else { hour }
    };
    let mut text: Vec<u8> = Vec::new();
    match directive {
        b'a' => text.extend_from_slice(WEEKDAY_SHORT[wday].as_bytes()),
        b'A' => text.extend_from_slice(WEEKDAY_FULL[wday].as_bytes()),
        b'b' | b'h' => text.extend_from_slice(MONTH_SHORT[month].as_bytes()),
        b'B' => text.extend_from_slice(MONTH_FULL[month].as_bytes()),
        b'c' => text.extend_from_slice(
            format!(
                "{} {} {:2} {:02}:{:02}:{:02} {}",
                WEEKDAY_SHORT[wday],
                MONTH_SHORT[month],
                tm.mday,
                tm.hour,
                tm.min,
                tm.sec,
                year
            )
            .as_bytes(),
        ),
        b'C' => push_number(&mut text, year.div_euclid(100), 2, '0', pad),
        b'd' => push_number(&mut text, i64::from(tm.mday), 2, '0', pad),
        b'D' | b'x' => text.extend_from_slice(
            format!("{:02}/{:02}/{:02}", tm.mon + 1, tm.mday, year.rem_euclid(100)).as_bytes(),
        ),
        b'e' => push_number(&mut text, i64::from(tm.mday), 2, ' ', pad),
        b'F' => text.extend_from_slice(
            format!("{:04}-{:02}-{:02}", year, tm.mon + 1, tm.mday).as_bytes(),
        ),
        b'g' => push_number(&mut text, iso_year.rem_euclid(100), 2, '0', pad),
        b'G' => push_number(&mut text, iso_year, 4, '0', pad),
        b'H' => push_number(&mut text, i64::from(tm.hour), 2, '0', pad),
        b'I' => push_number(&mut text, i64::from(hour12), 2, '0', pad),
        b'j' => push_number(&mut text, yday + 1, 3, '0', pad),
        b'k' => push_number(&mut text, i64::from(tm.hour), 2, ' ', pad),
        b'l' => push_number(&mut text, i64::from(hour12), 2, ' ', pad),
        b'm' => push_number(&mut text, i64::from(tm.mon + 1), 2, '0', pad),
        b'M' => push_number(&mut text, i64::from(tm.min), 2, '0', pad),
        b'n' => text.push(b'\n'),
        b'p' => text.extend_from_slice(if tm.hour < 12 { b"AM" } else { b"PM" }),
        b'P' => {
            #[cfg(target_os = "macos")]
            text.push(b'P');
            #[cfg(not(target_os = "macos"))]
            text.extend_from_slice(if tm.hour < 12 { b"am" } else { b"pm" });
        }
        b'r' => text.extend_from_slice(
            format!(
                "{:02}:{:02}:{:02} {}",
                hour12,
                tm.min,
                tm.sec,
                if tm.hour < 12 { "AM" } else { "PM" }
            )
            .as_bytes(),
        ),
        b'R' => text.extend_from_slice(format!("{:02}:{:02}", tm.hour, tm.min).as_bytes()),
        b's' => text.extend_from_slice(epoch_for_format(tm, tz).to_string().as_bytes()),
        b'S' => push_number(&mut text, i64::from(tm.sec), 2, '0', pad),
        b't' => text.push(b'\t'),
        b'T' | b'X' => {
            text.extend_from_slice(format!("{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec).as_bytes())
        }
        b'u' => push_number(&mut text, i64::from(iso_wday), 1, '0', pad),
        b'U' => push_number(&mut text, week_sunday, 2, '0', pad),
        b'V' => push_number(&mut text, iso_week, 2, '0', pad),
        b'w' => push_number(&mut text, i64::from(tm.wday.rem_euclid(7)), 1, '0', pad),
        b'W' => push_number(&mut text, week_monday, 2, '0', pad),
        b'y' => push_number(&mut text, year.rem_euclid(100), 2, '0', pad),
        b'Y' => push_number(&mut text, year, 4, '0', pad),
        b'v' => {
            #[cfg(target_os = "macos")]
            text.extend_from_slice(
                format!("{:2}-{}-{:04}", tm.mday, MONTH_SHORT[month], year).as_bytes(),
            );
            #[cfg(not(target_os = "macos"))]
            {
                text.push(b'%');
                text.push(directive);
            }
        }
        b'+' => {
            #[cfg(target_os = "macos")]
            {
                let zone = if suppress_tz_name {
                    b"UTC".to_vec()
                } else {
                    let epoch = tm_to_epoch(tm) - 60 * i64::from(tz_to_minutes(tz));
                    local_zone_name(epoch)
                };
                text.extend_from_slice(WEEKDAY_SHORT[wday].as_bytes());
                text.push(b' ');
                text.extend_from_slice(MONTH_SHORT[month].as_bytes());
                text.push(b' ');
                text.extend_from_slice(format!("{:2}", tm.mday).as_bytes());
                text.push(b' ');
                text.extend_from_slice(
                    format!("{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec).as_bytes(),
                );
                text.push(b' ');
                text.extend_from_slice(&zone);
                text.push(b' ');
                text.extend_from_slice(year.to_string().as_bytes());
            }
            #[cfg(not(target_os = "macos"))]
            {
                text.push(b'%');
                text.push(directive);
            }
        }
        _ => {
            #[cfg(target_os = "macos")]
            text.push(directive);
            #[cfg(not(target_os = "macos"))]
            {
                text.push(b'%');
                text.push(directive);
            }
        }
    }
    output.extend_from_slice(&text);
}

/// Formats a timestamp according to `mode`, as upstream `show_date`.
pub fn show_date(time: i64, mut tz: i32, mode: &DateMode, now: i64) -> Result<Vec<u8>> {
    if mode.kind == DateModeType::Unix {
        return Ok(time.to_string().into_bytes());
    }

    let mut human_tm = Tm::zero();
    let mut human_tz = -1;
    if mode.kind == DateModeType::Human {
        human_tz = local_time_tzoffset(now, &mut human_tm);
    }

    if mode.local {
        tz = local_tzoffset(time)?;
    }

    if mode.kind == DateModeType::Raw {
        return Ok(format!("{time} {:+05}", tz).into_bytes());
    }

    if mode.kind == DateModeType::Relative {
        return Ok(show_date_relative(time, now).into_bytes());
    }

    let mut tm;
    if mode.local {
        tm = local_tm(time);
        if tm.is_none() {
            tm = Tm::from_epoch_utc(0);
            tz = 0;
        }
    } else {
        tm = time_to_tm(time, tz)?;
        if tm.is_none() {
            tm = Tm::from_epoch_utc(0);
            tz = 0;
        }
    }
    let tm = tm.unwrap_or_else(Tm::zero);

    let mut output = Vec::new();
    let text = match mode.kind {
        DateModeType::Short => {
            format!("{:04}-{:02}-{:02}", tm.year + 1900, tm.mon + 1, tm.mday)
        }
        DateModeType::Iso8601 => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {:+05}",
            tm.year + 1900,
            tm.mon + 1,
            tm.mday,
            tm.hour,
            tm.min,
            tm.sec,
            tz
        ),
        DateModeType::Iso8601Strict => {
            let mut text = format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                tm.year + 1900,
                tm.mon + 1,
                tm.mday,
                tm.hour,
                tm.min,
                tm.sec
            );
            if tz == 0 {
                text.push('Z');
            } else {
                let sign = if tz >= 0 { '+' } else { '-' };
                let absolute = tz.unsigned_abs();
                text.push(sign);
                text.push_str(&format!("{:02}:{:02}", absolute / 100, absolute % 100));
            }
            text
        }
        DateModeType::Rfc2822 => format!(
            "{}, {} {} {} {:02}:{:02}:{:02} {:+05}",
            &WEEKDAY_NAMES[tm.wday as usize][..3],
            tm.mday,
            &MONTH_NAMES[tm.mon as usize][..3],
            tm.year + 1900,
            tm.hour,
            tm.min,
            tm.sec,
            tz
        ),
        DateModeType::Strftime => {
            let format = mode.strftime_format.as_deref().unwrap_or_default();
            output = strbuf_addftime(&tm, tz, format, !mode.local);
            return Ok(output);
        }
        _ => {
            show_date_normal(
                &mut output,
                time,
                &tm,
                tz,
                &human_tm,
                human_tz,
                mode.local,
                now,
            );
            return Ok(output);
        }
    };
    Ok(text.into_bytes())
}

/// Upstream `parse_date_basic`: returns the UTC timestamp and offset in minutes.
pub fn parse_date_basic(date: &[u8]) -> Option<(i64, i32)> {
    parse_date_basic_at(date, current_time())
}

/// Upstream `parse_date_basic` with the reference time supplied.
pub fn parse_date_basic_at(date: &[u8], now: i64) -> Option<(i64, i32)> {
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
            match_digit(&date[at_index..], &mut tm, &mut offset, &mut tm_gmt, now)
        } else if (c == b'-' || c == b'+') && at(date, at_index + 1).is_ascii_digit() {
            match_tz(&date[at_index..], &mut offset)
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
        let temp_time = mktime_tm(&tm).unwrap_or(-1);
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
    parse_date_at(date, current_time())
}

/// Upstream `parse_date` with the reference time supplied.
pub fn parse_date_at(date: &[u8], now: i64) -> Option<Vec<u8>> {
    let (timestamp, offset) = parse_date_basic_at(date, now)?;
    Some(date_string(timestamp, offset))
}

fn at(bytes: &[u8], index: usize) -> u8 {
    bytes.get(index).copied().unwrap_or(0)
}

/// Leading decimal digits as `strtoumax`: saturates at `u64::MAX`.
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

/// Leading decimal digits as `strtol`: saturates at `i64::MAX`.
fn parse_signed_digits(bytes: &[u8], start: usize) -> (i64, usize) {
    let mut index = start;
    let mut value: i64 = 0;
    let mut overflow = false;
    while let Some(&byte) = bytes.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        let digit = i64::from(byte - b'0');
        match value.checked_mul(10).and_then(|v| v.checked_add(digit)) {
            Some(next) => value = next,
            None => overflow = true,
        }
        index += 1;
    }
    (if overflow { i64::MAX } else { value }, index)
}

/// `strtol` on a byte slice: skips whitespace, accepts a sign, consumes digits.
fn parse_signed_long(bytes: &[u8]) -> (i64, usize) {
    let mut index = 0usize;
    while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
        index += 1;
    }
    let negative = match bytes.get(index) {
        Some(b'-') => {
            index += 1;
            true
        }
        Some(b'+') => {
            index += 1;
            false
        }
        _ => false,
    };
    let start = index;
    let (value, end) = parse_signed_digits(bytes, start);
    if end == start {
        return (0, 0);
    }
    (if negative { -value } else { value }, end)
}

fn match_string(date: &[u8], word: &str) -> usize {
    let word = word.as_bytes();
    let mut index = 0;
    loop {
        let d = at(date, index);
        if d == 0 {
            return index;
        }
        let w = word.get(index).copied().unwrap_or(0);
        if d == w || d.eq_ignore_ascii_case(&w) {
            index += 1;
            continue;
        }
        if !d.is_ascii_alphanumeric() {
            return index;
        }
        return 0;
    }
}

fn skip_alpha(date: &[u8]) -> usize {
    let mut index = 1;
    while at(date, index).is_ascii_alphabetic() {
        index += 1;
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
    if let Some(now_tm) = now_tm {
        let mut check = *tm;
        check.mon = (month - 1) as i32;
        check.mday = day as i32;
        if year == -1 {
            check.year = now_tm.year;
        } else if (1970..2100).contains(&year) {
            check.year = (year - 1900) as i32;
        } else if year > 70 && year < 100 {
            check.year = year as i32;
        } else if year < 38 {
            check.year = (year + 100) as i32;
        } else {
            return -1;
        }
        let specified = tm_to_epoch(&check);
        if specified != -1 && i128::from(now) + 10 * 24 * 3600 < i128::from(specified) {
            return -1;
        }
        tm.mon = check.mon;
        tm.mday = check.mday;
        if year != -1 {
            tm.year = check.year;
        }
        return 0;
    }
    tm.mon = (month - 1) as i32;
    tm.mday = day as i32;
    if year == -1 {
        return 1;
    }
    if (1970..2100).contains(&year) {
        tm.year = (year - 1900) as i32;
    } else if year > 70 && year < 100 {
        tm.year = year as i32;
    } else if year < 38 {
        tm.year = (year + 100) as i32;
    } else {
        return -1;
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

#[allow(clippy::too_many_arguments, reason = "mirrors upstream match_multi_number")]
fn match_multi_number(
    num: u64,
    separator: u8,
    date: &[u8],
    sep_index: usize,
    tm: &mut Tm,
    now: i64,
) -> usize {
    let mut pos = sep_index + 1;
    let (num2, end2) = parse_signed_digits(date, pos);
    pos = end2;
    let mut num3: i64 = -1;
    if at(date, pos) == separator && at(date, pos + 1).is_ascii_digit() {
        let (parsed, after_third) = parse_signed_digits(date, pos + 1);
        num3 = parsed;
        pos = after_third;
    }
    match separator {
        b':' => {
            if num3 < 0 {
                num3 = 0;
            }
            if set_time(num as i64, num2, num3, tm) {
                if at(date, pos) == b'.'
                    && at(date, pos + 1).is_ascii_digit()
                    && is_date_known(tm)
                {
                    let (_, after_fraction) = parse_unsigned(date, pos + 1);
                    pos = after_fraction;
                }
            } else {
                return 0;
            }
        }
        b'-' | b'/' | b'.' => {
            let now = if now == 0 { current_time() } else { now };
            let now_tm = Tm::from_epoch_utc(now);
            let refuse_future = now_tm.as_ref();
            if num > 70 {
                if set_date(num as i64, num2, num3, None, now, tm) == 0 {
                    return pos;
                }
                if set_date(num as i64, num3, num2, None, now, tm) == 0 {
                    return pos;
                }
            }
            if separator != b'.' && set_date(num3, num as i64, num2, refuse_future, now, tm) == 0
            {
                return pos;
            }
            if set_date(num3, num2, num as i64, refuse_future, now, tm) == 0 {
                return pos;
            }
            if separator == b'.' && set_date(num3, num as i64, num2, refuse_future, now, tm) == 0
            {
                return pos;
            }
            return 0;
        }
        _ => return 0,
    }
    pos
}

fn match_digit(
    bytes: &[u8],
    tm: &mut Tm,
    offset: &mut i32,
    tm_gmt: &mut bool,
    now: i64,
) -> usize {
    let (num, end) = parse_unsigned(bytes, 0);
    if num >= 100_000_000 && nodate(tm) {
        let epoch = num as i64;
        if let Some(parsed) = Tm::from_epoch_utc(epoch) {
            *tm = parsed;
            *tm_gmt = true;
            return end;
        }
    }

    let separator = at(bytes, end);
    if matches!(separator, b':' | b'.' | b'/' | b'-') && at(bytes, end + 1).is_ascii_digit() {
        let matched = match_multi_number(num, separator, bytes, end, tm, now);
        if matched != 0 {
            return matched;
        }
    }

    let mut digits = 0;
    while at(bytes, digits).is_ascii_digit() {
        digits += 1;
    }

    if digits == 8 || digits == 6 {
        let num1 = (num / 10_000) as i64;
        let num2 = ((num % 10_000) / 100) as i64;
        let num3 = (num % 100) as i64;
        if digits == 8 {
            let _ = set_date(num1, num2, num3, None, now, tm);
            return end;
        }
        if set_time(num1, num2, num3, tm)
            && at(bytes, end) == b'.'
            && at(bytes, end + 1).is_ascii_digit()
        {
            let (_, after_fraction) = parse_unsigned(bytes, end + 1);
            return after_fraction;
        }
        return end;
    }

    if maybe_iso8601(tm) {
        let mut num1 = num as u32;
        let mut num2 = 0u32;
        if digits == 4 {
            num1 = (num / 100) as u32;
            num2 = (num % 100) as u32;
        }
        if (digits == 4 || digits == 2)
            && !nodate(tm)
            && set_time(i64::from(num1), i64::from(num2), 0, tm)
        {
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

fn match_tz(date: &[u8], offset: &mut i32) -> usize {
    let (mut hour, mut end) = parse_unsigned(date, 1);
    let mut minutes: u64 = 0;
    if end - 1 == 4 {
        minutes = hour % 100;
        hour /= 100;
    } else if end - 1 != 2 {
        minutes = 99;
    } else if at(date, end) == b':' {
        let (parsed, after_minutes) = parse_unsigned(date, end + 1);
        end = after_minutes;
        minutes = parsed;
        if end - 1 != 5 {
            minutes = 99;
        }
    }
    if minutes < 60 && hour < 24 {
        let mut value = (hour * 60 + minutes) as i32;
        if at(date, 0) == b'-' {
            value = -value;
        }
        *offset = value;
    }
    end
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
    let (ofs, consumed) = parse_signed_long(date.get(digits_start..)?);
    if consumed != 4 {
        return None;
    }
    let after = at(date, digits_start + 4);
    if after != 0 && after != b'\n' {
        return None;
    }
    let stamp = i64::try_from(stamp).ok()?;
    let mut minutes = tz_to_minutes(ofs as i32);
    if sign == b'-' {
        minutes = -minutes;
    }
    Some((stamp, minutes))
}

/// Upstream `parse_date_format`, including `auto:` selection by caller-supplied
/// interactivity (stdout is a terminal or a pager is in use).
pub fn parse_date_format(format: &[u8], interactive: bool) -> Result<DateMode> {
    let mut format = format;
    if let Some(rest) = format.strip_prefix(b"auto:") {
        format = if interactive { rest } else { b"default" };
    }
    if format == b"local" {
        format = b"default-local";
    }
    let (kind, mut rest) = parse_date_type(format)?;
    let mut local = false;
    if let Some(rest_local) = rest.strip_prefix(b"-local") {
        local = true;
        rest = rest_local;
    }
    let mut mode = DateMode { kind, local, strftime_format: None };
    if kind == DateModeType::Strftime {
        let Some(rest_format) = rest.strip_prefix(b":") else {
            let mut message = b"date format missing colon separator: ".to_vec();
            message.extend_from_slice(format);
            return Err(Error::Fatal(message));
        };
        mode.strftime_format = Some(rest_format.to_vec());
    } else if !rest.is_empty() {
        let mut message = b"unknown date format ".to_vec();
        message.extend_from_slice(format);
        return Err(Error::Fatal(message));
    }
    Ok(mode)
}

fn parse_date_type(format: &[u8]) -> Result<(DateModeType, &[u8])> {
    for (prefix, kind) in [
        (&b"relative"[..], DateModeType::Relative),
        (&b"iso8601-strict"[..], DateModeType::Iso8601Strict),
        (&b"iso-strict"[..], DateModeType::Iso8601Strict),
        (&b"iso8601"[..], DateModeType::Iso8601),
        (&b"iso"[..], DateModeType::Iso8601),
        (&b"rfc2822"[..], DateModeType::Rfc2822),
        (&b"rfc"[..], DateModeType::Rfc2822),
        (&b"short"[..], DateModeType::Short),
        (&b"default"[..], DateModeType::Normal),
        (&b"human"[..], DateModeType::Human),
        (&b"raw"[..], DateModeType::Raw),
        (&b"unix"[..], DateModeType::Unix),
        (&b"format"[..], DateModeType::Strftime),
    ] {
        if let Some(rest) = format.strip_prefix(prefix) {
            return Ok((kind, rest));
        }
    }
    let mut message = b"unknown date format ".to_vec();
    message.extend_from_slice(format);
    Err(Error::Fatal(message))
}

fn update_tm(tm: &mut Tm, now: &Tm, mut sec: i64) -> i64 {
    if tm.mday < 0 {
        let offset = i64::from(tm.mday) + 1;
        if sec == 0 && offset < 0 {
            sec = -offset * 24 * 60 * 60;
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
    let base = mktime_tm(tm).unwrap_or(-1);
    let n = base.wrapping_sub(sec);
    if let Some(local) = local_tm(n) {
        *tm = local;
    }
    n
}

fn pending_number(tm: &mut Tm, num: &mut i32) {
    let number = *num;
    if number != 0 {
        *num = 0;
        if tm.mday < 0 && number < 32 {
            tm.mday = number;
        } else if tm.mon < 0 && number < 13 {
            tm.mon = number - 1;
        } else if tm.year < 0 {
            if number > 1969 && number < 2100 {
                tm.year = number - 1900;
            } else if number > 69 && number < 100 {
                tm.year = number;
            } else if number < 38 {
                tm.year = 100 + number;
            }
        }
    }
}

fn date_now(tm: &mut Tm, now: &Tm, num: &mut i32) {
    *num = 0;
    let _ = update_tm(tm, now, 0);
}

fn date_yesterday(tm: &mut Tm, now: &Tm, num: &mut i32) {
    *num = 0;
    tm.mday = -1;
    let _ = update_tm(tm, now, 24 * 60 * 60);
}

fn date_time(tm: &mut Tm, hour: i32) {
    if tm.mday < 0 && tm.hour < hour {
        tm.mday = -2;
    }
    tm.hour = hour;
    tm.min = 0;
    tm.sec = 0;
}

fn date_midnight(tm: &mut Tm, now: &Tm, num: &mut i32) {
    pending_number(tm, num);
    let _ = now;
    date_time(tm, 0);
}

fn date_noon(tm: &mut Tm, now: &Tm, num: &mut i32) {
    pending_number(tm, num);
    let _ = now;
    date_time(tm, 12);
}

fn date_tea(tm: &mut Tm, now: &Tm, num: &mut i32) {
    pending_number(tm, num);
    let _ = now;
    date_time(tm, 17);
}

fn date_pm(tm: &mut Tm, now: &Tm, num: &mut i32) {
    let n = *num;
    *num = 0;
    let mut hour = tm.hour;
    if n != 0 {
        hour = n;
        tm.min = 0;
        tm.sec = 0;
    }
    let _ = now;
    tm.hour = (hour % 12) + 12;
}

fn date_am(tm: &mut Tm, now: &Tm, num: &mut i32) {
    let n = *num;
    *num = 0;
    let mut hour = tm.hour;
    if n != 0 {
        hour = n;
        tm.min = 0;
        tm.sec = 0;
    }
    let _ = now;
    tm.hour = hour % 12;
}

fn date_never(tm: &mut Tm, now: &Tm, num: &mut i32) {
    let _ = now;
    if let Some(epoch) = local_tm(0) {
        *tm = epoch;
    }
    *num = 0;
}

fn date_today(tm: &mut Tm, now: &Tm, num: &mut i32) {
    if tm.hour == now.hour && tm.min == now.min && tm.sec == now.sec {
        date_time(tm, 0);
    }
    *num = 0;
    tm.mday = -1;
    let _ = update_tm(tm, now, 0);
}

type SpecialFn = fn(&mut Tm, &Tm, &mut i32);

const SPECIALS: [(&str, SpecialFn); 9] = [
    ("yesterday", date_yesterday),
    ("noon", date_noon),
    ("midnight", date_midnight),
    ("tea", date_tea),
    ("PM", date_pm),
    ("AM", date_am),
    ("never", date_never),
    ("now", date_now),
    ("today", date_today),
];

const NUMBER_NAME: [&str; 11] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
];

const TYPELEN: [(&str, i64); 5] = [
    ("seconds", 1),
    ("minutes", 60),
    ("hours", 60 * 60),
    ("days", 24 * 60 * 60),
    ("weeks", 7 * 24 * 60 * 60),
];

fn alpha_word_len(date: &[u8]) -> usize {
    let mut end = 1usize;
    while at(date, end).is_ascii_alphabetic() {
        end += 1;
    }
    end
}

#[allow(clippy::too_many_arguments, reason = "mirrors upstream approxidate_alpha")]
fn approxidate_alpha(
    date: &[u8],
    tm: &mut Tm,
    now: &Tm,
    num: &mut i32,
    touched: &mut bool,
) -> Option<usize> {
    let end = alpha_word_len(date);

    for (index, name) in MONTH_NAMES.iter().enumerate() {
        if match_string(date, name) >= 3 {
            tm.mon = index as i32;
            *touched = true;
            return Some(end);
        }
    }

    for (name, handler) in SPECIALS {
        if match_string(date, name) == name.len() {
            handler(tm, now, num);
            *touched = true;
            return Some(end);
        }
    }

    if *num == 0 {
        for (index, name) in NUMBER_NAME.iter().enumerate().skip(1) {
            if match_string(date, name) == name.len() {
                *num = index as i32;
                *touched = true;
                return Some(end);
            }
        }
        if match_string(date, "last") == 4 {
            *num = 1;
            *touched = true;
        }
        return Some(end);
    }

    for (kind, length) in TYPELEN {
        if match_string(date, kind) >= kind.len() - 1 {
            let n = *num as u64;
            let seconds = (length as u64).checked_mul(n)?;
            if date_overflows_unsigned(seconds) {
                return None;
            }
            let _ = update_tm(tm, now, seconds as i64);
            *num = 0;
            *touched = true;
            return Some(end);
        }
    }

    for (index, name) in WEEKDAY_NAMES.iter().enumerate() {
        if match_string(date, name) >= 3 {
            let max_days = i32::MAX / (24 * 60 * 60);
            let mut n = *num - 1;
            *num = 0;
            let mut diff = tm.wday - index as i32;
            if diff <= 0 {
                n += 1;
            }
            if n > (max_days - diff) / 7 {
                return None;
            }
            diff += 7 * n;
            let _ = update_tm(tm, now, i64::from(diff) * 24 * 60 * 60);
            *touched = true;
            return Some(end);
        }
    }

    if match_string(date, "months") >= 5 {
        let _ = update_tm(tm, now, 0);
        let mut n = i64::from(tm.mon) - i64::from(*num);
        *num = 0;
        if n < 0 {
            let turns = (-n + 11) / 12;
            n += 12 * turns;
            tm.year = tm.year.wrapping_sub(turns as i32);
        }
        tm.mon = n as i32;
        *touched = true;
        return Some(end);
    }

    if match_string(date, "years") >= 4 {
        let _ = update_tm(tm, now, 0);
        tm.year = tm.year.wrapping_sub(*num);
        *num = 0;
        *touched = true;
        return Some(end);
    }

    Some(end)
}

fn approxidate_digit(
    date: &[u8],
    tm: &mut Tm,
    num: &mut i32,
    now: i64,
) -> Option<usize> {
    let (number, end) = parse_unsigned(date, 0);
    if let Some(&separator) = date.get(end)
        && matches!(separator, b':' | b'.' | b'/' | b'-')
        && date.get(end + 1).is_some_and(|byte| byte.is_ascii_digit())
    {
        let matched = match_multi_number(number, separator, date, end, tm, now);
        if matched != 0 {
            return Some(matched);
        }
    }
    if at(date, 0) != b'0' || end <= 2 {
        if number > i32::MAX as u64 {
            return None;
        }
        *num = number as i32;
    }
    Some(end)
}

fn approxidate_str(date: &[u8], time_sec: i64, error_ret: &mut bool) -> i64 {
    let Some(mut tm) = local_tm(time_sec) else {
        *error_ret = true;
        return 0;
    };
    let now = tm;
    tm.year = -1;
    tm.mon = -1;
    tm.mday = -1;

    let mut number = 0i32;
    let mut touched = false;
    let mut index = 0usize;
    while index < date.len() {
        let c = date[index];
        if c == 0 {
            break;
        }
        let start = index;
        index += 1;
        if c.is_ascii_alphabetic() {
            match approxidate_alpha(&date[start..], &mut tm, &now, &mut number, &mut touched) {
                Some(advance) => index = start + advance,
                None => {
                    *error_ret = true;
                    return 0;
                }
            }
        } else if c.is_ascii_digit() {
            pending_number(&mut tm, &mut number);
            match approxidate_digit(&date[start..], &mut tm, &mut number, time_sec) {
                Some(advance) => index = start + advance,
                None => {
                    *error_ret = true;
                    return 0;
                }
            }
            touched = true;
        }
    }
    pending_number(&mut tm, &mut number);
    if !touched {
        *error_ret = true;
    }
    update_tm(&mut tm, &now, 0)
}

/// Upstream `approxidate_careful`: the timestamp and whether the parser reported an error.
pub fn approxidate_careful(
    date: &[u8],
    now: i64,
    error_ret: Option<&mut bool>,
) -> i64 {
    let mut dummy = false;
    let error = match error_ret {
        Some(error) => error,
        None => &mut dummy,
    };
    if let Some((timestamp, _)) = parse_date_basic_at(date, now) {
        *error = false;
        return timestamp;
    }
    let mut result_error = false;
    let result = approxidate_str(date, now, &mut result_error);
    *error = result_error;
    result
}

/// Upstream `approxidate`: the timestamp, ignoring the error flag.
pub fn approxidate(date: &[u8], now: i64) -> i64 {
    approxidate_careful(date, now, None)
}

/// Upstream `parse_expiry_date`: the timestamp and error flag. `all` and `now`
/// return the maximum representable timestamp, as upstream uses `TIME_MAX`.
pub fn parse_expiry_date(date: &[u8], now: i64) -> (i64, bool) {
    if date == b"never" || date == b"false" {
        (0, false)
    } else if date == b"all" || date == b"now" {
        (i64::MAX, false)
    } else {
        let mut error = false;
        let timestamp = approxidate_careful(date, now, Some(&mut error));
        (timestamp, error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const NOW: i64 = 1_251_660_000;

    fn show_row(input: &str, format: &str, expect: &str, now: i64) {
        let mut parts = input.split_whitespace();
        let time: i64 = parts.next().expect("time").parse().expect("parsed time");
        let tz: i32 = parts.next().unwrap_or("0").parse().expect("parsed tz");
        let mode = parse_date_format(format.as_bytes(), false).expect("date format");
        let got = show_date(time, tz, &mode, now).expect("show date");
        assert_eq!(
            String::from_utf8(got).expect("utf8"),
            expect,
            "show:{format} {input}"
        );
    }

    fn parse_row(input: &str, expect: &str, now: i64) {
        let got = match parse_date_basic_at(input.as_bytes(), now) {
            Some((time, offset)) => {
                assert_eq!(
                    parse_date_at(input.as_bytes(), now),
                    Some(date_string(time, offset))
                );
                let mode = DateMode::from_type(DateModeType::Iso8601);
                let hhmm = minutes_to_tz(offset);
                String::from_utf8(show_date(time, hhmm, &mode, now).expect("show"))
                    .expect("utf8")
            }
            None => {
                assert_eq!(parse_date_at(input.as_bytes(), now), None);
                "bad".to_owned()
            }
        };
        assert_eq!(got, expect, "parse {input}");
    }

    fn approx_row(spec: &str, expect: &str, now: i64) {
        let mut error = false;
        let time = approxidate_careful(spec.as_bytes(), now, Some(&mut error));
        assert!(!error, "approxidate error for {spec}");
        let mode = DateMode::from_type(DateModeType::Iso8601);
        let got = String::from_utf8(show_date(time, 0, &mode, now).expect("show"))
            .expect("utf8");
        assert_eq!(got, format!("{expect} +0000"), "approxidate {spec}");
    }

    fn relative_row(offset: i64, expect: &str) {
        let time = NOW - offset;
        assert_eq!(show_date_relative(time, NOW), expect);
        let mode = DateMode::from_type(DateModeType::Relative);
        let got = show_date(time, 0, &mode, NOW).expect("show");
        assert_eq!(String::from_utf8(got).expect("utf8"), expect);
    }

    fn human_row(offset: i64, expect: &str) {
        let time = NOW - offset;
        let mode = DateMode::from_type(DateModeType::Human);
        let got = show_date(time, 0, &mode, NOW).expect("show human");
        assert_eq!(String::from_utf8(got).expect("utf8"), expect);
    }

    fn run_relative_and_human() {
        relative_row(5, "5 seconds ago");
        relative_row(300, "5 minutes ago");
        relative_row(18000, "5 hours ago");
        relative_row(432000, "5 days ago");
        relative_row(1728000, "3 weeks ago");
        relative_row(13000000, "5 months ago");
        relative_row(37500000, "1 year, 2 months ago");
        relative_row(55188000, "1 year, 9 months ago");
        relative_row(630000000, "20 years ago");
        relative_row(31449600, "12 months ago");
        relative_row(62985600, "2 years ago");

        human_row(18000, "5 hours ago");
        human_row(432000, "Tue Aug 25 19:20");
        human_row(1728000, "Mon Aug 10 19:20");
        human_row(13000000, "Thu Apr 2 08:13");
        human_row(31449600, "Aug 31 2008");
        human_row(37500000, "Jun 22 2008");
        human_row(55188000, "Dec 1 2007");
        human_row(630000000, "Sep 13 1989");
    }

    fn run_show_rows_common() {
        let time = "1466000000 +0200";
        show_row(time, "iso8601", "2016-06-15 16:13:20 +0200", NOW);
        show_row(time, "iso8601-strict", "2016-06-15T16:13:20+02:00", NOW);
        show_row(
            "1466000000 +0000",
            "iso8601-strict",
            "2016-06-15T14:13:20Z",
            NOW,
        );
        show_row(time, "rfc2822", "Wed, 15 Jun 2016 16:13:20 +0200", NOW);
        show_row(time, "short", "2016-06-15", NOW);
        show_row(time, "default", "Wed Jun 15 16:13:20 2016 +0200", NOW);
        show_row(time, "raw", "1466000000 +0200", NOW);
        show_row(time, "unix", "1466000000", NOW);
        show_row(time, "iso-local", "2016-06-15 14:13:20 +0000", NOW);
        show_row(time, "raw-local", "1466000000 +0000", NOW);
        show_row(time, "unix-local", "1466000000", NOW);

        show_row(time, "format:%z", "+0200", NOW);
        show_row(time, "format-local:%z", "+0000", NOW);
        show_row(time, "format:%Z", "", NOW);
        show_row(time, "format-local:%Z", "UTC", NOW);
        show_row(time, "format:%%z", "%z", NOW);
        show_row(time, "format-local:%%z", "%z", NOW);
        show_row(time, "format:%Y-%m-%d %H:%M:%S", "2016-06-15 16:13:20", NOW);

        show_row("123456789 +1234", "format:%s", "123456789", NOW);
        show_row("123456789 -1234", "format:%s", "123456789", NOW);
        show_row("123456789 -1234", "format-local:%s", "123456789", NOW);

        let negative = "1466000000 -0200";
        show_row(negative, "iso8601", "2016-06-15 12:13:20 -0200", NOW);
        show_row(
            negative,
            "iso8601-strict",
            "2016-06-15T12:13:20-02:00",
            NOW,
        );
        show_row(
            negative,
            "rfc2822",
            "Wed, 15 Jun 2016 12:13:20 -0200",
            NOW,
        );
        show_row(
            negative,
            "default",
            "Wed Jun 15 12:13:20 2016 -0200",
            NOW,
        );
        show_row(negative, "raw", "1466000000 -0200", NOW);

        let future = "5758122296 -0400";
        show_row(future, "iso", "2152-06-19 18:24:56 -0400", NOW);
        show_row(future, "iso-local", "2152-06-19 22:24:56 +0000", NOW);

        let percent_p = if cfg!(target_os = "macos") { "P" } else { "pm" };
        show_row(time, "format:%P", percent_p, NOW);
        show_row(
            time,
            "format:[%_d][%-d][%0d][%_j][%-j][%_H][%-H][%0H][%_I][%-I]",
            "[15][15][15][167][167][16][16][16][ 4][4]",
            NOW,
        );
        #[cfg(target_os = "macos")]
        {
            show_row(time, "format:[%v]", "[15-Jun-2016]", NOW);
            show_row("0 +0000", "format:[%v]", "[ 1-Jan-1970]", NOW);
            show_row(
                time,
                "format:[%+]",
                "[Wed Jun 15 16:13:20 UTC 2016]",
                NOW,
            );
        }
    }

    fn run_parse_rows() {
        parse_row("2008", "bad", NOW);
        parse_row("2008-02", "bad", NOW);
        parse_row("2008-02-14", "bad", NOW);
        parse_row("2008-02-14 20:30:45", "2008-02-14 20:30:45 +0000", NOW);
        parse_row(
            "2008-02-14 20:30:45 -0500",
            "2008-02-14 20:30:45 -0500",
            NOW,
        );
        parse_row(
            "2008.02.14 20:30:45 -0500",
            "2008-02-14 20:30:45 -0500",
            NOW,
        );
        parse_row("20080214T20:30:45", "2008-02-14 20:30:45 +0000", NOW);
        parse_row("20080214T20:30", "2008-02-14 20:30:00 +0000", NOW);
        parse_row("20080214T20", "2008-02-14 20:00:00 +0000", NOW);
        parse_row("20080214T203045", "2008-02-14 20:30:45 +0000", NOW);
        parse_row("20080214T2030", "2008-02-14 20:30:00 +0000", NOW);
        parse_row("20080214T000000.20", "2008-02-14 00:00:00 +0000", NOW);
        parse_row(
            "20080214T00:00:00.20",
            "2008-02-14 00:00:00 +0000",
            NOW,
        );
        parse_row(
            "20080214T203045-04:00",
            "2008-02-14 20:30:45 -0400",
            NOW,
        );
        parse_row(
            "20080214T203045 -04:00",
            "2008-02-14 20:30:45 -0400",
            NOW,
        );
        parse_row(
            "20080214T203045.019-04:00",
            "2008-02-14 20:30:45 -0400",
            NOW,
        );
        parse_row(
            "2008-02-14 20:30:45.019-04:00",
            "2008-02-14 20:30:45 -0400",
            NOW,
        );
        parse_row(
            "2008-02-14 20:30:45 -0015",
            "2008-02-14 20:30:45 -0015",
            NOW,
        );
        parse_row(
            "2008-02-14 20:30:45 -5",
            "2008-02-14 20:30:45 +0000",
            NOW,
        );
        parse_row(
            "2008-02-14 20:30:45 -5:",
            "2008-02-14 20:30:45 +0000",
            NOW,
        );
        parse_row(
            "2008-02-14 20:30:45 -05",
            "2008-02-14 20:30:45 -0500",
            NOW,
        );
        parse_row(
            "2008-02-14 20:30:45 -:30",
            "2008-02-14 20:30:45 +0000",
            NOW,
        );
        parse_row(
            "2008-02-14 20:30:45 -05:00",
            "2008-02-14 20:30:45 -0500",
            NOW,
        );
        parse_row(
            "Thu, 7 Apr 2005 15:14:13 -0700",
            "2005-04-07 15:14:13 -0700",
            NOW,
        );

        parse_row("1970-01-01 00:00:00", "1970-01-01 00:00:00 +0000", NOW);
        parse_row("1970-01-01 00:00:00 +00", "1970-01-01 00:00:00 +0000", NOW);
        parse_row("1970-01-01 00:00:00 Z", "1970-01-01 00:00:00 +0000", NOW);
        parse_row("1970-01-01 00:00:00 -01", "1970-01-01 00:00:00 -0100", NOW);
        parse_row("1970-01-01 00:00:00 +01", "bad", NOW);
        parse_row("1970-01-01 00:00:00 +11", "bad", NOW);
        parse_row("1970-01-01 00:59:59 +01", "bad", NOW);
        parse_row("1970-01-01 01:00:00 +01", "1970-01-01 01:00:00 +0100", NOW);
        parse_row("1970-01-01 01:00:00 +11", "bad", NOW);
        parse_row("1970-01-02 00:00:00 +11", "1970-01-02 00:00:00 +1100", NOW);
        parse_row("1969-12-31 23:59:59", "bad", NOW);
        parse_row("1969-12-31 23:59:59 +00", "bad", NOW);
        parse_row("1969-12-31 23:59:59 Z", "bad", NOW);
        parse_row("1969-12-31 23:59:59 +11", "bad", NOW);
        parse_row("1969-12-31 23:59:59 -11", "bad", NOW);

        parse_row("@0 +0000", "1970-01-01 00:00:00 +0000", NOW);
        parse_row("@99999999 +0000", "1973-03-03 09:46:39 +0000", NOW);
        parse_row("99999999 +0000", "bad", NOW);
        parse_row("@100000000 +0000", "1973-03-03 09:46:40 +0000", NOW);
        parse_row("100000000 +0000", "1973-03-03 09:46:40 +0000", NOW);

        parse_row("2099-12-31 23:59:59", "2099-12-31 23:59:59 +0000", NOW);
        parse_row("2099-12-31 23:59:59 +00", "2099-12-31 23:59:59 +0000", NOW);
        parse_row("2099-12-31 23:59:59 Z", "2099-12-31 23:59:59 +0000", NOW);
        parse_row("2099-12-31 23:59:59 +01", "2099-12-31 23:59:59 +0100", NOW);
        parse_row("2099-12-31 23:59:59 -01", "bad", NOW);
        parse_row("2099-12-31 23:59:59 -11", "bad", NOW);
        parse_row("2099-12-31 23:00:00 -01", "bad", NOW);
        parse_row("2099-12-31 22:59:59 -01", "2099-12-31 22:59:59 -0100", NOW);
        parse_row("2100-00-00 00:00:00", "bad", NOW);
        parse_row("2099-12-30 00:00:00 -11", "2099-12-30 00:00:00 -1100", NOW);
        parse_row("2100-00-00 00:00:00 +00", "bad", NOW);
        parse_row("2100-00-00 00:00:00 Z", "bad", NOW);
        parse_row("2100-00-00 00:00:00 -11", "bad", NOW);
        parse_row("2100-00-00 00:00:00 +11", "bad", NOW);
    }

    fn run_approxidate_rows() {
        approx_row("now", "2009-08-30 19:20:00", NOW);
        approx_row("today", "2009-08-30 00:00:00", NOW);
        approx_row("5 seconds ago", "2009-08-30 19:19:55", NOW);
        approx_row("5.seconds.ago", "2009-08-30 19:19:55", NOW);
        approx_row("10.minutes.ago", "2009-08-30 19:10:00", NOW);
        approx_row("yesterday", "2009-08-29 19:20:00", NOW);
        approx_row("3.days.ago", "2009-08-27 19:20:00", NOW);
        approx_row("12:34:56.3.days.ago", "2009-08-27 12:34:56", NOW);
        approx_row("3.weeks.ago", "2009-08-09 19:20:00", NOW);
        approx_row("3.months.ago", "2009-05-30 19:20:00", NOW);
        approx_row("2.years.3.months.ago", "2007-05-30 19:20:00", NOW);

        let large = approxidate(b"Jan 1 2099 4000 weeks ago", NOW);
        assert_eq!(large, 1_651_778_400);

        let mut error = false;
        let _ = approxidate_careful(
            b"1 day 18446744073709551615 seconds ago",
            NOW,
            Some(&mut error),
        );
        assert!(error, "oversized quantity must set the error flag");
        let (_, expiry_error) =
            parse_expiry_date(b"1 day 18446744073709551615 seconds ago", NOW);
        assert!(expiry_error);
        let (_, valid_error) = parse_expiry_date(b"1 day 1 second ago", NOW);
        assert!(!valid_error);

        approx_row("6am yesterday", "2009-08-29 06:00:00", NOW);
        approx_row("6pm yesterday", "2009-08-29 18:00:00", NOW);
        approx_row("3:00", "2009-08-30 03:00:00", NOW);
        approx_row("15:00", "2009-08-30 15:00:00", NOW);
        approx_row("noon today", "2009-08-30 12:00:00", NOW);
        approx_row("today at noon", "2009-08-30 12:00:00", NOW - 12 * 3600);
        approx_row("noon today", "2009-09-01 12:00:00", NOW + 36 * 3600);
        approx_row("noon yesterday", "2009-08-29 12:00:00", NOW);
        approx_row(
            "noon yesterday",
            "2009-08-29 12:00:00",
            NOW - 12 * 3600,
        );
        approx_row("last Friday at noon", "2009-08-28 12:00:00", NOW);
        approx_row(
            "last Friday at noon",
            "2009-08-28 12:00:00",
            NOW - 12 * 3600,
        );
        approx_row("tea last saturday", "2009-08-29 17:00:00", NOW);
        approx_row(
            "tea last saturday",
            "2009-08-29 17:00:00",
            NOW - 12 * 3600,
        );
        approx_row("January 5th noon pm", "2009-01-05 12:00:00", NOW);
        approx_row(
            "January 5th noon pm",
            "2009-01-05 12:00:00",
            NOW - 12 * 3600,
        );
        approx_row("January 5th today pm", "2009-01-30 12:00:00", NOW);
        approx_row("10am noon", "2009-08-29 12:00:00", NOW);
        approx_row("January 5th yesterday", "2009-01-29 19:20:00", NOW);
        approx_row(
            "January 5th yesterday",
            "2008-12-31 19:20:00",
            NOW + 2 * 24 * 3600,
        );

        approx_row("last tuesday", "2009-08-25 19:20:00", NOW);
        approx_row("July 5th", "2009-07-05 19:20:00", NOW);
        approx_row("06/05/2009", "2009-06-05 19:20:00", NOW);
        approx_row("06.05.2009", "2009-05-06 19:20:00", NOW);
        approx_row("Jan 5 today", "2009-01-30 00:00:00", NOW);
        approx_row("Jun 6, 5AM", "2009-06-06 05:00:00", NOW);
        approx_row("5AM Jun 6", "2009-06-06 05:00:00", NOW);
        approx_row("6AM, June 7, 2009", "2009-06-07 06:00:00", NOW);
        approx_row("2008-12-01", "2008-12-01 19:20:00", NOW);
        approx_row("2009-12-01", "2009-12-01 19:20:00", NOW);
        approx_row("2000 +0000", "2000-08-30 19:20:00", NOW);
        approx_row("@2000 +0000", "1970-01-01 00:33:20", NOW);
    }

    fn run_utc_tables() {
        run_relative_and_human();
        run_show_rows_common();
        run_parse_rows();
        run_approxidate_rows();
    }

    fn run_est5_tables() {
        show_row(
            "1466000000 +0200",
            "format-local:%Y-%m-%d %H:%M:%S",
            "2016-06-15 09:13:20",
            NOW,
        );
        show_row(
            "0 +0000",
            "format-local:%s",
            "18446744073709551615",
            NOW,
        );
        parse_row(
            "2008-02-14 20:30:45",
            "2008-02-14 20:30:45 -0500",
            NOW,
        );
    }

    fn run_ny_tables() {
        show_row(
            "0 +1212",
            "format-local:%Z %z %Y-%m-%d %H:%M:%S",
            "EST +0000 1969-12-31 19:00:00",
            NOW,
        );
        show_row(
            "1466000000 +0200",
            "format-local:%Z %z %Y-%m-%d %H:%M:%S",
            "EDT -0400 2016-06-15 10:13:20",
            NOW,
        );
    }

    fn run_in_child(case: &str, tz: &str) {
        let exe = std::env::current_exe().expect("test executable");
        let output = Command::new(exe)
            .args(["--exact", "date::tests::upstream_table_child", "--nocapture"])
            .env("XGIT_DATE_UPSTREAM_TABLE", case)
            .env("TZ", tz)
            .output()
            .expect("spawn table child");
        assert!(
            output.status.success(),
            "child {case} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn upstream_timezone_tables() {
        run_in_child("utc", "UTC");
        run_in_child("est5", "EST5");
        if std::path::Path::new("/usr/share/zoneinfo/America/New_York").is_file()
            || std::path::Path::new("/var/db/timezone/zoneinfo/America/New_York").is_file()
        {
            run_in_child("ny", "America/New_York");
        }
    }

    #[test]
    fn upstream_table_child() {
        let Some(case) = std::env::var_os("XGIT_DATE_UPSTREAM_TABLE") else {
            return;
        };
        match case.to_str() {
            Some("utc") => run_utc_tables(),
            Some("est5") => run_est5_tables(),
            Some("ny") => run_ny_tables(),
            other => panic!("unknown table case {other:?}"),
        }
    }

    #[test]
    fn synthetic_tzif_picks_transition_type() {
        let mut data = Vec::new();
        data.extend_from_slice(b"TZif");
        data.push(0);
        data.extend_from_slice(&[0u8; 15]);
        for count in [0u32, 0, 0, 1, 2, 8] {
            data.extend_from_slice(&count.to_be_bytes());
        }
        data.extend_from_slice(&0i32.to_be_bytes());
        data.push(1);
        data.extend_from_slice(&0i32.to_be_bytes());
        data.extend_from_slice(&[0, 0]);
        data.extend_from_slice(&(-18000i32).to_be_bytes());
        data.extend_from_slice(&[0, 4]);
        data.extend_from_slice(b"LMT\0EST\0");
        assert_eq!(parse_tzif(&data, 100), Some(b"EST".to_vec()));
        assert_eq!(parse_tzif(&data, -1), Some(b"LMT".to_vec()));
    }

    #[test]
    fn date_mode_parsing_follows_upstream() {
        assert_eq!(
            parse_date_format(b"auto:short", false).unwrap().kind,
            DateModeType::Normal
        );
        assert_eq!(
            parse_date_format(b"auto:short", true).unwrap().kind,
            DateModeType::Short
        );
        assert_eq!(
            parse_date_format(b"auto:relative", false).unwrap().kind,
            DateModeType::Normal
        );
        assert_eq!(
            parse_date_format(b"auto:relative", true).unwrap().kind,
            DateModeType::Relative
        );
        let local = parse_date_format(b"local", false).unwrap();
        assert_eq!(local.kind, DateModeType::Normal);
        assert!(local.local);
        let short_local = parse_date_format(b"short-local", false).unwrap();
        assert_eq!(short_local.kind, DateModeType::Short);
        assert!(short_local.local);
        assert_eq!(
            parse_date_format(b"iso-strict", false).unwrap().kind,
            DateModeType::Iso8601Strict
        );
        assert_eq!(
            parse_date_format(b"rfc", false).unwrap().kind,
            DateModeType::Rfc2822
        );
        let strftime = parse_date_format(b"format:%Y", false).unwrap();
        assert_eq!(strftime.kind, DateModeType::Strftime);
        assert_eq!(strftime.strftime_format.as_deref(), Some(&b"%Y"[..]));
        let strftime_local = parse_date_format(b"format-local:%Y", false).unwrap();
        assert!(strftime_local.local);
        assert_eq!(strftime_local.strftime_format.as_deref(), Some(&b"%Y"[..]));
        assert_eq!(
            parse_date_format(b"format", false),
            Err(Error::Fatal(
                b"date format missing colon separator: format".to_vec()
            ))
        );
        assert_eq!(
            parse_date_format(b"bogus", false),
            Err(Error::Fatal(b"unknown date format bogus".to_vec()))
        );
        assert_eq!(
            parse_date_format(b"iso-localx", false),
            Err(Error::Fatal(b"unknown date format iso-localx".to_vec()))
        );
    }

    #[test]
    fn overflow_checks_and_expiry() {
        assert!(date_overflows(-1));
        assert!(date_overflows(i64::MIN));
        assert!(!date_overflows(0));
        assert!(!date_overflows(i64::MAX));
        let mode = DateMode::from_type(DateModeType::Short);
        assert!(matches!(
            show_date(i64::MAX, 200, &mode, 0),
            Err(Error::Fatal(_))
        ));
        assert!(matches!(
            show_date(-10, 0, &mode, 0),
            Err(Error::Fatal(_))
        ));
        assert_eq!(parse_expiry_date(b"never", NOW), (0, false));
        assert_eq!(parse_expiry_date(b"false", NOW), (0, false));
        assert_eq!(parse_expiry_date(b"all", NOW), (i64::MAX, false));
        assert_eq!(parse_expiry_date(b"now", NOW), (i64::MAX, false));
        let mut error = false;
        let _ = approxidate_careful(b"", NOW, Some(&mut error));
        assert!(error);
        let relative = DateMode::from_type(DateModeType::Relative);
        assert_eq!(
            String::from_utf8(show_date(NOW + 1, 0, &relative, NOW).unwrap()).unwrap(),
            "in the future"
        );
    }

    #[test]
    fn printed_dates_match_upstream() {
        assert_eq!(
            show_rfc2822(1_112_911_993, -700),
            "Thu, 7 Apr 2005 15:13:13 -0700"
        );
        assert_eq!(show_rfc2822(0, 0), "Thu, 1 Jan 1970 00:00:00 +0000");
        assert_eq!(
            show_rfc2822(i64::MAX, 200),
            "Thu, 1 Jan 1970 00:00:00 +0000"
        );
        assert_eq!(show_rfc2822(i64::MAX, 0), "Thu, 1 Jan 1970 00:00:00 +0000");
        assert_eq!(show_short(1_112_911_993, 200), "2005-04-08");
        assert_eq!(show_short(951_782_400, 0), "2000-02-29");
    }

    #[test]
    fn raw_timestamps_and_offsets_round_trip() {
        let parsed = parse_date(b"1112354055 +0200").unwrap();
        assert_eq!(parsed, b"1112354055 +0200");
        assert_eq!(parse_date(b"@1234567890 -0700").unwrap(), b"1234567890 -0700");
        assert_eq!(
            parse_date_basic(b"2005-04-07T22:13:13 +0200").unwrap(),
            (1_112_904_793, 120)
        );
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
