use std::ffi::OsString;

use xgit_core::{Result, VERSION};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    BuildOptions,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git version [--build-options]"],
    options: &[Opt::new(Id::BuildOptions, "", "build-options", "also print build options")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let build_options = parsed.events.last().is_some_and(|event| !event.negated);
    let mut text = format!("git version {VERSION}\n");
    if build_options {
        text.push_str(&format!(
            "cpu: {}\n\
             no commit associated with this build\n\
             sizeof-long: {}\n\
             sizeof-size_t: {}\n\
             shell-path: /bin/sh\n\
             rust: enabled\n\
             feature: fsmonitor--daemon\n\
             SHA-1: sha1-checked (collision detecting)\n\
             SHA-256: sha2\n\
             default-ref-storage-format: {}\n\
             default-hash: {}\n",
            std::env::consts::ARCH,
            size_of::<std::ffi::c_long>(),
            size_of::<usize>(),
            if xgit_core::BREAKING_CHANGES { "reftable" } else { "files" },
            if xgit_core::BREAKING_CHANGES { "sha256" } else { "sha1" },
        ));
    }
    context.write(text.as_bytes())?;
    Ok(0)
}
