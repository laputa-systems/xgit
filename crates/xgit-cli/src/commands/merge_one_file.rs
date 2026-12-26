//! `git merge-one-file`: the standard helper program to use with `git merge-index`.
//!
//! Ported from upstream Git `git-merge-one-file.sh` and the `-h` handling of `git-sh-setup.sh`.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::merge_strategies::{self, Shell};
use xgit_core::{Error, Result};

use super::{checkout_index, hash_object, merge_file, unpack_file, update_index};
use crate::context::Context;

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.first().is_some_and(|word| word.as_bytes() == b"-h") {
        context.write(&merge_strategies::one_file_usage())?;
        context.write(b"\n")?;
        return Ok(0);
    }
    let repository = context.repository()?;
    context.enter_work_tree(&repository)?;
    let words: Vec<&[u8]> = arguments.iter().map(|word| word.as_bytes()).collect();
    let mut shell = CommandShell { context };
    merge_strategies::one_file(&words, &mut shell)
}

struct CommandShell<'a, 'out> {
    context: &'a mut Context<'out>,
}

fn words(arguments: &[&[u8]]) -> Vec<OsString> {
    arguments.iter().map(|argument| OsString::from(OsStr::from_bytes(argument))).collect()
}

impl Shell for CommandShell<'_, '_> {
    fn git(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8> {
        let words = words(arguments);
        match command {
            "update-index" => update_index::run(self.context, &words),
            "checkout-index" => checkout_index::run(self.context, &words),
            "merge-file" => merge_file::run(self.context, &words),
            "unpack-file" => unpack_file::run(self.context, &words),
            "hash-object" => hash_object::run(self.context, &words),
            other => Err(Error::unsupported(format!("strategy command {other}"))),
        }
    }

    fn capture(&mut self, command: &str, arguments: &[&[u8]]) -> Result<Vec<u8>> {
        let words = words(arguments);
        let mut output = Vec::new();
        let status = {
            let mut inner = Context::new(self.context.environment.clone(), &mut output);
            inner.is_forced_bare = self.context.is_forced_bare;
            let status = match command {
                "unpack-file" => unpack_file::run(&mut inner, &words)?,
                "hash-object" => hash_object::run(&mut inner, &words)?,
                other => return Err(Error::unsupported(format!("strategy command {other}"))),
            };
            let _ = inner.out.flush();
            status
        };
        let _ = status;
        Ok(output)
    }

    fn echo(&mut self, line: &[u8]) -> Result<()> {
        self.context.write(&[line, b"\n"].concat())
    }

    fn error(&mut self, line: &[u8]) -> Result<()> {
        let _ = io::stderr().lock().write_all(&[line, b"\n"].concat());
        Ok(())
    }
}
