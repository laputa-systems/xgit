//! `git diff-tree`: compare the content and mode of blobs found via two tree objects.
//! Ported from upstream `builtin/diff-tree.c` with the revision pieces of `revision.c`.

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::attributes::{Attributes, Sources};
use xgit_core::commit_object::{Commit, Headers};
use xgit_core::convert::Precompose;
use xgit_core::index::Index;
use xgit_core::date;
use xgit_core::diff::{self, Options as DiffOptions};
use xgit_core::diffcore;
use xgit_core::log_tree::remerge;
use xgit_core::loose;
use xgit_core::object::ObjectKind;
use xgit_core::notes::{self, DisplayNotes, DisplayOptions, Notes};
use xgit_core::object_name::{Answer, Hint, ObjectNames};
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::pathspec::{self, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options;

const USAGE: &str = "\
git diff-tree [--stdin] [-m] [-s] [-v] [--no-commit-id] [--pretty]
              [-t] [-r] [-c | --cc] [--combined-all-paths] [--root] [--merge-base]
              [<common-diff-options>] <tree-ish> [<tree-ish>] [<path>...]

  -r            diff recursively
  -c            show combined diff for merge commits
  --cc          show combined diff for merge commits removing uninteresting hunks
  --combined-all-paths
                show name of file in all parents for combined diffs
  --root        include the initial commit as diff against /dev/null

common diff options:
  -z            output diff-raw with lines terminated with NUL.
  -p            output patch format.
  -u            synonym for -p.
  --patch-with-raw
                output both a patch and the diff-raw format.
  --stat        show diffstat instead of patch.
  --numstat     show numeric diffstat instead of patch.
  --patch-with-stat
                output a patch and prepend its diffstat.
  --name-only   show only names of changed files.
  --name-status show names and status of changed files.
  --full-index  show full object name on index lines.
  --abbrev=<n>  abbreviate object names in diff-tree header and diff-raw.
  -R            swap input file pairs.
  -B            detect complete rewrites.
  -M            detect renames.
  -C            detect copies.
  --find-copies-harder
                try unchanged files as candidate for copy detection.
  -l<n>         limit rename attempts up to <n> paths.
  -O<file>      reorder diffs according to the <file>.
  -S<string>    find filepair whose only one side contains the string.
  --pickaxe-all
                show all files diff when -S is used and hit is found.
  -a  --text    treat all files as text.
";

fn usage() -> Error {
    Error::Usage { text: format!("usage: {USAGE}").into_bytes(), requested: false }
}

fn unknown_option(option: &str) -> Error {
    Error::Usage {
        text: format!("error: unknown option `{option}'\nusage: {USAGE}").into_bytes(),
        requested: false,
    }
}

#[derive(Clone, Debug)]
struct Pending {
    oid: Oid,
    uninteresting: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MergeDiff {
    None,
    Separate,
    FirstParent,
    Combined,
    DenseCombined,
    Remerge,
}

#[derive(Clone, Debug)]
enum Pretty {
    Medium,
    Oneline,
    User { format: Vec<u8>, terminator: bool },
}

struct Cli {
    diff: DiffOptions,
    root: bool,
    no_commit_id: bool,
    verbose_header: bool,
    pretty: Option<Pretty>,
    stdin: bool,
    merge_base: bool,
    merge_diff: MergeDiff,
    combined_all_paths: bool,
    abbrev_commit: bool,
    always_show_header: bool,
    shown_one: bool,
    notes: DisplayOptions,
    show_notes: bool,
    show_notes_given: bool,
    show_notes_by_default: bool,
    pending: Vec<Pending>,
    paths: Vec<Vec<u8>>,
}

impl Cli {
    fn combine_merges(&self) -> bool {
        matches!(self.merge_diff, MergeDiff::Combined | MergeDiff::DenseCombined)
    }

    fn dense_combined(&self) -> bool {
        self.merge_diff == MergeDiff::DenseCombined
    }

    fn new() -> Self {
        Self {
            diff: DiffOptions::new(),
            root: false,
            no_commit_id: false,
            verbose_header: false,
            pretty: None,
            stdin: false,
            merge_base: false,
            merge_diff: MergeDiff::None,
            combined_all_paths: false,
            abbrev_commit: false,
            always_show_header: false,
            shown_one: false,
            notes: DisplayOptions::new(),
            show_notes: false,
            show_notes_given: false,
            show_notes_by_default: false,
            pending: Vec::new(),
            paths: Vec::new(),
        }
    }
}

fn get_commit_format(arg: &[u8]) -> Result<Pretty> {
    if let Some(rest) = arg.strip_prefix(b"format:") {
        return Ok(Pretty::User { format: rest.to_vec(), terminator: false });
    }
    if let Some(rest) = arg.strip_prefix(b"tformat:") {
        return Ok(Pretty::User { format: rest.to_vec(), terminator: true });
    }
    if arg.is_empty() || arg.contains(&b'%') {
        return Ok(Pretty::User { format: arg.to_vec(), terminator: true });
    }
    match arg {
        b"medium" | b"default" => Ok(Pretty::Medium),
        b"oneline" => Ok(Pretty::Oneline),
        _ => {
            let mut text = b"fatal: invalid --pretty format: ".to_vec();
            text.extend_from_slice(arg);
            Err(Error::Fatal(text))
        }
    }
}

fn resolve_one(
    names: &ObjectNames<'_>,
    text: &[u8],
) -> Result<Option<Oid>> {
    let options = xgit_core::object_name::Options { hint: Hint::Any, ..Default::default() };
    match names.resolve(text, &options)? {
        Answer::Found(named) => Ok(Some(named.oid)),
        _ => Ok(None),
    }
}

fn add_revision(cli: &mut Cli, names: &ObjectNames<'_>, arg: &[u8]) -> Result<bool> {
    if let Some(rest) = arg.strip_prefix(b"^")
        && !rest.is_empty()
        && !rest.starts_with(b"@")
        && !rest.starts_with(b"!")
        && !rest.starts_with(b"-")
    {
        if let Some(oid) = resolve_one(names, rest)? {
            cli.pending.push(Pending { oid, uninteresting: true });
            return Ok(true);
        }
        return Ok(false);
    }
    if let Some(at) = arg.windows(2).position(|window| window == b"..")
        && arg.get(at + 2) != Some(&b'.')
    {
        let left = if at == 0 { b"HEAD".as_slice() } else { &arg[..at] };
        let right_start = at + 2;
        let right_end = arg.len();
        let right = if right_start == right_end { b"HEAD".as_slice() } else { &arg[right_start..right_end] };
        let (Some(left_oid), Some(right_oid)) =
            (resolve_one(names, left)?, resolve_one(names, right)?)
        else {
            return Ok(false);
        };
        cli.pending.push(Pending { oid: left_oid, uninteresting: true });
        cli.pending.push(Pending { oid: right_oid, uninteresting: false });
        return Ok(true);
    }
    let Some(oid) = resolve_one(names, arg)? else { return Ok(false) };
    cli.pending.push(Pending { oid, uninteresting: false });
    Ok(true)
}

fn parse_args(
    cli: &mut Cli,
    arguments: &[OsString],
    names: &ObjectNames<'_>,
) -> Result<()> {
    let words: Vec<&[u8]> = arguments.iter().map(|arg| arg.as_bytes()).collect();
    let seen_dashdash = words.iter().any(|word| *word == b"--");
    let mut seen_end_of_options = false;
    let mut i = 0usize;
    while i < words.len() {
        let word = words[i];
        if word == b"--" {
            for path in &words[i + 1..] {
                cli.paths.push(path.to_vec());
            }
            break;
        }
        if !seen_end_of_options && word.len() > 1 && word[0] == b'-' {
            if options::end_of_options(word, &mut seen_end_of_options) {
                i += 1;
                continue;
            }
            if word.starts_with(b"--") {
                let (name, value) = match word.iter().position(|&b| b == b'=') {
                    Some(at) => (&word[..at], Some(&word[at + 1..])),
                    None => (word, None),
                };
                let name_str = std::str::from_utf8(name).unwrap_or("");
                match name_str {
                    "--stdin" => cli.stdin = true,
                    "--merge-base" => cli.merge_base = true,
                    "--root" => cli.root = true,
                    "--no-commit-id" => cli.no_commit_id = true,
                    "--always" => cli.always_show_header = true,
                    "--pretty" => {
                        cli.verbose_header = true;
                        cli.pretty = Some(match value {
                            Some(value) => get_commit_format(value)?,
                            None => Pretty::Medium,
                        });
                    }
                    "--format" => {
                        let Some(value) = value else {
                            return Err(unknown_option("--format"));
                        };
                        cli.verbose_header = true;
                        cli.pretty = Some(get_commit_format(value)?);
                    }
                    "--oneline" => {
                        cli.verbose_header = true;
                        cli.pretty = Some(Pretty::Oneline);
                        cli.abbrev_commit = true;
                    }
                    "--abbrev-commit" => cli.abbrev_commit = true,
                    "--no-abbrev-commit" => cli.abbrev_commit = false,
                    "--notes" => match value {
                        None => {
                            cli.notes.enable_default(&mut cli.show_notes);
                            cli.show_notes_given = true;
                        }
                        Some(reference) => {
                            cli.notes.enable_ref(&mut cli.show_notes, reference);
                            cli.show_notes_given = true;
                        }
                    },
                    "--show-notes" => match value {
                        None => {
                            cli.notes.enable_default(&mut cli.show_notes);
                            cli.show_notes_given = true;
                        }
                        Some(reference) => {
                            if cli.notes.use_default_notes < 0 {
                                cli.notes.use_default_notes = 1;
                            }
                            cli.notes.enable_ref(&mut cli.show_notes, reference);
                            cli.show_notes_given = true;
                        }
                    },
                    "--no-notes" => {
                        cli.notes.disable(&mut cli.show_notes);
                        cli.show_notes_given = true;
                    }
                    "--standard-notes" => {
                        cli.show_notes_given = true;
                        cli.notes.use_default_notes = 1;
                    }
                    "--no-standard-notes" => {
                        cli.notes.use_default_notes = 0;
                    }
                    "--show-notes-by-default" => cli.show_notes_by_default = true,
                    "--find-object" => {
                        let (spec, consumed_next) = match (value, words.get(i + 1).copied()) {
                            (Some(value), _) => (value, false),
                            (None, Some(next)) => (next, true),
                            (None, None) => {
                                return Err(Error::Failed {
                                    message: b"error: option `find-object' requires a value".to_vec(),
                                    status: 129,
                                });
                            }
                        };
                        let Some(oid) = resolve_one(names, spec)? else {
                            let mut text = b"error: unable to resolve '".to_vec();
                            text.extend_from_slice(spec);
                            text.extend_from_slice(b"'");
                            return Err(Error::Failed { message: text, status: 129 });
                        };
                        cli.diff.find_object = Some(oid);
                        cli.diff.recursive = true;
                        cli.diff.tree_in_recursive = true;
                        if consumed_next {
                            i += 1;
                        }
                    }
                    "--combined-all-paths" => cli.combined_all_paths = true,
                    "--cc" => {
                        cli.merge_diff = MergeDiff::DenseCombined;
                        cli.combined_all_paths = false;
                        cli.diff.remerge_diff = false;
                    }
                    "--dd" => {
                        cli.merge_diff = MergeDiff::FirstParent;
                        cli.combined_all_paths = false;
                        cli.diff.remerge_diff = false;
                    }
                    "--no-diff-merges" => {
                        cli.merge_diff = MergeDiff::None;
                        cli.combined_all_paths = false;
                        cli.diff.remerge_diff = false;
                    }
                    "--remerge-diff" => {
                        cli.merge_diff = MergeDiff::Remerge;
                        cli.combined_all_paths = false;
                        cli.diff.remerge_diff = true;
                    }
                    "--diff-merges" => {
                        let Some(value) = value else {
                            return Err(unknown_option("--diff-merges"));
                        };
                        cli.merge_diff = match value {
                            b"off" | b"none" => MergeDiff::None,
                            b"separate" => MergeDiff::Separate,
                            b"1" | b"first-parent" => MergeDiff::FirstParent,
                            b"c" | b"combined" => MergeDiff::Combined,
                            b"cc" | b"dense-combined" => MergeDiff::DenseCombined,
                            b"m" | b"on" => MergeDiff::Separate,
                            b"r" | b"remerge" => MergeDiff::Remerge,
                            other => {
                                let mut text = b"fatal: invalid value for '--diff-merges': '"
                                    .to_vec();
                                text.extend_from_slice(other);
                                text.extend_from_slice(b"'");
                                return Err(Error::Fatal(text));
                            }
                        };
                        cli.combined_all_paths = false;
                        cli.diff.remerge_diff = cli.merge_diff == MergeDiff::Remerge;
                    }
                    // diff-tree never advances graph state, so --graph draws no rows.
                    "--graph" | "--no-graph" => {}
                    "--all" | "--branches" | "--tags" | "--remotes" | "--decorate" => {
                        return Err(Error::unsupported(format!("diff-tree {name_str}")));
                    }
                    _ => {
                        let next = words.get(i + 1).copied();
                        match diff::options::parse_long(
                            &mut cli.diff,
                            &name[2..],
                            value,
                            next,
                        )? {
                            Some(consumed_next) => {
                                if consumed_next {
                                    i += 1;
                                }
                            }
                            None => return Err(unknown_option(name_str)),
                        }
                    }
                }
                i += 1;
                continue;
            }
            let bundle = &word[1..];
            let mut at = 0usize;
            while at < bundle.len() {
                let ch = bundle[at] as char;
                let rest = &bundle[at + 1..];
                match ch {
                    'r' => {
                        cli.diff.recursive = true;
                        at += 1;
                    }
                    't' => {
                        cli.diff.recursive = true;
                        cli.diff.tree_in_recursive = true;
                        at += 1;
                    }
                    'm' => {
                        cli.merge_diff = MergeDiff::Separate;
                        cli.combined_all_paths = false;
                        cli.diff.remerge_diff = false;
                        at += 1;
                    }
                    'c' => {
                        cli.merge_diff = MergeDiff::Combined;
                        cli.combined_all_paths = false;
                        cli.diff.remerge_diff = false;
                        at += 1;
                    }
                    'v' => {
                        cli.verbose_header = true;
                        at += 1;
                    }
                    'h' => {
                        return Err(Error::Usage {
                            text: format!("usage: {USAGE}").into_bytes(),
                            requested: true,
                        });
                    }
                    _ => {
                        let next = words.get(i + 1).copied();
                        match diff::options::parse_short(&mut cli.diff, ch, rest, next)? {
                            Some(diff::options::ShortOutcome::Consumed {
                                took_rest,
                                consumed_next,
                            }) => {
                                if consumed_next {
                                    i += 1;
                                }
                                if took_rest || consumed_next {
                                    break;
                                }
                                at += 1;
                            }
                            None => return Err(unknown_option(&format!("-{ch}"))),
                        }
                    }
                }
            }
            i += 1;
            continue;
        }
        if add_revision(cli, names, word)? {
            i += 1;
            continue;
        }
        if seen_dashdash {
            return Err(Error::Fatal([b"bad revision '".as_slice(), word, b"'"].concat()));
        }
        if word.first() == Some(&b'-') {
            return Err(options::option_must_precede(word));
        }
        for path in &words[i..] {
            cli.paths.push(path.to_vec());
        }
        break;
    }
    Ok(())
}

struct CommitData {
    oid: Oid,
    commit: Commit,
}

struct Runner<'a> {
    cli: &'a mut Cli,
    odb: &'a Odb,
    notes: Option<&'a Notes<'a>>,
    display_notes: Option<DisplayNotes>,
    output_encoding: Option<Vec<u8>>,
    repository: &'a Repository,
    attributes: Attributes,
    index: Index,
    hash: xgit_core::oid::HashKind,
    max_depth: i64,
    quote_path: bool,
    ellipsis: bool,
    environment: &'a xgit_core::environment::Environment,
    directory: &'a std::path::Path,
    refs: &'a Refs,
    now: i64,
}

impl<'a> Runner<'a> {
    fn build_pairs(
        &mut self,
        old_tree: Option<Oid>,
        new_tree: Option<Oid>,
    ) -> Result<Vec<diff::FilePair>> {
        let mut pairs = Vec::new();
        diff::diff_trees(
            self.odb,
            &mut pairs,
            old_tree,
            new_tree,
            b"",
            &mut self.cli.diff,
            self.max_depth,
        )?;
        diffcore::standard(&mut self.cli.diff, &mut pairs, self.odb)?;
        Ok(pairs)
    }

    fn flush_pairs(&mut self, pairs: &[diff::FilePair], out: &mut Vec<u8>) -> Result<()> {
        let sources = Sources {
            repository: Some(self.repository),
            odb: Some(self.odb),
            index: Some(&self.index),
        };
        let env = diff::DiffEnv {
            odb: self.odb,
            config: &self.repository.config,
            attributes: Some(&self.attributes),
            sources,
            quote_path: self.quote_path,
            ellipsis: self.ellipsis,
        };
        diff::flush(&mut self.cli.diff, pairs, &env, out)
    }

    fn read_commit(&self, oid: &Oid) -> Result<Option<CommitData>> {
        let Some((peeled, object)) = self.odb.read_peeled(oid, ObjectKind::Commit)? else {
            return Ok(None);
        };
        let commit = Commit::parse(&object.data, self.hash)?;
        Ok(Some(CommitData { oid: peeled, commit }))
    }

    fn commit_tree(&self, oid: &Oid) -> Result<Option<Oid>> {
        let Some((peeled, object)) = self.odb.read_peeled(oid, ObjectKind::Commit)? else {
            return Ok(None);
        };
        let headers = Headers::parse(&peeled, &object.data)?;
        Ok(Some(headers.tree))
    }

    fn abbrev_oid(&self, oid: &Oid, len: usize) -> Result<Vec<u8>> {
        let full = oid.to_string().into_bytes();
        if len == 0 {
            return Ok(full);
        }
        let digits = self.odb.unique_digits(oid, len)?;
        Ok(full[..digits.min(full.len())].to_vec())
    }

    fn show_commit_header(
        &mut self,
        commit: &CommitData,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        self.show_commit_header_from(commit, None, out)
    }

    fn show_commit_header_from(
        &mut self,
        commit: &CommitData,
        from: Option<&Oid>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        self.show_commit_header_with(commit, from, out, true)
    }

    fn show_commit_header_with(
        &mut self,
        commit: &CommitData,
        from: Option<&Oid>,
        out: &mut Vec<u8>,
        log_flush: bool,
    ) -> Result<()> {
        if self.cli.no_commit_id {
            return Ok(());
        }
        let abbrev_len = if self.cli.abbrev_commit { self.cli.diff.abbrev } else { self.hash.hex_len() };
        let oid_text = if self.cli.abbrev_commit && self.cli.diff.abbrev != 0 {
            self.abbrev_oid(&commit.oid, abbrev_len)?
        } else {
            commit.oid.to_string().into_bytes()
        };
        if !self.cli.verbose_header {
            out.extend_from_slice(&oid_text);
            out.push(self.cli.diff.line_termination);
            return Ok(());
        }
        let pretty = self.cli.pretty.clone().unwrap_or(Pretty::Medium);
        let use_terminator = match &pretty {
            Pretty::Oneline => true,
            Pretty::User { terminator, .. } => *terminator,
            Pretty::Medium => false,
        };
        if self.cli.shown_one && !use_terminator {
            out.push(self.cli.diff.line_termination);
        }
        self.cli.shown_one = true;
        match pretty {
            Pretty::Oneline => {
                out.extend_from_slice(&oid_text);
                if let Some(parent) = from {
                    out.extend_from_slice(b" (from ");
                    out.extend_from_slice(&self.abbrev_oid(parent, abbrev_len)?);
                    out.push(b')');
                }
                out.push(b' ');
                out.extend_from_slice(subject_of(&commit.commit.message));
                if let (Some(display), Some(notes)) = (self.display_notes.as_mut(), self.notes) {
                    display.format(
                        notes,
                        &commit.oid,
                        out,
                        self.output_encoding.as_deref(),
                        false,
                    )?;
                }
                out.push(self.cli.diff.line_termination);
            }
            Pretty::Medium => {
                out.extend_from_slice(b"commit ");
                out.extend_from_slice(&oid_text);
                if let Some(parent) = from {
                    out.extend_from_slice(b" (from ");
                    out.extend_from_slice(&self.abbrev_oid(parent, abbrev_len)?);
                    out.push(b')');
                }
                out.push(b'\n');
                if commit.commit.parents.len() > 1 {
                    out.extend_from_slice(b"Merge:");
                    for parent in &commit.commit.parents {
                        out.push(b' ');
                        if self.cli.diff.abbrev == 0 {
                            out.extend_from_slice(parent.to_string().as_bytes());
                        } else {
                            let digits = self.abbrev_oid(parent, self.cli.diff.abbrev)?;
                            out.extend_from_slice(&digits);
                        }
                    }
                    out.push(b'\n');
                }
                let author = author_name(&commit.commit.author);
                out.extend_from_slice(b"Author: ");
                out.extend_from_slice(author);
                out.push(b'\n');
                out.extend_from_slice(b"Date:   ");
                out.extend_from_slice(&author_date(&commit.commit.author)?);
                out.push(b'\n');
                out.push(b'\n');
                append_indented_message(&commit.commit.message, out);
                if let (Some(display), Some(notes)) = (self.display_notes.as_mut(), self.notes) {
                    display.format(
                        notes,
                        &commit.oid,
                        out,
                        self.output_encoding.as_deref(),
                        false,
                    )?;
                }
            }
            Pretty::User { format, terminator } => {
                let note = match (self.display_notes.as_mut(), self.notes) {
                    (Some(display), Some(notes)) => {
                        let mut buffer = Vec::new();
                        display.format(
                            notes,
                            &commit.oid,
                            &mut buffer,
                            self.output_encoding.as_deref(),
                            true,
                        )?;
                        Some(buffer)
                    }
                    _ => None,
                };
                expand_user_format(
                    &format,
                    commit,
                    note.as_deref(),
                    &abbrev_len_value(self.cli.abbrev_commit, self.cli.diff.abbrev, self.hash),
                    out,
                )?;
                if terminator {
                    out.push(b'\n');
                }
            }
        }
        if log_flush
            && self.cli.verbose_header
            && !matches!(self.cli.pretty, Some(Pretty::Oneline))
            && self.cli.diff.output_format & !diff::DIFF_FORMAT_NO_OUTPUT != 0
        {
            out.extend_from_slice(&self.cli.diff.line_prefix);
            if self.cli.diff.output_format & (diff::DIFF_FORMAT_DIFFSTAT | diff::DIFF_FORMAT_PATCH)
                == (diff::DIFF_FORMAT_DIFFSTAT | diff::DIFF_FORMAT_PATCH)
            {
                out.extend_from_slice(b"---");
            }
            out.push(b'\n');
        }
        Ok(())
    }

    fn diff_remerge(
        &mut self,
        commit: &CommitData,
        parents: &[Oid],
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if parents.len() > 2 {
            self.show_commit_header_with(commit, None, out, false)?;
            out.extend_from_slice(b"diff: warning: Skipping remerge-diff for octopus merges.\n");
            return Ok(());
        }
        let odb = self.odb;
        let repository = self.repository;
        let environment = self.environment;
        let directory = self.directory;
        let refs = self.refs;
        let now = self.now;
        let config = &repository.config;
        let writer = loose::Writer::open(odb, config, environment)?;
        writer.begin_transaction()?;
        let saved = self.cli.diff.additional_path_headers.take();
        let outcome = (|| -> Result<()> {
            let names = ObjectNames::new(repository, environment, directory, refs, odb);
            let request = remerge::Request {
                repository,
                environment,
                directory,
                odb,
                names: &names,
                config,
                refs,
                now,
            };
            let result = remerge::remerge(&request, parents, &self.cli.diff.pathspec)?;
            self.cli.diff.additional_path_headers = result.headers;
            let pairs = self.build_pairs(Some(result.tree), Some(commit.commit.tree))?;
            let show = !pairs.is_empty() || self.cli.diff.include_conflict_headers();
            if show {
                self.show_commit_header_with(commit, None, out, false)?;
                self.flush_pairs(&pairs, out)?;
            }
            Ok(())
        })();
        self.cli.diff.additional_path_headers = saved;
        writer.abort_transaction();
        outcome
    }

    fn diff_single_commit(&mut self, oid: Oid, out: &mut Vec<u8>) -> Result<()> {
        let Some(commit) = self.read_commit(&oid)? else { return Ok(()) };
        let tree = commit.commit.tree;
        let parents = commit.commit.parents.clone();
        match parents.len() {
            0 => {
                if !self.cli.root {
                    return Ok(());
                }
                let pairs = self.build_pairs(None, Some(tree))?;
                if pairs.is_empty() {
                    return Ok(());
                }
                self.show_commit_header(&commit, out)?;
                self.flush_pairs(&pairs, out)?;
            }
            1 => {
                let Some(parent_tree) = self.commit_tree(&parents[0])? else { return Ok(()) };
                let pairs = self.build_pairs(Some(parent_tree), Some(tree))?;
                if pairs.is_empty() {
                    return Ok(());
                }
                self.show_commit_header(&commit, out)?;
                self.flush_pairs(&pairs, out)?;
            }
            _ => {
                if self.cli.merge_diff == MergeDiff::Remerge {
                    self.diff_remerge(&commit, &parents, out)?;
                    return Ok(());
                }
                if self.cli.combine_merges() {
                    self.diff_combined(&commit, &parents, tree, out)?;
                    return Ok(());
                }
                if matches!(self.cli.merge_diff, MergeDiff::Separate | MergeDiff::FirstParent) {
                    let first_parent_only = self.cli.merge_diff == MergeDiff::FirstParent;
                    for parent in &parents {
                        let Some(parent_tree) = self.commit_tree(parent)? else { continue };
                        let pairs = self.build_pairs(Some(parent_tree), Some(tree))?;
                        if !pairs.is_empty() {
                            let shown =
                                (!first_parent_only).then_some(parent);
                            self.show_commit_header_from(&commit, shown, out)?;
                            self.flush_pairs(&pairs, out)?;
                        }
                        if first_parent_only {
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Upstream `diff_tree_combined` over the parents of one merge commit.
    fn diff_combined(
        &mut self,
        commit: &CommitData,
        parents: &[Oid],
        tree: Oid,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let num_parent = parents.len();
        if num_parent == 0 {
            return Ok(());
        }
        if self.cli.diff.pickaxe.is_some() {
            return Err(Error::fatal(
                "combined diff and '--ignore-matching-lines' cannot be used together",
            ));
        }
        self.show_commit_header_with(commit, None, out, false)?;
        if self.cli.verbose_header
            && self.cli.diff.output_format != 0
            && self.cli.diff.output_format != diff::DIFF_FORMAT_NO_OUTPUT
            && !commit_format_is_empty(self.cli)
        {
            out.extend_from_slice(&self.cli.diff.line_prefix);
            out.push(self.cli.diff.line_termination);
        }
        let output_format = self.cli.diff.output_format;
        let recursive = self.cli.diff.recursive;
        self.cli.diff.recursive = true;
        // Upstream `diff_tree_combined` intersects the multitree paths and filters them with
        // `combined_objfind`, unless another diffcore transformation forces a per-parent scan.
        let generic_pathscan = diff::combine::needs_generic_pathscan(&self.cli.diff);
        let find_object = self.cli.diff.find_object;
        let combined_objfind = find_object.filter(|_| !generic_pathscan);
        if combined_objfind.is_some() {
            self.cli.diff.find_object = None;
        }
        let mut paths: Vec<diff::combine::CombinedPath> = Vec::new();
        for (index, parent) in parents.iter().enumerate() {
            let Some(parent_tree) = self.commit_tree(parent)? else { continue };
            let stat_opt = output_format & diff::STAT_FORMAT_MASK;
            if index == 0 && stat_opt != 0 {
                self.cli.diff.output_format = stat_opt;
            } else {
                self.cli.diff.output_format = diff::DIFF_FORMAT_NO_OUTPUT;
            }
            let pairs = self.build_pairs(Some(parent_tree), Some(tree))?;
            diff::combine::intersect_paths(
                &mut paths,
                &pairs,
                index,
                num_parent,
                self.cli.combined_all_paths,
                self.hash,
            );
            self.flush_pairs(&pairs, out)?;
        }
        self.cli.diff.output_format = output_format;
        self.cli.diff.recursive = recursive;
        self.cli.diff.find_object = find_object;
        if let Some(object) = combined_objfind {
            paths = diff::combine::objfind_paths(paths, &object);
        }
        if paths.is_empty() {
            return Ok(());
        }
        let mut needsep = false;
        if output_format & (diff::DIFF_FORMAT_RAW | diff::DIFF_FORMAT_NAME | diff::DIFF_FORMAT_NAME_STATUS)
            != 0
        {
            let env = self.env();
            let options: &diff::Options = &self.cli.diff;
            diff::combine::show_raw(
                &paths,
                options,
                &env,
                self.cli.combined_all_paths,
                out,
            )?;
            needsep = true;
        } else if output_format & diff::STAT_FORMAT_MASK != 0 {
            needsep = true;
        }
        if output_format & diff::DIFF_FORMAT_PATCH != 0 {
            if needsep {
                out.extend_from_slice(&self.cli.diff.line_prefix);
                out.push(self.cli.diff.line_termination);
            }
            let env = self.env();
            let options: &diff::Options = &self.cli.diff;
            diff::combine::show_patch(
                &paths,
                options,
                &env,
                self.cli.dense_combined(),
                self.cli.combined_all_paths,
                out,
            )?;
        }
        Ok(())
    }

    fn env(&self) -> diff::DiffEnv<'_> {
        let sources = Sources {
            repository: Some(self.repository),
            odb: Some(self.odb),
            index: Some(&self.index),
        };
        diff::DiffEnv {
            odb: self.odb,
            config: &self.repository.config,
            attributes: Some(&self.attributes),
            sources,
            quote_path: self.quote_path,
            ellipsis: self.ellipsis,
        }
    }
}

fn subject_of(message: &[u8]) -> &[u8] {
    let end = message.iter().position(|&byte| byte == b'\n').unwrap_or(message.len());
    &message[..end]
}

fn author_name(author: &[u8]) -> &[u8] {
    match author.iter().rposition(|&byte| byte == b'>') {
        Some(end) => &author[..=end],
        None => author,
    }
}

fn author_date(author: &[u8]) -> Result<Vec<u8>> {
    let Some(gt) = author.iter().rposition(|&byte| byte == b'>') else {
        return Ok(Vec::new());
    };
    let rest = &author[gt + 1..];
    let rest = rest.strip_prefix(b" ").unwrap_or(rest);
    let mut parts = rest.splitn(2, |&byte| byte == b' ');
    let timestamp = parts
        .next()
        .and_then(|text| std::str::from_utf8(text).ok())
        .and_then(|text| text.parse::<i64>().ok())
        .unwrap_or(0);
    let tz_text = parts.next().unwrap_or(b"+0000");
    let tz_sign = if tz_text.first() == Some(&b'-') { -1 } else { 1 };
    let digits: Vec<u8> = tz_text.iter().copied().filter(u8::is_ascii_digit).collect();
    let tz_number: i32 = std::str::from_utf8(&digits)
        .ok()
        .and_then(|text| text.parse::<i32>().ok())
        .unwrap_or(0)
        * tz_sign;
    let mode = date::DateMode::from_type(date::DateModeType::Normal);
    date::show_date(timestamp, tz_number, &mode, 0)
}

fn append_indented_message(message: &[u8], out: &mut Vec<u8>) {
    for line in message.split_inclusive(|&byte| byte == b'\n') {
        let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
        if trimmed.is_empty() {
            out.push(b'\n');
        } else {
            out.extend_from_slice(b"    ");
            out.extend_from_slice(trimmed);
            out.push(b'\n');
        }
    }
}

fn abbrev_len_value(abbrev_commit: bool, abbrev: usize, hash: xgit_core::oid::HashKind) -> usize {
    if abbrev_commit && abbrev != 0 { abbrev } else { hash.hex_len() }
}

fn expand_user_format(
    format: &[u8],
    commit: &CommitData,
    note: Option<&[u8]>,
    abbrev_len: &usize,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut at = 0usize;
    while at < format.len() {
        if format[at] != b'%' {
            out.push(format[at]);
            at += 1;
            continue;
        }
        at += 1;
        if at >= format.len() {
            out.push(b'%');
            break;
        }
        let ch = format[at];
        at += 1;
        match ch {
            b'%' => out.push(b'%'),
            b's' => out.extend_from_slice(subject_of(&commit.commit.message)),
            b'N' => {
                if let Some(note) = note {
                    out.extend_from_slice(note);
                }
            }
            b'H' => out.extend_from_slice(commit.oid.to_string().as_bytes()),
            b'h' => {
                let full = commit.oid.to_string();
                let digits = (*abbrev_len).min(full.len());
                out.extend_from_slice(&full.as_bytes()[..digits]);
            }
            _ => {
                out.push(b'%');
                out.push(ch);
            }
        }
    }
    Ok(())
}

/// Upstream `userformat_find_requirements` for the notes placeholder.
fn format_wants_notes(format: &[u8]) -> bool {
    let mut at = 0usize;
    while at < format.len() {
        if format[at] != b'%' {
            at += 1;
            continue;
        }
        at += 1;
        if format.get(at) == Some(&b'%') {
            at += 1;
            continue;
        }
        if matches!(format.get(at), Some(b'+' | b'-' | b' ')) {
            at += 1;
        }
        if format.get(at) == Some(&b'N') {
            return true;
        }
    }
    false
}

fn commit_format_is_empty(cli: &Cli) -> bool {
    matches!(&cli.pretty, Some(Pretty::User { format, .. }) if format.is_empty())
}

fn is_space_byte(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn parse_parent_list(rest: &[u8], hash: xgit_core::oid::HashKind, odb: &Odb) -> Vec<Oid> {
    let mut parents = Vec::new();
    if rest.first().is_some_and(|&byte| is_space_byte(byte)) {
        let mut tail = &rest[1..];
        loop {
            if tail.len() < hash.hex_len() {
                break;
            }
            let Some(parent) = Oid::from_hex(hash, &tail[..hash.hex_len()]) else { break };
            if let Ok(Some(object)) = odb.read(&parent) {
                if object.kind == ObjectKind::Commit {
                    parents.push(parent);
                }
            } else if let Ok(None) = odb.read(&parent) {
            }
            tail = &tail[hash.hex_len()..];
            if tail.first().is_some_and(|&byte| is_space_byte(byte)) {
                tail = &tail[1..];
            } else {
                break;
            }
        }
    }
    parents
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1
        && matches!(arguments[0].as_bytes(), b"-h" | b"--help-all")
    {
        let mut text = b"usage: ".to_vec();
        text.extend_from_slice(USAGE.as_bytes());
        text.push(b'\n');
        context.write(&text)?;
        return Ok(0);
    }
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let arguments = precompose.arguments(arguments);
    let work_tree = repository.work_tree.as_deref().map(|path| precompose.path(path));
    let directory = context.directory()?.to_owned();
    let prefix = repository.prefix(&directory).map(|prefix| precompose.os_str(&prefix));
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let names = ObjectNames::new(&repository, &context.environment, &directory, &refs, &odb);
    let mut cli = Cli::new();
    cli.diff.read_basic_config(&repository.config)?;
    cli.diff.set_runtime(&context.environment, &repository, odb.notices())?;
    parse_args(&mut cli, &arguments, &names)?;
    if cli.diff.output_format == 0 {
        cli.diff.output_format = if cli.dense_combined() {
            diff::DIFF_FORMAT_PATCH
        } else {
            diff::DIFF_FORMAT_RAW
        };
    }
    if !cli.show_notes_given && cli.show_notes_by_default {
        cli.notes.enable_default(&mut cli.show_notes);
        cli.show_notes_given = true;
    }
    if !cli.show_notes_given
        && let Some(Pretty::User { format, .. }) = &cli.pretty
        && format_wants_notes(format)
    {
        cli.show_notes = true;
    }
    let environment = context.environment.clone();
    let notes = if cli.show_notes {
        Some(Notes::new(&repository, &environment, &refs, &odb, &directory)?)
    } else {
        None
    };
    let display_notes = match notes.as_ref() {
        Some(notes) => Some(notes::load_display_notes(notes, Some(&cli.notes))?),
        None => None,
    };
    let output_encoding = if display_notes.is_some() {
        match repository.config.string("i18n.logoutputencoding")? {
            Some(value) => Some(value.to_vec()),
            None => repository.config.string("i18n.commitencoding")?.map(|value| value.to_vec()),
        }
    } else {
        None
    };
    if cli.combined_all_paths && !cli.combine_merges() {
        return Err(Error::fatal("--combined-all-paths makes no sense without -c or --cc"));
    }
    if cli.stdin && cli.merge_base {
        return Err(Error::fatal("options '--stdin' and '--merge-base' cannot be used together"));
    }
    if cli.merge_base && cli.pending.len() != 2 {
        return Err(Error::fatal("--merge-base only works with two commits"));
    }
    let merge_base_commit = if cli.merge_base {
        if cli.pending.iter().any(|pending| pending.uninteresting) {
            return Err(Error::fatal("--merge-base does not work with ranges"));
        }
        let mut commits = Vec::new();
        for pending in &cli.pending {
            match names.peel_to_commit(&pending.oid)? {
                Some(commit) => commits.push(commit),
                None => {
                    let kind = match odb.read(&pending.oid)? {
                        Some(object) => object.kind.name().to_owned(),
                        None => "unknown".to_owned(),
                    };
                    return Err(Error::Fatal(
                        format!("object {} is a {}, not a commit", pending.oid, kind)
                            .into_bytes(),
                    ));
                }
            }
        }
        let bases = names.merge_bases(&commits[0], &commits[1])?;
        if bases.is_empty() {
            return Err(Error::fatal("no merge base found"));
        }
        if bases.len() > 1 {
            return Err(Error::fatal("multiple merge bases found"));
        }
        Some(bases[0])
    } else {
        None
    };
    cli.diff.rotate_to_strict = true;
    if !cli.paths.is_empty() {
        let byte_args: Vec<&[u8]> = cli.paths.iter().map(Vec::as_slice).collect();
        let globals = pathspec::Global::from_environment(&context.environment)?;
        let prefix_bytes = prefix.as_ref().map(|value| value.as_bytes().to_vec());
        let parse_options = ParseOptions {
            flags: ParseFlags::default(),
            globals,
            prefix: prefix_bytes.as_deref(),
            work_tree: work_tree.as_deref(),
            git_dir: Some(repository.git_dir.as_path()),
        };
        cli.diff.pathspec = Pathspec::parse(&parse_options, Magic::NONE, &byte_args)?;
    }
    cli.diff.finalize(repository.format.hash, &repository.config)?;
    let max_depth = repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH);
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let ellipsis = context
        .environment
        .get("GIT_PRINT_SHA1_ELLIPSIS")
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"yes"));

    let mut attributes = Attributes::load(
        &context.environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    if repository.work_tree.is_none() && !repository.config.flag("core.bare")?.unwrap_or(false) {
        attributes.set_direction(xgit_core::attributes::Direction::Index);
    }
    let index_path = Index::path(&repository, &context.environment, &directory);
    let index = Index::read(&index_path, repository.format.hash, odb.notices())?;
    let now = date::now(&environment);
    let mut runner = Runner {
        cli: &mut cli,
        odb: &odb,
        notes: notes.as_ref(),
        display_notes,
        output_encoding,
        repository: &repository,
        attributes,
        index,
        hash: repository.format.hash,
        max_depth,
        quote_path,
        ellipsis,
        environment: &environment,
        directory: &directory,
        refs: &refs,
        now,
    };
    let mut out = Vec::new();
    let read_stdin = runner.cli.stdin;
    if read_stdin {
        runner.cli.diff.rotate_to_strict = false;
    }
    match runner.cli.pending.len() {
        0 => {
            if !read_stdin {
                return Err(usage());
            }
        }
        1 => {
            let oid = runner.cli.pending[0].oid;
            runner.diff_single_commit(oid, &mut out)?;
        }
        2 => {
            let mut first = runner.cli.pending[0].oid;
            let mut second = runner.cli.pending[1].oid;
            let second_uninteresting = runner.cli.pending[1].uninteresting;
            if !runner.cli.merge_base && second_uninteresting {
                std::mem::swap(&mut first, &mut second);
            }
            if let Some(base) = merge_base_commit {
                first = base;
            }
            let pairs = runner.build_pairs(Some(first), Some(second))?;
            if !pairs.is_empty() {
                runner.flush_pairs(&pairs, &mut out)?;
            }
        }
        _ => {}
    }
    if !out.is_empty() {
        context.write(&out)?;
        out.clear();
    }
    if read_stdin {
        let stdin = std::io::stdin();
        let mut reader = BufReader::new(stdin.lock());
        let hash = runner.hash;
        loop {
            let mut line = Vec::new();
            let read = reader.read_until(b'\n', &mut line);
            match read {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) => {
                    return Err(Error::fatal(format!(
                        "cannot read from standard input: {}",
                        xgit_core::error::errno_text(&error)
                    )));
                }
            }
            let has_hex = line.len() >= hash.hex_len()
                && Oid::from_hex(hash, &line[..hash.hex_len()]).is_some();
            if !has_hex {
                context.write(&line)?;
                let _ = context.out.flush();
                continue;
            }
            if !line.ends_with(b"\n") {
                continue;
            }
            let Some(oid) = Oid::from_hex(hash, &line[..hash.hex_len()]) else { continue };
            let content = &line[..line.len() - 1];
            let rest = &content[hash.hex_len()..];
            let Some(object) = odb.read(&oid)? else { continue };
            let mut line_out = Vec::new();
            match object.kind {
                ObjectKind::Commit => {
                    let commit = Commit::parse(&object.data, hash)?;
                    let parents = parse_parent_list(rest, hash, &odb);
                    let fake = rest.first().is_some_and(|&byte| is_space_byte(byte));
                    let commit_data = CommitData {
                        oid,
                        commit: Commit { parents: if fake { parents } else { commit.parents.clone() }, ..commit },
                    };
                    let tree = commit_data.commit.tree;
                    let parents = commit_data.commit.parents.clone();
                    match parents.len() {
                        0 => {
                            if runner.cli.root {
                                let pairs = runner.build_pairs(None, Some(tree))?;
                                if !pairs.is_empty() {
                                    runner.show_commit_header(&commit_data, &mut line_out)?;
                                    runner.flush_pairs(&pairs, &mut line_out)?;
                                }
                            }
                        }
                        1 => {
                            if let Some(parent_tree) = runner.commit_tree(&parents[0])? {
                                let pairs = runner.build_pairs(Some(parent_tree), Some(tree))?;
                                if !pairs.is_empty() {
                                    runner.show_commit_header(&commit_data, &mut line_out)?;
                                    runner.flush_pairs(&pairs, &mut line_out)?;
                                }
                            }
                        }
                        _ => {
                            if runner.cli.merge_diff == MergeDiff::Remerge {
                                runner.diff_remerge(&commit_data, &parents, &mut line_out)?;
                            } else if runner.cli.combine_merges() {
                                runner.diff_combined(&commit_data, &parents, tree, &mut line_out)?;
                            } else if matches!(
                                runner.cli.merge_diff,
                                MergeDiff::Separate | MergeDiff::FirstParent
                            ) {
                                let first_parent_only =
                                    runner.cli.merge_diff == MergeDiff::FirstParent;
                                for parent in &parents {
                                    let Some(parent_tree) = runner.commit_tree(parent)? else {
                                        continue;
                                    };
                                    let pairs = runner.build_pairs(Some(parent_tree), Some(tree))?;
                                    if !pairs.is_empty() {
                                        let shown = (!first_parent_only).then_some(parent);
                                        runner.show_commit_header_from(
                                            &commit_data,
                                            shown,
                                            &mut line_out,
                                        )?;
                                        runner.flush_pairs(&pairs, &mut line_out)?;
                                    }
                                    if first_parent_only {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                ObjectKind::Tree => {
                    let mut tail = rest;
                    let Some(first) = tail.first().copied() else { continue };
                    if !is_space_byte(first) {
                        return Err(Error::failed("Need exactly two trees, separated by a space"));
                    }
                    tail = &tail[1..];
                    if tail.len() != hash.hex_len() {
                        return Err(Error::failed("Need exactly two trees, separated by a space"));
                    }
                    let Some(second) = Oid::from_hex(hash, tail) else {
                        return Err(Error::failed("Need exactly two trees, separated by a space"));
                    };
                    if runner.odb.read(&second)?.is_none_or(|obj| obj.kind != ObjectKind::Tree) {
                        continue;
                    }
                    line_out.extend_from_slice(oid.to_string().as_bytes());
                    line_out.push(b' ');
                    line_out.extend_from_slice(second.to_string().as_bytes());
                    line_out.push(b'\n');
                    let pairs = runner.build_pairs(Some(oid), Some(second))?;
                    if !pairs.is_empty() {
                        runner.flush_pairs(&pairs, &mut line_out)?;
                    }
                }
                other => {
                    let mut text = b"error: Object ".to_vec();
                    text.extend_from_slice(oid.to_string().as_bytes());
                    text.extend_from_slice(b" is a ");
                    text.extend_from_slice(other.name().as_bytes());
                    text.extend_from_slice(b", not a commit or tree");
                    return Err(Error::Failed { message: text, status: 1 });
                }
            }
            if !line_out.is_empty() {
                context.write(&line_out)?;
                let _ = context.out.flush();
            }
        }
    }
    let mut status = 0u8;
    if runner.cli.diff.exit_with_status && runner.cli.diff.has_changes {
        status |= 1;
    }
    if runner.cli.diff.output_format & diff::DIFF_FORMAT_CHECKDIFF != 0 && runner.cli.diff.check_failed
    {
        status |= 2;
    }
    Ok(status)
}
