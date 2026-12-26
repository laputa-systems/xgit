//! `git merge-index`: run a merge program for files that need merging.
//!
//! Ported from upstream Git `builtin/merge-index.c`.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::index::{Entry, FullIndex, Index, Stage};
use xgit_core::odb::{Notices, Odb};
use xgit_core::refs::Refs;
use xgit_core::run_command::ChildProcess;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str = "git merge-index [-o] [-q] <merge-program> (-a | [--] [<filename>...])";

struct Runner<'a> {
    environment: &'a Environment,
    program: OsString,
    one_shot: bool,
    quiet: bool,
    errors: usize,
    notices: Notices,
}

/// The words upstream passes to the merge program: the ids of stages 1 to 3, the path, and the
/// modes of those stages. A stage the index does not have is an empty word.
fn merge_arguments(program: &OsStr, path: &[u8], entries: &[Entry]) -> Vec<OsString> {
    let mut ids: [OsString; 3] = std::array::from_fn(|_| OsString::new());
    let mut modes: [OsString; 3] = std::array::from_fn(|_| OsString::new());
    for entry in entries {
        let stage = entry.stage as usize;
        if (1..=3).contains(&stage) {
            ids[stage - 1] = OsString::from(entry.oid.to_string());
            modes[stage - 1] = OsString::from(format!("{:o}", entry.mode.bits()));
        }
    }
    let mut arguments = Vec::with_capacity(8);
    arguments.push(program.to_owned());
    arguments.extend(ids);
    arguments.push(OsString::from(OsStr::from_bytes(path)));
    arguments.extend(modes);
    arguments
}

fn not_in_cache(path: &[u8]) -> Error {
    Error::fatal(message([&"git merge-index: " as _, &path as _, &" not in the cache" as _]))
}

fn merge_entry(index: &Index, position: usize, path: &[u8], runner: &mut Runner<'_>) -> Result<usize> {
    let entries = index.entries();
    let count = entries
        .get(position..)
        .map_or(0, |rest| rest.iter().take_while(|entry| entry.path == path).count());
    if count == 0 {
        return Err(not_in_cache(path));
    }
    let arguments = merge_arguments(&runner.program, path, &entries[position..position + count]);
    let status = ChildProcess::new(runner.environment, arguments).run(&runner.notices);
    let _ = runner.notices.write_to(&mut io::stderr().lock());
    if status != 0 {
        if runner.one_shot {
            runner.errors += 1;
        } else if !runner.quiet {
            return Err(Error::fatal("merge program failed"));
        } else {
            return Err(Error::Status(1));
        }
    }
    Ok(count)
}

fn merge_one_path(index: &Index, path: &[u8], runner: &mut Runner<'_>) -> Result<()> {
    let entries = index.entries();
    let start = entries.partition_point(|entry| entry.path.as_slice() < path);
    let merged = entries[start..]
        .iter()
        .take_while(|entry| entry.path == path)
        .any(|entry| entry.stage == Stage::Merged);
    if merged {
        return Ok(());
    }
    merge_entry(index, start, path, runner)?;
    Ok(())
}

fn merge_all(index: &Index, runner: &mut Runner<'_>) -> Result<()> {
    let entries = index.entries();
    let mut position = 0;
    while position < entries.len() {
        if entries[position].stage == Stage::Merged {
            position += 1;
            continue;
        }
        let found = merge_entry(index, position, &entries[position].path, runner)?;
        position += found;
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    if arguments.len() < 2 {
        return Err(usage(USAGE));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let index_path = Index::path(&repository, &context.environment, &directory);
    let index = Index::read_with_sparsity(
        &repository,
        &context.environment,
        &odb,
        &index_path,
        FullIndex::Required,
    )?;

    let mut next = 0;
    let mut one_shot = false;
    let mut quiet = false;
    if arguments[next] == "-o" {
        one_shot = true;
        next += 1;
    }
    if arguments.get(next).is_some_and(|word| word == "-q") {
        quiet = true;
        next += 1;
    }
    let Some(program) = arguments.get(next) else { return Ok(0) };
    next += 1;
    let mut runner = Runner {
        environment: &context.environment,
        program: program.clone(),
        one_shot,
        quiet,
        errors: 0,
        notices: Notices::default(),
    };
    let mut force_file = false;
    for argument in &arguments[next..] {
        let bytes = argument.as_bytes();
        if !force_file && bytes.first() == Some(&b'-') {
            if bytes == b"--" {
                force_file = true;
                continue;
            }
            if bytes == b"-a" {
                merge_all(&index, &mut runner)?;
                continue;
            }
            return Err(Error::fatal(message([
                &"git merge-index: unknown option " as _,
                &argument.as_os_str() as _,
            ])));
        }
        merge_one_path(&index, bytes, &mut runner)?;
    }
    if runner.errors != 0 && !runner.quiet {
        return Err(Error::fatal("merge program failed"));
    }
    Ok(runner.errors as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xgit_core::oid::{HashKind, Oid};
    use xgit_core::tree::Mode;

    fn entry(path: &[u8], stage: Stage, mode: Mode, byte: u8) -> Entry {
        let oid = Oid::from_raw(HashKind::Sha1, &[byte; 20]).unwrap();
        Entry::new(path.to_vec(), stage, mode, oid)
    }

    #[test]
    fn merge_arguments_fill_each_stage_and_leave_missing_stages_empty() {
        let path = b"file";
        let entries = [
            entry(path, Stage::Base, Mode::FILE, 0x11),
            entry(path, Stage::Theirs, Mode::EXECUTABLE, 0x33),
        ];
        let arguments = merge_arguments(OsStr::new("merge-one-file"), path, &entries);
        let texts: Vec<Vec<u8>> = arguments.iter().map(|argument| argument.as_bytes().to_vec()).collect();
        let base = "1111111111111111111111111111111111111111".to_owned();
        let theirs = "3333333333333333333333333333333333333333".to_owned();
        assert_eq!(
            texts,
            [
                b"merge-one-file".to_vec(),
                base.into_bytes(),
                Vec::new(),
                theirs.into_bytes(),
                path.to_vec(),
                b"100644".to_vec(),
                Vec::new(),
                b"100755".to_vec(),
            ]
        );
    }
}
