//! `git merge-octopus`: resolve two or more trees.
//!
//! Ported from upstream Git `git-merge-octopus.sh` and `git-sh-setup.sh`.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::ctype;
use xgit_core::merge_strategies::{self, Shell};
use xgit_core::{Error, Result};

use super::{diff_index, merge_base, merge_index, read_tree, rev_parse, write_tree};
use crate::context::{Context, write_error};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.first().is_some_and(|word| word.as_bytes() == b"-h") {
        context.write(&merge_strategies::octopus_usage())?;
        context.write(b"\n")?;
        return Ok(0);
    }
    let words: Vec<&[u8]> = arguments.iter().map(|word| word.as_bytes()).collect();
    let mut shell = CommandShell { context };
    merge_strategies::octopus(&words, &mut shell)
}

struct CommandShell<'a, 'out> {
    context: &'a mut Context<'out>,
}

fn words(arguments: &[&[u8]]) -> Vec<OsString> {
    arguments.iter().map(|argument| OsString::from(OsStr::from_bytes(argument))).collect()
}

fn run_command(context: &mut Context<'_>, command: &str, arguments: &[OsString]) -> Result<u8> {
    match command {
        "diff-index" => diff_index::run(context, arguments),
        "rev-parse" => rev_parse::run(context, arguments),
        "write-tree" => write_tree::run(context, arguments),
        "merge-base" => merge_base::run(context, arguments),
        "read-tree" => read_tree::run(context, arguments),
        "merge-index" => merge_index::run(context, arguments),
        other => Err(Error::unsupported(format!("strategy command {other}"))),
    }
}

fn report(error: &Error) {
    let (prefix, text): (&[u8], &[u8]) = match error {
        Error::Usage { text, requested: true } => {
            let _ = io::stdout().lock().write_all(text);
            return;
        }
        Error::Usage { text, requested: false } => {
            let _ = io::stderr().lock().write_all(text);
            return;
        }
        Error::Status(_) | Error::ClosedOutput => return,
        Error::Fatal(text) => (b"fatal: ", text),
        Error::Failed { message, .. } => (b"error: ", message),
        Error::Unsupported(what) => (b"xgit: unsupported: ", what),
    };
    let line = [prefix, &ctype::without_controls(text), b"\n"].concat();
    let _ = io::stderr().lock().write_all(&line);
}

impl CommandShell<'_, '_> {
    fn execute(
        &mut self,
        command: &str,
        arguments: &[&[u8]],
        capture: bool,
        discard_stderr: bool,
    ) -> Result<(u8, Vec<u8>)> {
        self.context.out.flush().map_err(|error| write_error(&error))?;
        let starting_directory = std::env::current_dir().ok();
        let arguments = words(arguments);
        let mut output = Vec::new();
        let status = {
            let mut inner = Context::new(self.context.environment.clone(), &mut output);
            inner.is_forced_bare = self.context.is_forced_bare;
            match run_command(&mut inner, command, &arguments) {
                Ok(status) => status,
                Err(error) => {
                    if !discard_stderr {
                        report(&error);
                    }
                    error.status()
                }
            }
        };
        if let Some(directory) = starting_directory {
            let _ = std::env::set_current_dir(directory);
        }
        if !capture && !output.is_empty() {
            self.context.write(&output)?;
        }
        Ok((status, output))
    }
}

impl Shell for CommandShell<'_, '_> {
    fn git(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8> {
        Ok(self.execute(command, arguments, false, false)?.0)
    }

    fn capture(&mut self, command: &str, arguments: &[&[u8]]) -> Result<Vec<u8>> {
        Ok(self.execute(command, arguments, true, false)?.1)
    }

    fn capture_status(
        &mut self,
        command: &str,
        arguments: &[&[u8]],
        discard_stderr: bool,
    ) -> Result<(u8, Vec<u8>)> {
        self.execute(command, arguments, true, discard_stderr)
    }

    fn variable(&self, name: &[u8]) -> Option<Vec<u8>> {
        let name = std::str::from_utf8(name).ok()?;
        self.context.environment.get(name).map(|value| value.as_bytes().to_vec())
    }

    fn echo(&mut self, line: &[u8]) -> Result<()> {
        self.context.write(&[line, b"\n"].concat())
    }

    fn error(&mut self, line: &[u8]) -> Result<()> {
        let _ = io::stderr().lock().write_all(&[line, b"\n"].concat());
        Ok(())
    }
}
