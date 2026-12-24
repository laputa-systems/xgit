use std::ffi::OsString;

use xgit_core::Result;

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

/// The upstream release whose behavior xgit implements.
const COMPATIBLE_WITH: &str = "2.98.0";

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
    let mut text = format!("git version {COMPATIBLE_WITH} (xgit {})\n", env!("CARGO_PKG_VERSION"));
    if build_options {
        text.push_str(&format!(
            "cpu: {}\n\
             no commit associated with this build\n\
             sizeof-long: {}\n\
             sizeof-size_t: {}\n\
             shell-path: /bin/sh\n\
             rust: enabled\n\
             SHA-1: sha1-checked (collision detecting)\n\
             SHA-256: sha2\n\
             default-ref-storage-format: files\n\
             default-hash: sha1\n",
            std::env::consts::ARCH,
            size_of::<std::ffi::c_long>(),
            size_of::<usize>(),
        ));
    }
    context.write(text.as_bytes())?;
    Ok(0)
}
