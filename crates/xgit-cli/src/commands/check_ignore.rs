//! `git check-ignore`: read paths from the command line or standard input and report which
//! exclude pattern matches each.
//!
//! Ported from upstream Git `builtin/check-ignore.c`, with the pattern engine in
//! `xgit_core::ignore`.

use std::ffi::OsString;
use std::io::{self, BufRead as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::error::message;
use xgit_core::ignore::IgnoreMatch;
use xgit_core::index::{Index, Worktree};
use xgit_core::odb::Odb;
use xgit_core::pathspec::{Global, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::tree::Mode;
use xgit_core::{Error, Result, ignore::IgnoreMatcher};

use crate::context::{Context, write_error};
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    Quiet,
    Verbose,
    Group,
    Stdin,
    NullTerminated,
    NonMatching,
    NoIndex,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git check-ignore [<options>] <pathname>...",
        "git check-ignore [<options>] --stdin",
    ],
    options: &[
        Opt::new(Id::Quiet, "q", "quiet", "suppress progress reporting"),
        Opt::new(Id::Verbose, "v", "verbose", "be verbose"),
        Opt::group(Id::Group, ""),
        Opt::new(Id::Stdin, "", "stdin", "read file names from stdin"),
        Opt::new(Id::NullTerminated, "z", "", "terminate input and output records by a NUL character"),
        Opt::new(Id::NonMatching, "n", "non-matching", "show non-matching input paths"),
        Opt::new(Id::NoIndex, "", "no-index", "ignore index when checking"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Default)]
struct Options {
    quiet: bool,
    verbose: bool,
    stdin_paths: bool,
    nul_term_line: bool,
    show_non_matching: bool,
    no_index: bool,
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options::default();
    for event in &parsed.events {
        match event.id {
            Id::Quiet => options.quiet = !event.negated,
            Id::Verbose => options.verbose = !event.negated,
            Id::Stdin => options.stdin_paths = !event.negated,
            Id::NullTerminated => options.nul_term_line = !event.negated,
            Id::NonMatching => options.show_non_matching = !event.negated,
            Id::NoIndex => options.no_index = !event.negated,
            Id::Group => {}
        }
    }

    let repository = context.repository()?;
    let prefix = context.enter_work_tree(&repository)?;

    if options.stdin_paths {
        if !parsed.arguments.is_empty() {
            return Err(Error::fatal("cannot specify pathnames with --stdin"));
        }
    } else {
        if options.nul_term_line {
            return Err(Error::fatal("-z only makes sense with --stdin"));
        }
        if parsed.arguments.is_empty() {
            return Err(Error::fatal("no path specified"));
        }
    }
    if options.quiet {
        if parsed.arguments.len() > 1 {
            return Err(Error::fatal("--quiet is only valid with a single pathname"));
        }
        if options.verbose {
            return Err(Error::fatal("cannot have both --quiet and --verbose"));
        }
    }
    if options.show_non_matching && !options.verbose {
        return Err(Error::fatal("--non-matching is only valid with --verbose"));
    }

    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let result = execute(context, &repository, &odb, prefix.as_bytes(), &parsed.arguments, options);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result
}

fn execute(
    context: &mut Context<'_>,
    repository: &Repository,
    odb: &Odb,
    prefix: &[u8],
    arguments: &[OsString],
    options: Options,
) -> Result<u8> {
    let index = if options.no_index {
        None
    } else {
        let path = Index::path(repository, &context.environment, context.directory()?);
        let index = Index::read(&path, odb.hash(), odb.notices())
            .map_err(|_| Error::fatal("index file corrupt"))?;
        Some(index)
    };
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let worktree = Worktree::open(repository, &context.environment, odb)?;
    let mut matcher = IgnoreMatcher::new(
        &context.environment,
        repository,
        index.as_ref(),
        Some(odb),
        odb.notices(),
    )?;

    let num_ignored = if options.stdin_paths {
        check_stdin(
            context,
            repository,
            &worktree,
            &mut matcher,
            index.as_ref(),
            prefix,
            options,
            quote_path,
        )?
    } else {
        let paths: Vec<Vec<u8>> =
            arguments.iter().map(|argument| argument.as_bytes().to_vec()).collect();
        check_ignore(
            context,
            repository,
            &worktree,
            &mut matcher,
            index.as_ref(),
            prefix,
            &paths,
            options,
            quote_path,
        )?
    };
    Ok(if num_ignored > 0 { 0 } else { 1 })
}

#[allow(clippy::too_many_arguments)]
fn check_stdin(
    context: &mut Context<'_>,
    repository: &Repository,
    worktree: &Worktree<'_>,
    matcher: &mut IgnoreMatcher<'_>,
    index: Option<&Index>,
    prefix: &[u8],
    options: Options,
    quote_path: bool,
) -> Result<usize> {
    let delimiter = if options.nul_term_line { 0 } else { b'\n' };
    let mut input = io::stdin().lock();
    let mut buffer = Vec::new();
    let mut num_ignored = 0usize;
    loop {
        buffer.clear();
        let read = input
            .read_until(delimiter, &mut buffer)
            .map_err(|error| Error::fatal(format!("read error: {}", xgit_core::error::errno_text(&error))))?;
        if read == 0 {
            break;
        }
        if buffer.last() == Some(&delimiter) {
            buffer.pop();
        }
        let path = if !options.nul_term_line && buffer.first() == Some(&b'"') {
            let Some((unquoted, _)) = quote::unquote_c_style(&buffer) else {
                return Err(Error::fatal("line is badly quoted"));
            };
            unquoted
        } else {
            buffer.clone()
        };
        let paths = [path];
        num_ignored += check_ignore(
            context,
            repository,
            worktree,
            matcher,
            index,
            prefix,
            &paths,
            options,
            quote_path,
        )?;
        context.out.flush().map_err(|error| write_error(&error))?;
    }
    Ok(num_ignored)
}

#[allow(clippy::too_many_arguments)]
fn check_ignore(
    context: &mut Context<'_>,
    repository: &Repository,
    worktree: &Worktree<'_>,
    matcher: &mut IgnoreMatcher<'_>,
    index: Option<&Index>,
    prefix: &[u8],
    paths: &[Vec<u8>],
    options: Options,
    quote_path: bool,
) -> Result<usize> {
    if paths.is_empty() {
        if !options.quiet {
            let _ = io::stderr().lock().write_all(b"no pathspec given.\n");
        }
        return Ok(0);
    }
    let slices: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    let globals = Global::from_environment(&context.environment)?;
    let parse_options = ParseOptions {
        flags: ParseFlags::default(),
        globals,
        prefix: Some(prefix),
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    let pathspec = parse_check_pathspec(&parse_options, &slices)?;
    for item in &pathspec.items {
        if worktree.is_beyond_symlink(&item.pattern) {
            return Err(Error::fatal(message([
                &"pathspec '" as _,
                &item.original as _,
                &"' is beyond a symbolic link" as _,
            ])));
        }
    }
    die_path_inside_submodule(index, &pathspec)?;
    let seen = find_seen(&pathspec, index);
    let mut num_ignored = 0usize;
    for (slot, item) in pathspec.items.iter().enumerate() {
        let mut pattern: Option<IgnoreMatch> = None;
        if !seen[slot] {
            let matched = matcher.last_matching_pattern(&item.pattern)?;
            pattern = match matched {
                Some(matched) if options.verbose || !matched.negative => Some(matched),
                _ => None,
            };
        }
        if !options.quiet && (pattern.is_some() || options.show_non_matching) {
            let mut record = Vec::new();
            output_pattern(&mut record, &item.original, pattern.as_ref(), options, quote_path);
            context.write(&record)?;
        }
        if pattern.is_some() {
            num_ignored += 1;
        }
    }
    Ok(num_ignored)
}

/// `check-ignore` accepts only the `:/` pathspec magic; everything else it rejects as
/// unsupported. The shared parser knows no `attr` magic yet and refuses it with its own
/// unsupported error, so this reports the command's rejection in upstream's wording.
fn parse_check_pathspec(options: &ParseOptions<'_>, arguments: &[&[u8]]) -> Result<Pathspec> {
    let mask = Magic::ALL.without(Magic::FROM_TOP);
    match Pathspec::parse(options, mask, arguments) {
        Ok(pathspec) => Ok(pathspec),
        Err(Error::Unsupported(_)) => {
            for argument in arguments {
                if matches!(
                    Pathspec::parse(options, mask, &[*argument]),
                    Err(Error::Unsupported(_))
                ) {
                    let mut text = argument.to_vec();
                    text.extend_from_slice(b": pathspec magic not supported by this command: 'attr'");
                    return Err(Error::Fatal(text));
                }
            }
            Err(Error::unsupported("pathspec magic 'attr'"))
        }
        Err(error) => Err(error),
    }
}

fn die_path_inside_submodule(index: Option<&Index>, pathspec: &Pathspec) -> Result<()> {
    let Some(index) = index else {
        return Ok(());
    };
    for entry in index.entries() {
        if entry.mode != Mode::GITLINK {
            continue;
        }
        let name = entry.path.as_slice();
        for item in &pathspec.items {
            let pattern = item.pattern.as_slice();
            if pattern.len() <= name.len()
                || pattern[name.len()] != b'/'
                || &pattern[..name.len()] != name
                || pattern.len() == name.len() + 1
            {
                continue;
            }
            return Err(Error::fatal(message([
                &"Pathspec '" as _,
                &item.original as _,
                &"' is in submodule '" as _,
                &name as _,
                &"'" as _,
            ])));
        }
    }
    Ok(())
}

fn find_seen(pathspec: &Pathspec, index: Option<&Index>) -> Vec<bool> {
    let mut seen = vec![false; pathspec.items.len()];
    let Some(index) = index else {
        return seen;
    };
    if index.entries().is_empty() {
        return seen;
    }
    for (slot, item) in pathspec.items.iter().enumerate() {
        let single = Pathspec {
            items: vec![item.clone()],
            magic: item.magic,
            has_wildcard: item.nowildcard_len < item.pattern.len(),
            recursive: false,
        };
        seen[slot] = index.entries().iter().any(|entry| {
            let is_dir = entry.mode.is_directory() || entry.mode == Mode::GITLINK;
            single.matches(&entry.path, is_dir)
        });
    }
    seen
}

fn output_pattern(
    out: &mut Vec<u8>,
    path: &[u8],
    pattern: Option<&IgnoreMatch>,
    options: Options,
    quote_path: bool,
) {
    if !options.nul_term_line {
        if !options.verbose {
            quote::quote_c_style(path, quote_path, out);
            out.push(b'\n');
        } else {
            if let Some(pattern) = pattern {
                quote::quote_c_style(&pattern.source, quote_path, out);
                out.push(b':');
                out.extend_from_slice(pattern.line_number.to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(&pattern.displayed_pattern());
                out.push(b'\t');
            } else {
                out.extend_from_slice(b"::\t");
            }
            quote::quote_c_style(path, quote_path, out);
            out.push(b'\n');
        }
    } else if !options.verbose {
        out.extend_from_slice(path);
        out.push(0);
    } else if let Some(pattern) = pattern {
        out.extend_from_slice(&pattern.source);
        out.push(0);
        out.extend_from_slice(pattern.line_number.to_string().as_bytes());
        out.push(0);
        out.extend_from_slice(&pattern.displayed_pattern());
        out.push(0);
        out.extend_from_slice(path);
        out.push(0);
    } else {
        out.extend_from_slice(b"\0\0\0");
        out.extend_from_slice(path);
        out.push(0);
    }
}
