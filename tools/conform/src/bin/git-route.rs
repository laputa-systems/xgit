//! Stands in for `git` during a hybrid run: commands xgit implements go to xgit, the rest
//! go to the pinned oracle. It exists only inside the test harness and is never shipped.
//!
//! `routes` beside the executable holds the xgit path, the oracle path, then one xgit
//! command per line. An empty first line sends everything to the oracle. A dashed name
//! such as `git-http-backend` resolves to that file beside the oracle.

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::process::{CommandExt as _, parent_id};
use std::path::{Path, PathBuf};
use std::process::{Command, exit};

/// Set for every process xgit starts, so a call back into the router can be examined.
const INSIDE: &str = "CONFORM_INSIDE_XGIT";
/// Names a file that collects the commands a script invokes, each with the length its verbose
/// log had by then.
const TRACE: &str = "CONFORM_TRACE";
const LOG: &str = "CONFORM_LOG";

const OPTIONS_WITH_VALUE: [&str; 9] = [
    "-C", "-c", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env",
    "--shallow-file", "--attr-source",
];

fn main() {
    let mut argv = std::env::args_os();
    let zero = argv.next().unwrap_or_default();
    let arguments: Vec<OsString> = argv.collect();
    let command = dashed(&zero).or_else(|| subcommand(&arguments));

    if let (Some(file), Some(command)) = (std::env::var_os(TRACE), &command) {
        let log = std::env::var_os(LOG).and_then(|log| std::fs::metadata(log).ok());
        let place = format!("\t{}\n", log.map_or(0, |log| log.len()));
        let line = [command.as_encoded_bytes(), place.as_bytes()].concat();
        let opened = std::fs::OpenOptions::new().append(true).create(true).open(&file);
        if let Err(error) = opened.and_then(|mut file| file.write_all(&line)) {
            fail(&format!("cannot trace to {}: {error}", file.display()));
        }
    }

    let routes = beside_executable("routes");
    let text = std::fs::read_to_string(&routes)
        .unwrap_or_else(|error| fail(&format!("{}: {error}", routes.display())));
    let mut lines = text.lines();
    let (xgit, oracle) = (lines.next().unwrap_or_default(), lines.next().unwrap_or_default());
    let implemented = !xgit.is_empty()
        && command.as_ref().is_some_and(|command| lines.any(|line| OsStr::new(line) == command));

    let target = match (implemented, dashed(&zero)) {
        (true, _) => PathBuf::from(xgit),
        (false, Some(_)) => Path::new(oracle).with_file_name(Path::new(&zero).file_name().unwrap_or_default()),
        (false, None) => PathBuf::from(oracle),
    };
    // A shell replaces itself with a helper that a setting names, so xgit is then its parent.
    let is_credential_helper =
        command.as_ref().is_some_and(|command| command.as_encoded_bytes().starts_with(b"credential-"));
    let is_delegation = !implemented
        && !is_credential_helper
        && std::env::var_os(INSIDE).is_some()
        && started_by(Path::new(xgit))
        && !parent_runs_subcommand("for-each-repo");
    if is_delegation {
        let name = command.unwrap_or_default();
        fail(&format!("xgit delegated `git {}` instead of implementing it", name.display()));
    }
    let mut child = Command::new(&target);
    child.args(&arguments);
    if dashed(&zero).is_some() {
        child.arg0(&zero);
    } else {
        child.arg0("git");
    }
    if implemented {
        child.env(INSIDE, "1");
    } else {
        child.env_remove(INSIDE);
    }
    fail(&format!("{}: {}", target.display(), child.exec()))
}

fn dashed(zero: &OsStr) -> Option<OsString> {
    let name = Path::new(zero).file_name()?.to_str()?;
    if name == "scalar" {
        return Some(name.into());
    }
    name.strip_prefix("git-").map(OsString::from)
}

fn subcommand(arguments: &[OsString]) -> Option<OsString> {
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let text = argument.to_string_lossy();
        if OPTIONS_WITH_VALUE.contains(&text.as_ref()) {
            arguments.next();
        } else if text == "--version" || text == "-v" {
            return Some("version".into());
        } else if text == "--help" || text == "-h" {
            return Some("help".into());
        } else if !text.starts_with('-') {
            return Some(argument.clone());
        }
    }
    None
}

fn beside_executable(name: &str) -> PathBuf {
    match std::env::current_exe().and_then(std::fs::canonicalize) {
        Ok(path) => path.with_file_name(name),
        Err(error) => fail(&format!("cannot locate the router: {error}")),
    }
}

/// Hooks, aliases and editors may run `git` from below xgit; xgit itself may not.
fn started_by(xgit: &Path) -> bool {
    if let Ok(parent) = std::fs::read_link(format!("/proc/{}/exe", parent_id())) {
        return std::fs::canonicalize(xgit).is_ok_and(|xgit| xgit == parent);
    }
    let output = Command::new("/bin/ps").args(["-o", "comm=", "-p", &parent_id().to_string()]).output();
    let Ok(output) = output else { return true };
    let parent = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    parent == "git" || Path::new(&parent) == xgit
}

/// Commands that start `git` with subcommands the user chose, as upstream does.
fn parent_runs_subcommand(name: &str) -> bool {
    if let Ok(bytes) = std::fs::read(format!("/proc/{}/cmdline", parent_id())) {
        return bytes.split(|&byte| byte == 0).any(|arg| arg == name.as_bytes());
    }
    let output = Command::new("/bin/ps").args(["-o", "args=", "-p", &parent_id().to_string()]).output();
    let Ok(output) = output else { return false };
    String::from_utf8_lossy(&output.stdout).split_whitespace().any(|arg| arg == name)
}

fn fail(message: &str) -> ! {
    eprintln!("conform-router: {message}");
    exit(126)
}
