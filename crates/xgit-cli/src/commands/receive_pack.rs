//! `git receive-pack`: accepting a push into a repository. Ported from upstream
//! `builtin/receive-pack.c`.

use std::ffi::OsString;
use std::io;
use std::os::fd::AsFd as _;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::connect;
use xgit_core::environment::Environment;
use xgit_core::error::errno_text;
use xgit_core::receive_pack::{self, Options};
use xgit_core::repository::Repository;
use xgit_core::{Error, Result, trace};

use crate::context::Context;
use crate::options::{usage_if_asked, Event, Opt, Rules, Syntax};

const USAGE: &str = "git receive-pack <git-dir>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Quiet,
    SkipConnectivityCheck,
    StatelessRpc,
    AdvertiseRefs,
    RejectThinPack,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git receive-pack <git-dir>"],
    options: &[
        Opt::new(Id::Quiet, "q", "quiet", "quiet"),
        Opt::new(Id::SkipConnectivityCheck, "", "skip-connectivity-check", "").hidden(),
        Opt::new(Id::StatelessRpc, "", "stateless-rpc", "").hidden(),
        Opt::new(Id::AdvertiseRefs, "", "http-backend-info-refs", "").hidden(),
        Opt::new(Id::AdvertiseRefs, "", "advertise-refs", "").hidden(),
        Opt::new(Id::RejectThinPack, "", "reject-thin-pack-for-testing", "").hidden(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn fold(events: &[Event<Id>]) -> Options {
    let mut options = Options::default();
    for event in events {
        let value = !event.negated;
        match event.id {
            Id::Quiet => options.quiet = value,
            Id::SkipConnectivityCheck => options.skip_connectivity_check = value,
            Id::StatelessRpc => options.stateless_rpc = value,
            Id::AdvertiseRefs => options.advertise_refs = value,
            Id::RejectThinPack => options.reject_thin = value,
        }
    }
    options
}

fn open_repository(environment: &Environment, path: &[u8]) -> Result<Repository> {
    match connect::open_local_repository(environment, path) {
        Ok(repository) => Ok(repository),
        Err(error) => {
            let mut missing = b"'".to_vec();
            missing.extend_from_slice(path);
            missing.extend_from_slice(b"' does not appear to be a git repository");
            match &error {
                Error::Fatal(text) if text.starts_with(&missing) => Err(Error::Fatal(missing)),
                _ => Err(error),
            }
        }
    }
}

fn pinned_input() -> Result<std::fs::File> {
    let input = io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .map_err(|error| Error::fatal(format!("read error on input: {}", errno_text(&error))))?;
    Ok(std::fs::File::from(input))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let options = fold(&parsed.events);
    if parsed.arguments.len() > 1 {
        return Err(SYNTAX.misuse(Some(b"too many arguments")));
    }
    if parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(Some(b"you must specify a directory")));
    }
    trace::packet_trace_identity("receive-pack");
    let mut open_environment = context.environment.clone();
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_IMPLICIT_WORK_TREE"] {
        open_environment.remove(name);
    }
    let path = parsed.arguments[0].as_bytes().to_vec();
    let repository = open_repository(&open_environment, &path)?;
    let directory = repository.git_dir.clone();
    let mut environment = context.environment.clone();
    environment.set("GIT_DIR", ".");
    context.change_directory(&directory)?;
    let input = pinned_input()?;
    let mut stderr = io::stderr().lock();
    let out = &mut *context.out;
    receive_pack::run(&repository, &environment, &directory, input, out, &mut stderr, &options)?;
    Ok(0)
}
