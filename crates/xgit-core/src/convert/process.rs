//! Filters that keep running and convert one file after another (`filter.<name>.process`).
//!
//! Ported from upstream `convert.c` and `sub-process.c`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout};

use crate::error::message;
use crate::odb::Notices;
use crate::pktline::{self, ReadError, WriteError};
use crate::run_command::{ChildProcess, Running};
use crate::{Error, number};

use super::delayed::DelayedCheckout;
use super::filter::{Direction, Launcher, Outcome};

const VERSION: i64 = 2;

/// The running filters by command line.
#[derive(Debug, Default)]
pub struct Processes(BTreeMap<Vec<u8>, Process>);

thread_local! {
    /// Upstream keeps the filter processes in one map for the whole Git process, so that
    /// different converters of one command share a process and its single session.
    static SHARED: RefCell<BTreeMap<Option<PathBuf>, Processes>> = RefCell::new(BTreeMap::new());
}

/// Runs `body` with the processes shared by every converter of this worktree.
pub(super) fn with_shared<R>(work_tree: Option<&Path>, body: impl FnOnce(&mut Processes) -> R) -> R {
    SHARED.with(|shared| {
        let mut shared = shared.borrow_mut();
        let processes = shared.entry(work_tree.map(Path::to_owned)).or_default();
        body(processes)
    })
}

/// The pipes come first so that they are closed before the child is waited for, which is how it
/// learns that there is no more work.
#[derive(Debug)]
struct Process {
    input: ChildStdin,
    output: ChildStdout,
    child: Running,
    capabilities: Capabilities,
}

#[derive(Clone, Copy, Debug, Default)]
struct Capabilities {
    clean: bool,
    smudge: bool,
    delay: bool,
}

impl Capabilities {
    fn get_mut(&mut self, name: &[u8]) -> Option<&mut bool> {
        match name {
            b"clean" => Some(&mut self.clean),
            b"smudge" => Some(&mut self.smudge),
            b"delay" => Some(&mut self.delay),
            _ => None,
        }
    }
}

/// Why an exchange with a filter ended early.
#[derive(Debug)]
enum Failure {
    /// The filter answered with this status, or with something else than was expected.
    Status(Vec<u8>),
    /// The pipe is broken, which has been reported where upstream does.
    Broken,
    /// Upstream dies.
    Fatal(Error),
}

impl From<ReadError> for Failure {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::Closed => Self::Broken,
            error => Self::Fatal(Error::Fatal(error.message())),
        }
    }
}

type Exchanged<T> = Result<T, Failure>;

impl Processes {
    /// Upstream `apply_multi_file_filter`.
    pub fn apply(
        &mut self,
        launcher: &Launcher,
        command: &[u8],
        direction: Direction<'_>,
        path: &[u8],
        data: &[u8],
        mut delayed: Option<&mut DelayedCheckout>,
    ) -> crate::Result<Outcome> {
        let notices = &launcher.notices;
        if !self.0.contains_key(command) {
            let Some(process) = Process::start(launcher, command)? else { return Ok(Outcome::Unfiltered) };
            self.0.insert(command.to_vec(), process);
        }
        let Some(process) = self.0.get_mut(command) else { return Ok(Outcome::Unfiltered) };
        let is_wanted = match direction {
            Direction::Clean => process.capabilities.clean,
            Direction::Smudge(_) => process.capabilities.smudge,
        };
        if !is_wanted {
            return Ok(Outcome::Unfiltered);
        }
        let can_delay = process.capabilities.delay && delayed.as_ref().is_some_and(|delayed| delayed.is_allowed());
        match process.convert(direction, path, data, can_delay, notices) {
            Ok(Some(output)) => Ok(Outcome::Filtered(output)),
            Ok(None) => {
                if let Some(delayed) = &mut delayed {
                    delayed.insert(command, path);
                }
                Ok(Outcome::Delayed)
            }
            Err(failure) => {
                self.fail(command, failure, Some(direction), notices)?;
                Ok(Outcome::Unfiltered)
            }
        }
    }

    pub fn available_blobs(
        &mut self,
        command: &[u8],
        notices: &Notices,
    ) -> crate::Result<Option<BTreeSet<Vec<u8>>>> {
        let Some(process) = self.0.get_mut(command) else {
            notices.error(message([
                &"external filter '" as _,
                &command as _,
                &"' is not available anymore although not all paths have been filtered" as _,
            ]));
            return Ok(None);
        };
        match process.available_blobs(notices) {
            Ok(paths) => Ok(Some(paths)),
            Err(failure) => {
                self.fail(command, failure, None, notices)?;
                Ok(None)
            }
        }
    }

