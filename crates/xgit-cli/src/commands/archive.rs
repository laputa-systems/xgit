//! `git archive`: create an archive from a tree. Ported from upstream `builtin/archive.c`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use xgit_core::archive::{self, ExtraOption, Request};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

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

struct Folded {
    format: Option<Vec<u8>>,
    prefix: Option<Vec<u8>>,
    extras: Vec<ExtraOption>,
    output: Option<Vec<u8>>,
    worktree_attributes: bool,
    verbose: bool,
    mtime: Option<Vec<u8>>,
    list: bool,
    remote: Option<Vec<u8>>,
    exec: Option<Vec<u8>>,
    remote_args: Vec<Vec<u8>>,
}

fn value(event: &Event<Id>) -> Vec<u8> {
    event.value.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default()
}

fn fold(events: &[Event<Id>]) -> Folded {
    let mut folded = Folded {
        format: None,
        prefix: None,
        extras: Vec::new(),
        output: None,
        worktree_attributes: false,
        verbose: false,
        mtime: None,
        list: false,
        remote: None,
        exec: None,
        remote_args: Vec::new(),
    };
    for event in events {
        match event.id {
            Id::Format => {
                if event.negated {
                    folded.format = None;
                    folded.remote_args.push(b"--no-format".to_vec());
                } else {
                    let text = value(event);
                    let mut argument = b"--format=".to_vec();
                    argument.extend_from_slice(&text);
                    folded.remote_args.push(argument);
                    folded.format = Some(text);
                }
            }
            Id::Prefix => {
                if event.negated {
                    folded.prefix = None;
                    folded.remote_args.push(b"--no-prefix".to_vec());
                } else {
                    let text = value(event);
                    let mut argument = b"--prefix=".to_vec();
                    argument.extend_from_slice(&text);
                    folded.remote_args.push(argument);
                    folded.prefix = Some(text);
                }
            }
            Id::AddFile => {
                if event.negated {
                    folded.extras.clear();
                    folded.remote_args.push(b"--no-add-file".to_vec());
                } else {
                    let text = value(event);
                    let base = folded.prefix.clone().unwrap_or_default();
                    let mut argument = b"--add-file=".to_vec();
                    argument.extend_from_slice(&text);
                    folded.remote_args.push(argument);
                    folded.extras.push(ExtraOption::File { arg: text, base });
                }
            }
            Id::AddVirtualFile => {
                if event.negated {
                    folded.extras.clear();
                    folded.remote_args.push(b"--no-add-virtual-file".to_vec());
                } else {
                    let text = value(event);
                    let mut argument = b"--add-virtual-file=".to_vec();
                    argument.extend_from_slice(&text);
                    folded.remote_args.push(argument);
                    folded.extras.push(ExtraOption::Virtual { arg: text });
                }
            }
            Id::Output => {
                folded.output = if event.negated { None } else { Some(value(event)) };
            }
            Id::WorktreeAttributes => {
                folded.worktree_attributes = !event.negated;
                folded
                    .remote_args
                    .push(if event.negated { b"--no-worktree-attributes".to_vec() } else { b"--worktree-attributes".to_vec() });
            }
            Id::Verbose => {
                folded.verbose = !event.negated;
                folded.remote_args.push(if event.negated { b"--no-verbose".to_vec() } else { b"--verbose".to_vec() });
            }
            Id::Mtime => {
                let text = value(event);
                let mut argument = b"--mtime=".to_vec();
                argument.extend_from_slice(&text);
                folded.remote_args.push(argument);
                folded.mtime = Some(text);
            }
            Id::List => {
                folded.list = !event.negated;
                folded.remote_args.push(if event.negated { b"--no-list".to_vec() } else { b"--list".to_vec() });
            }
            Id::Remote => {
                folded.remote = if event.negated { None } else { Some(value(event)) };
            }
            Id::Exec => {
                folded.exec = if event.negated { None } else { Some(value(event)) };
            }
        }
    }
    folded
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

fn prefix_filename(prefix: &[u8], argument: &[u8]) -> Vec<u8> {
    if prefix.is_empty() || argument.first() == Some(&b'/') {
        argument.to_vec()
    } else {
        let mut out = Vec::with_capacity(prefix.len() + argument.len());
        out.extend_from_slice(prefix);
        out.extend_from_slice(argument);
        out
    }
}

fn open_output(path: &[u8]) -> Result<fs::File> {
    let path = Path::new(OsStr::from_bytes(path));
    fs::File::create(path).map_err(|error| Error::io("could not open", path, &error))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let (words, compression_level) = split_number_options(arguments);
    let parsed = SYNTAX.parse(&context.environment, &words)?;
    let folded = fold(&parsed.events);
    let positional: Vec<Vec<u8>> =
        parsed.arguments.iter().map(|word| word.as_bytes().to_vec()).collect();
    let environment = context.environment.clone();

    if let Some(remote) = folded.remote.clone() {
        let repository = context.repository_if_any()?;
        let cwd_prefix = match &repository {
            Some(repository) => context.follow_setup(repository)?.as_bytes().to_vec(),
            None => Vec::new(),
        };
        let config = match &repository {
            Some(repository) => repository.config.clone(),
            None => context.config()?,
        };
        let output_path =
            folded.output.as_deref().map(|output| prefix_filename(&cwd_prefix, output));
        let mut file = match &output_path {
            Some(path) => Some(open_output(path)?),
            None => None,
        };
        let sink: &mut dyn std::io::Write = match &mut file {
            Some(file) => file,
            None => &mut *context.out,
        };
        let treeish = positional.first().cloned();
        let paths = positional.get(1..).map(<[Vec<u8>]>::to_vec).unwrap_or_default();
        let mut remote_args = folded.remote_args.clone();
        if let Some(level) = compression_level {
            remote_args.push(format!("-{level}").into_bytes());
        }
        if !positional.is_empty() {
            remote_args.push(b"--".to_vec());
            remote_args.extend(positional);
        }
        let exec = folded.exec.clone();
        let server_request = Request {
            format: folded.format,
            prefix: folded.prefix,
            name_hint: None,
            worktree_attributes: folded.worktree_attributes,
            verbose: folded.verbose,
            mtime: folded.mtime,
            compression_level,
            treeish,
            paths,
            extras: folded.extras,
            list: folded.list,
            is_remote: true,
        };
        archive::write_remote(
            &environment,
            &config,
            repository.as_ref(),
            output_path.as_deref(),
            &remote,
            exec.as_deref(),
            remote_args,
            server_request,
            sink,
        )?;
        sink.flush().map_err(|error| Error::fatal(format!("write failure: {error}")))?;
        return Ok(0);
    }

    if folded.list {
        if let Some(first) = positional.first() {
            let mut text = b"extra command line parameter '".to_vec();
            text.extend_from_slice(first);
            text.push(b'\'');
            return Err(Error::fatal(text));
        }
        let repository = context.repository_if_any()?;
        let cwd_prefix = match &repository {
            Some(repository) => context.follow_setup(repository)?.as_bytes().to_vec(),
            None => Vec::new(),
        };
        let config = context.config()?;
        let output_path = folded.output.as_deref().map(|output| prefix_filename(&cwd_prefix, output));
        let mut file = match &output_path {
            Some(path) => Some(open_output(path)?),
            None => None,
        };
        let sink: &mut dyn std::io::Write = match &mut file {
            Some(file) => file,
            None => &mut *context.out,
        };
        archive::print_list(&config, false, sink)?;
        sink.flush().map_err(|error| Error::fatal(format!("write failure: {error}")))?;
        return Ok(0);
    }

    let repository = context.repository()?;
    let cwd_prefix = context.follow_setup(&repository)?.as_bytes().to_vec();
    let directory = context.directory()?.to_owned();
    let output_path = folded.output.as_deref().map(|output| prefix_filename(&cwd_prefix, output));

    let Some(treeish) = positional.first().cloned() else {
        return Err(SYNTAX.misuse(None));
    };
    let paths = positional[1..].to_vec();
    let request = Request {
        format: folded.format,
        prefix: folded.prefix,
        name_hint: output_path.clone(),
        worktree_attributes: folded.worktree_attributes,
        verbose: folded.verbose,
        mtime: folded.mtime,
        compression_level,
        treeish: Some(treeish),
        paths,
        extras: folded.extras,
        list: false,
        is_remote: false,
    };
    let mut file = match &output_path {
        Some(path) => Some(open_output(path)?),
        None => None,
    };
    let sink: &mut dyn std::io::Write = match &mut file {
        Some(file) => file,
        None => &mut *context.out,
    };
    archive::write_local(&environment, &repository, &directory, cwd_prefix, &request, sink)?;
    sink.flush().map_err(|error| Error::fatal(format!("write failure: {error}")))?;
    Ok(0)
}
