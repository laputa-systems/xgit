//! `git remote-https`: the smart HTTPS remote helper. Ported from upstream `remote-curl.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::http;
use xgit_core::Result;

use crate::context::Context;

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let repository = context.repository_if_any()?;
    let directory = context.directory()?.to_path_buf();
    let environment = context.environment.clone();
    let words: Vec<Vec<u8>> = arguments.iter().map(|argument| argument.as_bytes().to_vec()).collect();
    let stdin = io::stdin();
    let mut input = stdin.lock();
    http::run(&environment, repository.as_ref(), &directory, &words, &mut input, context.out)
}
