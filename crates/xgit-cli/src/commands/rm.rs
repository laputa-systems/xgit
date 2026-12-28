//! `git rm`: remove files from the working tree and from the index.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::convert::Precompose;
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::index::Index;
use xgit_core::odb::Odb;
use xgit_core::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::rm::{self, Options};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    DryRun,
    Quiet,
    Cached,
    Force,
    Recursive,
    IgnoreUnmatch,
    Sparse,
    PathspecFromFile,
    PathspecFileNul,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git rm [-f | --force] [-n] [-r] [--cached] [--ignore-unmatch]\n\
               [--quiet] [--pathspec-from-file=<file> [--pathspec-file-nul]]\n\
               [--] [<pathspec>...]"],
    options: &[
        Opt::new(Id::DryRun, "n", "dry-run", "dry run"),
        Opt::new(Id::Quiet, "q", "quiet", "do not list removed files"),
        Opt::new(Id::Cached, "", "cached", "only remove from the index"),
        Opt::new(Id::Force, "f", "force", "override the up-to-date check"),
        Opt::new(Id::Recursive, "r", "", "allow recursive removal"),
        Opt::new(
            Id::IgnoreUnmatch,
            "",
            "ignore-unmatch",
            "exit with a zero status even if nothing matched",
        ),
        Opt::new(
            Id::Sparse,
            "",
            "sparse",
            "allow updating entries outside of the sparse-checkout cone",
        ),
        Opt::new(
            Id::PathspecFromFile,
            "",
            "pathspec-from-file",
            "read pathspec from file",
        )
        .takes("file"),
        Opt::new(
            Id::PathspecFileNul,
            "",
            "pathspec-file-nul",
            "with --pathspec-from-file, pathspec elements are separated with NUL character",
        ),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Default)]
struct Cli {
    options: Options,
    pathspec_from_file: Option<OsString>,
    pathspec_file_nul: bool,
}

impl Cli {
    fn apply(&mut self, event: Event<Id>) -> Result<()> {
        let on = !event.negated;
        match event.id {
            Id::DryRun => self.options.dry_run = on,
            Id::Quiet => self.options.quiet = on,
            Id::Cached => self.options.cached = on,
            Id::Force => self.options.force = on,
            Id::Recursive => self.options.recursive = on,
            Id::IgnoreUnmatch => self.options.ignore_unmatch = on,
            Id::Sparse => self.options.sparse = on,
            Id::PathspecFromFile => self.pathspec_from_file = event.value,
            Id::PathspecFileNul => self.pathspec_file_nul = on,
        }
        Ok(())
    }
}

fn parse_pathspec_options<'a>(
    repository: &'a Repository,
    environment: &Environment,
    prefix: &'a [u8],
    work_tree: Option<&'a Path>,
) -> Result<ParseOptions<'a>> {
    Ok(ParseOptions {
        flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
        globals: Global::from_environment(environment)?,
        prefix: (!prefix.is_empty()).then_some(prefix),
        work_tree,
        git_dir: Some(repository.git_dir.as_path()),
    })
}

fn pathspec_file_lines(file: &OsStr, nul: bool) -> Result<Vec<Vec<u8>>> {
    let data = if file.as_bytes() == b"-" {
        let mut data = Vec::new();
        io::stdin().lock().read_to_end(&mut data).map_err(|error| {
            Error::fatal(format!("read error from stdin: {}", errno_text(&error)))
        })?;
        data
    } else {
        let path = Path::new(file);
        fs::read(path).map_err(|error| {
            Error::fatal(message([
                &"could not open '" as _,
                &path as _,
                &"' for reading: " as _,
                &errno_text(&error) as _,
            ]))
        })?
    };
    let delimiter = if nul { b'\0' } else { b'\n' };
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < data.len() {
        let (mut line, next) = match data[start..].iter().position(|&byte| byte == delimiter) {
            Some(offset) => (data[start..start + offset].to_vec(), start + offset + 1),
            None => (data[start..].to_vec(), data.len()),
        };
        start = next;
        if !nul && line.last() == Some(&b'\r') {
            line.pop();
        }
        if !nul && line.first() == Some(&b'"') {
            let Some((unquoted, _)) = quote::unquote_c_style(&line) else {
                return Err(Error::fatal(message([&"line is badly quoted: " as _, &line as _])));
            };
            line = unquoted;
        }
        lines.push(line);
    }
    Ok(lines)
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut cli = Cli::default();
    for event in parsed.events {
        cli.apply(event)?;
    }
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let prefix = repository.prefix(context.directory()?).unwrap_or_default();
    let prefix_bytes = precompose.bytes(prefix.as_bytes());
    let work_tree = repository.work_tree.as_deref().map(|path| precompose.path(path));
    let parse_options =
        parse_pathspec_options(&repository, &context.environment, &prefix_bytes, work_tree.as_deref())?;
    let precomposed: Vec<Vec<u8>> = parsed
        .arguments
        .iter()
        .map(|word| precompose.bytes(word.as_bytes()))
        .collect();
    let arguments: Vec<&[u8]> = precomposed.iter().map(Vec::as_slice).collect();
    let mut pathspec = Pathspec::parse(&parse_options, Magic::NONE, &arguments)?;
    if let Some(file) = &cli.pathspec_from_file {
        if !pathspec.items.is_empty() {
            return Err(Error::fatal(
                "'--pathspec-from-file' and pathspec arguments cannot be used together",
            ));
        }
        let file = precompose.os_str(file);
        let lines = pathspec_file_lines(&file, cli.pathspec_file_nul)?;
        let borrowed: Vec<&[u8]> = lines.iter().map(Vec::as_slice).collect();
        pathspec = Pathspec::parse(&parse_options, Magic::NONE, &borrowed)?;
    } else if cli.pathspec_file_nul {
        return Err(Error::fatal(
            "the option '--pathspec-file-nul' requires '--pathspec-from-file'",
        ));
    }
    if pathspec.items.is_empty() {
        return Err(Error::fatal("No pathspec was given. Which files should I remove?"));
    }
    if !cli.options.cached {
        context.enter_work_tree(&repository)?;
    }
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let index_path = Index::path(&repository, &context.environment, &directory);
    let result = rm::run(
        &repository,
        &context.environment,
        &odb,
        &refs,
        &index_path,
        &prefix,
        &pathspec,
        &cli.options,
        context.out,
    );
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usage_text_matches_upstream() {
        let Err(Error::Usage { text, requested: true }) =
            SYNTAX.parse(&Environment::default(), &[OsString::from("-h")])
        else {
            panic!("-h did not request usage");
        };
        let text = String::from_utf8(text).unwrap();
        assert!(text.starts_with(
            "usage: git rm [-f | --force] [-n] [-r] [--cached] [--ignore-unmatch]\n       [--quiet] [--pathspec-from-file=<file> [--pathspec-file-nul]]\n       [--] [<pathspec>...]\n\n"
        ));
    }
}
