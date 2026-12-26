//! `git merge-resolve`: resolve two heads, using every merge base.
//!
//! Ported from upstream Git `git-merge-resolve.sh` and the `-h` handling of `git-sh-setup.sh`.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::merge_strategies::{self, Shell};
use xgit_core::{Error, Result};

use super::{diff_index, merge_index, read_tree, update_index, write_tree};
use crate::context::Context;

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.first().is_some_and(|word| word.as_bytes() == b"-h") {
        context.write(merge_strategies::resolve_usage())?;
        context.write(b"\n")?;
        return Ok(0);
    }
    let words: Vec<&[u8]> = arguments.iter().map(|word| word.as_bytes()).collect();
    let mut shell = CommandShell { context };
    merge_strategies::resolve(&words, &mut shell)
}

struct CommandShell<'a, 'out> {
    context: &'a mut Context<'out>,
}

fn words(arguments: &[&[u8]]) -> Vec<OsString> {
    arguments.iter().map(|argument| OsString::from(OsStr::from_bytes(argument))).collect()
}

fn report_child(context: &mut Context<'_>, error: &Error) {
    crate::trace_error(context, error);
    crate::report(error);
}

impl Shell for CommandShell<'_, '_> {
    fn git(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8> {
        let words = words(arguments);
        let result = match command {
            "diff-index" => diff_index::run(self.context, &words),
            "update-index" => update_index::run(self.context, &words),
            "read-tree" => read_tree::run(self.context, &words),
            "merge-index" => merge_index::run(self.context, &words),
            other => return Err(Error::unsupported(format!("strategy command {other}"))),
        };
        match result {
            Ok(status) => Ok(status),
            Err(error @ Error::ClosedOutput) => Err(error),
            Err(error) => {
                report_child(self.context, &error);
                Ok(error.status())
            }
        }
    }

    fn capture(&mut self, command: &str, arguments: &[&[u8]]) -> Result<Vec<u8>> {
        let words = words(arguments);
        let mut output = Vec::new();
        let result = {
            let mut inner = Context::new(self.context.environment.clone(), &mut output);
            inner.is_forced_bare = self.context.is_forced_bare;
            let result = match command {
                "diff-index" => diff_index::run(&mut inner, &words),
                "write-tree" => write_tree::run(&mut inner, &words),
                other => return Err(Error::unsupported(format!("strategy command {other}"))),
            };
            let _ = inner.out.flush();
            result
        };
        match command {
            "diff-index" => {
                if let Err(error) = result {
                    report_child(self.context, &error);
                }
                Ok(output)
            }
            "write-tree" => match result {
                Ok(0) => Ok(output),
                Ok(status) => Err(Error::Status(status)),
                Err(error) => Err(error),
            },
            other => Err(Error::unsupported(format!("strategy command {other}"))),
        }
    }

    fn echo(&mut self, line: &[u8]) -> Result<()> {
        self.context.write(&[line, b"\n"].concat())?;
        self.context.out.flush().map_err(|error| crate::context::write_error(&error))
    }

    fn error(&mut self, line: &[u8]) -> Result<()> {
        let _ = io::stderr().lock().write_all(&[line, b"\n"].concat());
        Ok(())
    }
}
