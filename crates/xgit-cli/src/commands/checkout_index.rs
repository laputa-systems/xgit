//! `git checkout-index`: copy files from the index to the working tree.
//!
//! Ported from upstream `builtin/checkout-index.c`, `path.c` and `quote.c`.

use std::ffi::OsString;
use std::io::{self, BufRead as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::entry::Checkout;
use xgit_core::error::{errno_text, message};
use xgit_core::index::{Entry, Index, Stage, WritePolicy};
use xgit_core::lockfile::Lock;
use xgit_core::odb::Odb;
use xgit_core::pathspec::{Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Step, Steps, Syntax};

const CHECKOUT_ALL: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    All,
    IgnoreSkipWorktree,
    Force,
    Quiet,
    NoCreate,
    UpdateStat,
    NulTerminated,
    Stdin,
    Temp,
    Prefix,
    Stage,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git checkout-index [<options>] [--] [<file>...]"],
    options: &[
        Opt::new(Id::All, "a", "all", "check out all files in the index"),
        Opt::new(
            Id::IgnoreSkipWorktree,
            "",
            "ignore-skip-worktree-bits",
            "do not skip files with skip-worktree set",
        ),
        Opt::new(Id::Force, "f", "force", "force overwrite of existing files"),
        Opt::new(
            Id::Quiet,
            "q",
            "quiet",
            "no warning for existing files and files not in index",
        ),
        Opt::new(Id::NoCreate, "n", "no-create", "don't checkout new files"),
        Opt::new(Id::UpdateStat, "u", "index", "update stat information in the index file"),
        Opt::new(Id::NulTerminated, "z", "", "paths are separated with NUL character"),
        Opt::new(Id::Stdin, "", "stdin", "read list of paths from the standard input"),
        Opt::new(Id::Temp, "", "temp", "write the content to temporary files"),
        Opt::new(Id::Prefix, "", "prefix", "when creating files, prepend <string>").takes("string"),
        Opt::new(Id::Stage, "", "stage", "copy out the files from named stage")
            .takes("(1|2|3|all)")
            .no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Default)]
struct Options {
    all: bool,
    ignore_skip_worktree: bool,
    force: bool,
    quiet: bool,
    not_new: bool,
    index_opt: bool,
    nul_term_line: bool,
    read_from_stdin: bool,
    to_tempfile: Option<bool>,
    base_dir: Vec<u8>,
    stage: u8,
}

impl Options {
    fn apply(&mut self, event: Event<Id>) -> Result<()> {
        let on = !event.negated;
        match event.id {
            Id::All => self.all = on,
            Id::IgnoreSkipWorktree => self.ignore_skip_worktree = on,
            Id::Force => self.force = on,
            Id::Quiet => self.quiet = on,
            Id::NoCreate => self.not_new = on,
            Id::UpdateStat => self.index_opt = on,
            Id::NulTerminated => self.nul_term_line = on,
            Id::Stdin => self.read_from_stdin = on,
            Id::Temp => self.to_tempfile = Some(on),
            Id::Prefix => {
                self.base_dir = if event.negated {
                    Vec::new()
                } else {
                    event.value.as_deref().map(|value| value.as_bytes().to_vec()).unwrap_or_default()
                };
            }
            Id::Stage => {
                let value = event.value.as_deref().map(|value| value.as_bytes()).unwrap_or_default();
                if value == b"all" {
                    self.stage = CHECKOUT_ALL;
                } else {
                    match value.first().copied() {
                        Some(digit @ b'1'..=b'3') => self.stage = digit - b'0',
                        _ => return Err(Error::fatal("stage should be between 1 and 3 or all")),
                    }
                }
            }
        }
        Ok(())
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if matches!(arguments, [word] if word == "-h" || word == "--help-all") {
        SYNTAX.parse(&context.environment, arguments)?;
    }
    let repository = context.repository()?;
    let original_directory = context.directory()?.to_owned();
    let index_path = Index::path(&repository, &context.environment, &original_directory);
    let prefix = context.enter_work_tree(&repository)?.as_bytes().to_vec();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, context.directory()?, &refs)?;
    let result = checkout(context, &repository, &odb, &index_path, &prefix, arguments);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result
}

