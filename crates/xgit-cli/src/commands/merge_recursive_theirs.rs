//! `git merge-recursive-theirs`: the recursive merge strategy and its historical name.
//!
//! Ported from upstream `builtin/merge-recursive.c` and `git.c`.

use std::ffi::OsString;

use xgit_core::Result;

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str = "git merge-recursive-theirs <base>... -- <head> <remote> ...";

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    if arguments.len() < 3 {
        return Err(usage(USAGE));
    }
    super::merge_recursive::run(context, arguments)
}