    /// Decides whether the filter can go on: `error` concerns one file, `abort` all of a
    /// direction, and after anything else the next file gets a new process. Upstream
    /// `handle_filter_error`.
    fn fail(
        &mut self,
        command: &[u8],
        failure: Failure,
        direction: Option<Direction<'_>>,
        notices: &Notices,
    ) -> crate::Result<()> {
        match (failure, direction) {
            (Failure::Fatal(error), _) => return Err(error),
            (Failure::Status(status), _) if status == b"error" => return Ok(()),
            (Failure::Status(status), Some(direction)) if status == b"abort" => {
                if let Some(process) = self.0.get_mut(command) {
                    match direction {
                        Direction::Clean => process.capabilities.clean = false,
                        Direction::Smudge(_) => process.capabilities.smudge = false,
                    }
                }
                return Ok(());
            }
            (Failure::Status(_) | Failure::Broken, _) => {}
        }
        notices.error(message([&"external filter '" as _, &command as _, &"' failed" as _]));
        if let Some(process) = self.0.remove(command) {
            process.child.terminate();
        }
        Ok(())
    }
}

impl Process {
    /// Upstream `subprocess_start`. `None` after a failure that has been reported.
    fn start(launcher: &Launcher, command: &[u8]) -> crate::Result<Option<Self>> {
        let notices = &launcher.notices;
        let report = |before: &str, after: &str| notices.error(message([&before as _, &command as _, &after as _]));
        let line = launcher.command(command.to_vec());
        let started = ChildProcess { clean_on_exit: true, class: Some("subprocess"), ..line }.start(notices);
        let pipes = started.ok().and_then(|mut child| Some((child.stdin.take()?, child.stdout.take()?, child)));
        let Some((input, output, child)) = pipes else {
            report("cannot fork to run subprocess '", "'");
            return Ok(None);
        };
        let mut process = Self { input, output, child, capabilities: Capabilities::default() };
        match process.shake_hands(command, notices) {
            Ok(()) => Ok(Some(process)),
            Err(Failure::Fatal(error)) => Err(error),
            Err(Failure::Status(_) | Failure::Broken) => {
                report("initialization for subprocess '", "' failed");
                process.child.terminate();
                Ok(None)
            }
        }
    }

    /// Upstream `subprocess_handshake`.
    fn shake_hands(&mut self, command: &[u8], notices: &Notices) -> Exchanged<()> {
        let broken = |text: Vec<u8>| {
            notices.error(text);
            Failure::Broken
        };
        let unsent = |failure, what: &str| match failure {
            Failure::Fatal(_) => failure,
            _ => broken(format!("Could not write {what}").into_bytes()),
        };
        let unread = |error: ReadError, what: &str| match Failure::from(error) {
            Failure::Broken => {
                broken(message([&format!("could not read {what} from subprocess '") as _, &command as _, &"'" as _]))
            }
            failure => failure,
        };
        let unexpected = |line: Option<&[u8]>, wanted: &str| {
            let line = line.unwrap_or(b"<flush packet>");
            broken(message([&"Unexpected line '" as _, &line as _, &format!("', expected {wanted}") as _]))
        };

        self.send(b"git-filter-client", b"", notices).map_err(|failure| unsent(failure, "client identification"))?;
        let version = VERSION.to_string();
        self.send(b"version=", version.as_bytes(), notices)
            .map_err(|failure| unsent(failure, "requested version"))?;
        self.flush(notices).map_err(|failure| unsent(failure, "flush packet"))?;

        let line = pktline::read_line(&mut self.output).map_err(|error| unread(error, "greeting"))?;
        if line.as_deref() != Some(b"git-filter-server") {
            return Err(unexpected(line.as_deref(), "git-filter-server"));
        }
        let line = pktline::read_line(&mut self.output).map_err(|error| unread(error, "version"))?;
        let version = line.as_deref().and_then(|line| parse_version(line.strip_prefix(b"version=")?));
        let version = version.ok_or_else(|| unexpected(line.as_deref(), "version"))?;
        let line = pktline::read_line(&mut self.output).map_err(|error| unread(error, "version flush"))?;
        if line.is_some() {
            return Err(unexpected(line.as_deref(), "flush"));
        }
        if version != VERSION {
            return Err(broken(format!("Version {version} not supported").into_bytes()));
        }

        for name in ["clean", "smudge", "delay"] {
            self.send(b"capability=", name.as_bytes(), notices)
                .map_err(|failure| unsent(failure, "requested capability"))?;
        }
        self.flush(notices).map_err(|failure| unsent(failure, "flush packet"))?;
        while let Some(line) = pktline::read_line(&mut self.output).map_err(|error| unread(error, "capabilities"))? {
            let Some(name) = line.strip_prefix(b"capability=") else { continue };
            let capability = self.capabilities.get_mut(name).ok_or_else(|| {
                Failure::Fatal(Error::Fatal(message([
                    &"subprocess '" as _,
                    &command as _,
                    &"' requested unsupported capability '" as _,
                    &name as _,
                    &"'" as _,
                ])))
            })?;
            *capability = true;
        }
        Ok(())
    }

