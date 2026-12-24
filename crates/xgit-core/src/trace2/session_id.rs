//! The id that every event of a process carries. Ported from upstream `trace2/tr2_sid.c` and
//! `trace2/tr2_tbuf.c`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::oid::HashKind;
use crate::{date, system};

/// The ids of all parent `git` processes and this one, joined by `/`.
#[derive(Clone, Debug)]
pub(super) struct SessionId {
    pub(super) text: Vec<u8>,
    /// The number of parents.
    pub(super) depth: usize,
}

impl SessionId {
    pub(super) fn new(parent: Option<&OsStr>) -> Self {
        let mut text = match parent {
            Some(parent) if !parent.is_empty() => [parent.as_bytes(), b"/"].concat(),
            _ => Vec::new(),
        };
        let depth = text.iter().filter(|&&byte| byte == b'/').count();
        let mut hasher = HashKind::Sha1.hasher();
        hasher.update(&system::hostname());
        // A host name crafted to collide has no digest; upstream dies, but a trace must not.
        let host = hasher.finish().map_or_else(|_| "Localhost".to_owned(), |id| format!("H{:.8}", id.to_string()));
        let (day, time, fraction) = utc_now();
        let own = format!("{}T{}.{fraction}Z-{host}-P{:08x}", day.replace('-', ""), time.replace(':', ""), std::process::id());
        text.extend_from_slice(own.as_bytes());
        Self { text, depth }
    }

    /// This process alone, which is also a valid file name.
    pub(super) fn own(&self) -> &[u8] {
        self.text.rsplit(|&byte| byte == b'/').next().unwrap_or_default()
    }
}

fn since_epoch() -> (i64, u32) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    (i64::try_from(now.as_secs()).unwrap_or(i64::MAX), now.subsec_micros())
}

/// Date, time and microseconds.
fn utc_now() -> (String, String, String) {
    let (seconds, fraction) = since_epoch();
    let time = seconds % 86_400;
    let time = format!("{:02}:{:02}:{:02}", time / 3_600, time / 60 % 60, time % 60);
    (date::show_short(seconds, 0), time, format!("{fraction:06}"))
}

/// `2026-01-31T23:59:59.000000Z`
pub(super) fn utc_timestamp() -> String {
    let (day, time, fraction) = utc_now();
    format!("{day}T{time}.{fraction}Z")
}

/// `23:59:59.000000` in the user's time zone.
pub(super) fn local_timestamp() -> String {
    let (seconds, fraction) = since_epoch();
    match system::to_local_time(seconds) {
        Some(time) => format!("{:02}:{:02}:{:02}.{fraction:06}", time.hour, time.minute, time.second),
        None => format!("00:00:00.{fraction:06}"),
    }
}
