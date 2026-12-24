//! The two date formats that messages about object names contain. The `date` module will own
//! them.

const MONTHS: [&str; 12] =
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const DAY: i64 = 86_400;

/// `zone` is the zone's four digits read as a number, so +0130 is 130.
fn local(time: i64, zone: i32) -> i64 {
    time.saturating_add(i64::from(zone / 100 * 60 + zone % 100) * 60)
}

/// The year, month from 1, and day of a day count since the epoch, in the Gregorian calendar.
fn civil(days: i64) -> (i64, usize, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let (month, year) = if shifted_month < 10 { (shifted_month + 3, 0) } else { (shifted_month - 9, 1) };
    (era * 400 + year_of_era + year, usize::try_from(month).unwrap_or(1), day)
}

/// `2005-04-07`.
pub(super) fn short(time: i64, zone: i32) -> String {
    let (year, month, day) = civil(local(time, zone).div_euclid(DAY));
    format!("{year:04}-{month:02}-{day:02}")
}

/// `Thu, 7 Apr 2005 15:13:13 -0700`.
pub(super) fn rfc2822(time: i64, zone: i32) -> String {
    let local = local(time, zone);
    let (days, seconds) = (local.div_euclid(DAY), local.rem_euclid(DAY));
    let (year, month, day) = civil(days);
    let weekday = WEEKDAYS[usize::try_from(days.rem_euclid(7)).unwrap_or(0)];
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let month = MONTHS[month - 1];
    format!("{weekday}, {day} {month} {year} {hour:02}:{minute:02}:{second:02} {zone:+05}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_match_upstream() {
        assert_eq!(rfc2822(1_112_911_993, -700), "Thu, 7 Apr 2005 15:13:13 -0700");
        assert_eq!(short(1_112_911_993, 200), "2005-04-08");
        assert_eq!(short(951_782_400, 0), "2000-02-29");
        assert_eq!(rfc2822(0, 0), "Thu, 1 Jan 1970 00:00:00 +0000");
    }
}
