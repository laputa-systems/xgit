//! The crontab scheduler: installs git's marked block into the user's crontab.

use std::ffi::OsString;
use std::fs;
use std::io::{Read as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::environment::Environment;
use crate::run_command::Stream;
use crate::Result;

use super::super::write_error;
use super::{command, exec_path, extra_config_parameters, random_minute, start_external};

const BEGIN_LINE: &[u8] = b"# BEGIN GIT MAINTENANCE SCHEDULE";
const END_LINE: &[u8] = b"# END GIT MAINTENANCE SCHEDULE";

pub(super) fn available(environment: &Environment) -> bool {
    let cmd = command(environment, "crontab");
    if cmd.testing {
        return cmd.available;
    }
    if cfg!(target_os = "macos") {
        return false;
    }
    let directory = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    let mut words = cmd.words.clone();
    words.push(OsString::from("-l"));
    start_external(environment, &directory, &words, Stream::Null, Stream::Null, Stream::Null).is_ok()
}

fn existing_crontab(
    environment: &Environment,
    directory: &Path,
    words: &[OsString],
    stderr: &mut dyn Write,
) -> Option<Vec<u8>> {
    let mut list_words = words.to_vec();
    list_words.push(OsString::from("-l"));
    let mut running = match start_external(
        environment,
        directory,
        &list_words,
        Stream::Null,
        Stream::Pipe,
        Stream::Null,
    ) {
        Ok(running) => running,
        Err(_) => {
            write_error(stderr, b"failed to run 'crontab -l'; your system might not support 'cron'");
            return None;
        }
    };
    let mut output = Vec::new();
    if let Some(mut stdout) = running.stdout.take() {
        let _ = stdout.read_to_end(&mut output);
    }
    let _ = running.finish();
    Some(output)
}

pub(super) fn update(
    enable: bool,
    environment: &Environment,
    directory: &Path,
    stderr: &mut dyn Write,
) -> Result<bool> {
    let cmd = command(environment, "crontab");
    let Some(existing) = existing_crontab(environment, directory, &cmd.words, stderr) else {
        return Ok(false);
    };
    let mut out = Vec::new();
    let mut lines: Vec<&[u8]> = existing.split(|&byte| byte == b'\n').collect();
    if existing.ends_with(b"\n") {
        lines.pop();
    }
    if existing.is_empty() {
        lines.clear();
    }
    let mut in_old_region = false;
    for line in lines {
        if !in_old_region && line == BEGIN_LINE {
            in_old_region = true;
        } else if in_old_region && line == END_LINE {
            in_old_region = false;
        } else if !in_old_region {
            out.extend_from_slice(line);
            out.push(b'\n');
        }
    }
    if enable {
        let minute = random_minute(environment);
        let exec = exec_path(environment);
        out.extend_from_slice(b"# BEGIN GIT MAINTENANCE SCHEDULE\n");
        out.extend_from_slice(b"# The following schedule was created by Git\n");
        out.extend_from_slice(b"# Any edits made in this region might be\n");
        out.extend_from_slice(b"# replaced in the future by a Git command.\n\n");
        let rows: [(&[u8], &[u8], &[u8]); 3] = [
            (b"1-23", b"*", b"hourly"),
            (b"0", b"1-6", b"daily"),
            (b"0", b"0", b"weekly"),
        ];
        for (hours, days, frequency) in rows {
            out.extend_from_slice(minute.to_string().as_bytes());
            out.push(b' ');
            out.extend_from_slice(hours);
            out.extend_from_slice(b" * * ");
            out.extend_from_slice(days);
            out.extend_from_slice(b" \"");
            out.extend_from_slice(&exec);
            out.extend_from_slice(b"/git\" --exec-path=\"");
            out.extend_from_slice(&exec);
            out.extend_from_slice(b"\" ");
            out.extend_from_slice(extra_config_parameters());
            out.extend_from_slice(b"for-each-repo --keep-going --config=maintenance.repo maintenance run --schedule=");
            out.extend_from_slice(frequency);
            out.push(b'\n');
        }
        out.extend_from_slice(b"\n# END GIT MAINTENANCE SCHEDULE\n");
    }
    let mut prefix = directory.as_os_str().as_bytes().to_vec();
    prefix.extend_from_slice(b"/.git_cron_edit_tmp");
    let (name, mut file) = match crate::tempfile::create(&prefix) {
        Ok(created) => created,
        Err(_) => {
            write_error(stderr, b"failed to create crontab temporary file");
            return Ok(false);
        }
    };
    if file.write_all(&out).is_err() {
        write_error(stderr, b"failed to open temporary file");
        let _ = fs::remove_file(std::path::PathBuf::from(crate::maintenance::os_string(&name)));
        return Ok(false);
    }
    drop(file);
    let temp_path = std::path::PathBuf::from(crate::maintenance::os_string(&name));
    let mut edit_words = cmd.words.clone();
    edit_words.push(crate::maintenance::os_string(&name));
    let status = start_external(
        environment,
        directory,
        &edit_words,
        Stream::Null,
        Stream::Inherit,
        Stream::Inherit,
    );
    let result = match status {
        Ok(running) => {
            let code = running.finish();
            if code != 0 {
                write_error(stderr, b"'crontab' died");
                false
            } else {
                true
            }
        }
        Err(_) => {
            write_error(stderr, b"failed to run 'crontab'; your system might not support 'cron'");
            false
        }
    };
    let _ = fs::remove_file(temp_path);
    Ok(result)
}
