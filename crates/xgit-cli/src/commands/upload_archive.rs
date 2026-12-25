//! `git upload-archive`: the server of `git archive --remote`. Ported from upstream
//! `builtin/upload-archive.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use xgit_core::archive::ExtraOption;
use xgit_core::connect;
use xgit_core::environment::Environment;
use xgit_core::repository::Repository;
use xgit_core::upload_archive::{self, Action, Options};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{usage, usage_if_asked, Event, Opt, Rules, Syntax};

const USAGE: &str = "git upload-archive <repository>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Format,
    Prefix,
    AddFile,
    AddVirtualFile,
    Output,
    WorktreeAttributes,
    Verbose,
    Mtime,
    List,
    Remote,
    Exec,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git archive [<options>] <tree-ish> [<path>...]",
        "git archive --list",
        "git archive --remote <repo> [--exec <cmd>] [<options>] <tree-ish> [<path>...]",
        "git archive --remote <repo> [--exec <cmd>] --list",
    ],
    options: &[
        Opt::group(Id::Format, ""),
        Opt::new(Id::Format, "", "format", "archive format").takes("fmt"),
        Opt::new(Id::Prefix, "", "prefix", "prepend prefix to each pathname in the archive").takes("prefix"),
        Opt::new(Id::AddFile, "", "add-file", "add untracked file to archive").takes("file"),
        Opt::new(Id::AddVirtualFile, "", "add-virtual-file", "add untracked file to archive")
            .takes("path:content"),
        Opt::new(Id::Output, "o", "output", "write the archive to this file").takes("file"),
        Opt::new(Id::WorktreeAttributes, "", "worktree-attributes", "read .gitattributes in working directory"),
        Opt::new(Id::Verbose, "v", "verbose", "report archived files on stderr"),
        Opt::new(Id::Mtime, "", "mtime", "set modification time of archive entries").takes("time").no_negation(),
        Opt::group(Id::List, ""),
        Opt::new(Id::List, "l", "list", "list supported archive formats"),
        Opt::group(Id::Remote, ""),
        Opt::new(Id::Remote, "", "remote", "retrieve the archive from remote repository <repo>").takes("repo"),
        Opt::new(Id::Exec, "", "exec", "path to the remote git-upload-archive command").takes("command"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn value(event: &Event<Id>) -> Vec<u8> {
    event.value.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default()
}

fn fold(events: &[Event<Id>]) -> Options {
    let mut options = Options::default();
    for event in events {
        match event.id {
            Id::Format => {
                options.format = if event.negated { None } else { Some(value(event)) };
            }
            Id::Prefix => {
                options.prefix = if event.negated { None } else { Some(value(event)) };
            }
            Id::AddFile => {
                if event.negated {
                    options.extras.clear();
                } else {
                    let arg = value(event);
                    let base = options.prefix.clone().unwrap_or_default();
                    options.extras.push(ExtraOption::File { arg, base });
                }
            }
            Id::AddVirtualFile => {
                if event.negated {
                    options.extras.clear();
                } else {
                    options.extras.push(ExtraOption::Virtual { arg: value(event) });
                }
            }
            Id::Output => options.output = !event.negated,
            Id::WorktreeAttributes => options.worktree_attributes = !event.negated,
            Id::Verbose => options.verbose = !event.negated,
            Id::Mtime => options.mtime = Some(value(event)),
            Id::List => options.list = !event.negated,
            Id::Remote => options.remote = !event.negated,
            Id::Exec => options.exec = !event.negated,
        }
    }
    options
}

fn split_number_options(arguments: &[OsString]) -> (Vec<OsString>, Option<i32>) {
    let mut words = Vec::with_capacity(arguments.len());
    let mut level = None;
    let mut after_dashdash = false;
    for word in arguments {
        let bytes = word.as_bytes();
        if after_dashdash {
            words.push(word.clone());
            continue;
        }
        if bytes == b"--" {
            after_dashdash = true;
            words.push(word.clone());
            continue;
        }
        if bytes.len() >= 2 && bytes[0] == b'-' && bytes[1].is_ascii_digit() {
            let mut end = 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            let digits = std::str::from_utf8(&bytes[1..end]).unwrap_or("0");
            let parsed: i32 = digits.parse().unwrap_or(i32::MAX);
            level = Some(parsed);
            if end < bytes.len() {
                let mut rest = vec![b'-'];
                rest.extend_from_slice(&bytes[end..]);
                words.push(OsString::from_vec(rest));
            }
            continue;
        }
        words.push(word.clone());
    }
    (words, level)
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

fn serve(environment: &Environment, path: &[u8], out: &mut dyn io::Write) -> Result<()> {
    let repository = open_repository(environment, path)?;
    let stdin = io::stdin();
    let arguments = upload_archive::read_arguments(&mut stdin.lock())?;
    let words: Vec<OsString> = arguments.into_iter().map(OsString::from_vec).collect();
    let (words, compression_level) = split_number_options(&words);
    let parsed = SYNTAX.parse(environment, &words)?;
    let mut options = fold(&parsed.events);
    options.compression_level = compression_level;
    options.positional = parsed.arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    match options.action()? {
        Action::List => upload_archive::serve_list(&repository.config, out),
        Action::Archive(request) => {
            if request.treeish.is_none() {
                return Err(SYNTAX.misuse(None));
            }
            upload_archive::serve_archive(environment, &repository, &request, out)
        }
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    if arguments.len() != 1 {
        return Err(usage(USAGE));
    }
    let path = arguments[0].as_bytes().to_vec();
    let environment = context.environment.clone();
    upload_archive::write_ack(&mut *context.out)?;
    let outcome = serve(&environment, &path, &mut *context.out);
    upload_archive::finish(&mut *context.out, outcome)
}
