//! `git checkout--worker`: writes the index entries a parallel checkout parent sends.
//!
//! Ported from upstream `builtin/checkout--worker.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::convert::Converter;
use xgit_core::odb::Odb;
use xgit_core::parallel_checkout::{WorkerState, worker_loop};
use xgit_core::refs::Refs;
use xgit_core::Result;

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Prefix,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git checkout--worker [<options>]"],
    options: &[Opt::new(Id::Prefix, "", "prefix", "when creating files, prepend <string>").takes("string")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    let mut base_dir = Vec::new();
    for event in parsed.events {
        if event.id == Id::Prefix {
            base_dir = if event.negated {
                Vec::new()
            } else {
                event.value.as_deref().map(|value| value.as_bytes()).unwrap_or_default().to_vec()
            };
        }
    }

    let repository = context.repository()?;
    context.enter_work_tree(&repository)?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let converter = Converter::load(&context.environment, &repository.config, Some(&repository), odb.notices())?;
    let state = WorkerState { base_dir, refresh_cache: true };
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let result = worker_loop(&mut input, &mut *context.out, &state, &repository, &odb, &converter);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result?;
    Ok(0)
}