    /// The converted content, or `None` if the filter delays it.
    fn convert(
        &mut self,
        direction: Direction<'_>,
        path: &[u8],
        data: &[u8],
        can_delay: bool,
        notices: &Notices,
    ) -> Exchanged<Option<Vec<u8>>> {
        let (command, metadata) = match direction {
            Direction::Clean => (&b"clean"[..], None),
            Direction::Smudge(metadata) => (&b"smudge"[..], Some(metadata)),
        };
        self.send(b"command=", command, notices)?;
        if path.len() > pktline::MAX_DATA - b"pathname=\n".len() {
            notices.error("path name too long for external filter");
            return Err(Failure::Broken);
        }
        self.send(b"pathname=", path, notices)?;
        if let Some(metadata) = metadata {
            if let Some(name) = &metadata.ref_name {
                self.send(b"ref=", name, notices)?;
            }
            for (key, oid) in [(&b"treeish="[..], metadata.treeish), (b"blob=", metadata.blob)] {
                if let Some(oid) = oid.filter(|oid| !oid.is_null()) {
                    self.send(key, oid.to_string().as_bytes(), notices)?;
                }
            }
        }
        if can_delay {
            self.send(b"can-delay=", b"1", notices)?;
        }
        self.flush(notices)?;
        pktline::write_data(&mut self.input, data).map_err(|error| {
            notices.error(error.message());
            Failure::Broken
        })?;
        self.flush(notices)?;

        let status = self.status(Vec::new())?;
        if can_delay && status == b"delayed" {
            return Ok(None);
        }
        let status = succeed(status)?;
        let output = pktline::read_data(&mut self.output)?;
        succeed(self.status(status)?)?;
        Ok(Some(output))
    }

    /// Upstream dies if the filter ends before the list does, unlike everywhere else.
    fn available_blobs(&mut self, notices: &Notices) -> Exchanged<BTreeSet<Vec<u8>>> {
        self.send(b"command=", b"list_available_blobs", notices)?;
        self.flush(notices)?;
        let mut paths = BTreeSet::new();
        let fatal = |error: ReadError| Failure::Fatal(Error::Fatal(error.message()));
        while let Some(line) = pktline::read_line(&mut self.output).map_err(fatal)? {
            if let Some(path) = line.strip_prefix(b"pathname=") {
                paths.insert(path.to_vec());
            }
        }
        succeed(self.status(Vec::new())?)?;
        Ok(paths)
    }

    /// The last status in the next list, or else `status`. Upstream `subprocess_read_status`.
    fn status(&mut self, mut status: Vec<u8>) -> Exchanged<Vec<u8>> {
        while let Some(line) = pktline::read_line(&mut self.output)? {
            if let Some(value) = line.strip_prefix(b"status=") {
                status = value.to_vec();
            }
        }
        Ok(status)
    }

    fn send(&mut self, key: &[u8], value: &[u8], notices: &Notices) -> Exchanged<()> {
        pktline::write(&mut self.input, &[key, value, b"\n"].concat()).map_err(|error| match error {
            WriteError::TooLong => Failure::Fatal(Error::fatal("protocol error: impossibly long line")),
            WriteError::Io(_) => {
                notices.error("packet write with format failed");
                Failure::Broken
            }
        })
    }

    fn flush(&mut self, notices: &Notices) -> Exchanged<()> {
        pktline::write_flush(&mut self.input).map_err(|_| {
            notices.error("flush packet write failed");
            Failure::Broken
        })
    }
}

fn succeed(status: Vec<u8>) -> Exchanged<Vec<u8>> {
    if status == b"success" { Ok(status) } else { Err(Failure::Status(status)) }
}

/// Upstream `strtol_i`.
fn parse_version(text: &[u8]) -> Option<i64> {
    let (version, end) = number::leading_decimal(text)?;
    (end == text.len() && i32::try_from(version).is_ok()).then_some(version)
}
