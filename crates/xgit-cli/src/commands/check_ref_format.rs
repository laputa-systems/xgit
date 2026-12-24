//! `git check-ref-format`: validate a ref name and optionally normalize or expand it.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::refname::{self, RefNameOptions};
use xgit_core::{Error, Result};

use crate::context::Context;

const USAGE: &[u8] = b"usage: git check-ref-format [--normalize] [<options>] <refname>\n   or: git check-ref-format --branch <branchname-shorthand>\n";

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1 {
        let argument = arguments[0].as_bytes();
        if argument == b"-h" || argument == b"--help-all" {
            context.write(USAGE)?;
            return Ok(0);
        }
    }
    if arguments.len() == 2 && arguments[0].as_bytes() == b"--branch" {
        return run_branch(context, arguments[1].as_bytes());
    }

    let mut normalize = false;
    let mut options = RefNameOptions::default();
    let mut index = 0usize;
    while let Some(argument) = arguments.get(index) {
        let bytes = argument.as_bytes();
        if bytes.first() != Some(&b'-') {
            break;
        }
        match bytes {
            b"--normalize" | b"--print" => normalize = true,
            b"--allow-onelevel" => options.allow_onelevel = true,
            b"--no-allow-onelevel" => options.allow_onelevel = false,
            b"--refspec-pattern" => options.refspec_pattern = true,
            _ => return Err(usage_error()),
        }
        index += 1;
    }
    if arguments.len() != index + 1 {
        return Err(usage_error());
    }

    let input = arguments[index].as_bytes();
    let candidate = if normalize { refname::collapse_slashes(input) } else { input.to_vec() };
    if !refname::check_refname_format(&candidate, options) {
        return Ok(1);
    }
    if normalize {
        let mut line = candidate;
        line.push(b'\n');
        context.write(&line)?;
    }
    Ok(0)
}

fn run_branch(context: &mut Context<'_>, argument: &[u8]) -> Result<u8> {
    let repository = context.repository_if_any()?;
    let Some(branch) = refname::check_branch_name(argument, repository.as_ref())? else {
        let mut text = b"'".to_vec();
        text.extend_from_slice(argument);
        text.extend_from_slice(b"' is not a valid branch name");
        return Err(Error::Fatal(text));
    };
    let mut line = branch;
    line.push(b'\n');
    context.write(&line)?;
    Ok(0)
}

fn usage_error() -> Error {
    Error::Usage { text: USAGE.to_vec(), requested: false }
}
