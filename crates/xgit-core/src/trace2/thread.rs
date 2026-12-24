//! What each thread keeps for its trace: open regions, stopwatches and counters. Ported from
//! upstream `trace2/tr2_tls.c`, `trace2/tr2_tmr.c` and `trace2/tr2_ctr.c`.

use std::cell::RefCell;
use std::time::{Duration, Instant};

pub(super) const MAX_NAME: usize = 24;

/// Every stopwatch. Upstream has only these two, for its tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Timer {
    Test1,
    Test2,
}

impl Timer {
    const ALL: [Self; 2] = [Self::Test1, Self::Test2];

    pub(super) fn category(self) -> &'static str {
        "test"
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Test1 => "test1",
            Self::Test2 => "test2",
        }
    }

    /// Whether each thread also reports its share.
    pub(super) fn per_thread(self) -> bool {
        self == Self::Test2
    }
}

/// Every counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Counter {
    Test1,
    Test2,
    /// Excluded parts of `packed-refs` that an iteration skipped.
    PackedRefsJumps,
    ReftableReseeks,
    FsyncWriteoutOnly,
    FsyncHardwareFlush,
}

impl Counter {
    const ALL: [Self; 6] = [
        Self::Test1,
        Self::Test2,
        Self::PackedRefsJumps,
        Self::ReftableReseeks,
        Self::FsyncWriteoutOnly,
        Self::FsyncHardwareFlush,
    ];

    pub(super) fn category(self) -> &'static str {
        match self {
            Self::Test1 | Self::Test2 => "test",
            Self::PackedRefsJumps => "packed-refs",
            Self::ReftableReseeks => "reftable",
            Self::FsyncWriteoutOnly | Self::FsyncHardwareFlush => "fsync",
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Test1 => "test1",
            Self::Test2 => "test2",
            Self::PackedRefsJumps => "jumps_made",
            Self::ReftableReseeks => "reseeks_made",
            Self::FsyncWriteoutOnly => "writeout-only",
            Self::FsyncHardwareFlush => "hardware-flush",
        }
    }

    pub(super) fn per_thread(self) -> bool {
        self == Self::Test2
    }
}

/// The completed intervals of a stopwatch.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Times {
    pub(super) intervals: u64,
    pub(super) total: Duration,
    pub(super) shortest: Duration,
    pub(super) longest: Duration,
}

impl Times {
    fn add(&mut self, other: &Self) {
        if other.intervals == 0 {
            return;
        }
        self.shortest = if self.intervals == 0 { other.shortest } else { self.shortest.min(other.shortest) };
        self.longest = self.longest.max(other.longest);
        self.total = self.total.saturating_add(other.total);
        self.intervals += other.intervals;
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Totals {
    timers: [Times; Timer::ALL.len()],
    counters: [u64; Counter::ALL.len()],
}

impl Totals {
    pub(super) fn add(&mut self, other: &Self) {
        for (sum, times) in self.timers.iter_mut().zip(&other.timers) {
            sum.add(times);
        }
        for (sum, value) in self.counters.iter_mut().zip(other.counters) {
            *sum = sum.wrapping_add(value);
        }
    }

    /// The stopwatches that were used.
    pub(super) fn timers(&self) -> impl Iterator<Item = (Timer, Times)> {
        Timer::ALL.into_iter().zip(self.timers).filter(|(_, times)| times.intervals > 0)
    }

    /// The counters that are not zero.
    pub(super) fn counters(&self) -> impl Iterator<Item = (Counter, u64)> {
        Counter::ALL.into_iter().zip(self.counters).filter(|&(_, value)| value > 0)
    }
}

/// A stopwatch that is running, and how many times it was started since.
#[derive(Clone, Copy, Debug)]
struct Running {
    since: Instant,
    starts: u32,
}

pub(super) struct Thread {
    main: bool,
    pub(super) name: Vec<u8>,
    /// When each open region began, in microseconds. The first entry is the thread itself.
    pub(super) regions: Vec<u64>,
    running: [Option<Running>; Timer::ALL.len()],
    pub(super) totals: Totals,
}

thread_local! {
    static CURRENT: RefCell<Option<Thread>> = const { RefCell::new(None) };
}

impl Thread {
    pub(super) fn main(number: u32) -> Self {
        Self { main: true, ..Self::new(number, "main", 0) }
    }

    pub(super) fn new(number: u32, name: &str, started: u64) -> Self {
        let mut name = if number > 0 { format!("th{number:02}:{name}") } else { name.to_owned() }.into_bytes();
        name.truncate(MAX_NAME);
        Self { main: false, name, regions: vec![started], running: Default::default(), totals: Totals::default() }
    }

    pub(super) fn install(self) {
        CURRENT.with_borrow_mut(|current| *current = Some(self));
    }

    pub(super) fn remove() {
        CURRENT.with_borrow_mut(|current| *current = None);
    }

    pub(super) fn is_main() -> bool {
        CURRENT.with_borrow(|current| current.as_ref().is_some_and(|thread| thread.main))
    }

    pub(super) fn with_current<T>(create: impl FnOnce() -> Self, action: impl FnOnce(&mut Self) -> T) -> T {
        CURRENT.with_borrow_mut(|current| action(current.get_or_insert_with(create)))
    }

    /// Closes regions that an error left open.
    pub(super) fn unwind(&mut self) {
        self.regions.truncate(1);
    }

    /// The time since the innermost region began.
    pub(super) fn inside(&self, now: u64) -> u64 {
        self.regions.last().map_or(0, |began| now.saturating_sub(*began))
    }

    pub(super) fn timer_start(&mut self, timer: Timer) {
        match &mut self.running[timer as usize] {
            Some(running) => running.starts += 1,
            idle => *idle = Some(Running { since: Instant::now(), starts: 1 }),
        }
    }

    pub(super) fn timer_stop(&mut self, timer: Timer) {
        let Some(running) = &mut self.running[timer as usize] else { return };
        running.starts -= 1;
        if running.starts == 0 {
            let interval = running.since.elapsed();
            self.running[timer as usize] = None;
            let once = Times { intervals: 1, total: interval, shortest: interval, longest: interval };
            self.totals.timers[timer as usize].add(&once);
        }
    }

    pub(super) fn counter_add(&mut self, counter: Counter, amount: u64) {
        let value = &mut self.totals.counters[counter as usize];
        *value = value.wrapping_add(amount);
    }
}
