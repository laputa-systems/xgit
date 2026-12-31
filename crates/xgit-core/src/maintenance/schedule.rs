//! Choosing, validating and updating background maintenance schedulers.

mod crontab;
mod launchctl;
mod schtasks;
mod systemd;

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::environment::Environment;
use crate::error::errno_text;
use crate::lockfile::{Lock, LockOptions};
use crate::odb::Notices;
use crate::repository::Repository;
use crate::run_command::{ChildProcess, Running, Stream};
use crate::{Error, Result};

use super::{os_string, register, write_error};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scheduler {
    Auto = 0,
    Cron = 1,
    Systemd = 2,
    Launchctl = 3,
    Schtasks = 4,
}

pub(super) const ALL: [Scheduler; 4] =
    [Scheduler::Cron, Scheduler::Systemd, Scheduler::Launchctl, Scheduler::Schtasks];

impl Scheduler {
    pub(super) fn parse(value: &[u8]) -> Option<Self> {
        if value.eq_ignore_ascii_case(b"auto") {
            Some(Self::Auto)
        } else if value.eq_ignore_ascii_case(b"cron") || value.eq_ignore_ascii_case(b"crontab") {
            Some(Self::Cron)
        } else if value.eq_ignore_ascii_case(b"systemd") || value.eq_ignore_ascii_case(b"systemd-timer") {
            Some(Self::Systemd)
        } else if value.eq_ignore_ascii_case(b"launchctl") {
            Some(Self::Launchctl)
        } else if value.eq_ignore_ascii_case(b"schtasks") {
            Some(Self::Schtasks)
        } else {
            None
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cron => "crontab",
            Self::Systemd => "systemctl",
            Self::Launchctl => "launchctl",
            Self::Schtasks => "schtasks",
        }
    }

    fn available(self, environment: &Environment) -> bool {
        match self {
            Self::Auto => false,
            Self::Cron => crontab::available(environment),
            Self::Systemd => systemd::available(environment),
            Self::Launchctl => launchctl::available(environment),
            Self::Schtasks => schtasks::available(environment),
        }
    }

    fn update(
        self,
        repository: &Repository,
        enable: bool,
        environment: &Environment,
        directory: &Path,
        stderr: &mut dyn Write,
    ) -> Result<bool> {
        match self {
            Self::Auto => Ok(false),
            Self::Cron => crontab::update(enable, environment, directory, stderr),
            Self::Systemd => systemd::update(repository, enable, environment, directory, stderr),
            Self::Launchctl => launchctl::update(repository, enable, environment, directory, stderr),
            Self::Schtasks => schtasks::update(repository, enable, environment, directory, stderr),
        }
    }
}

pub(super) struct ScheduleCommand {
    pub testing: bool,
    pub available: bool,
    pub words: Vec<OsString>,
}

fn split_words(text: &[u8]) -> Vec<OsString> {
    text.split(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        .filter(|word| !word.is_empty())
        .map(os_string)
        .collect()
}

pub(super) fn command(environment: &Environment, name: &str) -> ScheduleCommand {
    let Some(testing) = environment.get("GIT_TEST_MAINT_SCHEDULER") else {
        let words = vec![os_string(name.as_bytes())];
        return ScheduleCommand { testing: false, available: false, words };
    };
    let testing_bytes = testing.as_bytes();
    for item in testing_bytes.split(|&byte| byte == b',') {
        let Some(colon) = item.iter().position(|&byte| byte == b':') else { continue };
        if &item[..colon] == name.as_bytes() {
            let value = &item[colon + 1..];
            return ScheduleCommand { testing: true, available: true, words: split_words(value) };
        }
    }
    ScheduleCommand { testing: true, available: false, words: split_words(name.as_bytes()) }
}

pub(super) fn start_external(
    environment: &Environment,
    directory: &Path,
    words: &[OsString],
    stdin: Stream,
    stdout: Stream,
    stderr: Stream,
) -> std::io::Result<Running> {
    let mut process = ChildProcess::new(environment, words.to_vec());
    process.directory = Some(directory);
    process.stdin = stdin;
    process.stdout = stdout;
    process.stderr = stderr;
    let notices = Notices::default();
    process.start(&notices)
}

pub(super) fn run_external(environment: &Environment, directory: &Path, words: &[OsString]) -> std::io::Result<i32> {
    Ok(start_external(environment, directory, words, Stream::Null, Stream::Null, Stream::Null)?.finish())
}

pub(super) fn extra_config_parameters() -> &'static [u8] {
    b"-c credential.interactive=false -c core.askPass=true "
}

pub(super) fn extra_launchctl_strings() -> &'static [u8] {
    b"<string>-c</string>\n<string>credential.interactive=false</string>\n\
      <string>-c</string>\n<string>core.askPass=true</string>\n"
}

pub(super) fn random_minute(environment: &Environment) -> u32 {
    if environment.get("GIT_TEST_MAINT_SCHEDULER").is_some() {
        return 13;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.subsec_nanos() as u64);
    ((nanos ^ (u64::from(std::process::id()) << 8)) % 60) as u32
}

