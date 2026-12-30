//! The programs that `filter.<name>.*` configures, and running one for a single file.

use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};

use crate::Result;
use crate::config::Config;
use crate::environment::Environment;
use crate::error::message;
use crate::odb::Notices;
use crate::oid::Oid;
use crate::quote;
use crate::run_command::{ChildProcess, Stream};

use super::delayed::DelayedCheckout;

/// What a filter is told about the blob of a file. Null ids are left out. Upstream
/// `struct checkout_metadata`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckoutMetadata {
    pub ref_name: Option<Vec<u8>>,
    /// The commit being checked out, or else the tree.
    pub treeish: Option<Oid>,
    pub blob: Option<Oid>,
}

/// Upstream `struct convert_driver`.
#[derive(Debug, Default)]
pub struct Driver {
    pub name: Vec<u8>,
    clean: Option<Vec<u8>>,
    smudge: Option<Vec<u8>>,
    process: Option<Vec<u8>>,
    /// Whether content that the filter could not convert must not be used.
    pub required: bool,
}

impl Driver {
    /// Whether a smudge or process command is configured, even if its value is empty.
    pub(crate) fn smudges(&self) -> bool {
        self.smudge.is_some() || self.process.is_some()
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Direction<'a> {
    Clean,
    Smudge(&'a CheckoutMetadata),
}

#[derive(Debug)]
pub enum Outcome {
    /// There is no command for this direction, or it failed, which has been reported.
    Unfiltered,
    Filtered(Vec<u8>),
    Delayed,
}

/// How to start a filter.
#[derive(Debug)]
pub struct Launcher {
    environment: Environment,
    work_tree: Option<PathBuf>,
    pub notices: Notices,
}

impl Launcher {
    pub fn command(&self, line: Vec<u8>) -> ChildProcess<'_> {
        ChildProcess {
            shell: true,
            base: self.work_tree.as_deref(),
            stdin: Stream::Pipe,
            stdout: Stream::Pipe,
            ..ChildProcess::new(&self.environment, vec![OsString::from_vec(line)])
        }
    }
}

#[derive(Debug)]
pub struct Filters {
    config: Config,
    drivers: OnceCell<Vec<Driver>>,
    launcher: Launcher,
}

impl Filters {
    pub fn new(environment: &Environment, config: &Config, work_tree: Option<&Path>, notices: &Notices) -> Self {
        Self {
            config: config.clone(),
            drivers: OnceCell::new(),
            launcher: Launcher {
                environment: environment.clone(),
                work_tree: work_tree.map(Path::to_owned),
                notices: notices.clone(),
            },
        }
    }

    fn with_processes<R>(&self, body: impl FnOnce(&mut super::process::Processes) -> R) -> R {
        super::process::with_shared(self.launcher.work_tree.as_deref(), body)
    }

    /// Every configured driver. Fails for a malformed setting of any of them, which is why this
    /// waits until some content is converted.
    pub fn drivers(&self) -> Result<&[Driver]> {
        if let Some(drivers) = self.drivers.get() {
            return Ok(drivers);
        }
        let drivers = read_drivers(&self.config)?;
        Ok(self.drivers.get_or_init(|| drivers))
    }

    /// Upstream `apply_filter`.
    pub fn apply(
        &self,
        driver: &Driver,
        direction: Direction<'_>,
        path: &[u8],
        data: &[u8],
        delayed: Option<&mut DelayedCheckout>,
    ) -> Result<Outcome> {
        let single = match direction {
            _ if driver.process.is_some() => None,
            Direction::Clean => driver.clean.as_deref(),
            Direction::Smudge(_) => driver.smudge.as_deref(),
        };
        if let Some(command) = single.filter(|command| !command.is_empty()) {
            return Ok(self.run(command, path, data));
        }
        match driver.process.as_deref().filter(|command| !command.is_empty()) {
            Some(command) => self.with_processes(|processes| {
                processes.apply(&self.launcher, command, direction, path, data, delayed)
            }),
            None => Ok(Outcome::Unfiltered),
        }
    }

    pub fn available_blobs(&self, command: &[u8]) -> Result<Option<BTreeSet<Vec<u8>>>> {
        let notices = &self.launcher.notices;
        self.with_processes(|processes| processes.available_blobs(command, notices))
    }

    /// Upstream `apply_single_file_filter`, which reports a failed program twice.
    fn run(&self, command: &[u8], path: &[u8], data: &[u8]) -> Outcome {
        let notices = &self.launcher.notices;
        let report = |before: &str, after: &str| notices.error(message([&before as _, &command as _, &after as _]));
        let Ok(mut child) = self.launcher.command(expand(command, path)).start(notices) else {
            report("cannot fork to run external filter '", "'");
            report("external filter '", "' failed");
            return Outcome::Unfiltered;
        };
        let exchange = child.exchange(data);
        if exchange.write.is_err() {
            report("cannot feed the input to external filter '", "'");
        }
        let status = child.finish();
        if status != 0 {
            report("external filter '", &format!("' failed {status}"));
        }
        if exchange.read.is_err() {
            report("read from external filter '", "' failed");
        }
        if exchange.write.is_err() || status != 0 {
            report("external filter '", "' failed");
        } else if exchange.read.is_ok() {
            return Outcome::Filtered(exchange.output);
        }
        Outcome::Unfiltered
    }
}

/// Upstream `read_convert_config`.
fn read_drivers(config: &Config) -> Result<Vec<Driver>> {
    let mut drivers: Vec<Driver> = Vec::new();
    for entry in config.entries() {
        let Some(rest) = entry.key.strip_prefix(b"filter.") else { continue };
        let Some(dot) = rest.iter().rposition(|&byte| byte == b'.') else { continue };
        let (name, variable) = (&rest[..dot], &rest[dot + 1..]);
        let known = drivers.iter().position(|driver| driver.name == name);
        let at = known.unwrap_or(drivers.len());
        if known.is_none() {
            drivers.push(Driver { name: name.to_vec(), ..Driver::default() });
        }
        let driver = &mut drivers[at];
        let command = match variable {
            b"clean" => &mut driver.clean,
            b"smudge" => &mut driver.smudge,
            b"process" => &mut driver.process,
            b"required" => {
                driver.required = entry.flag()?;
                continue;
            }
            _ => continue,
        };
        *command = Some(entry.string()?.to_vec());
    }
    Ok(drivers)
}

/// Puts the quoted path in place of each `%f` and a percent sign in place of `%%`.
fn expand(command: &[u8], path: &[u8]) -> Vec<u8> {
    let mut line = Vec::new();
    let mut rest = command;
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        match (byte, tail.first()) {
            (b'%', Some(b'%')) => line.push(b'%'),
            (b'%', Some(b'f')) => quote::shell(path, &mut line),
            _ => {
                line.push(byte);
                continue;
            }
        }
        rest = &tail[1..];
    }
    line
}
