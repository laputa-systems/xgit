//! `git prune-packed`: remove loose objects that already exist in a pack.
//!
//! Ported from upstream Git `builtin/prune-packed.c` and `prune-packed.c`.

use std::ffi::OsString;
use std::fs;
use std::io::{self, IsTerminal as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::error::errno_text;
use xgit_core::odb::Odb;
use xgit_core::progress::Progress;
use xgit_core::refs::Refs;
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
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let mut progress = (options.verbose)
        .then(|| Progress::start_delayed(&context.environment, "Removing duplicate objects", Some(256)))
        .transpose()?;
    let mut show = |value| {
        if let Some(progress) = &mut progress {
            progress.update(&mut io::stderr().lock(), value);
        }
    };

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
            let directory = odb.directory().0.join(format!("{shard:02x}"));
            if fs::read_dir(&directory).is_ok() {
                show(u64::from(shard) + 1);
                if !options.dry_run {
                    let _ = fs::remove_dir(&directory);
                }
            }
        }
    }
    show(256);
    if let Some(progress) = progress {
        progress.stop(&mut io::stderr().lock());
    }

    let _ = odb.notices().write_to(&mut io::stderr().lock());
    if let Some(problem) = failure {
        return Err(problem);
    }
    Ok(0)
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
}
