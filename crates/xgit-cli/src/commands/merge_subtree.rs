//! `git merge-subtree`: the recursive merge strategy with the subtree shift enabled.
//!
//! Ported from upstream `builtin/merge-recursive.c` and `git.c`.

use std::ffi::OsString;

use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{usage, usage_if_asked};

const USAGE: &str = "git merge-subtree <base>... -- <head> <remote> ...";

pub fn run(_context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    if arguments.len() < 3 {
        return Err(usage(USAGE));
    }
    Err(Error::unsupported("merge-subtree, which needs the subtree shift"))
}
