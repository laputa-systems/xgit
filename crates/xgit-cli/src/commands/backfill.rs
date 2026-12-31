//! `git backfill`: download missing objects in a partial clone.

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::date;
use xgit_core::error::message;
use xgit_core::list_filter;
use xgit_core::odb::Odb;
use xgit_core::pathspec::{self, Magic, ParseOptions, Pathspec};
use xgit_core::promisor::{self, BackfillOptions};
use xgit_core::refs::Refs;
use xgit_core::revwalk::Revision;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Id {
    MinBatchSize,
    Sparse,
    IncludeEdges,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git backfill [--min-batch-size=<n>] [--[no-]sparse] [--[no-]include-edges] [<revision-range>]"],
    options: &[
        Opt::new(Id::MinBatchSize, "", "min-batch-size", "Minimum number of objects to request at a time")
            .takes("n"),
        Opt::new(Id::Sparse, "", "sparse", "Restrict the missing objects to the current sparse-checkout"),
        Opt::new(Id::IncludeEdges, "", "include-edges", "Include blobs from boundary commits in the backfill"),
    ],
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: true },
};

fn unsigned(_name: &str, value: &OsStr) -> Result<u64> {
    let (number, rest) = xgit_core::number::strtoul(value.as_bytes(), xgit_core::number::Radix::Decimal);
    if rest.is_empty() && !value.is_empty() {
        return Ok(number);
    }
    Err(Error::Fatal(
        message([&"invalid unsigned integer value: '" as _, &value.as_bytes() as _, &"'" as _]),
    ))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let mut min_batch_size = 50_000u64;
    let mut sparse = None;
    let mut include_edges = true;
    for event in &parsed.events {
        match event.id {
            Id::MinBatchSize => {
                let value = event.value.as_ref().ok_or_else(|| Error::fatal("BUG: missing --min-batch-size value"))?;
                min_batch_size = unsigned("--min-batch-size", value)?;
            }
            Id::Sparse => sparse = Some(!event.negated),
            Id::IncludeEdges => include_edges = !event.negated,
        }
    }
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let mut revision = Revision::new(
        &odb,
        &repository,
        &context.environment,
        &directory,
        &refs,
        &repository.config,
    );
    let mut filter = None;
    let prefix = repository.prefix(&directory);
    let mut pathspec_words: Vec<Vec<u8>> = Vec::new();
    parse_revisions(
        &mut revision,
        &context.environment,
        &repository,
        &prefix,
        &mut filter,
        &parsed.arguments,
        &mut pathspec_words,
    )?;
    if !pathspec_words.is_empty() {
        let parse_options = ParseOptions {
            flags: pathspec::ParseFlags::default(),
            globals: pathspec::Global::from_environment(&context.environment)?,
            prefix: prefix.as_ref().map(|prefix| prefix.as_bytes()),
            work_tree: repository.work_tree.as_deref(),
            git_dir: Some(repository.git_dir.as_path()),
        };
        let words: Vec<&[u8]> = pathspec_words.iter().map(Vec::as_slice).collect();
        let pathspec = Pathspec::parse(&parse_options, Magic::NONE, &words)?;
        revision.set_prune_data(pathspec);
    }
    let sparse = match sparse {
        Some(sparse) => sparse,
        None => xgit_core::sparse::SparseSettings::from_config(&repository, &context.environment)?
            .apply_sparse_checkout,
    };
    let options = BackfillOptions { min_batch_size, sparse, include_edges, filter };
    promisor::backfill(&context.environment, &repository, &odb, &mut revision, &options)?;
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn parse_revisions(
    revision: &mut Revision<'_>,
    environment: &xgit_core::environment::Environment,
    repository: &xgit_core::repository::Repository,
    prefix: &Option<OsString>,
    filter: &mut Option<list_filter::FilterOptions>,
    words: &[OsString],
    pathspec: &mut Vec<Vec<u8>>,
) -> Result<()> {
    let mut index = 0usize;
    let mut after_dashdash = false;
    let mut end_of_options = false;
    let mut stdin_read = false;
    while index < words.len() {
        let word = words[index].as_bytes().to_vec();
        index += 1;
        if after_dashdash {
            pathspec.push(word);
            continue;
        }
        if word == b"--" {
            after_dashdash = true;
            continue;
        }
        if !end_of_options && word.len() > 1 && word[0] == b'-' {
            if word == b"--end-of-options" {
                end_of_options = true;
                continue;
            }
            if option(revision, environment, filter, words, &mut index, &word)? {
                continue;
            }
            if word == b"--stdin" {
                if stdin_read {
                    return Err(Error::fatal("--stdin given twice?"));
                }
                stdin_read = true;
                read_stdin(revision, filter, pathspec)?;
                continue;
            }
            return Err(Error::Fatal(
                message([&"unrecognized argument: " as _, &word as _]),
            ));
        }
        if revision.add_revision_arg(&word, 0)? {
            continue;
        }
        if word.first() == Some(&b'^') {
            return Err(Error::Fatal(message([&"bad revision '" as _, &word as _, &"'" as _])));
        }
        if exists_in_worktree(repository, prefix, &word) {
            pathspec.push(word);
            while index < words.len() {
                pathspec.push(words[index].as_bytes().to_vec());
                index += 1;
            }
            break;
        }
        return Err(Error::Fatal(message([
            &"ambiguous argument '" as _,
            &word as _,
            &"': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'" as _,
        ])));
    }
    Ok(())
}

fn exists_in_worktree(
    repository: &xgit_core::repository::Repository,
    prefix: &Option<OsString>,
    word: &[u8],
) -> bool {
    let Some(work_tree) = &repository.work_tree else { return false };
    let mut path = work_tree.clone();
    if let Some(prefix) = prefix {
        path.push(OsStr::from_bytes(prefix.as_bytes()));
    }
    path.push(OsStr::from_bytes(word));
    std::fs::metadata(path).is_ok()
}

fn read_stdin(
    revision: &mut Revision<'_>,
    filter: &mut Option<list_filter::FilterOptions>,
    pathspec: &mut Vec<Vec<u8>>,
) -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin()
        .read_to_end(&mut input)
        .map_err(|e| Error::fatal(format!("could not read from stdin: {e}")))?;
    let mut at = 0usize;
    let mut seen_dashdash = false;
    while at < input.len() {
        let end = input[at..].iter().position(|&byte| byte == b'\n').map_or(input.len(), |o| at + o);
        let line = input[at..end].strip_suffix(b"\r").unwrap_or(&input[at..end]).to_vec();
        at = end + 1;
        if line.is_empty() {
            break;
        }
        if seen_dashdash {
            pathspec.push(line);
            continue;
        }
        if line == b"--" {
            seen_dashdash = true;
            continue;
        }
        if line.len() > 1 && line[0] == b'-' {
            if line == b"--end-of-options" {
                continue;
            }
            if line == b"--all" {
                revision.add_all_refs(0)?;
                continue;
            }
            if !handle_filter(filter, &line)? {
                return Err(Error::Fatal(message([&"invalid option '" as _, &line as _, &"' in --stdin mode" as _])));
            }
            continue;
        }
        if !revision.add_revision_arg(&line, 0)? {
            return Err(Error::Fatal(message([&"bad revision '" as _, &line as _, &"'" as _])));
        }
    }
    Ok(())
}

