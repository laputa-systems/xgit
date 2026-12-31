//! What only the C library can answer on every platform: the account database, name
//! resolution, the local time zone, character encodings, page writeback, process ancestry and
//! the APFS and XFS filesystem calls that have no safe wrapper.
//! The one module with `unsafe` code; each block is a single call whose inputs and outputs are
//! owned here.
#![expect(
    unsafe_code,
    reason = "getpwuid_r, getpwnam_r, getaddrinfo, localtime_r, strftime, mktime, iconv, sync_file_range, getppid, proc_pidinfo, umask, clonefile, renameatx_np, lchflags, lstat, open and the ACL calls have no safe equivalent"
)]

use std::ffi::{CStr, CString};
#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::io::Read as _;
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

/// The names of the parent process, its parent and so on, nearest first, stopping before
/// `process_ancestry`'s own process. Empty when the platform cannot tell them.
pub fn process_ancestry() -> Vec<Vec<u8>> {
    #[cfg(target_os = "macos")]
    {
        const LIMIT: usize = 10;
        let mut names = Vec::new();
        // SAFETY: getppid has no preconditions.
        let mut pid = unsafe { libc::getppid() };
        let mut depth = 0;
        while pid > 0 && depth < LIMIT {
            let Some((name, ppid)) = darwin_process(pid) else { break };
            names.push(name);
            if ppid == pid {
                break;
            }
            pid = ppid;
            depth += 1;
        }
        names
    }
    #[cfg(target_os = "linux")]
    {
        let mut names = Vec::new();
        // SAFETY: getppid has no preconditions.
        let mut pid = unsafe { libc::getppid() };
        while pid > 0 {
            let Some((name, ppid)) = linux_process(pid) else { break };
            names.push(name);
            if ppid <= 0 || ppid == pid {
                break;
            }
            pid = ppid;
        }
        names
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        compile_error!("process ancestry is implemented only for macOS and Linux")
    }
}

/// Marks every open descriptor above standard error close-on-exec until dropped, so a
/// spawned child does not inherit the parent's pipes and files (upstream's
/// `close_fd_above_stderr`). Dropping restores the previous flags in this process.
pub struct CloexecAboveStderr {
    saved: Vec<(i32, i32)>,
}

impl CloexecAboveStderr {
    pub fn new() -> Self {
        let mut saved = Vec::new();
        // Upstream caps the scan at 4096 descriptors so the child does not pay for an
        // unbounded limit on macOS.
        for fd in 3..4096 {
            // SAFETY: fcntl only reads the descriptor's flags; an unopened descriptor fails.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                // SAFETY: fcntl updates this process's descriptor flags.
                if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == 0 {
                    saved.push((fd, flags));
                }
            }
        }
        Self { saved }
    }
}

impl Drop for CloexecAboveStderr {
    fn drop(&mut self) {
        for &(fd, flags) in &self.saved {
            // SAFETY: restores the flags read for this same descriptor.
            let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, flags) };
        }
    }
}

/// The command name and parent pid of a process, as upstream `get_proc_info` reads them.
#[cfg(target_os = "macos")]
fn darwin_process(pid: libc::pid_t) -> Option<(Vec<u8>, libc::pid_t)> {
    /// `struct proc_bsdinfo` of macOS `sys/proc_info.h`, in the one version the OS ABI fixes.
    #[repr(C)]
    struct ProcBsdInfo {
        flags: u32,
        status: u32,
        xstatus: u32,
        pid: u32,
        ppid: u32,
        uid: u32,
        gid: u32,
        ruid: u32,
        rgid: u32,
        svuid: u32,
        svgid: u32,
        rfu_1: u32,
        comm: [u8; 16],
        name: [u8; 32],
        nfiles: u32,
        pgid: u32,
        pjobc: u32,
        tdev: u32,
        tpgid: u32,
        nice: i32,
        start_tvsec: u64,
        start_tvusec: u64,
    }
    const PROC_PIDTBSDINFO: libc::c_int = 3;
    let mut info = MaybeUninit::<ProcBsdInfo>::uninit();
    let size = libc::c_int::try_from(std::mem::size_of::<ProcBsdInfo>()).ok()?;
    // SAFETY: `info` is a valid writable buffer of `size` bytes, as `proc_pidinfo` expects.
    let filled = unsafe {
        libc::proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size)
    };
    if filled != size {
        return None;
    }
    // SAFETY: `proc_pidinfo` filled the whole struct.
    let info = unsafe { info.assume_init() };
    let name = info.comm.iter().take_while(|&&byte| byte != 0).copied().collect();
    Some((name, libc::pid_t::try_from(info.ppid).ok()?))
}

/// Reads `/proc/<pid>/stat` as upstream `stat_parent_pid` does.
#[cfg(target_os = "linux")]
fn linux_process(pid: libc::pid_t) -> Option<(Vec<u8>, libc::pid_t)> {
    let mut file = File::open(format!("/proc/{pid}/stat")).ok()?;
    let mut buffer = [0_u8; 64];
    let mut total = 0;
    while total < buffer.len() {
        let count = file.read(&mut buffer[total..]).ok()?;
        if count == 0 {
            break;
        }
        total += count;
    }
    parse_proc_stat(&buffer[..total])
}

/// The command name and parent pid of one `/proc/<pid>/stat` line, as upstream `parse_proc_stat`.
#[cfg(target_os = "linux")]
fn parse_proc_stat(bytes: &[u8]) -> Option<(Vec<u8>, libc::pid_t)> {
    let open = bytes.iter().position(|&byte| byte == b'(')?;
    let close = bytes.iter().rposition(|&byte| byte == b')')?;
    if close <= open {
        return None;
    }
    let name = bytes[open + 1..close].to_vec();
    let rest = bytes.get(close + 4..)?;
    let space = rest.iter().position(|&byte| byte == b' ')?;
    let ppid = std::str::from_utf8(&rest[..space]).ok()?.parse().ok()?;
    Some((name, ppid))
}

