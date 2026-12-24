//! What only the C library can answer on every platform: the account database, name
//! resolution and the local time zone. The one module with `unsafe` code; each block is a
//! single call whose inputs and outputs are owned here.
#![allow(unsafe_code, reason = "getpwuid_r, getaddrinfo, localtime_r, strftime and mktime have no safe equivalent")]

use std::ffi::{CStr, CString};
use std::mem::MaybeUninit;
use std::ptr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub name: Vec<u8>,
    /// The raw GECOS field: full name, then comma-separated extras.
    pub gecos: Vec<u8>,
}

/// The account of the real user, or `None` when the database has no entry for it.
pub fn account() -> Option<Account> {
    let user = rustix::process::getuid().as_raw();
    let mut buffer = vec![0; 1024];
    loop {
        let mut entry = MaybeUninit::<libc::passwd>::uninit();
        let mut found = ptr::null_mut();
        // SAFETY: `entry`, `buffer` and `found` are valid for writes for the whole call, and the
        // length passed is the length of `buffer`.
        let status = unsafe {
            libc::getpwuid_r(user, entry.as_mut_ptr(), buffer.as_mut_ptr(), buffer.len(), &raw mut found)
        };
        if status == libc::ERANGE && buffer.len() < 1 << 20 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 || found.is_null() {
            return None;
        }
        // SAFETY: a non-null result means `entry` was filled in, with strings inside `buffer`,
        // which is still alive.
        let entry = unsafe { entry.assume_init() };
        // SAFETY: as above; both are null or NUL-terminated.
        let (name, gecos) = unsafe { (text(entry.pw_name), text(entry.pw_gecos)) };
        return Some(Account { name: name?, gecos: gecos.unwrap_or_default() });
    }
}

/// # Safety
/// `string` is null or points to a NUL-terminated string that outlives the call.
unsafe fn text(string: *const libc::c_char) -> Option<Vec<u8>> {
    // SAFETY: the caller's contract.
    (!string.is_null()).then(|| unsafe { CStr::from_ptr(string) }.to_bytes().to_vec())
}

pub fn hostname() -> Vec<u8> {
    rustix::system::uname().nodename().to_bytes().to_vec()
}

/// The name the resolver considers canonical for `host`. May use the network.
pub fn canonical_hostname(host: &[u8]) -> Option<Vec<u8>> {
    let host = CString::new(host).ok()?;
    // SAFETY: `addrinfo` is plain data for which all-zero is the documented empty hint.
    let mut hints: libc::addrinfo = unsafe { MaybeUninit::zeroed().assume_init() };
    hints.ai_flags = libc::AI_CANONNAME;
    let mut list = ptr::null_mut();
    // SAFETY: `host` is NUL-terminated, and `hints` and `list` are valid for the call.
    let status = unsafe { libc::getaddrinfo(host.as_ptr(), ptr::null(), &raw const hints, &raw mut list) };
    if status != 0 || list.is_null() {
        return None;
    }
    // SAFETY: on success `list` points to a valid list until it is freed below.
    let name = unsafe { text((*list).ai_canonname) };
    // SAFETY: `list` came from `getaddrinfo` and is freed once.
    unsafe { libc::freeaddrinfo(list) };
    name
}

/// A calendar date and time in the zone that `TZ` or the system selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    /// 1 to 12.
    pub month: i32,
    pub day: i32,
    pub hour: i32,
    pub minute: i32,
    pub second: i32,
    /// Days since Sunday. Ignored by [`from_local_time`].
    pub weekday: i32,
}

pub fn to_local_time(epoch: i64) -> Option<LocalTime> {
    let mut fields = MaybeUninit::<libc::tm>::uninit();
    // SAFETY: both pointers are valid for the call. Nothing in xgit changes the environment
    // that it reads the time zone from.
    let result = unsafe { libc::localtime_r(&raw const epoch, fields.as_mut_ptr()) };
    if result.is_null() {
        return None;
    }
    // SAFETY: a non-null result means every field was written.
    let fields = unsafe { fields.assume_init() };
    Some(LocalTime {
        year: fields.tm_year.checked_add(1900)?,
        month: fields.tm_mon + 1,
        day: fields.tm_mday,
        hour: fields.tm_hour,
        minute: fields.tm_min,
        second: fields.tm_sec,
        weekday: fields.tm_wday,
    })
}

/// `strftime` for an instant in the local zone or in UTC. `None` when the instant has no
/// calendar date, the format holds a NUL, or the C library still reports no result with a
/// buffer of one mebibyte.
pub fn format_time(epoch: i64, local: bool, format: &[u8]) -> Option<Vec<u8>> {
    // The C library reports an empty result and a full buffer alike, so ask for one more byte.
    let format = CString::new([format, b" "].concat()).ok()?;
    let mut fields = MaybeUninit::<libc::tm>::uninit();
    // SAFETY: both pointers are valid for the call.
    let result = unsafe {
        if local {
            libc::localtime_r(&raw const epoch, fields.as_mut_ptr())
        } else {
            libc::gmtime_r(&raw const epoch, fields.as_mut_ptr())
        }
    };
    if result.is_null() {
        return None;
    }
    // SAFETY: a non-null result means every field was written.
    let fields = unsafe { fields.assume_init() };
    let mut buffer = vec![0_u8; 256];
    loop {
        // SAFETY: `buffer` is valid for writes of the length passed, `format` is NUL-terminated,
        // and the zone name in `fields` belongs to the C library, which keeps it.
        let length = unsafe {
            libc::strftime(buffer.as_mut_ptr().cast(), buffer.len(), format.as_ptr(), &raw const fields)
        };
        if length > 0 {
            buffer.truncate(length - 1);
            return Some(buffer);
        }
        if buffer.len() >= 1 << 20 {
            return None;
        }
        buffer.resize(buffer.len() * 2, 0);
    }
}

/// `mktime`, letting the C library decide whether daylight saving time applies.
pub fn from_local_time(time: &LocalTime) -> Option<i64> {
    // SAFETY: `tm` is plain data; the zone name pointer is output only.
    let mut fields: libc::tm = unsafe { MaybeUninit::zeroed().assume_init() };
    fields.tm_year = time.year.checked_sub(1900)?;
    fields.tm_mon = time.month.checked_sub(1)?;
    fields.tm_mday = time.day;
    fields.tm_hour = time.hour;
    fields.tm_min = time.minute;
    fields.tm_sec = time.second;
    fields.tm_isdst = -1;
    // SAFETY: `fields` is valid for reads and writes for the call.
    let epoch = unsafe { libc::mktime(&raw mut fields) };
    (epoch != -1).then_some(epoch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_running_user_and_host_have_names() {
        assert!(account().is_some_and(|account| !account.name.is_empty()));
        assert!(!hostname().is_empty());
        assert_eq!(canonical_hostname(b"host\0name"), None);
    }

    #[test]
    fn formatted_times_fill_any_length() {
        assert_eq!(format_time(0, false, b"%Y-%m-%d %H:%M:%S"), Some(b"1970-01-01 00:00:00".to_vec()));
        assert_eq!(format_time(0, false, b""), Some(Vec::new()));
        assert_eq!(format_time(0, false, &b"%Y".repeat(1000)), Some(b"1970".repeat(1000)));
        assert_eq!(format_time(0, false, b"%Y\0"), None);
    }

    #[test]
    fn local_time_round_trips_in_any_zone() {
        for epoch in [1, 1_112_354_055, 1_700_000_000, 4_000_000_000] {
            assert_eq!(from_local_time(&to_local_time(epoch).unwrap()), Some(epoch));
        }
    }
}