fn handle_filter(filter: &mut Option<list_filter::FilterOptions>, word: &[u8]) -> Result<bool> {
    if word == b"--no-filter" {
        *filter = None;
        return Ok(true);
    }
    let Some(value) = word.strip_prefix(b"--filter=") else { return Ok(false) };
    list_filter::parse_filter(filter, value)?;
    Ok(true)
}

fn option(
    revision: &mut Revision<'_>,
    environment: &xgit_core::environment::Environment,
    filter: &mut Option<list_filter::FilterOptions>,
    words: &[OsString],
    index: &mut usize,
    word: &[u8],
) -> Result<bool> {
    if handle_filter(filter, word)? {
        return Ok(true);
    }
    let value_after = |index: &mut usize| -> Result<Vec<u8>> {
        let value = words
            .get(*index)
            .ok_or_else(|| Error::Fatal(message([&word as _, &" requires a value" as _])))?;
        *index += 1;
        Ok(value.as_bytes().to_vec())
    };
    if word == b"--all" {
        revision.add_all_refs(0)?;
        return Ok(true);
    }
    if word == b"--branches" {
        revision.add_branch_refs(None, 0)?;
        return Ok(true);
    }
    if let Some(pattern) = word.strip_prefix(b"--branches=") {
        revision.add_branch_refs(Some(pattern), 0)?;
        return Ok(true);
    }
    if word == b"--tags" {
        revision.add_tag_refs(None, 0)?;
        return Ok(true);
    }
    if let Some(pattern) = word.strip_prefix(b"--tags=") {
        revision.add_tag_refs(Some(pattern), 0)?;
        return Ok(true);
    }
    if word == b"--remotes" {
        revision.add_remote_refs(None, 0)?;
        return Ok(true);
    }
    if let Some(pattern) = word.strip_prefix(b"--remotes=") {
        revision.add_remote_refs(Some(pattern), 0)?;
        return Ok(true);
    }
    if let Some(pattern) = word.strip_prefix(b"--glob=") {
        revision.add_glob_refs(pattern, 0)?;
        return Ok(true);
    }
    if word == b"--objects" {
        let options = revision.options_mut();
        options.tag_objects = true;
        options.tree_objects = true;
        options.blob_objects = true;
        return Ok(true);
    }
    if word == b"--objects-edge" || word == b"--objects-edge-aggressive" {
        let options = revision.options_mut();
        options.tag_objects = true;
        options.tree_objects = true;
        options.blob_objects = true;
        options.edge_hint = true;
        options.edge_hint_aggressive = word == b"--objects-edge-aggressive";
        return Ok(true);
    }
    if word == b"--first-parent" {
        revision.options_mut().first_parent_only = true;
        return Ok(true);
    }
    for (name, kind) in [("since", 0u8), ("after", 0u8), ("until", 1u8), ("before", 1u8), ("since-as-filter", 2u8)] {
        let value = if word == format!("--{name}").as_bytes() {
            Some(value_after(index)?)
        } else if let Some(value) = word.strip_prefix(format!("--{name}=").as_bytes()) {
            Some(value.to_vec())
        } else {
            None
        };
        if let Some(value) = value {
            let now = date::now(environment);
            let time = date::approxidate(&value, now);
            match kind {
                0 => revision.options_mut().max_age = time,
                1 => revision.options_mut().min_age = time,
                _ => revision.options_mut().max_age_as_filter = time,
            }
            return Ok(true);
        }
    }
    if let Some(value) = word.strip_prefix(b"--max-age=") {
        let value = std::str::from_utf8(value).map_err(|_| Error::fatal("bad --max-age value"))?;
        revision.options_mut().max_age = value.parse().map_err(|_| Error::fatal("bad --max-age value"))?;
        return Ok(true);
    }
    if let Some(value) = word.strip_prefix(b"--min-age=") {
        let value = std::str::from_utf8(value).map_err(|_| Error::fatal("bad --min-age value"))?;
        revision.options_mut().min_age = value.parse().map_err(|_| Error::fatal("bad --min-age value"))?;
        return Ok(true);
    }
    if word == b"--follow" {
        return Err(Error::Fatal(message([&"'--follow' cannot be used with 'git backfill'" as _])));
    }
    if word == b"--diff-filter" || word.starts_with(b"--diff-filter=") {
        return Err(Error::Fatal(message([&"'--diff-filter' cannot be used with 'git backfill'" as _])));
    }
    if word == b"--diff-merges" || word.starts_with(b"--diff-merges=") {
        return Err(Error::Fatal(message([&"'--diff-merges' cannot be used with 'git backfill'" as _])));
    }
    if word.starts_with(b"-L") {
        return Err(Error::Fatal(message([&"'-L' cannot be used with 'git backfill'" as _])));
    }
    if word.starts_with(b"-S") {
        return Err(Error::Fatal(message([&"'-S' cannot be used with 'git backfill'" as _])));
    }
    if word.starts_with(b"-G") {
        return Err(Error::Fatal(message([&"'-G' cannot be used with 'git backfill'" as _])));
    }
    Ok(false)
}
