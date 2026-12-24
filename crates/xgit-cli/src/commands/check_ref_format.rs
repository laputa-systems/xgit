//! `git check-ref-format`: validate a ref name and optionally normalize or expand it.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::error::message;
use xgit_core::object_name;
use xgit_core::refname::{self, RefNameOptions};
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str = "git check-ref-format [--normalize] [<options>] <refname>\n   or: git check-ref-format --branch <branchname-shorthand>";

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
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
            _ => return Err(usage(USAGE)),
        }
        index += 1;
    }
    if arguments.len() != index + 1 {
        return Err(usage(USAGE));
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
    let refs = context.repository_if_any()?.map(|repository| Refs::open(&repository)).transpose()?;
    let branch = object_name::branch_ref(refs.as_ref(), argument)?;
    let Some(short) = branch.name.strip_prefix(b"refs/heads/").filter(|_| branch.is_valid) else {
        return Err(Error::Fatal(message([&"'" as _, &argument as _, &"' is not a valid branch name" as _])));
    };
    context.write(&[short, b"\n"].concat())?;
    Ok(0)
}
