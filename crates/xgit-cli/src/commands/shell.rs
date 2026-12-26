//! `git shell`: the restricted login shell. Ported from upstream `shell.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt as _;

use xgit_core::shell::{self, Action, Service};
use xgit_core::Result;

use crate::context::Context;

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let action = {
        let stdin = io::stdin();
        let stderr = io::stderr();
        let mut input = stdin.lock();
        let mut errors = stderr.lock();
        shell::dispatch(&context.environment, arguments, &mut input, &mut *context.out, &mut errors)?
    };
    match action {
        Action::Done(status) => Ok(status),
        Action::Serve { service, argument } => {
            let words = [OsString::from_vec(argument)];
            match service {
                Service::UploadPack => super::upload_pack::run(context, &words),
                Service::ReceivePack => super::receive_pack::run(context, &words),
                Service::UploadArchive => super::upload_archive::run(context, &words),
            }
        }
    }
}
