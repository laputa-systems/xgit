//! Running several programs at once without mixing what they print.
//!
//! Ported from upstream `run-command.c`, `run_processes_parallel`. Threads read the output, where
//! upstream polls.

use std::io::{self, Read, Write as _};
use std::num::NonZeroU32;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Duration;

use super::{ChildProcess, Running, Stream};
use crate::error::errno_text;
use crate::odb::Notices;
use crate::trace2::{self, Region};
use crate::{Error, Result};

/// How many programs start before output is looked at again.
const SPAWN_CAP: usize = 4;
/// How long to wait for output before more programs start.
const PATIENCE: Duration = Duration::from_millis(100);

/// How many pieces of output may wait to be looked at. Programs that write faster are held up.
const CHUNKS_WAITING: usize = 64;

/// The programs to run and what to do when they end.
pub trait Tasks {
    /// The next program. After the first `None` this may be called again.
    ///
    /// # Errors
    ///
    /// An error ends everything. Programs that are still running are waited for.
    fn next(&mut self) -> Result<Option<ChildProcess<'_>>>;

    /// The program did not start. No other one is started after that.
    fn start_failed(&mut self);

    /// `status` is that of [`Running::finish`].
    fn finished(&mut self, status: i32);
}

/// How to run them. Upstream `struct run_process_parallel_opts`.
#[derive(Clone, Copy, Debug)]
pub struct Options<'a> {
    /// Names of the trace region.
    pub category: &'a str,
    pub label: &'a str,
    /// How many may run at a time.
    pub processes: NonZeroU32,
    /// Whether programs write directly to where their streams go. Otherwise all they write goes to
    /// standard error, that of one program after that of another.
    pub ungroup: bool,
}

/// Runs all programs. Notices, also those from before, are written to standard error as soon as
/// they arise, so that they keep their place among what the programs print. The caller must have
/// flushed its standard output.
///
/// # Errors
///
/// Those of [`Tasks::next`], and a failure to read output.
pub fn run(options: &Options<'_>, tasks: &mut dyn Tasks, notices: &Notices) -> Result<()> {
    let message = format!("max:{}", options.processes);
    let region = Region::new(options.category, options.label, None);
    trace2::region_enter(&Region { message: Some(message.as_bytes()), ..region });
    let (sender, receiver) = mpsc::sync_channel(CHUNKS_WAITING);
    let mut runner = Runner {
        processes: usize::try_from(options.processes.get()).unwrap_or(usize::MAX),
        ungroup: options.ungroup,
        notices,
        receiver,
        slots: Vec::new(),
        owner: 0,
        finished_output: Vec::new(),
        is_shutting_down: false,
        sender,
    };
    runner.run(tasks)?;
    trace2::region_leave(&region);
    Ok(())
}

/// What a program wrote; nothing at the end.
type Chunk = (usize, io::Result<Vec<u8>>);

struct Slot {
    running: Running,
    /// What the program wrote and nobody has seen yet.
    output: Vec<u8>,
    has_ended: bool,
}

struct Runner<'a> {
    processes: usize,
    ungroup: bool,
    notices: &'a Notices,
    /// Dropped before the slots: they wait for programs, and those for whoever reads their output.
    receiver: Receiver<Chunk>,
    slots: Vec<Option<Slot>>,
    /// The slot whose output is shown while it runs.
    owner: usize,
    /// The output of programs that ended while another was shown.
    finished_output: Vec<u8>,
    is_shutting_down: bool,
    sender: SyncSender<Chunk>,
}

impl Runner<'_> {
    fn run(&mut self, tasks: &mut dyn Tasks) -> Result<()> {
        loop {
            for _ in 0..SPAWN_CAP {
                let is_full = self.slots.iter().flatten().count() >= self.processes;
                if is_full || self.is_shutting_down || !self.start_one(tasks)? {
                    break;
                }
            }
            if self.slots.iter().all(Option::is_none) {
                return Ok(());
            }
            if self.ungroup {
                self.slots.iter_mut().flatten().for_each(|slot| slot.has_ended = true);
            } else {
                self.receive()?;
                self.show_owner();
            }
            self.collect(tasks);
        }
    }

    /// Whether a program was started. Upstream `pp_start_one`.
    fn start_one(&mut self, tasks: &mut dyn Tasks) -> Result<bool> {
        let Some(mut process) = tasks.next()? else { return Ok(false) };
        process.clean_on_exit = true;
        if !self.ungroup {
            process.stderr = Stream::Pipe;
            process.stdout_to_stderr = true;
        }
        self.report();
        let started = process.start(self.notices);
        self.report();
        let Ok(mut running) = started else {
            tasks.start_failed();
            self.is_shutting_down = true;
            return Ok(false);
        };
        let index = self.slots.iter().position(Option::is_none).unwrap_or(self.slots.len());
        if !self.ungroup && let Some(stream) = running.stderr.take() {
            let sender = self.sender.clone();
            let reader = thread::Builder::new().spawn(move || forward(index, stream, &sender));
            reader.map_err(|e| Error::fatal(format!("cannot start a thread: {}", errno_text(&e))))?;
        }
        let slot = Some(Slot { running, output: Vec::new(), has_ended: false });
        match self.slots.get_mut(index) {
            Some(free) => *free = slot,
            None => self.slots.push(slot),
        }
        Ok(true)
    }

    /// Takes one piece only: what a program wrote is shown before its end is dealt with.
    fn receive(&mut self) -> Result<()> {
        let (index, read) = match self.receiver.recv_timeout(PATIENCE) {
            Ok(chunk) => chunk,
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return Ok(()),
        };
        let bytes = read.map_err(|e| Error::fatal(format!("read: {}", errno_text(&e))))?;
        if let Some(Some(slot)) = self.slots.get_mut(index) {
            slot.has_ended = bytes.is_empty();
            slot.output.extend(bytes);
        }
        Ok(())
    }

    /// Upstream `pp_output`.
    fn show_owner(&mut self) {
        if let Some(Some(slot)) = self.slots.get_mut(self.owner)
            && !slot.has_ended
        {
            show(&mut slot.output);
        }
    }

    /// Upstream `pp_collect_finished`.
    fn collect(&mut self, tasks: &mut dyn Tasks) {
        while let Some(index) = self.slots.iter().position(|slot| slot.as_ref().is_some_and(|slot| slot.has_ended)) {
            let Some(mut slot) = self.slots[index].take() else { return };
            let status = slot.running.finish();
            self.report();
            tasks.finished(status);
            if index != self.owner {
                self.finished_output.append(&mut slot.output);
                continue;
            }
            show(&mut slot.output);
            show(&mut self.finished_output);
            let is_working = |&index: &usize| self.slots[index].as_ref().is_some_and(|slot| !slot.has_ended);
            let next = (self.owner..self.slots.len()).chain(0..self.owner).find(is_working);
            self.owner = next.unwrap_or(self.owner);
        }
    }

    fn report(&self) {
        let _ = self.notices.write_to(&mut io::stderr().lock());
    }
}

fn show(output: &mut Vec<u8>) {
    let _ = io::stderr().lock().write_all(output);
    output.clear();
}

fn forward(index: usize, mut stream: impl Read, sender: &SyncSender<Chunk>) {
    let mut buffer = [0; 8192];
    loop {
        let read = match stream.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            read => read.map(|count| buffer[..count].to_vec()),
        };
        let is_last = read.as_ref().map_or(true, Vec::is_empty);
        if sender.send((index, read)).is_err() || is_last {
            return;
        }
    }
}
