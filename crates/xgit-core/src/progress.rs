//! Progress lines on standard error. Upstream `progress.c`.

use std::fmt;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use crate::environment::Environment;
use crate::trace2::{self, Region};
use crate::{Error, Result, config, number};

const TICK: Duration = Duration::from_secs(1);
const RATE_INTERVAL: Duration = Duration::from_millis(500);
const RATE_SAMPLES: usize = 8;

/// A counter that is redrawn when its percentage changes and once a second.
///
/// Failed writes are ignored: a command does not fail because no one sees its progress.
pub struct Progress {
    title: Vec<u8>,
    trace_label: String,
    stopped: bool,
    /// 0 when the end is not known.
    total: u64,
    value: Option<u64>,
    percent: Option<u64>,
    /// Ticks to wait before the first line.
    delay: u64,
    started: Instant,
    ticked: Instant,
    counters: String,
    /// The title has a line of its own, because the terminal is too narrow for both.
    split: bool,
    columns: usize,
    /// Whether standard error is this process's to draw on, asked at every draw.
    in_foreground: fn() -> bool,
    throughput: Option<Throughput>,
}

struct Throughput {
    previous_total: u64,
    total: u64,
    previous: Instant,
    /// Bytes and 1/1024 seconds of the last intervals, oldest first.
    samples: Vec<(u64, u64)>,
    display: String,
}

impl fmt::Debug for Progress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let title = self.title.escape_ascii().to_string();
        f.debug_struct("Progress").field("title", &title).field("value", &self.value).finish_non_exhaustive()
    }
}

impl Progress {
    /// Without a `total`, only the count is shown.
    pub fn start(environment: &Environment, title: impl Into<Vec<u8>>, total: Option<u64>) -> Self {
        let now = Instant::now();
        let title = title.into();
        let trace_label = String::from_utf8_lossy(&title).into_owned();
        let progress = Self {
            title,
            trace_label,
            stopped: false,
            total: total.unwrap_or(0),
            value: None,
            percent: None,
            delay: 0,
            started: now,
            ticked: now,
            counters: String::new(),
            split: false,
            columns: terminal_columns(environment),
            in_foreground,
            throughput: None,
        };
        trace2::region_enter(&Region::new("progress", &progress.trace_label, None));
        progress
    }

    /// Shows nothing for work that ends within `GIT_PROGRESS_DELAY` seconds, by default one.
    pub fn start_delayed(
        environment: &Environment,
        title: impl Into<Vec<u8>>,
        total: Option<u64>,
    ) -> Result<Self> {
        let delay = match environment.get("GIT_PROGRESS_DELAY") {
            Some(text) => {
                delay_seconds(text.as_encoded_bytes()).ok_or_else(|| Error::fatal("failed to parse GIT_PROGRESS_DELAY"))?
            }
            None => 1,
        };
        let mut progress = Self::start(environment, title, total);
        progress.delay = delay;
        Ok(progress)
    }

    /// Records how much is done. Upstream `display_progress`.
    pub fn update(&mut self, stderr: &mut dyn Write, value: u64) {
        let tick = self.ticked.elapsed() >= TICK;
        self.draw(stderr, value, tick, None);
    }

    /// Records how many bytes have been received, to be shown with a rate from now on.
    /// Upstream `display_throughput`.
    pub fn received(&mut self, total: u64) {
        let now = Instant::now();
        let Some(throughput) = &mut self.throughput else {
            self.throughput = Some(Throughput {
                previous_total: total,
                total,
                previous: now,
                samples: Vec::new(),
                display: String::new(),
            });
            return;
        };
        throughput.total = total;
        let elapsed = now - throughput.previous;
        if elapsed <= RATE_INTERVAL {
            return;
        }
        let bytes = total.saturating_sub(throughput.previous_total);
        throughput.samples.push((bytes, binary_milliseconds(elapsed)));
        (throughput.previous_total, throughput.previous) = (total, now);
        let sums = throughput.samples.iter().fold((0, 0), |sum, sample| (sum.0 + sample.0, sum.1 + sample.1));
        throughput.display = throughput_text(total, sums.0 / sums.1.max(1));
        if throughput.samples.len() == RATE_SAMPLES {
            throughput.samples.remove(0);
        }
    }

    /// Ends the line with "done".
    pub fn stop(self, stderr: &mut dyn Write) {
        self.stop_with(stderr, "done");
    }

    /// Ends the line with a message. Upstream `stop_progress_msg`.
    pub fn stop_with(mut self, stderr: &mut dyn Write, message: &str) {
        if let Some(value) = self.value {
            if let Some(throughput) = &mut self.throughput {
                let rate = throughput.total / binary_milliseconds(self.started.elapsed()).max(1);
                throughput.display = throughput_text(throughput.total, rate);
            }
            self.draw(stderr, value, true, Some(message));
        }
        self.log_trace2();
        self.stopped = true;
    }

