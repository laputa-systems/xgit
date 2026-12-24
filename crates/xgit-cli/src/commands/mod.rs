//! One module per command. Adding a command is one `mod` line and one table row, both in
//! alphabetical order.

use std::ffi::OsString;

use xgit_core::Result;

use crate::context::Context;

mod check_ref_format;
mod hash_object;
mod stripspace;
mod version;

/// Runs a command on the words after its name and returns the exit status.
pub type Run = fn(&mut Context<'_>, &[OsString]) -> Result<u8>;

/// Only finished behavior belongs here: `--list-cmds=builtins` prints this table, and the
/// test harness grades every command in it.
pub const COMMANDS: &[(&str, Run)] = &[
    ("check-ref-format", check_ref_format::run),
    ("hash-object", hash_object::run),
    ("stripspace", stripspace::run),
    ("version", version::run),
];

/// Commands upstream has and xgit does not yet: they get a refusal instead of
/// "not a git command".
pub const UPSTREAM: &str = include_str!("upstream.txt");
