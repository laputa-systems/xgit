//! `git whatchanged`: `log` with the legacy whatchanged defaults. Ported from
//! upstream `builtin/log.c` (`cmd_whatchanged`).

use std::ffi::OsString;

use xgit_core::Result;

use crate::context::Context;

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    super::log::run_whatchanged(context, arguments)
}
