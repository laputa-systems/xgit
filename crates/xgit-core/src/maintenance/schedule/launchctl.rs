//! The launchctl scheduler on macOS: writes user LaunchAgent plists.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::environment::Environment;
use crate::lockfile::{Lock, LockOptions};
use crate::repository::Repository;
use crate::run_command::Stream;
use crate::{Error, Result};

use super::super::Schedule;
use super::{command, exec_path, extra_launchctl_strings, random_minute, run_external, start_external};

fn service_name(frequency: &str) -> Vec<u8> {
    format!("org.git-scm.git.{frequency}").into_bytes()
}

fn expand_home(environment: &Environment, value: &[u8]) -> Result<Vec<u8>> {
    if let Some(rest) = value.strip_prefix(b"~") {
        let Some(home) = environment.get("HOME") else {
            let mut message = b"failed to expand path '".to_vec();
            message.extend_from_slice(value);
            message.push(b'\'');
            return Err(Error::Fatal(message));
        };
        let resolved = std::fs::canonicalize(Path::new(home))
            .unwrap_or_else(|_| PathBuf::from(home));
        let mut path = resolved.as_os_str().as_bytes().to_vec();
        path.extend_from_slice(rest);
        return Ok(path);
    }
    Ok(value.to_vec())
}

fn service_filename(environment: &Environment, name: &[u8]) -> Result<Vec<u8>> {
    let mut template = b"~/Library/LaunchAgents/".to_vec();
    template.extend_from_slice(name);
    template.extend_from_slice(b".plist");
    expand_home(environment, &template)
}

pub(super) fn available(environment: &Environment) -> bool {
    let cmd = command(environment, "launchctl");
    if cmd.testing {
        return cmd.available;
    }
    cfg!(target_os = "macos")
}

fn uid() -> Vec<u8> {
    format!("gui/{}", rustix::process::getuid().as_raw()).into_bytes()
}

fn boot_plist(environment: &Environment, directory: &Path, enable: bool, filename: &[u8]) -> Result<i32> {
    let cmd = command(environment, "launchctl");
    let mut words: Vec<OsString> = cmd.words;
    words.push(OsString::from(if enable { "bootstrap" } else { "bootout" }));
    words.push(crate::maintenance::os_string(&uid()));
    words.push(crate::maintenance::os_string(filename));
    run_external(environment, directory, &words).map_err(|_| Error::Fatal(b"failed to start launchctl".to_vec()))
}

fn remove_plist(environment: &Environment, directory: &Path, schedule: Schedule) -> Result<i32> {
    let frequency = schedule.frequency().unwrap_or("");
    let name = service_name(frequency);
    let filename = service_filename(environment, &name)?;
    let result = boot_plist(environment, directory, false, &filename)?;
    let _ = fs::remove_file(PathBuf::from(crate::maintenance::os_string(&filename)));
    Ok(result)
}

fn remove_plists(environment: &Environment, directory: &Path) -> Result<i32> {
    for schedule in [Schedule::Hourly, Schedule::Daily, Schedule::Weekly] {
        let status = remove_plist(environment, directory, schedule)?;
        if status != 0 {
            return Ok(status);
        }
    }
    Ok(0)
}

fn list_contains(environment: &Environment, directory: &Path, name: &[u8], cmd_words: &[OsString]) -> Result<bool> {
    let mut words = cmd_words.to_vec();
    words.push(OsString::from("list"));
    words.push(crate::maintenance::os_string(name));
    let running = start_external(environment, directory, &words, Stream::Null, Stream::Null, Stream::Null)
        .map_err(|_| Error::Fatal(b"failed to start launchctl".to_vec()))?;
    Ok(running.finish() == 0)
}

