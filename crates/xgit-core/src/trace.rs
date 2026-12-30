//! Plain trace keys controlled by `GIT_TRACE_SETUP`, `GIT_TRACE_PACKET` and
//! `GIT_TRACE_PACKFILE`, and the packet lines they record.
//!
//! Ported from upstream `trace.c` and the packet tracing in `pkt-line.c`.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::fd::AsFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::panic::Location;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{errno_text, message};
use crate::system;

/// A trace target named by an environment variable. Its destination is opened on first use.
pub struct TraceKey {
    name: &'static str,
    state: Mutex<State>,
}

struct State {
    file: Option<File>,
    initialized: bool,
}

static BARE: TraceKey = TraceKey::new("GIT_TRACE_BARE");
pub static SETUP: TraceKey = TraceKey::new("GIT_TRACE_SETUP");
pub static PACKET: TraceKey = TraceKey::new("GIT_TRACE_PACKET");
pub static PACKFILE: TraceKey = TraceKey::new("GIT_TRACE_PACKFILE");
pub static TRACE: TraceKey = TraceKey::new("GIT_TRACE");

impl TraceKey {
    pub const fn new(name: &'static str) -> Self {
        Self { name, state: Mutex::new(State { file: None, initialized: false }) }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the key names a destination. The value is opened once and remembered.
    pub fn want(&self) -> bool {
        self.lock().file(self.name).is_some()
    }

    /// Uses `value` for this key instead of the environment variable, as upstream
    /// `trace_override_envvar` does.
    pub fn override_envvar(&self, value: &OsStr) {
        let mut state = self.lock();
        state.file = open_value(self.name, Some(value));
        state.initialized = true;
    }

    /// Writes a message, completed with a newline if it has none.
    #[track_caller]
    pub fn printf(&self, text: &[u8]) {
        self.line(text, Location::caller());
    }

    /// Writes data, completed with a newline if it has none.
    #[track_caller]
    pub fn strbuf(&self, data: &[u8]) {
        self.line(data, Location::caller());
    }

    /// Writes bytes with nothing added.
    pub fn verbatim(&self, data: &[u8]) {
        let mut state = self.lock();
        let result = {
            let Some(file) = state.file(self.name) else { return };
            file.write_all(data)
        };
        if let Err(error) = result {
            state.file = None;
            drop(state);
            write_failed(self.name, &error);
        }
    }

    fn line(&self, data: &[u8], location: &Location<'_>) {
        let line = compose_line(BARE.want(), data, location);
        let mut state = self.lock();
        let result = {
            let Some(file) = state.file(self.name) else { return };
            file.write_all(&line)
        };
        if let Err(error) = result {
            state.file = None;
            drop(state);
            write_failed(self.name, &error);
        }
    }
}

impl State {
    fn file(&mut self, name: &'static str) -> Option<&mut File> {
        if !self.initialized {
            let value = std::env::var_os(name);
            self.file = open_value(name, value.as_deref());
            self.initialized = true;
        }
        self.file.as_mut()
    }
}

fn open_value(name: &str, value: Option<&OsStr>) -> Option<File> {
    let value = value?;
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes == b"0" || bytes.eq_ignore_ascii_case(b"false") {
        return None;
    }
    if bytes == b"1" || bytes.eq_ignore_ascii_case(b"true") {
        return descriptor(2);
    }
    if let [digit @ b'1'..=b'9'] = bytes {
        return descriptor(*digit - b'0');
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return match OpenOptions::new().append(true).create(true).open(path) {
            Ok(file) => Some(file),
            Err(error) => {
                warn(&message([
                    &"could not open '" as _,
                    &bytes as _,
                    &format!("' for tracing: {}", errno_text(&error)) as _,
                ]));
                None
            }
        };
    }
    warn(&message([
        &format!("unknown trace value for '{name}': ") as _,
        &bytes as _,
        &format!("\n         If you want to trace into a file, then please set {name}\n         to an absolute pathname (starting with /)") as _,
    ]));
    None
}

fn descriptor(number: u8) -> Option<File> {
    if number == 2 {
        return std::io::stderr().as_fd().try_clone_to_owned().ok().map(File::from);
    }
    OpenOptions::new().append(true).open(format!("/dev/fd/{number}")).ok()
}

fn write_failed(name: &str, error: &std::io::Error) {
    warn(&message([
        &format!("unable to write trace for {name}: ") as _,
        &errno_text(error) as _,
    ]));
}

fn warn(text: &[u8]) {
    let mut line = b"warning: ".to_vec();
    line.extend_from_slice(text);
    if !line.ends_with(b"\n") {
        line.push(b'\n');
    }
    let _ = std::io::stderr().lock().write_all(&line);
}

fn compose_line(bare: bool, data: &[u8], location: &Location<'_>) -> Vec<u8> {
    let mut line = Vec::with_capacity(data.len() + 64);
    if !bare {
        line.extend_from_slice(&prefix(location));
    }
    line.extend_from_slice(data);
    if !line.is_empty() && !line.ends_with(b"\n") {
        line.push(b'\n');
    }
    line
}

fn prefix(location: &Location<'_>) -> Vec<u8> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
    let (hour, minute, second) = system::to_local_time(seconds).map_or((0, 0, 0), |time| {
        (time.hour, time.minute, time.second)
    });
    let file = location.file().rsplit('/').next().unwrap_or(location.file());
    let mut text = format!("{hour:02}:{minute:02}:{second:02}.{:06} {file}:{}", now.subsec_micros(), location.line());
    while text.len() < 40 {
        text.push(' ');
    }
    text.into_bytes()
}

/// Upstream `sq_quote_buf_pretty`: quotes a word only when it has bytes outside letters,
/// digits and `+,-./:=@_^`; the empty word becomes `''`.
fn quote_pretty(word: &[u8], out: &mut Vec<u8>) {
    const OK: &[u8] = b"+,-./:=@_^";
    if word.is_empty() {
        out.extend_from_slice(b"''");
        return;
    }
    let plain = word.iter().all(|&byte| byte.is_ascii_alphanumeric() || OK.contains(&byte));
    if plain {
        out.extend_from_slice(word);
    } else {
        crate::quote::shell(word, out);
    }
}

/// Upstream `trace_argv_printf(argv, "trace: built-in: git")`, written when `GIT_TRACE`
/// names a destination.
#[track_caller]
pub fn builtin_argv(arguments: &[&[u8]]) {
    if !TRACE.want() {
        return;
    }
    let mut line = b"trace: built-in: git".to_vec();
    for word in arguments {
        line.push(b' ');
        quote_pretty(word, &mut line);
    }
    TRACE.printf(&line);
}

const DEFAULT_IDENTITY: &[u8] = b"git";

// A local upload-pack runs on a thread inside the fetch process; upstream gives it a
// process of its own, so identity and pack state follow the thread rather than the process.
thread_local! {
    static IDENTITY: std::cell::RefCell<Option<Vec<u8>>> = const { std::cell::RefCell::new(None) };
    static PACKET_STATE: std::cell::RefCell<PacketState> =
        const { std::cell::RefCell::new(PacketState { in_pack: false, sideband: false }) };
}

struct PacketState {
    in_pack: bool,
    sideband: bool,
}

/// Names the program in packet trace lines. Upstream `packet_trace_identity`.
pub fn packet_trace_identity(program: &str) {
    IDENTITY.with(|identity| {
        *identity.borrow_mut() = Some(program.as_bytes().to_vec());
    });
}

/// Restores the previous packet trace identity when dropped.
pub(crate) struct PacketTraceIdentity(Option<Vec<u8>>);

/// Sets the packet trace identity until the guard is dropped.
pub(crate) fn packet_trace_identity_guard(program: &str) -> PacketTraceIdentity {
    let previous = IDENTITY.with(|identity| identity.borrow_mut().replace(program.as_bytes().to_vec()));
    PacketTraceIdentity(previous)
}

impl Drop for PacketTraceIdentity {
    fn drop(&mut self) {
        IDENTITY.with(|identity| *identity.borrow_mut() = self.0.take());
    }
}

fn identity() -> Vec<u8> {
    IDENTITY.with(|identity| identity.borrow().clone()).unwrap_or_else(|| DEFAULT_IDENTITY.to_vec())
}

/// Records one packet's payload, from a read (`write` false) or a write.
pub fn packet_trace(data: &[u8], write: bool) {
    if !PACKET.want() && !PACKFILE.want() {
        return;
    }
    PACKET_STATE.with(|state| {
        let mut state = state.borrow_mut();
        trace_packet(&mut state, &PACKET, &PACKFILE, data, write);
    });
}

fn trace_packet(state: &mut PacketState, packet: &TraceKey, pack: &TraceKey, data: &[u8], write: bool) {
    let mut data = data;
    if state.in_pack {
        if packet_trace_pack(pack, data, state.sideband) {
            return;
        }
    } else if data.starts_with(b"PACK") || data.starts_with(b"\x01PACK") {
        state.in_pack = true;
        state.sideband = data.first() == Some(&1);
        packet_trace_pack(pack, data, state.sideband);
        data = b"PACK ...";
    }
    if !packet.want() {
        return;
    }
    packet.strbuf(&format_packet(&identity(), data, write));
}

fn packet_trace_pack(pack: &TraceKey, data: &[u8], sideband: bool) -> bool {
    if !sideband {
        pack.verbatim(data);
        true
    } else if data.first() == Some(&1) {
        pack.verbatim(&data[1..]);
        true
    } else {
        false
    }
}

fn format_packet(prefix: &[u8], data: &[u8], write: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32);
    out.extend_from_slice(b"packet: ");
    out.resize(out.len() + 12usize.saturating_sub(prefix.len()), b' ');
    out.extend_from_slice(prefix);
    out.push(if write { b'>' } else { b'<' });
    out.push(b' ');
    for &byte in data {
        if byte == b'\n' {
            continue;
        }
        if (0x20..=0x7e).contains(&byte) {
            out.push(byte);
        } else {
            out.extend_from_slice(format!("\\{byte:o}").as_bytes());
        }
    }
    out.push(b'\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("xgit-trace-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn packet_trace_identity_belongs_to_its_thread() {
        packet_trace_identity("fetch");
        let other = std::thread::spawn(|| {
            packet_trace_identity("upload-pack");
            identity()
        })
        .join()
        .unwrap();
        assert_eq!(other, b"upload-pack");
        assert_eq!(identity(), b"fetch");
    }

