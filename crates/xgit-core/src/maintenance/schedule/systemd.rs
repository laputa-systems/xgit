//! The systemd-timer scheduler on Linux: user unit files under XDG config home.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::lockfile::{Lock, LockOptions};
use crate::repository::Repository;
use crate::run_command::Stream;
use crate::{Error, Result};

use super::super::{Schedule, write_error, write_warning};
use super::{command, exec_path, extra_config_parameters, random_minute, start_external};

fn unit_file(environment: &Environment, name: &[u8]) -> Result<PathBuf> {
    let base = match environment.get("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        Some(config) => PathBuf::from(config),
        None => {
            let home = environment.get("HOME").ok_or_else(|| Error::Fatal(b"$HOME not set".to_vec()))?;
            PathBuf::from(home).join(".config")
        }
    };
    Ok(base.join("systemd").join("user").join(OsStr::from_bytes(name)))
}

fn timer_name(frequency: &str) -> Vec<u8> {
    format!("git-maintenance@{frequency}.timer").into_bytes()
}

fn service_name() -> Vec<u8> {
    b"git-maintenance@.service".to_vec()
}

pub(super) fn available(environment: &Environment) -> bool {
    let cmd = command(environment, "systemctl");
    if cmd.testing {
        return cmd.available;
    }
    let mut words = cmd.words;
    words.push(OsString::from("--user"));
    words.push(OsString::from("list-timers"));
    let directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match start_external(environment, &directory, &words, Stream::Null, Stream::Null, Stream::Null) {
        Ok(running) => running.finish() == 0,
        Err(_) => false,
    }
}

fn write_unit(environment: &Environment, name: &[u8], contents: &[u8], stderr: &mut dyn Write) -> bool {
    let path = match unit_file(environment, name) {
        Ok(path) => path,
        Err(_) => return false,
    };
    if let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_err()
    {
        let mut message = b"failed to create directories for '".to_vec();
        message.extend_from_slice(path.as_os_str().as_encoded_bytes());
        message.push(b'\'');
        write_error(stderr, &message);
        return false;
    }
    let mut lock = match Lock::acquire(&path, LockOptions::default()) {
        Ok(lock) => lock,
        Err(_) => return false,
    };
    if lock.write_all(contents).is_err() || lock.commit().is_err() {
        let mut message = b"failed to write to '".to_vec();
        message.extend_from_slice(path.as_os_str().as_encoded_bytes());
        message.push(b'\'');
        write_error(stderr, &message);
        return false;
    }
    true
}

fn write_timer_file(
    environment: &Environment,
    schedule: Schedule,
    minute: u32,
    stderr: &mut dyn Write,
) -> bool {
    let frequency = schedule.frequency().unwrap_or("");
    let pattern = match schedule {
        Schedule::Hourly => format!("*-*-* 1..23:{minute:02}:00"),
        Schedule::Daily => format!("Tue..Sun *-*-* 0:{minute:02}:00"),
        Schedule::Weekly => format!("Mon 0:{minute:02}:00"),
        Schedule::None => return false,
    };
    let unit = format!(
        "# This file was created and is maintained by Git.\n\
         # Any edits made in this file might be replaced in the future\n\
         # by a Git command.\n\
         \n\
         [Unit]\n\
         Description=Optimize Git repositories data\n\
         \n\
         [Timer]\n\
         OnCalendar={pattern}\n\
         Persistent=true\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n"
    );
    write_unit(environment, &timer_name(frequency), unit.as_bytes(), stderr)
}

fn write_service_template(environment: &Environment, stderr: &mut dyn Write) -> bool {
    let exec = exec_path(environment);
    let mut contents = b"# This file was created and is maintained by Git.\n\
        # Any edits made in this file might be replaced in the future\n\
        # by a Git command.\n\
        \n\
        [Unit]\n\
        Description=Optimize Git repositories data\n\
        \n\
        [Service]\n\
        Type=oneshot\n\
        ExecStart=\""
        .to_vec();
    contents.extend_from_slice(&exec);
    contents.extend_from_slice(b"/git\" --exec-path=\"");
    contents.extend_from_slice(&exec);
    contents.push(b'"');
    contents.push(b' ');
    contents.extend_from_slice(extra_config_parameters());
    contents.extend_from_slice(
        b"for-each-repo --keep-going --config=maintenance.repo maintenance run --schedule=%i\n\
          LockPersonality=yes\n\
          MemoryDenyWriteExecute=yes\n\
          NoNewPrivileges=yes\n\
          RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_VSOCK\n\
          RestrictNamespaces=yes\n\
          RestrictRealtime=yes\n\
          RestrictSUIDSGID=yes\n\
          SystemCallArchitectures=native\n\
          SystemCallFilter=@system-service\n",
    );
    write_unit(environment, &service_name(), &contents, stderr)
}