fn schedule_plist(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    schedule: Schedule,
) -> Result<i32> {
    let frequency = schedule.frequency().unwrap_or("");
    let name = service_name(frequency);
    let filename = service_filename(environment, &name)?;
    let exec = exec_path(environment);
    let minute = random_minute(environment);
    let mut plist = b"<?xml version=\"1.0\"?>\n\
        <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
        <plist version=\"1.0\"><dict>\n\
        <key>Label</key><string>".to_vec();
    plist.extend_from_slice(&name);
    plist.extend_from_slice(
        b"</string>\n<key>ProgramArguments</key>\n<array>\n<string>",
    );
    plist.extend_from_slice(&exec);
    plist.extend_from_slice(b"/git</string>\n<string>--exec-path=");
    plist.extend_from_slice(&exec);
    plist.extend_from_slice(b"</string>\n");
    plist.extend_from_slice(extra_launchctl_strings());
    plist.extend_from_slice(
        b"<string>for-each-repo</string>\n<string>--keep-going</string>\n\
          <string>--config=maintenance.repo</string>\n<string>maintenance</string>\n\
          <string>run</string>\n<string>--schedule=",
    );
    plist.extend_from_slice(frequency.as_bytes());
    plist.extend_from_slice(b"</string>\n</array>\n<key>StartCalendarInterval</key>\n<array>\n");
    match schedule {
        Schedule::Hourly => {
            for hour in 1..=23 {
                plist.extend_from_slice(
                    format!(
                        "<dict>\n<key>Hour</key><integer>{hour}</integer>\n\
                         <key>Minute</key><integer>{minute}</integer>\n</dict>\n"
                    )
                    .as_bytes(),
                );
            }
        }
        Schedule::Daily => {
            for weekday in 1..=6 {
                plist.extend_from_slice(
                    format!(
                        "<dict>\n<key>Weekday</key><integer>{weekday}</integer>\n\
                         <key>Hour</key><integer>0</integer>\n\
                         <key>Minute</key><integer>{minute}</integer>\n</dict>\n"
                    )
                    .as_bytes(),
                );
            }
        }
        Schedule::Weekly => {
            plist.extend_from_slice(
                format!(
                    "<dict>\n<key>Weekday</key><integer>0</integer>\n\
                     <key>Hour</key><integer>0</integer>\n\
                     <key>Minute</key><integer>{minute}</integer>\n</dict>\n"
                )
                .as_bytes(),
            );
        }
        Schedule::None => {}
    }
    plist.extend_from_slice(b"</array>\n</dict>\n</plist>\n");
    let path = PathBuf::from(crate::maintenance::os_string(&filename));
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            let mut message = b"failed to create directories for '".to_vec();
            message.extend_from_slice(&filename);
            message.push(b'\'');
            let _ = error;
            Error::Fatal(message)
        })?;
    }
    let timeout = match repository.config.get("gc.launchctlplistlocktimeoutms") {
        Some(entry) => entry.size()?,
        None => 150,
    };
    let mut lock = Lock::try_acquire(
        &path,
        LockOptions { follow_symlinks: false, timeout: Some(Duration::from_millis(timeout)), ..LockOptions::default() },
    )
    .map_err(|error| Error::io("could not lock", &path, &error))?;
    let unchanged = fs::read(&path).is_ok_and(|existing| existing == plist);
    let list_cmd = command(environment, "launchctl");
    if unchanged && list_contains(environment, directory, &name, &list_cmd.words)? {
        drop(lock);
        return Ok(0);
    }
    lock.write_all(&plist).map_err(|error| Error::io("could not write", &path, &error))?;
    lock.commit().map_err(|error| Error::io("could not write", &path, &error))?;
    let _ = boot_plist(environment, directory, false, &filename)?;
    let status = boot_plist(environment, directory, true, &filename)?;
    if status != 0 {
        let mut message = b"failed to bootstrap service ".to_vec();
        message.extend_from_slice(&filename);
        return Err(Error::Fatal(message));
    }
    Ok(0)
}

fn add_plists(repository: &Repository, environment: &Environment, directory: &Path) -> Result<i32> {
    for schedule in [Schedule::Hourly, Schedule::Daily, Schedule::Weekly] {
        let status = schedule_plist(repository, environment, directory, schedule)?;
        if status != 0 {
            return Ok(status);
        }
    }
    Ok(0)
}

pub(super) fn update(
    repository: &Repository,
    enable: bool,
    environment: &Environment,
    directory: &Path,
    _stderr: &mut dyn Write,
) -> Result<bool> {
    let status = if enable {
        add_plists(repository, environment, directory)?
    } else {
        remove_plists(environment, directory)?
    };
    Ok(status == 0)
}
