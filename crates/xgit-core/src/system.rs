//! What only the C library can answer on every platform: the account database, name
//! resolution, the local time zone, character encodings and page writeback. The one module with
//! `unsafe` code; each block is a single call whose inputs and outputs are owned here.
#![expect(
    unsafe_code,
    reason = "getpwuid_r, getpwnam_r, getaddrinfo, localtime_r, strftime, mktime, iconv and sync_file_range have no safe equivalent"
)]

use std::ffi::{CStr, CString};
#[cfg(target_os = "linux")]
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd as _;
use std::ptr;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    pub name: Vec<u8>,
    /// The raw GECOS field: full name, then comma-separated extras.
    pub gecos: Vec<u8>,
}

/// Hands the file's dirty pages to the device without flushing the device's cache.
#[cfg(target_os = "linux")]
pub(crate) fn writeout(file: &File) -> io::Result<()> {
    // SAFETY: sync_file_range only reads the valid open descriptor and integer flags.
    let result = unsafe {
        libc::sync_file_range(
            file.as_raw_fd(),
            0,
            0,
            libc::SYNC_FILE_RANGE_WAIT_BEFORE | libc::SYNC_FILE_RANGE_WRITE | libc::SYNC_FILE_RANGE_WAIT_AFTER,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The account of the real user, or `None` when the database has no entry for it.
pub fn account() -> Option<Account> {
    let entry = password_entry(AccountKey::User(rustix::process::getuid().as_raw()))?;
    Some(Account { name: entry.name?, gecos: entry.gecos.unwrap_or_default() })
}

/// The home directory of the account called `name`, or `None` when there is no such account
/// or the database cannot be read.
pub fn home_directory(name: &[u8]) -> Option<Vec<u8>> {
    let name = CString::new(name).ok()?;
    password_entry(AccountKey::Name(&name))?.directory
}

enum AccountKey<'a> {
    User(libc::uid_t),
    Name(&'a CStr),
}

struct PasswordEntry {
    name: Option<Vec<u8>>,
    gecos: Option<Vec<u8>>,
    directory: Option<Vec<u8>>,
}

fn password_entry(key: AccountKey<'_>) -> Option<PasswordEntry> {
    let mut buffer = vec![0; 1024];
    loop {
        let mut entry = MaybeUninit::<libc::passwd>::uninit();
        let mut found = ptr::null_mut();
        let (into, text_buffer, length) = (entry.as_mut_ptr(), buffer.as_mut_ptr(), buffer.len());
        let status = match key {
            // SAFETY: `entry`, `buffer` and `found` are valid for writes for the whole call, and
            // the length passed is the length of `buffer`.
            AccountKey::User(user) => unsafe {
                libc::getpwuid_r(user, into, text_buffer, length, &raw mut found)
            },
            // SAFETY: as above; `name` is NUL-terminated.
            AccountKey::Name(name) => unsafe {
                libc::getpwnam_r(name.as_ptr(), into, text_buffer, length, &raw mut found)
            },
        };
        if status == libc::EINTR {
            continue;
        }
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
        // SAFETY: as above; each is null or NUL-terminated, and `text` copies it.
        return Some(unsafe {
            PasswordEntry {
                name: text(entry.pw_name),
                gecos: text(entry.pw_gecos),
                directory: text(entry.pw_dir),
            }
        });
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
    /// Whether daylight saving time applies: positive, zero, or negative when unknown.
    pub daylight: i32,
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
        daylight: fields.tm_isdst,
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

/// `mktime`.
pub fn from_local_time(time: &LocalTime) -> Option<i64> {
    // SAFETY: `tm` is plain data; the zone name pointer is output only.
    let mut fields: libc::tm = unsafe { MaybeUninit::zeroed().assume_init() };
    fields.tm_year = time.year.checked_sub(1900)?;
    fields.tm_mon = time.month.checked_sub(1)?;
    fields.tm_mday = time.day;
    fields.tm_hour = time.hour;
    fields.tm_min = time.minute;
    fields.tm_sec = time.second;
    fields.tm_isdst = time.daylight;
    // SAFETY: `fields` is valid for reads and writes for the call.
    let epoch = unsafe { libc::mktime(&raw mut fields) };
    (epoch != -1).then_some(epoch)
}

// The `libc` crate has these too, but deprecates them.
#[cfg_attr(target_vendor = "apple", link(name = "iconv"))]
unsafe extern "C" {
    fn iconv_open(to: *const libc::c_char, from: *const libc::c_char) -> *mut libc::c_void;
    fn iconv(
        descriptor: *mut libc::c_void,
        input: *mut *mut libc::c_char,
        input_left: *mut libc::size_t,
        output: *mut *mut libc::c_char,
        output_left: *mut libc::size_t,
    ) -> libc::size_t;
    fn iconv_close(descriptor: *mut libc::c_void) -> libc::c_int;
}

/// A conversion between two character encodings, as the C library's `iconv` does it.
#[derive(Debug)]
pub struct Iconv(*mut libc::c_void);

impl Iconv {
    /// `None` if the C library does not know one of the encodings.
    pub fn open(from: &[u8], to: &[u8]) -> Option<Self> {
        let from = CString::new(from).ok()?;
        let to = CString::new(to).ok()?;
        // SAFETY: both names are NUL-terminated and valid for the call.
        let descriptor = unsafe { iconv_open(to.as_ptr(), from.as_ptr()) };
        (descriptor as isize != -1).then_some(Self(descriptor))
    }

    /// Converts a whole text. `None` if it is not valid in its encoding, ends within a character,
    /// or cannot be written in the other encoding. An encoding with shift states is left in the
    /// last one, as upstream does.
    pub fn convert(&mut self, text: &[u8]) -> Option<Vec<u8>> {
        // No encoding needs this many bytes for one; the limit ends the loop in any case.
        let limit = text.len().checked_mul(64)?.checked_add(64)?;
        let mut capacity = text.len().checked_add(32)?;
        loop {
            // SAFETY: the descriptor is open, and null pointers ask for its initial state.
            unsafe { iconv(self.0, ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut()) };
            let mut output = vec![0_u8; capacity];
            let mut input = text.as_ptr().cast::<libc::c_char>().cast_mut();
            let mut input_left = text.len();
            let mut end = output.as_mut_ptr().cast::<libc::c_char>();
            let mut output_left = output.len();
            // SAFETY: the descriptor is open. `input` and `end` point to as many bytes as the
            // lengths beside them say, in two buffers that outlive the call, and `iconv` only
            // reads the first.
            let result = unsafe {
                iconv(self.0, &raw mut input, &raw mut input_left, &raw mut end, &raw mut output_left)
            };
            if result != usize::MAX {
                output.truncate(output.len().checked_sub(output_left)?);
                return (input_left == 0).then_some(output);
            }
            // Starting over with more room avoids the C libraries that cannot resume.
            if io::Error::last_os_error().raw_os_error() != Some(libc::E2BIG) || capacity >= limit {
                return None;
            }
            capacity = capacity.checked_mul(2)?.min(limit);
        }
    }
}

impl Drop for Iconv {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from `iconv_open` and is closed once.
        unsafe { iconv_close(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_changes_its_encoding_or_is_refused() {
        let convert = |from: &str, to: &str, text: &[u8]| Iconv::open(from.as_bytes(), to.as_bytes())?.convert(text);
        assert_eq!(convert("ISO-8859-1", "UTF-8", b"\xe9"), Some("é".into()));
        assert_eq!(convert("UTF-8", "UTF-16LE", "aé".as_bytes()), Some(b"a\0\xe9\0".to_vec()));
        assert_eq!(convert("UTF-8", "UTF-32BE", &b"x".repeat(1000)), Some(b"\0\0\0x".repeat(1000)));
        assert_eq!(convert("UTF-8", "UTF-16BE", b""), Some(Vec::new()));
        assert_eq!(convert("UTF-8", "UTF-16LE", b"\xff"), None);
        assert_eq!(convert("UTF-16LE", "UTF-8", b"abc"), None);
        assert_eq!(convert("no-such-encoding", "UTF-8", b"a"), None);
        assert_eq!(convert("UTF-8\0", "UTF-8", b"a"), None);
        let mut converter = Iconv::open(b"UTF-16LE", b"UTF-8").unwrap();
        assert_eq!(converter.convert(b"a"), None);
        assert_eq!(converter.convert(b"a\0"), Some(b"a".to_vec()));
    }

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
    fn home_directories_come_from_the_account_database() {
        let name = account().unwrap().name;
        let shell = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf %s ~{}", String::from_utf8(name.clone()).unwrap()))
            .output()
            .unwrap();
        assert!(shell.stdout.starts_with(b"/"));
        assert_eq!(home_directory(&name), Some(shell.stdout));
        assert_eq!(home_directory(b"no-such-account-xgit"), None);
        assert_eq!(home_directory(b"root\0x"), None);
        assert_eq!(home_directory(b""), None);
    }

    #[test]
    fn local_time_round_trips_in_any_zone() {
        for epoch in [1, 1_112_354_055, 1_700_000_000, 4_000_000_000] {
            assert_eq!(from_local_time(&to_local_time(epoch).unwrap()), Some(epoch));
        }
    }
}
