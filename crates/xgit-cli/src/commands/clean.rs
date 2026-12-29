//! `git clean`: remove untracked files from the working tree.
//!
//! Ported from upstream Git `builtin/clean.c`, with the logic in `xgit_core::clean`.

use std::ffi::OsString;
use std::io::{self, BufReader, IsTerminal as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::clean::{self, Options};
use xgit_core::index::Index;
use xgit_core::odb::Odb;
use xgit_core::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::refs::Refs;
use xgit_core::Result;

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Quiet,
    DryRun,
    Force,
    Interactive,
    Directories,
    Exclude,
    Ignored,
    IgnoredOnly,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git clean [-d] [-f] [-i] [-n] [-q] [-e <pattern>] [-x | -X] [--] [<pathspec>...]"],
    options: &[
        Opt::new(Id::Quiet, "q", "quiet", "do not print names of files removed"),
        Opt::new(Id::DryRun, "n", "dry-run", "dry run"),
        Opt::new(Id::Force, "f", "force", "force"),
        Opt::new(Id::Interactive, "i", "interactive", "interactive cleaning"),
        Opt::new(Id::Directories, "d", "", "remove whole directories"),
        Opt::new(Id::Exclude, "e", "exclude", "add <pattern> to ignore rules")
            .takes("pattern")
            .no_negation(),
        Opt::new(Id::Ignored, "x", "", "remove ignored files, too"),
        Opt::new(Id::IgnoredOnly, "X", "", "remove only ignored files"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options::default();
    for event in &parsed.events {
        match event.id {
            Id::Quiet => options.quiet = !event.negated,
            Id::DryRun => options.dry_run = !event.negated,
            Id::Force => {
                if event.negated {
                    options.force = options.force.saturating_sub(1);
                } else {
                    options.force += 1;
                }
            }
            Id::Interactive => options.interactive = !event.negated,
            Id::Directories => options.remove_directories = !event.negated,
            Id::Exclude => {
                if let Some(value) = &event.value {
                    options.excludes.push(value.as_bytes().to_vec());
                }
            }
            Id::Ignored => options.ignored = !event.negated,
            Id::IgnoredOnly => options.ignored_only = !event.negated,
        }
    }
    if !parsed.arguments.is_empty() {
        options.remove_directories = true;
    }
    let repository = context.repository()?;
    let original_directory =
        xgit_core::repository::startup_directory(&context.environment).unwrap_or_default();
    let prefix = context.enter_work_tree(&repository)?;
    let prefix_bytes = prefix.as_bytes().to_vec();
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let index_path = Index::path(&repository, &context.environment, &directory);
    let index = Index::read_with_sparsity(
        &repository,
        &context.environment,
        &odb,
        &index_path,
        xgit_core::index::FullIndex::NotRequired,
    )?;
    let mut settings = clean::Settings::from_config(&repository.config)?;
    settings.columns.set_terminal_width(&context.environment);
    let colors_on =
        settings.colors_enabled(&context.environment, io::stdout().is_terminal())?;
    let globals = Global::from_environment(&context.environment)?;
    let byte_arguments: Vec<&[u8]> =
        parsed.arguments.iter().map(|argument| argument.as_bytes()).collect();
    let parse_options = ParseOptions {
        flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
        globals,
        prefix: if prefix_bytes.is_empty() { None } else { Some(&prefix_bytes) },
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    let pathspec = Pathspec::parse(&parse_options, Magic::NONE, &byte_arguments)?;
    let mut err = io::stderr().lock();
    let mut input = BufReader::new(io::stdin().lock());
    let result = clean::run(
        &context.environment,
        &repository,
        &index,
        &odb,
        &pathspec,
        &prefix_bytes,
        &original_directory,
        &options,
        &settings,
        colors_on,
        context.out,
        &mut err,
        &mut input,
    );
    let _ = odb.notices().write_to(&mut err);
    result
}
