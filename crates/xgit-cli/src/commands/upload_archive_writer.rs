//! `git upload-archive--writer`: the archiver subprocess of `git upload-archive`.
//! Ported from upstream `builtin/upload-archive.c` and `archive.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use xgit_core::archive::{self, ExtraOption, Request};
use xgit_core::connect;
use xgit_core::environment::Environment;
use xgit_core::error::message;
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

fn open_repository(environment: &Environment, path: &[u8]) -> Result<xgit_core::repository::Repository> {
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

fn action(options: Options) -> Result<Action> {
    if options.remote {
        return Err(Error::fatal("Unexpected option --remote"));
    }
    if options.exec {
        return Err(Error::fatal("the option '--exec' requires '--remote'"));
    }
    if options.output {
        return Err(Error::fatal("Unexpected option --output"));
    }
    if options.extras.iter().any(|extra| matches!(extra, ExtraOption::File { .. })) {
        return Err(Error::fatal("options '--add-file' and '--remote' cannot be used together"));
    }
    if options.list {
        if let Some(first) = options.positional.first() {
            return Err(Error::Fatal(message([
                &"extra command line parameter '" as _,
                first as _,
                &"'" as _,
            ])));
        }
        return Ok(Action::List);
    }
    let treeish = options.positional.first().cloned();
    let paths = options.positional.get(1..).map_or_else(Vec::new, <[Vec<u8>]>::to_vec);
    Ok(Action::Archive(Request {
        format: options.format,
        prefix: options.prefix,
        name_hint: None,
        worktree_attributes: options.worktree_attributes,
        verbose: options.verbose,
        mtime: options.mtime,
        compression_level: options.compression_level,
        treeish,
        paths,
        extras: options.extras,
        list: false,
        is_remote: true,
    }))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments, USAGE)?;
    if arguments.len() != 1 {
        return Err(usage(USAGE));
    }
    let path = arguments[0].as_bytes().to_vec();
    let environment = context.environment.clone();
    let repository = open_repository(&environment, &path)?;
    let stdin = io::stdin();
    let received = upload_archive::read_arguments(&mut stdin.lock())?;
    let words: Vec<OsString> = received.into_iter().map(OsString::from_vec).collect();
    let (words, compression_level) = split_number_options(&words);
    let parsed = SYNTAX.parse(&environment, &words)?;
    let mut options = fold(&parsed.events);
    options.compression_level = compression_level;
    options.positional = parsed.arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    match action(options)? {
        Action::List => {
            archive::print_list(&repository.config, true, &mut *context.out)?;
            Ok(0)
        }
        Action::Archive(request) => {
            if request.treeish.is_none() {
                return Err(SYNTAX.misuse(None));
            }
            let directory = repository.work_tree.clone().unwrap_or_else(|| repository.git_dir.clone());
            archive::write_local(
                &environment,
                &repository,
                &directory,
                Vec::new(),
                &request,
                &mut *context.out,
            )?;
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbose_reaches_the_request() {
        let options = Options { verbose: true, positional: vec![b"HEAD".to_vec()], ..Options::default() };
        let Action::Archive(request) = action(options).unwrap() else { panic!("expected an archive") };
        assert!(request.verbose);
        assert!(request.is_remote);
        assert_eq!(request.treeish.as_deref(), Some(b"HEAD".as_slice()));
    }

    #[test]
    fn list_refuses_positional_arguments() {
        let options = Options { list: true, positional: vec![b"HEAD".to_vec()], ..Options::default() };
        match action(options) {
            Err(error) => assert_eq!(error, Error::fatal("extra command line parameter 'HEAD'")),
            Ok(_) => panic!("expected a refusal"),
        }
    }

    #[test]
    fn compression_level_is_taken_from_a_number_option() {
        let words = [OsString::from("-9"), OsString::from("HEAD")];
        let (rest, level) = split_number_options(&words);
        assert_eq!(level, Some(9));
        assert_eq!(rest, vec![OsString::from("HEAD")]);
    }
}
