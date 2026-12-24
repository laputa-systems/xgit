//! `git prune-packed`: remove loose objects that already exist in a pack.
//!
//! Ported from upstream Git `builtin/prune-packed.c` and `prune-packed.c`.

use std::ffi::OsString;
use std::fs;
use std::io::{self, IsTerminal as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use xgit_core::environment::Environment;
use xgit_core::error::errno_text;
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    DryRun,
    Quiet,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git prune-packed [-n | --dry-run] [-q | --quiet]"],
    options: &[
        Opt::new(Id::DryRun, "n", "dry-run", "dry run"),
        Opt::new(Id::Quiet, "q", "quiet", "be quiet"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Options {
    dry_run: bool,
    verbose: bool,
}

impl Options {
    fn fold(initial_verbose: bool, events: &[Event<Id>]) -> Self {
        let mut options = Self { dry_run: false, verbose: initial_verbose };
        for event in events {
            match event.id {
                Id::DryRun => options.dry_run = !event.negated,
                Id::Quiet => options.verbose = event.negated,
            }
        }
        options
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let options = Options::fold(io::stderr().is_terminal(), &parsed.events);
    if !parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(Some(b"too many arguments")));
    }

    let repository = context.repository()?;
    let original_directory = context.directory()?.to_owned();
    if repository.prefix(&original_directory).is_some()
        && let Some(root) = repository.work_tree.as_ref()
    {
        context.change_directory(root)?;
    }
    let directory = context.directory()?.to_owned();
    let objects = object_directory(&repository, &context.environment, &directory);
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let mut progress = Progress::start(options.verbose, &context.environment)?;

    let mut failure: Option<Error> = None;
    odb.loose_files(&mut |file| {
        if failure.is_some() {
            return;
        }
        let Some(oid) = &file.oid else { return };
        match odb.packed(oid) {
            Ok(true) => {
                if options.dry_run {
                    if let Err(problem) = context.write(&dry_run_line(&file.display)) {
                        failure = Some(problem);
                    }
                } else {
                    unlink_or_warn(&file.path, &file.display);
                }
            }
            Ok(false) => {}
            Err(problem) => failure = Some(problem.into()),
        }
    });

    if failure.is_none() {
        for shard in 0..=u8::MAX {
            let directory = objects.join(format!("{shard:02x}"));
            if fs::read_dir(&directory).is_ok() {
                progress.display(u64::from(shard) + 1);
                if !options.dry_run {
                    let _ = fs::remove_dir(&directory);
                }
            }
        }
    }
    progress.display(256);
    progress.finish();

    let _ = odb.notices().write_to(&mut io::stderr().lock());
    if let Some(problem) = failure {
        return Err(problem);
    }
    Ok(0)
}

/// The primary object directory, as [`Odb::open`] resolves it.
fn object_directory(repository: &Repository, environment: &Environment, directory: &Path) -> PathBuf {
    match environment.get("GIT_OBJECT_DIRECTORY") {
        Some(path) => directory.join(path),
        None => repository.common_dir.join("objects"),
    }
}

fn dry_run_line(display: &Path) -> Vec<u8> {
    let mut line = b"rm -f ".to_vec();
    line.extend_from_slice(display.as_os_str().as_bytes());
    line.push(b'\n');
    line
}

/// Upstream `unlink_or_warn`: a missing file is already gone; anything else warns.
fn unlink_or_warn(path: &Path, display: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            let mut line = b"warning: unable to unlink '".to_vec();
            line.extend_from_slice(display.as_os_str().as_bytes());
            line.extend_from_slice(b"': ");
            line.extend_from_slice(errno_text(&error).as_bytes());
            line.push(b'\n');
            let _ = io::stderr().lock().write_all(&line);
        }
    }
}

/// Upstream's delayed progress display for the 256 loose-object subdirectories.
struct Progress {
    active: bool,
    title: &'static str,
    total: u64,
    started: Instant,
    delay: Duration,
    last_value: Option<u64>,
    last_percent: Option<u64>,
    last_count_len: usize,
}

impl Progress {
    fn start(active: bool, environment: &Environment) -> Result<Self> {
        let delay = if active {
            match environment.get("GIT_PROGRESS_DELAY") {
                Some(value) => parse_delay(value.as_bytes())
                    .ok_or_else(|| Error::fatal("failed to parse GIT_PROGRESS_DELAY"))?,
                None => Duration::from_secs(1),
            }
        } else {
            Duration::ZERO
        };
        Ok(Self {
            active,
            title: "Removing duplicate objects",
            total: 256,
            started: Instant::now(),
            delay,
            last_value: None,
            last_percent: None,
            last_count_len: 0,
        })
    }

    fn display(&mut self, n: u64) {
        if !self.active {
            return;
        }
        if !self.delay.is_zero() {
            if self.started.elapsed() < self.delay {
                return;
            }
            self.delay = Duration::ZERO;
        }
        let percent = n * 100 / self.total;
        if self.last_percent == Some(percent) {
            return;
        }
        self.last_percent = Some(percent);
        self.last_value = Some(n);
        self.write(n, "\r");
    }

    fn finish(&mut self) {
        if let Some(n) = self.last_value {
            self.write(n, ", done.\n");
        }
    }

    fn write(&mut self, n: u64, eol: &str) {
        let percent = n * 100 / self.total;
        let counters = format!("{percent:3}% ({n}/{})", self.total);
        let clear = if counters.len() < self.last_count_len {
            self.last_count_len - counters.len() + 1
        } else {
            0
        };
        self.last_count_len = counters.len();
        let padding = " ".repeat(clear);
        let line = format!("{}: {counters}{padding}{eol}", self.title);
        let _ = io::stderr().lock().write_all(line.as_bytes());
    }
}

fn parse_delay(text: &[u8]) -> Option<Duration> {
    let digits = text.strip_prefix(b"+").unwrap_or(text);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut value = 0_u64;
    for digit in digits {
        value = value.checked_mul(10)?.checked_add(u64::from(digit - b'0'))?;
    }
    Some(Duration::from_secs(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_fold_negations_in_order() {
        let events = [
            Event { id: Id::DryRun, negated: false, value: None },
            Event { id: Id::Quiet, negated: false, value: None },
        ];
        assert_eq!(Options::fold(true, &events), Options { dry_run: true, verbose: false });
        let events = [
            Event { id: Id::DryRun, negated: true, value: None },
            Event { id: Id::Quiet, negated: true, value: None },
        ];
        assert_eq!(Options::fold(false, &events), Options { dry_run: false, verbose: true });
    }

    #[test]
    fn dry_run_line_keeps_path_bytes() {
        let path = Path::new(std::ffi::OsStr::from_bytes(b".git/objects/ab/cd"));
        assert_eq!(dry_run_line(path), b"rm -f .git/objects/ab/cd\n");
    }

    #[test]
    fn progress_delay_parses_unsigned_decimal() {
        assert_eq!(parse_delay(b"0"), Some(Duration::ZERO));
        assert_eq!(parse_delay(b"+2"), Some(Duration::from_secs(2)));
        assert_eq!(parse_delay(b"-1"), None);
        assert_eq!(parse_delay(b"x"), None);
    }
}
