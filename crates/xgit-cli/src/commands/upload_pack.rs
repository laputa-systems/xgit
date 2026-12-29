//! `git upload-pack`: serving fetches. Ported from upstream `builtin/upload-pack.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use xgit_core::connect;
use xgit_core::environment::Environment;
use xgit_core::repository::Repository;
use xgit_core::upload_pack::{self, Options};
use xgit_core::{Error, Result, trace};

use crate::context::Context;
use crate::options::{self, Event, Opt, Rules, Syntax};

const USAGE: &str = "git-upload-pack [--[no-]strict] [--timeout=<n>] [--stateless-rpc]\n                [--advertise-refs] <directory>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    StatelessRpc,
    AdvertiseRefs,
    Strict,
    Timeout,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[USAGE],
    options: &[
        Opt::new(Id::StatelessRpc, "", "stateless-rpc", "quit after a single request/response exchange"),
        Opt::new(
            Id::AdvertiseRefs,
            "",
            "http-backend-info-refs",
            "serve up the info/refs for git-http-backend",
        )
        .hidden(),
        Opt::new(Id::AdvertiseRefs, "", "advertise-refs", "alias of --http-backend-info-refs").hidden(),
        Opt::new(
            Id::Strict,
            "",
            "strict",
            "do not try <directory>/.git/ if <directory> is no Git directory",
        ),
        Opt::new(Id::Timeout, "", "timeout", "interrupt transfer after <n> seconds of inactivity").takes("n"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn fold(events: &[Event<Id>]) -> Result<Options> {
    let mut options = Options::default();
    for event in events {
        match event.id {
            Id::StatelessRpc => options.stateless_rpc = !event.negated,
            Id::AdvertiseRefs => options.advertise_refs = !event.negated,
            Id::Strict => options.strict = !event.negated,
            Id::Timeout => {
                let value = event.value.as_deref().unwrap_or_default();
                let number = options::integer("option `timeout'", value)?;
                if number < 0 {
                    return Err(SYNTAX.misuse(None));
                }
                options.timeout = number as u64;
            }
        }
    }
    Ok(options)
}

fn missing_text(path: &[u8]) -> Vec<u8> {
    let mut text = b"'".to_vec();
    text.extend_from_slice(path);
    text.extend_from_slice(b"' does not appear to be a git repository");
    text
}

fn strict_open(environment: &Environment, path: &[u8]) -> Result<Repository> {
    let missing = || Error::Fatal(missing_text(path));
    let mut candidate = path.to_vec();
    while candidate.len() > 1 && candidate.last() == Some(&b'/') {
        candidate.pop();
    }
    let candidate = PathBuf::from(std::ffi::OsString::from(String::from_utf8_lossy(&candidate).into_owned()));
    let metadata = match std::fs::metadata(&candidate) {
        Ok(metadata) => metadata,
        Err(_) => return Err(missing()),
    };
    let repository = connect::open_local_repository(environment, path).map_err(|_| missing())?;
    if metadata.is_dir() {
        let (Ok(found), Ok(expected)) = (
            std::fs::canonicalize(&repository.git_dir),
            std::fs::canonicalize(&candidate),
        ) else {
            return Err(missing());
        };
        if found != expected {
            return Err(missing());
        }
    }
    Ok(repository)
}

fn open_repository(environment: &Environment, path: &[u8], strict: bool) -> Result<Repository> {
    let found = if strict {
        strict_open(environment, path)
    } else {
        connect::open_local_repository(environment, path)
    };
    match found {
        Ok(repository) => Ok(repository),
        Err(error) => {
            let missing = missing_text(path);
            match &error {
                Error::Fatal(text) if text.starts_with(&missing) => Err(Error::Fatal(missing)),
                _ => Err(error),
            }
        }
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let options = fold(&parsed.events)?;
    if parsed.arguments.len() != 1 {
        return Err(SYNTAX.misuse(None));
    }
    if parsed.arguments[0].as_bytes().is_empty() {
        return Err(Error::fatal("empty string as argument"));
    }
    trace::packet_trace_identity("upload-pack");
    let mut open_environment = context.environment.clone();
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_IMPLICIT_WORK_TREE"] {
        open_environment.remove(name);
    }
    // Upstream `enter_repo` with `ENTER_REPO_ANY_OWNER_OK`: serving a repository skips the
    // ownership check.
    open_environment.push_config(b"safe.directory", Some(b"*"));
    let environment = context.environment.clone();
    let path = parsed.arguments[0].as_bytes().to_vec();
    let repository = open_repository(&open_environment, &path, options.strict)?;
    let directory = context.directory()?.to_path_buf();
    let mut stdin = io::stdin().lock();
    let out = &mut *context.out;
    upload_pack::run(repository, &environment, &directory, &mut stdin, out, &options)?;
    Ok(0)
}
