//! `git update-server-info`: write the files dumb HTTP clients read.
//!
//! Behavior follows upstream `builtin/update-server-info.c`.

use std::ffi::OsString;
use std::io;

use xgit_core::Result;
use xgit_core::server_info::ServerInfo;

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Force,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git update-server-info [-f | --force]"],
    options: &[Opt::new(Id::Force, "f", "force", "update the info files from scratch")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut force = 0i32;
    for event in &parsed.events {
        if event.id == Id::Force {
            if event.negated {
                force -= 1;
            } else {
                force += 1;
            }
        }
    }
    if !parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let server = ServerInfo::open(&repository, &context.environment, &directory)?;
    let outcome = server.update(force != 0);
    let _ = server.notices().write_to(&mut io::stderr().lock());
    outcome?;
    Ok(0)
}