    #[test]
    fn packet_lines_escape_bytes_and_pad_the_identity() {
        let line = format_packet(b"ls-remote", b"version 2\n\0\x01\x1f\x7f", false);
        assert_eq!(line, b"packet:    ls-remote< version 2\\0\\1\\37\\177\n");
        assert_eq!(
            format_packet(b"upload-pack", b"0000", true),
            b"packet:  upload-pack> 0000\n"
        );
    }

    #[test]
    fn lines_get_a_prefix_unless_bare_and_verbatim_does_not() {
        let location = Location::caller();
        assert_eq!(compose_line(true, b"one", location), b"one\n");
        assert_eq!(compose_line(true, b"", location), b"");
        let prefixed = compose_line(false, b"one", location);
        assert!(prefixed.ends_with(b"one\n"));
        assert!(String::from_utf8_lossy(&prefixed).contains("trace.rs:"));

        let path = scratch("key");
        let key = TraceKey::new("GIT_TRACE_TEST_KEY");
        key.override_envvar(path.as_os_str());
        assert!(key.want());
        key.printf(b"one");
        key.strbuf(b"two\n");
        key.verbatim(b"raw");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(" one\n"));
        assert!(text.ends_with(" two\nraw"));
        assert!(text.contains("trace.rs:"));
        key.override_envvar(OsStr::new("0"));
        assert!(!key.want());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn trace_values_are_off_unless_enabled() {
        assert!(open_value("GIT_TRACE_TEST", None).is_none());
        assert!(open_value("GIT_TRACE_TEST", Some(OsStr::new(""))).is_none());
        assert!(open_value("GIT_TRACE_TEST", Some(OsStr::new("0"))).is_none());
        assert!(open_value("GIT_TRACE_TEST", Some(OsStr::new("false"))).is_none());
        assert!(open_value("GIT_TRACE_TEST", Some(OsStr::new("relative"))).is_none());
        assert!(open_value("GIT_TRACE_TEST", Some(OsStr::new("2"))).is_some());
    }