/// A fresh descriptor for standard error, for a background thread that must report while
/// another thread holds the standard library's stderr lock.
pub(crate) fn stderr_file() -> Option<std::fs::File> {
    let fd = rustix::io::dup(std::io::stderr()).ok()?;
    Some(std::fs::File::from(fd))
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

/// The process umask, read without changing it for any caller that runs afterwards.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn umask() -> u32 {
    // SAFETY: umask has no preconditions; the mask is restored immediately.
    let mask = unsafe { libc::umask(0) } as u32;
    // SAFETY: as above.
    unsafe { libc::umask(mask as libc::mode_t) };
    mask
}

#[cfg(target_os = "macos")]
fn cow_path(path: &std::path::Path) -> io::Result<CString> {
    use std::os::unix::ffi::OsStrExt as _;
    CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

/// The APFS `clonefile` flags of macOS `sys/clonefile.h`.
#[cfg(target_os = "macos")]
const CLONE_NOFOLLOW: u32 = 0x0001;
#[cfg(target_os = "macos")]
const CLONE_NOOWNERCOPY: u32 = 0x0002;
#[cfg(target_os = "macos")]
const CLONE_NOFOLLOW_ANY: u32 = 0x0008;

/// Clones one file or directory with APFS extent sharing.
#[cfg(target_os = "macos")]
pub(crate) fn clonefile_apfs(source: &std::path::Path, destination: &std::path::Path) -> io::Result<()> {
    let source = cow_path(source)?;
    let destination = cow_path(destination)?;
    // SAFETY: both paths are NUL-terminated and valid for the call.
    let result = unsafe {
        libc::clonefile(source.as_ptr(), destination.as_ptr(), CLONE_NOFOLLOW | CLONE_NOFOLLOW_ANY | CLONE_NOOWNERCOPY)
    };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Moves `source` to `destination` and fails if `destination` exists.
#[cfg(target_os = "macos")]
pub(crate) fn renameatx_excl(source: &std::path::Path, destination: &std::path::Path) -> io::Result<()> {
    let source = cow_path(source)?;
    let destination = cow_path(destination)?;
    // SAFETY: both paths are NUL-terminated and valid for the call.
    let result = unsafe {
        libc::renameatx_np(libc::AT_FDCWD, source.as_ptr(), libc::AT_FDCWD, destination.as_ptr(), libc::RENAME_EXCL)
    };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// The BSD flags of a path, without following a symlink.
#[cfg(target_os = "macos")]
pub(crate) fn lstat_flags(path: &std::path::Path) -> io::Result<u32> {
    let path = cow_path(path)?;
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the path is NUL-terminated and `stat` is valid for writes.
    let result = unsafe { libc::lstat(path.as_ptr(), stat.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: lstat succeeded and filled the whole struct.
    Ok(unsafe { stat.assume_init() }.st_flags)
}

/// Clears the BSD flags that a clone must not inherit, as `worktree_cow_clear_flags` does.
#[cfg(target_os = "macos")]
pub(crate) fn clear_clone_flags(path: &std::path::Path, flags: u32) -> io::Result<()> {
    let donor = libc::UF_NODUMP | libc::UF_IMMUTABLE | libc::UF_APPEND | libc::UF_OPAQUE | libc::UF_HIDDEN;
    if flags & donor == 0 {
        return Ok(());
    }
    let path = cow_path(path)?;
    // SAFETY: the path is NUL-terminated and valid for the call.
    let result = unsafe { libc::lchflags(path.as_ptr(), flags & !donor) };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Whether the directory has no extended ACL, so its clone can be installed as one tree.
#[cfg(target_os = "macos")]
pub(crate) fn acl_can_snapshot(path: &std::path::Path) -> bool {
    const ACL_TYPE_EXTENDED: u32 = 0x0000_0100;
    unsafe extern "C" {
        fn acl_get_file(path: *const libc::c_char, acl_type: u32) -> *mut libc::c_void;
        fn acl_free(object: *mut libc::c_void) -> libc::c_int;
    }
    let Ok(path) = cow_path(path) else { return false };
    // SAFETY: the path is NUL-terminated and valid for the call.
    let acl = unsafe { acl_get_file(path.as_ptr(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        return io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT);
    }
    // SAFETY: `acl` came from `acl_get_file` and is freed once.
    unsafe { acl_free(acl) };
    false
}

/// Opens a path read-only without following any symlink in it, as `O_NOFOLLOW_ANY` does.
#[cfg(target_os = "macos")]
pub(crate) fn open_nofollow_any(path: &std::path::Path) -> io::Result<std::fs::File> {
    use std::os::unix::io::FromRawFd as _;
    let path = cow_path(path)?;
    // SAFETY: the path is NUL-terminated and valid for the call.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW_ANY) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is an open descriptor owned by this function.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_ancestry_names_at_least_one_parent() {
        let names = process_ancestry();
        assert!(names.iter().all(|name| !name.is_empty()));
        assert!(names.len() <= 10 || !cfg!(target_os = "macos"));
        assert!(!names.is_empty(), "a test process always has a parent");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_proc_stat_line_gives_the_command_and_parent_pid() {
        assert_eq!(parse_proc_stat(b"123 (a b) S 456 1 2 3\n"), Some((b"a b".to_vec(), 456)));
        assert_eq!(parse_proc_stat(b"1 (x)) R 2 0 0\n"), Some((b"x)".to_vec(), 2)));
        assert_eq!(parse_proc_stat(b"1 (x) S "), None);
        assert_eq!(parse_proc_stat(b"no parens"), None);
    }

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
