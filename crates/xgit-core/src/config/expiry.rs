//! Expiry dates. The date module is to own this: nothing outside uses more than
//! [`parse_expiry_date`].

use crate::date;
use crate::system;

/// Upstream `parse_expiry_date`: `never`, `all` or an approximate date.
pub fn parse_expiry_date(value: &[u8]) -> Option<u64> {
    if value == b"never" || value == b"false" {
        return Some(0);
    }
    if value == b"all" || value == b"now" {
        return Some(u64::MAX);
    }
    let timestamp = match date::parse_date_basic(value) {
        Some((timestamp, _)) => Some(timestamp),
        None => approxidate(value),
    };
    timestamp.and_then(|timestamp| u64::try_from(timestamp).ok())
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
            if byte != b'0' || cursor - at <= 2 {
                number = i32::try_from(digit).ok()?;
            }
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
    fn expiry_dates_handle_special_absolute_and_relative() {
        assert_eq!(parse_expiry_date(b"never"), Some(0));
        assert_eq!(parse_expiry_date(b"false"), Some(0));
        assert_eq!(parse_expiry_date(b"all"), Some(u64::MAX));
        assert_eq!(parse_expiry_date(b"was-wednesday"), None);
        assert!(parse_expiry_date(b"Fri Jun 4 15:46:55 2010").is_some());
        assert!(parse_expiry_date(b"3.weeks.5.days 00:00").is_some());
        assert!(parse_expiry_date(b"1M").is_some());
        assert!(parse_expiry_date(b"10").is_some());
        assert_eq!(parse_expiry_date(b"abc"), None);
    }
}