    #[test]
    fn pack_data_goes_to_the_packfile_key_and_the_packet_line_says_pack() {
        let packet_path = scratch("packet");
        let pack_path = scratch("pack");
        let packet = TraceKey::new("GIT_TRACE_TEST_PACKET");
        let pack = TraceKey::new("GIT_TRACE_TEST_PACK");
        packet.override_envvar(packet_path.as_os_str());
        pack.override_envvar(pack_path.as_os_str());
        let mut state = PacketState { in_pack: false, sideband: false };
        trace_packet(&mut state, &packet, &pack, b"PACKpayload", true);
        trace_packet(&mut state, &packet, &pack, b"more", true);
        assert_eq!(std::fs::read(&pack_path).unwrap(), b"PACKpayloadmore");
        assert!(std::fs::read_to_string(&packet_path).unwrap().contains("packet:          git> PACK ...\n"));

        let _ = std::fs::remove_file(&packet_path);
        let _ = std::fs::remove_file(&pack_path);
        packet.override_envvar(packet_path.as_os_str());
        pack.override_envvar(pack_path.as_os_str());
        let mut state = PacketState { in_pack: false, sideband: false };
        trace_packet(&mut state, &packet, &pack, b"\x01PACKsideband", false);
        trace_packet(&mut state, &packet, &pack, b"\x01more", false);
        trace_packet(&mut state, &packet, &pack, b"\x02progress", false);
        trace_packet(&mut state, &packet, &pack, b"0000", false);
        assert_eq!(std::fs::read(&pack_path).unwrap(), b"PACKsidebandmore");
        let text = std::fs::read_to_string(&packet_path).unwrap();
        assert!(text.contains("packet:          git< PACK ...\n"));
        assert!(text.contains("packet:          git< \\2progress\n"));
        assert!(text.contains("packet:          git< 0000\n"));
        assert!(!text.contains("sideband"));
        let _ = std::fs::remove_file(&packet_path);
        let _ = std::fs::remove_file(&pack_path);
    }
}
