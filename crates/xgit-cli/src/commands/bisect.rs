//! `git bisect`: find the commit that introduced a change. Ported from upstream
//! `builtin/bisect.c`.

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use xgit_core::bisect_cmd::{self, Driver, Run};
use xgit_core::environment::Environment;
use xgit_core::odb::{Notices, Odb};
use xgit_core::oid::Oid;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::run_command::ChildProcess;
use xgit_core::{Error, Result};

use crate::context::Context;

struct Effects {
    environment: Environment,
    forced_bare: bool,
}

fn report_nested(error: &Error) {
    let (prefix, text): (&[u8], &[u8]) = match error {
        Error::Fatal(text) => (b"fatal: ", text),
        Error::Failed { message, .. } => (b"error: ", message),
        Error::Unsupported(what) => (b"xgit: unsupported: ", what),
        Error::Usage { text, .. } => {
            let _ = io::stderr().write_all(text);
            return;
        }
        Error::Status(_) | Error::ClosedOutput => return,
    };
    let mut line = prefix.to_vec();
    line.extend_from_slice(text);
    line.push(b'\n');
    let _ = io::stderr().write_all(&line);
}

impl Effects {
    fn nested(&mut self, command: &str, args: &[Vec<u8>], out: &mut dyn Write) -> Result<u8> {
        let saved = std::env::current_dir().ok();
        let arguments: Vec<OsString> =
            args.iter().map(|arg| OsString::from_vec(arg.clone())).collect();
        let result = {
            let mut nested = Context::new(self.environment.clone(), out);
            nested.is_forced_bare = self.forced_bare;
            match command {
                "checkout" => crate::commands::checkout::run(&mut nested, &arguments),
                "show" => crate::commands::show::run(&mut nested, &arguments),
                "log" => crate::commands::log::run(&mut nested, &arguments),
                _ => Err(Error::fatal("unknown internal command")),
            }
        };
        if let Some(saved) = saved {
            let _ = std::env::set_current_dir(saved);
        }
        match result {
            Ok(status) => Ok(status),
            Err(error) => {
                let status = error.status();
                report_nested(&error);
                Ok(status)
            }
        }
    }
}

impl Driver for Effects {
    fn checkout(&mut self, args: &[Vec<u8>], out: &mut dyn Write) -> Result<u8> {
        self.nested("checkout", args, out)
    }

    fn show(&mut self, oid: &Oid, out: &mut dyn Write) -> Result<u8> {
        let args = vec![
            b"--stat".to_vec(),
            b"--summary".to_vec(),
            b"--no-abbrev-commit".to_vec(),
            b"--diff-merges=first-parent".to_vec(),
            oid.to_string().into_bytes(),
        ];
        self.nested("show", &args, out)
    }

    fn visualize(&mut self, args: &[Vec<u8>], out: &mut dyn Write) -> Result<u8> {
        self.nested("log", args, out)
    }

    fn shell(&mut self, command: &[u8]) -> Result<i32> {
        let mut process = ChildProcess::new(
            &self.environment,
            vec![OsString::from_vec(command.to_vec())],
        );
        process.shell = true;
        let notices = Notices::default();
        let status = process.run(&notices);
        let mut stderr = io::stderr().lock();
        let _ = notices.write_to(&mut stderr);
        Ok(status)
    }
}

fn unknown_option(arg: &[u8]) -> Error {
    let name = arg.strip_prefix(b"--").unwrap_or(arg);
    let mut reason = b"unknown option `".to_vec();
    reason.extend_from_slice(name);
    reason.extend_from_slice(b"'");
    bisect_cmd::usage_error(Some(&reason))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let args: Vec<Vec<u8>> = arguments.iter().map(|arg| arg.as_bytes().to_vec()).collect();
    if args.is_empty() {
        return Err(bisect_cmd::usage_error(Some(b"need a command")));
    }
    match args[0].as_slice() {
        b"-h" | b"--help" | b"--help-all" => {
            return Err(Error::Usage { text: bisect_cmd::usage_text(), requested: true });
        }
        b"help" => {
            return Err(Error::Usage { text: bisect_cmd::usage_text(), requested: false });
        }
        _ => {}
    }
    if args[0].starts_with(b"-") {
        return Err(unknown_option(&args[0]));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let environment = context.environment.clone();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &environment, &directory, &refs)?;
    let mut driver =
        Effects { environment: environment.clone(), forced_bare: context.is_forced_bare };
    let stderr = io::stderr();
    let mut err = stderr.lock();
    let workspace = Workspace {
        repository: &repository,
        directory: &directory,
        environment: &environment,
        refs: &refs,
        odb: &odb,
        driver: &mut driver,
    };
    let mut run = Run {
        repository: workspace.repository,
        environment: workspace.environment,
        directory: workspace.directory,
        refs: workspace.refs,
        odb: workspace.odb,
        out: context.out,
        err: &mut err,
        driver: workspace.driver,
    };
    let option = args[0].as_slice();
    let rest = &args[1..];
    let outcome = match option {
        b"start" => bisect_cmd::start(&mut run, rest),
        b"reset" => bisect_cmd::reset(&mut run, rest),
        b"next" => {
            if rest.is_empty() {
                bisect_cmd::next(&mut run)
            } else {
                Err(Error::failed("'git bisect next' requires 0 arguments"))
            }
        }
        b"log" => bisect_cmd::log(&mut run),
        b"terms" => bisect_cmd::terms(&mut run, rest),
        b"replay" => bisect_cmd::replay(&mut run, rest),
        b"skip" => bisect_cmd::skip(&mut run, rest),
        b"visualize" | b"view" => bisect_cmd::visualize(&mut run, rest),
        b"run" => bisect_cmd::run_command(&mut run, rest),
        _ => bisect_cmd::state(&mut run, &args),
    };
    bisect_cmd::finalize(&mut run, outcome)
}

struct Workspace<'a> {
    repository: &'a Repository,
    directory: &'a Path,
    environment: &'a Environment,
    refs: &'a Refs,
    odb: &'a Odb,
    driver: &'a mut Effects,
}
