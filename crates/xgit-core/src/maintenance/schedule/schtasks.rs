//! The schtasks scheduler on Windows: creates per-frequency scheduled tasks.

use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::repository::Repository;
use crate::run_command::Stream;
use crate::{Error, Result};

use super::super::Schedule;
use super::{command, exec_path, extra_config_parameters, random_minute, run_external, start_external};

fn task_name(frequency: &str) -> Vec<u8> {
    format!("Git Maintenance ({frequency})").into_bytes()
}

pub(super) fn available(environment: &Environment) -> bool {
    let cmd = command(environment, "schtasks");
    if cmd.testing {
        return cmd.available;
    }
    cfg!(target_os = "windows")
}

fn remove_task(environment: &Environment, directory: &Path, schedule: Schedule) -> bool {
    let frequency = schedule.frequency().unwrap_or("");
    let name = task_name(frequency);
    let cmd = command(environment, "schtasks");
    let mut words = cmd.words;
    for word in [b"/delete".as_slice(), b"/tn", &name, b"/f"] {
        words.push(crate::maintenance::os_string(word));
    }
    match run_external(environment, directory, &words) {
        Ok(status) => status == 0,
        Err(_) => false,
    }
}

fn remove_tasks(environment: &Environment, directory: &Path) -> bool {
    let mut ok = true;
    for schedule in [Schedule::Hourly, Schedule::Daily, Schedule::Weekly] {
        if !remove_task(environment, directory, schedule) {
            ok = false;
            break;
        }
    }
    ok
}

fn xml_for(schedule: Schedule, minute: u32, exec: &[u8], frequency: &str) -> Vec<u8> {
    let mut xml = b"<?xml version=\"1.0\" ?>\n\
        <Task version=\"1.4\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
        <Triggers>\n\
        <CalendarTrigger>\n"
        .to_vec();
    let body = match schedule {
        Schedule::Hourly => format!(
            "<StartBoundary>2020-01-01T01:{minute:02}:00</StartBoundary>\n\
             <Enabled>true</Enabled>\n\
             <ScheduleByDay>\n\
             <DaysInterval>1</DaysInterval>\n\
             </ScheduleByDay>\n\
             <Repetition>\n\
             <Interval>PT1H</Interval>\n\
             <Duration>PT23H</Duration>\n\
             <StopAtDurationEnd>false</StopAtDurationEnd>\n\
             </Repetition>\n"
        ),
        Schedule::Daily => format!(
            "<StartBoundary>2020-01-01T00:{minute:02}:00</StartBoundary>\n\
             <Enabled>true</Enabled>\n\
             <ScheduleByWeek>\n\
             <DaysOfWeek>\n\
             <Monday />\n\
             <Tuesday />\n\
             <Wednesday />\n\
             <Thursday />\n\
             <Friday />\n\
             <Saturday />\n\
             </DaysOfWeek>\n\
             <WeeksInterval>1</WeeksInterval>\n\
             </ScheduleByWeek>\n"
        ),
        Schedule::Weekly => format!(
            "<StartBoundary>2020-01-01T00:{minute:02}:00</StartBoundary>\n\
             <Enabled>true</Enabled>\n\
             <ScheduleByWeek>\n\
             <DaysOfWeek>\n\
             <Sunday />\n\
             </DaysOfWeek>\n\
             <WeeksInterval>1</WeeksInterval>\n\
             </ScheduleByWeek>\n"
        ),
        Schedule::None => String::new(),
    };
    xml.extend_from_slice(body.as_bytes());
    xml.extend_from_slice(
        b"</CalendarTrigger>\n\
          </Triggers>\n\
          <Principals>\n\
          <Principal id=\"Author\">\n\
          <LogonType>InteractiveToken</LogonType>\n\
          <RunLevel>LeastPrivilege</RunLevel>\n\
          </Principal>\n\
          </Principals>\n\
          <Settings>\n\
          <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n\
          <Enabled>true</Enabled>\n\
          <Hidden>true</Hidden>\n\
          <UseUnifiedSchedulingEngine>true</UseUnifiedSchedulingEngine>\n\
          <WakeToRun>false</WakeToRun>\n\
          <ExecutionTimeLimit>PT72H</ExecutionTimeLimit>\n\
          <Priority>7</Priority>\n\
          </Settings>\n\
          <Actions Context=\"Author\">\n\
          <Exec>\n\
          <Command>\"",
    );
    xml.extend_from_slice(exec);
    xml.extend_from_slice(b"\\headless-git.exe\"</Command>\n<Arguments>--exec-path=\"");
    xml.extend_from_slice(exec);
    xml.extend_from_slice(b"\" ");
    xml.extend_from_slice(extra_config_parameters());
    xml.extend_from_slice(b"for-each-repo --keep-going --config=maintenance.repo maintenance run --schedule=");
    xml.extend_from_slice(frequency.as_bytes());
    xml.extend_from_slice(b"</Arguments>\n</Exec>\n</Actions>\n</Task>\n");
    xml
}

fn schedule_task(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    schedule: Schedule,
) -> Result<bool> {
    let frequency = schedule.frequency().unwrap_or("");
    let name = task_name(frequency);
    let minute = random_minute(environment);
    let exec = exec_path(environment);
    let mut prefix = repository.common_dir.as_os_str().as_bytes().to_vec();
    prefix.extend_from_slice(b"/schedule_");
    prefix.extend_from_slice(frequency.as_bytes());
    prefix.push(b'_');
    let (temp_name, mut file) = match crate::tempfile::create(&prefix) {
        Ok(created) => created,
        Err(_) => return Err(Error::Fatal(b"failed to create temp xml file".to_vec())),
    };
    let xml = xml_for(schedule, minute, &exec, frequency);
    let temp_path = PathBuf::from(crate::maintenance::os_string(&temp_name));
    if file.write_all(&xml).is_err() {
        let _ = fs::remove_file(&temp_path);
        return Err(Error::Fatal(b"failed to create temp xml file".to_vec()));
    }
    drop(file);
    let cmd = command(environment, "schtasks");
    let mut words = cmd.words;
    for word in [b"/create".as_slice(), b"/tn", &name, b"/f", b"/xml", &temp_name] {
        words.push(crate::maintenance::os_string(word));
    }
    let started = start_external(environment, directory, &words, Stream::Null, Stream::Null, Stream::Null);
    let result = match started {
        Ok(running) => Ok(running.finish() == 0),
        Err(_) => Err(Error::Fatal(b"failed to start schtasks".to_vec())),
    };
    let _ = fs::remove_file(temp_path);
    result
}

fn schedule_tasks(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
) -> Result<bool> {
    for schedule in [Schedule::Hourly, Schedule::Daily, Schedule::Weekly] {
        if !schedule_task(repository, environment, directory, schedule)? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn update(
    repository: &Repository,
    enable: bool,
    environment: &Environment,
    directory: &Path,
    _stderr: &mut dyn Write,
) -> Result<bool> {
    if enable {
        schedule_tasks(repository, environment, directory)
    } else {
        Ok(remove_tasks(environment, directory))
    }
}