    fn log_trace2(&self) {
        trace2::data_integer("progress", None, "total_objects", self.total as i64);
        if let Some(throughput) = &self.throughput {
            trace2::data_integer("progress", None, "total_bytes", throughput.total as i64);
        }
        trace2::region_leave(&Region::new("progress", &self.trace_label, None));
    }

    fn draw(&mut self, stderr: &mut dyn Write, value: u64, tick: bool, done: Option<&str>) {
        if tick {
            self.ticked = Instant::now();
        }
        if self.delay > 0 {
            self.delay -= u64::from(tick);
            if !tick || self.delay > 0 {
                return;
            }
        }
        self.value = Some(value);
        let rate = self.throughput.as_ref().map_or("", |throughput| &throughput.display);
        let before = self.counters.len();
        let percent = (u128::from(value) * 100).checked_div(self.total.into());
        if let Some(percent) = percent.map(|percent| u64::try_from(percent).unwrap_or(u64::MAX)) {
            if self.percent == Some(percent) && !tick {
                return;
            }
            self.percent = Some(percent);
            self.counters = format!("{percent:3}% ({value}/{}){rate}", self.total);
        } else if tick {
            self.counters = format!("{value}{rate}");
        } else {
            return;
        }
        if done.is_none() && !(self.in_foreground)() {
            return;
        }
        // The width includes the end of the line itself, which is one column at least.
        let clear = if self.counters.len() < before { before - self.counters.len() + 1 } else { 0 };
        let end = done.map_or_else(|| "\r".to_owned(), |message| format!(", {message}.\n"));
        let title_width = String::from_utf8_lossy(&self.title).chars().count();
        let mut line = Vec::new();
        if self.split {
            line.extend_from_slice(format!("  {}{end:>clear$}", self.counters).as_bytes());
        } else if done.is_none() && self.columns < title_width + self.counters.len() + 2 {
            let clear = self.columns.saturating_sub(title_width + 1);
            line.extend_from_slice(&self.title);
            line.extend_from_slice(format!(":{:clear$}\n  {}{end}", "", self.counters).as_bytes());
            self.split = true;
        } else {
            line.extend_from_slice(&self.title);
            line.extend_from_slice(format!(": {}{end:>clear$}", self.counters).as_bytes());
        }
        let _ = stderr.write_all(&line);
        let _ = stderr.flush();
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        if !self.stopped {
            self.log_trace2();
        }
    }
}

fn delay_seconds(text: &[u8]) -> Option<u64> {
    if text.contains(&b'-') {
        return None;
    }
    u64::try_from(config::parse_integer(text)?).ok()
}

/// Time in 1/1024 seconds.
fn binary_milliseconds(time: Duration) -> u64 {
    u64::try_from((time.as_nanos() * 4398) >> 32).unwrap_or(u64::MAX)
}

/// `rate` is in KiB per second.
fn throughput_text(total: u64, rate: u64) -> String {
    let (value, unit) = humanise(rate * 1024);
    let unit = match unit {
        Unit::Bytes => "bytes/s",
        Unit::Kibi => "KiB/s",
        Unit::Mebi => "MiB/s",
        Unit::Gibi => "GiB/s",
    };
    format!(", {} | {value} {unit}", humanise_bytes(total))
}

/// Upstream `strbuf_humanise_bytes`.
pub fn humanise_bytes(bytes: u64) -> String {
    let (value, unit) = humanise(bytes);
    let unit = match unit {
        Unit::Bytes if bytes == 1 => "byte",
        Unit::Bytes => "bytes",
        Unit::Kibi => "KiB",
        Unit::Mebi => "MiB",
        Unit::Gibi => "GiB",
    };
    format!("{value} {unit}")
}

enum Unit {
    Bytes,
    Kibi,
    Mebi,
    Gibi,
}

fn humanise(bytes: u64) -> (String, Unit) {
    let hundredths = |shifted: u64, bits: u32| {
        format!("{}.{:02}", shifted >> bits, ((shifted & ((1 << bits) - 1)) * 100) >> bits)
    };
    if bytes > 1 << 30 {
        (format!("{}.{:02}", bytes >> 30, (bytes & ((1 << 30) - 1)) / 10_737_419), Unit::Gibi)
    } else if bytes > 1 << 20 {
        (hundredths(bytes + 5243, 20), Unit::Mebi)
    } else if bytes > 1 << 10 {
        (hundredths(bytes + 5, 10), Unit::Kibi)
    } else {
        (bytes.to_string(), Unit::Bytes)
    }
}