fn delete_file(environment: &Environment, name: &[u8], warning: bool, stderr: &mut dyn Write) -> bool {
    let Ok(path) = unit_file(environment, name) else { return true };
    match fs::remove_file(&path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            let mut message = b"failed to delete '".to_vec();
            message.extend_from_slice(path.as_os_str().as_encoded_bytes());
            message.extend_from_slice(b"': ");
            message.extend_from_slice(crate::error::errno_text(&error).as_bytes());
            if warning {
                write_warning(stderr, &message);
            } else {
                write_error(stderr, &message);
            }
            false
        }
    }
}

fn enable_unit(
    environment: &Environment,
    directory: &Path,
    enable: bool,
    schedule: Schedule,
    minute: u32,
    stderr: &mut dyn Write,
) -> bool {
    if enable && !write_timer_file(environment, schedule, minute, stderr) {
        return false;
    }
    let frequency = schedule.frequency().unwrap_or("");
    let cmd = command(environment, "systemctl");
    let mut words = cmd.words;
    words.push(OsString::from("--user"));
    words.push(OsString::from(if enable { "enable" } else { "disable" }));
    words.push(OsString::from("--now"));
    words.push(OsString::from(format!("git-maintenance@{frequency}.timer")));
    let stderr_stream = if enable { Stream::Inherit } else { Stream::Null };
    let running = match start_external(
        environment,
        directory,
        &words,
        Stream::Null,
        Stream::Inherit,
        stderr_stream,
    ) {
        Ok(running) => running,
        Err(_) => {
            write_error(stderr, b"failed to start systemctl");
            return false;
        }
    };
    let status = running.finish();
    if status != 0 && enable {
        write_error(stderr, b"failed to run systemctl");
        return false;
    }
    true
}

fn delete_unit_files(environment: &Environment, stderr: &mut dyn Write) -> bool {
    let mut ok = delete_file(environment, b"git-maintenance@.timer", true, stderr);
    for schedule in [Schedule::Hourly, Schedule::Daily, Schedule::Weekly] {
        let name = timer_name(schedule.frequency().unwrap_or(""));
        ok &= delete_file(environment, &name, false, stderr);
    }
    ok &= delete_file(environment, &service_name(), false, stderr);
    ok
}

fn delete_units(
    environment: &Environment,
    directory: &Path,
    minute: u32,
    stderr: &mut dyn Write,
) -> bool {
    let mut ok = true;
    for schedule in [Schedule::Hourly, Schedule::Daily, Schedule::Weekly] {
        ok &= enable_unit(environment, directory, false, schedule, minute, stderr);
    }
    ok &= delete_unit_files(environment, stderr);
    ok
}

fn setup_units(environment: &Environment, directory: &Path, minute: u32, stderr: &mut dyn Write) -> bool {
    let wrote = write_service_template(environment, stderr);
    let enabled = wrote
        && [Schedule::Hourly, Schedule::Daily, Schedule::Weekly]
            .into_iter()
            .all(|schedule| enable_unit(environment, directory, true, schedule, minute, stderr));
    if enabled {
        delete_file(environment, b"git-maintenance@.timer", true, stderr);
        true
    } else {
        let _ = delete_units(environment, directory, minute, stderr);
        false
    }
}

pub(super) fn update(
    _repository: &Repository,
    enable: bool,
    environment: &Environment,
    directory: &Path,
    stderr: &mut dyn Write,
) -> Result<bool> {
    let minute = random_minute(environment);
    Ok(if enable {
        setup_units(environment, directory, minute, stderr)
    } else {
        delete_units(environment, directory, minute, stderr)
    })
}