fn checkout(
    context: &mut Context<'_>,
    repository: &Repository,
    odb: &Odb,
    index_path: &std::path::Path,
    prefix: &[u8],
    arguments: &[OsString],
) -> Result<u8> {
    let mut index = match Index::read(index_path, odb.hash(), odb.notices()) {
        Ok(index) => index,
        Err(Error::Unsupported(what)) => return Err(Error::Unsupported(what)),
        Err(_) => return Err(Error::fatal("invalid cache")),
    };

    let mut options = Options::default();
    let mut words: Vec<OsString> = Vec::new();
    let mut steps: Steps<'_, Id> = SYNTAX.steps(&context.environment, arguments)?;
    while let Some(step) = steps.step()? {
        match step {
            Step::Option(event) => options.apply(event)?,
            Step::Argument(word) => words.push(word),
        }
    }

    let to_tempfile = options.to_tempfile.unwrap_or(options.stage == CHECKOUT_ALL);
    if !to_tempfile && options.stage == CHECKOUT_ALL {
        return Err(Error::fatal("options '--stage=all' and '--no-temp' cannot be used together"));
    }

    let mut policy: Option<WritePolicy> = None;
    let mut lock: Option<Lock> = None;
    let mut refresh_cache = false;
    if options.index_opt && options.base_dir.is_empty() && !to_tempfile {
        let loaded = WritePolicy::load(repository, &context.environment, odb.notices())?;
        let held = Lock::acquire(index_path, loaded.lock_options())?;
        loaded.prepare(&mut index)?;
        policy = Some(loaded);
        lock = Some(held);
        refresh_cache = true;
    }

    let mut state = Checkout::new(repository, &context.environment, odb)?;
    state.base_dir = options.base_dir.clone();
    state.force = options.force;
    state.quiet = options.quiet;
    state.not_new = options.not_new;
    state.refresh_cache = refresh_cache;

    let mut topath: [Vec<u8>; 4] = std::array::from_fn(|_| Vec::new());
    let mut errs = false;
    for word in &words {
        if options.all {
            return Err(Error::fatal("git checkout-index: don't mix '--all' and explicit filenames"));
        }
        if options.read_from_stdin {
            return Err(Error::fatal("git checkout-index: don't mix '--stdin' and explicit filenames"));
        }
        let path = prefix_path(prefix, repository, word.as_bytes())?;
        errs |= checkout_file(context, &mut index, &mut state, &options, to_tempfile, prefix, &path, &mut topath)?;
    }

    if options.read_from_stdin {
        if options.all {
            return Err(Error::fatal("git checkout-index: don't mix '--all' and '--stdin'"));
        }
        let delimiter = if options.nul_term_line { 0 } else { b'\n' };
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        loop {
            let mut line = Vec::new();
            let read = reader.read_until(delimiter, &mut line).map_err(|error| {
                Error::fatal(format!("unable to read from standard input: {}", errno_text(&error)))
            })?;
            if read == 0 {
                break;
            }
            if line.last() == Some(&delimiter) {
                line.pop();
            }
            let unquoted = if !options.nul_term_line && line.first() == Some(&b'"') {
                match quote::unquote_c_style(&line) {
                    Some((decoded, _)) => decoded,
                    None => return Err(Error::fatal("line is badly quoted")),
                }
            } else {
                line
            };
            let path = prefix_path(prefix, repository, &unquoted)?;
            errs |= checkout_file(
                context,
                &mut index,
                &mut state,
                &options,
                to_tempfile,
                prefix,
                &path,
                &mut topath,
            )?;
        }
    }

    if options.all {
        errs |= checkout_all(context, &mut index, &mut state, &options, to_tempfile, prefix, &mut topath)?;
    }

    if errs {
        return Ok(1);
    }
    if let (Some(lock), Some(loaded)) = (lock, policy) {
        index.write(lock, &loaded, state.worktree(), odb.notices(), || {
            Error::fatal("Unable to write new index file")
        })?;
    }
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn checkout_file(
    context: &mut Context<'_>,
    index: &mut Index,
    state: &mut Checkout<'_>,
    options: &Options,
    to_tempfile: bool,
    prefix: &[u8],
    name: &[u8],
    topath: &mut [Vec<u8>; 4],
) -> Result<bool> {
    let start = index.entries().partition_point(|entry| entry.path.as_slice() < name);
    let mut selected: Vec<Entry> = Vec::new();
    let mut has_same_name = false;
    let mut is_file = false;
    let mut is_skipped = true;
    let mut pos = start;
    while pos < index.entries().len() {
        let entry = &index.entries()[pos];
        if entry.path.as_slice() != name {
            break;
        }
        has_same_name = true;
        pos += 1;
        if entry.mode.is_directory() {
            break;
        }
        is_file = true;
        if !options.ignore_skip_worktree && entry.skip_worktree {
            break;
        }
        is_skipped = false;
        if entry.stage as u8 != options.stage && (options.stage != CHECKOUT_ALL || entry.stage == Stage::Merged) {
            continue;
        }
        selected.push(entry.clone());
    }

    let mut had_error = false;
    if !selected.is_empty() {
        for entry in selected {
            let mut temp = Vec::new();
            let done = if to_tempfile {
                let done = state.checkout_entry(index, &entry, Some(&mut temp))?;
                if done {
                    topath[entry.stage as usize] = temp;
                }
                done
            } else {
                state.checkout_entry(index, &entry, None)?
            };
            if !done {
                had_error = true;
            }
        }
        if to_tempfile {
            write_tempfile_record(context, name, prefix, options, topath)?;
        }
        return Ok(had_error);
    }

    if has_same_name && options.stage == CHECKOUT_ALL {
        return Ok(false);
    }
    if !options.quiet {
        let mut text = b"git checkout-index: ".to_vec();
        text.extend_from_slice(name);
        text.push(b' ');
        if !has_same_name {
            text.extend_from_slice(b"is not in the cache");
        } else if !is_file {
            text.extend_from_slice(b"is a sparse directory");
        } else if is_skipped {
            text.extend_from_slice(b"has skip-worktree enabled; use '--ignore-skip-worktree-bits' to checkout");
        } else if options.stage != 0 {
            text.extend_from_slice(format!("does not exist at stage {}", options.stage).as_bytes());
        } else {
            text.extend_from_slice(b"is unmerged");
        }
        text.push(b'\n');
        let _ = io::stderr().lock().write_all(&text);
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn checkout_all(
    context: &mut Context<'_>,
    index: &mut Index,
    state: &mut Checkout<'_>,
    options: &Options,
    to_tempfile: bool,
    prefix: &[u8],
    topath: &mut [Vec<u8>; 4],
) -> Result<bool> {
    let mut errs = false;
    let mut last_name: Option<Vec<u8>> = None;
    let mut at = 0;
    while at < index.entries().len() {
        let entry = index.entries()[at].clone();
        if entry.mode.is_directory() {
            if !entry.skip_worktree {
                return Err(Error::fatal(message([
                    &"sparse directory '" as _,
                    &entry.path as _,
                    &"' does not have skip-worktree set" as _,
                ])));
            }
            if options.ignore_skip_worktree {
                return Err(Error::unsupported(
                    "checking out a sparse index with --ignore-skip-worktree-bits",
                ));
            }
        }
        if !options.ignore_skip_worktree && entry.skip_worktree {
            at += 1;
            continue;
        }
        if entry.stage as u8 != options.stage && (options.stage != CHECKOUT_ALL || entry.stage == Stage::Merged) {
            at += 1;
            continue;
        }
        if !prefix.is_empty() && (entry.path.len() <= prefix.len() || !entry.path.starts_with(prefix)) {
            at += 1;
            continue;
        }
        if to_tempfile
            && let Some(last) = &last_name
            && last.as_slice() != entry.path.as_slice()
        {
            write_tempfile_record(context, last, prefix, options, topath)?;
        }
        let mut temp = Vec::new();
        let done = if to_tempfile {
            let done = state.checkout_entry(index, &entry, Some(&mut temp))?;
            if done {
                topath[entry.stage as usize] = temp;
            }
            done
        } else {
            state.checkout_entry(index, &entry, None)?
        };
        if !done {
            errs = true;
        }
        last_name = Some(entry.path);
        at += 1;
    }
    if to_tempfile && let Some(last) = &last_name {
        write_tempfile_record(context, last, prefix, options, topath)?;
    }
    Ok(errs)
}

fn write_tempfile_record(
    context: &mut Context<'_>,
    name: &[u8],
    prefix: &[u8],
    options: &Options,
    topath: &mut [Vec<u8>; 4],
) -> Result<()> {
    let mut line = Vec::new();
    let mut have_tempname = false;
    if options.stage == CHECKOUT_ALL {
        have_tempname = (1..4).any(|stage| !topath[stage].is_empty());
        if have_tempname {
            for (offset, slot) in topath[1..].iter().enumerate() {
                if offset > 0 {
                    line.push(b' ');
                }
                if slot.is_empty() {
                    line.push(b'.');
                } else {
                    line.extend_from_slice(slot);
                }
            }
        }
    } else if let Some(slot) = topath.get(options.stage as usize).filter(|slot| !slot.is_empty()) {
        have_tempname = true;
        line.extend_from_slice(slot);
    }
    if have_tempname {
        line.push(b'\t');
        let relative = relative_path(name, prefix);
        if options.nul_term_line {
            line.extend_from_slice(&relative);
            line.push(0);
        } else {
            quote::quote_c_style(&relative, false, &mut line);
            line.push(b'\n');
        }
    }
    for slot in topath.iter_mut() {
        slot.clear();
    }
    if !line.is_empty() {
        context.write(&line)?;
    }
    Ok(())
}

fn prefix_path(prefix: &[u8], repository: &Repository, argument: &[u8]) -> Result<Vec<u8>> {
    if argument.is_empty() {
        return Ok(prefix.to_vec());
    }
    let options = ParseOptions {
        flags: ParseFlags { literal_path: true, ..ParseFlags::default() },
        prefix: (!prefix.is_empty()).then_some(prefix),
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(&repository.git_dir),
        ..ParseOptions::default()
    };
    match Pathspec::parse(&options, Magic::NONE, &[argument]) {
        Ok(pathspec) => Ok(pathspec.items.into_iter().next().map(|item| item.pattern).unwrap_or_default()),
        Err(Error::Fatal(text)) => {
            let lead = [argument, b": "].concat();
            Err(Error::fatal(text.strip_prefix(&lead[..]).unwrap_or(&text)))
        }
        Err(error) => Err(error),
    }
}

/// Upstream `relative_path` on Unix paths.
fn relative_path(input: &[u8], prefix: &[u8]) -> Vec<u8> {
    if input.is_empty() {
        return b"./".to_vec();
    }
    if prefix.is_empty() {
        return input.to_vec();
    }
    let same_root = |a: &[u8], b: &[u8]| (a.first() == Some(&b'/')) == (b.first() == Some(&b'/'));
    if !same_root(input, prefix) {
        return input.to_vec();
    }
    let mut i = 0_usize;
    let mut j = 0_usize;
    let mut prefix_off = 0_usize;
    let mut in_off = 0_usize;
    while i < prefix.len() && j < input.len() && prefix[i] == input[j] {
        if prefix[i] == b'/' {
            while i < prefix.len() && prefix[i] == b'/' {
                i += 1;
            }
            while j < input.len() && input[j] == b'/' {
                j += 1;
            }
            prefix_off = i;
            in_off = j;
        } else {
            i += 1;
            j += 1;
        }
    }
    if i >= prefix.len() && prefix_off < prefix.len() {
        if j >= input.len() {
            in_off = input.len();
        } else if input[j] == b'/' {
            while j < input.len() && input[j] == b'/' {
                j += 1;
            }
            in_off = j;
        } else {
            i = prefix_off;
        }
    } else if j >= input.len()
        && in_off < input.len()
        && prefix.get(i) == Some(&b'/')
    {
        while i < prefix.len() && prefix[i] == b'/' {
            i += 1;
        }
        in_off = input.len();
    }
    let rest = &input[in_off.min(input.len())..];
    if i >= prefix.len() {
        return if rest.is_empty() { b"./".to_vec() } else { rest.to_vec() };
    }
    let mut out = Vec::new();
    while i < prefix.len() {
        if prefix[i] == b'/' {
            out.extend_from_slice(b"../");
            while i < prefix.len() && prefix[i] == b'/' {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    if prefix.last() != Some(&b'/') {
        out.extend_from_slice(b"../");
    }
    out.extend_from_slice(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_strip_the_prefix_and_fall_back_with_parents() {
        assert_eq!(relative_path(b"file", b""), b"file");
        assert_eq!(relative_path(b"sub/file", b"sub/"), b"file");
        assert_eq!(relative_path(b"sub/a/b", b"sub/"), b"a/b");
        assert_eq!(relative_path(b"other/file", b"sub/"), b"../other/file");
        assert_eq!(relative_path(b"sub/", b"sub/"), b"./");
        assert_eq!(relative_path(b"", b"sub/"), b"./");
    }

    #[test]
    fn stage_values_follow_upstream() {
        use std::os::unix::ffi::OsStringExt as _;
        let stage = |value: &[u8]| {
            let mut options = Options::default();
            options
                .apply(Event { id: Id::Stage, negated: false, value: Some(OsString::from_vec(value.to_vec())) })
                .map(|()| options.stage)
        };
        assert_eq!(stage(b"all"), Ok(CHECKOUT_ALL));
        assert_eq!(stage(b"2"), Ok(2));
        assert_eq!(stage(b"1abc"), Ok(1));
        assert!(stage(b"4").is_err());
        assert!(stage(b"").is_err());
    }
}