/// The width of the terminal on standard output, unless `COLUMNS` overrides it. Upstream
/// `term_columns`.
fn terminal_columns(environment: &Environment) -> usize {
    let given = environment
        .get("COLUMNS")
        .and_then(|text| number::leading_decimal(text.as_encoded_bytes()))
        .and_then(|(columns, _)| usize::try_from(columns).ok())
        .filter(|columns| *columns > 0);
    let measured = || rustix::termios::tcgetwinsize(io::stdout()).ok().map(|size| usize::from(size.ws_col));
    given.or_else(|| measured().filter(|columns| *columns > 0)).unwrap_or(80)
}

/// Whether standard error is this process's to draw on: it is no terminal, or one that has
/// this process group in the foreground. Upstream `is_foreground_fd`.
fn in_foreground() -> bool {
    match rustix::termios::tcgetpgrp(io::stderr()) {
        Ok(group) => group == rustix::process::getpgrp(),
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests can run on a terminal, in the background.
    fn drawn(mut progress: Progress) -> Progress {
        progress.in_foreground = || true;
        progress
    }

    fn environment(columns: &str) -> Environment {
        let mut environment = Environment::default();
        environment.set("COLUMNS", columns);
        environment
    }

    #[test]
    fn a_known_total_shows_each_percentage_once() {
        let mut out = Vec::new();
        let mut progress = drawn(Progress::start(&environment("80"), "Resolving deltas", Some(2)));
        for value in [0, 0, 1, 2] {
            progress.update(&mut out, value);
        }
        progress.stop(&mut out);
        let expected = "Resolving deltas:   0% (0/2)\rResolving deltas:  50% (1/2)\r\
                        Resolving deltas: 100% (2/2)\rResolving deltas: 100% (2/2), done.\n";
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }

    #[test]
    fn an_open_count_waits_for_the_clock_or_the_end() {
        let mut out = Vec::new();
        let mut progress = Progress::start(&environment("80"), "Counting", None);
        progress.update(&mut out, 7);
        assert!(out.is_empty());
        progress.stop_with(&mut out, "enough");
        assert_eq!(out, b"Counting: 7, enough.\n");
    }

    #[test]
    fn a_shorter_line_clears_the_longer_one() {
        let mut out = Vec::new();
        let mut progress = drawn(Progress::start(&environment("80"), "T", Some(10)));
        progress.counters = " 90% (9/10), 1.00 MiB".to_owned();
        progress.update(&mut out, 10);
        assert_eq!(out, b"T: 100% (10/10)         \r");
    }

    #[test]
    fn a_narrow_terminal_moves_the_counters_to_their_own_line() {
        let mut out = Vec::new();
        let mut progress = drawn(Progress::start(&environment("20"), "Long title here", Some(2)));
        progress.update(&mut out, 1);
        progress.update(&mut out, 2);
        progress.stop(&mut out);
        let expected = "Long title here:    \n   50% (1/2)\r  100% (2/2)\r  100% (2/2), done.\n";
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }

    #[test]
    fn short_work_with_a_delay_stays_silent() {
        let mut out = Vec::new();
        let mut environment = environment("80");
        let mut quick = Progress::start_delayed(&environment, "Checking objects", Some(1)).unwrap();
        quick.update(&mut out, 1);
        quick.stop(&mut out);
        assert!(out.is_empty());
        environment.set("GIT_PROGRESS_DELAY", "0");
        let mut eager = drawn(Progress::start_delayed(&environment, "Checking objects", Some(1)).unwrap());
        eager.update(&mut out, 1);
        assert_eq!(out, b"Checking objects: 100% (1/1)\r");
        for invalid in ["", "-1", "2x"] {
            environment.set("GIT_PROGRESS_DELAY", invalid);
            assert!(Progress::start_delayed(&environment, "Checking objects", Some(1)).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn a_background_process_shows_only_the_end() {
        let mut out = Vec::new();
        let mut progress = Progress::start(&environment("80"), "T", Some(1));
        progress.in_foreground = || false;
        progress.update(&mut out, 1);
        assert!(out.is_empty());
        progress.stop(&mut out);
        assert_eq!(out, b"T: 100% (1/1), done.\n");
    }

    #[test]
    fn sizes_round_like_upstream() {
        let shown = [0, 1, 1024, 1025, 1 << 20, (1 << 20) + 1, 3 << 30].map(humanise_bytes);
        assert_eq!(shown, ["0 bytes", "1 byte", "1024 bytes", "1.00 KiB", "1024.00 KiB", "1.00 MiB", "3.00 GiB"]);
        assert_eq!(throughput_text(2048, 3), ", 2.00 KiB | 3.00 KiB/s");
    }
}