pub(super) fn exec_path(environment: &Environment) -> Vec<u8> {
    if let Some(path) = environment.get("GIT_EXEC_PATH") {
        return path.as_bytes().to_vec();
    }
    let Ok(exe) = std::env::current_exe().and_then(std::fs::canonicalize) else {
        return b"git-core".to_vec();
    };
    let parent = exe.parent().unwrap_or(Path::new("/"));
    let directory = if parent.file_name().is_some_and(|name| name == "bin") {
        parent.parent().unwrap_or(Path::new("/")).join("libexec/git-core")
    } else {
        parent.to_path_buf()
    };
    directory.as_os_str().as_bytes().to_vec()
}

fn resolve(environment: &Environment, scheduler: Scheduler) -> Result<Scheduler> {
    if scheduler != Scheduler::Auto {
        return Ok(scheduler);
    }
    if cfg!(target_os = "macos") {
        Ok(Scheduler::Launchctl)
    } else if cfg!(target_os = "windows") {
        Ok(Scheduler::Schtasks)
    } else if cfg!(target_os = "linux") {
        if systemd::available(environment) {
            Ok(Scheduler::Systemd)
        } else if crontab::available(environment) {
            Ok(Scheduler::Cron)
        } else {
            Err(Error::Fatal(b"neither systemd timers nor crontab are available".to_vec()))
        }
    } else {
        Ok(Scheduler::Cron)
    }
}

fn validate(environment: &Environment, scheduler: Scheduler) -> Result<()> {
    if !scheduler.available(environment) {
        let message = format!("{} scheduler is not available", scheduler.name());
        return Err(Error::Fatal(message.into_bytes()));
    }
    Ok(())
}

fn update_background(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    selected: Option<Scheduler>,
    enable: bool,
    stderr: &mut dyn Write,
) -> Result<bool> {
    let Some(_lock) = schedule_lock_with_message(repository, environment, directory, stderr)? else {
        return Ok(false);
    };
    for scheduler in ALL {
        if enable && selected == Some(scheduler) {
            continue;
        }
        if !scheduler.available(environment) {
            continue;
        }
        let _ = scheduler.update(repository, false, environment, directory, stderr);
    }
    if enable {
        let Some(scheduler) = selected else { return Ok(false) };
        return scheduler.update(repository, true, environment, directory, stderr);
    }
    Ok(true)
}

fn schedule_lock_with_message(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    stderr: &mut dyn Write,
) -> Result<Option<Lock>> {
    let objects = super::object_dir(repository, environment, directory)?;
    let target = objects.join("schedule");
    match Lock::try_acquire(&target, LockOptions { follow_symlinks: false, ..LockOptions::default() }) {
        Ok(lock) => Ok(Some(lock)),
        Err(error) => {
            let absolute = std::path::absolute(&target).unwrap_or_else(|_| target.clone());
            let mut lock_path = absolute.as_os_str().as_bytes().to_vec();
            lock_path.extend_from_slice(b".lock");
            let mut message = b"unable to create '".to_vec();
            message.extend_from_slice(&lock_path);
            message.extend_from_slice(b"': ");
            message.extend_from_slice(errno_text(&error).as_bytes());
            message.extend_from_slice(
                b".\n\nAnother scheduled git-maintenance(1) process seems to be running in this\n\
                  repository. Please make sure no other maintenance processes are running and\n\
                  then try again. If it still fails, a git-maintenance(1) process may have\n\
                  crashed in this repository earlier: remove the file manually to continue.",
            );
            write_error(stderr, &message);
            Ok(None)
        }
    }
}

/// Installs the selected scheduler and registers the repository with it.
///
/// # Errors
/// Returns an error for an unknown or unavailable scheduler or a failed schedule update.
pub fn scheduled_start(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    scheduler: Option<&[u8]>,
    stderr: &mut dyn Write,
) -> Result<()> {
    let parsed = match scheduler {
        None => Scheduler::Auto,
        Some(value) => match Scheduler::parse(value) {
            Some(scheduler) => scheduler,
            None => {
                let mut message = b"unrecognized --scheduler argument '".to_vec();
                message.extend_from_slice(value);
                message.push(b'\'');
                return Err(Error::Failed { message, status: 129 });
            }
        },
    };
    let resolved = resolve(environment, parsed)?;
    validate(environment, resolved)?;
    if !update_background(repository, environment, directory, Some(resolved), true, stderr)? {
        return Err(Error::Fatal(b"failed to set up maintenance schedule".to_vec()));
    }
    if register::register(repository, environment, directory, None, stderr).is_err() {
        super::write_warning(stderr, b"failed to add repo to global config");
    }
    Ok(())
}

/// Removes every available scheduler's schedule.
///
/// # Errors
/// Returns an error when the schedule lock or a scheduler command fails.
pub fn scheduled_stop(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    stderr: &mut dyn Write,
) -> Result<()> {
    if !update_background(repository, environment, directory, None, false, stderr)? {
        return Err(Error::Status(1));
    }
    Ok(())
}
