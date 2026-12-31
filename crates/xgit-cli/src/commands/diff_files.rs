//! `git diff-files`: compare the worktree with the index.
//! Ported from upstream `builtin/diff-files.c`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::attributes::{Attributes, Sources};
use xgit_core::convert::Precompose;
use xgit_core::diff::{self, Options as DiffOptions};
use xgit_core::diff_lib::{self, DiffFilesOptions};
use xgit_core::environment::Environment;
use xgit_core::index::{FullIndex, Index};
use xgit_core::object_name::{self, Answer, Hint, ObjectNames};
use xgit_core::odb::Odb;
use xgit_core::pathspec::{self, Magic, ParseFlags, ParseOptions};
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options;

const USAGE: &str = "\
git diff-files [-q] [-0 | -1 | -2 | -3 | -c | --cc] [<common-diff-options>] [<path>...]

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
    let mut text = b"usage: ".to_vec();
    text.extend_from_slice(USAGE.as_bytes());
    text.push(b'\n');
    Error::Usage { text, requested: false }
}

fn usage_requested() -> Error {
    let mut text = b"usage: ".to_vec();
    text.extend_from_slice(USAGE.as_bytes());
    text.push(b'\n');
    Error::Usage { text, requested: true }
}

struct Cli {
    diff: DiffOptions,
    max_count: i64,
    ita_invisible_in_index: bool,
    combine_merges: bool,
    dense_combined: bool,
    combined_all_paths: bool,
    merges_imply_patch: bool,
    merges_need_diff: bool,
    paths: Vec<Vec<u8>>,
}

impl Cli {
    fn new() -> Self {
        Self {
            diff: DiffOptions::new(),
            max_count: -1,
            ita_invisible_in_index: true,
            combine_merges: false,
            dense_combined: false,
            combined_all_paths: false,
            merges_imply_patch: false,
            merges_need_diff: false,
            paths: Vec::new(),
        }
    }

    fn suppress_merges(&mut self) {
        self.combine_merges = false;
        self.dense_combined = false;
        self.combined_all_paths = false;
        self.merges_imply_patch = false;
        self.merges_need_diff = false;
    }
}

fn parse_count(text: &[u8]) -> Option<i64> {
    if text.is_empty() || !text.iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut value: i64 = 0;
    for &byte in text {
        value = value.checked_mul(10)?.checked_add(i64::from(byte - b'0'))?;
    }
    Some(value)
}

fn parse_diff_merges(cli: &mut Cli, value: &[u8]) -> Result<()> {
    let kind = match value {
        b"off" | b"none" => 0u8,
        b"c" | b"combined" => 1,
        b"cc" | b"dense-combined" => 2,
        b"1" | b"first-parent" | b"separate" | b"m" | b"on" | b"r" | b"remerge" => 3,
        _ => {
            let mut message = b"invalid value for '--diff-merges': '".to_vec();
            message.extend_from_slice(value);
            message.extend_from_slice(b"'");
            return Err(Error::Fatal(message));
        }
    };
    cli.suppress_merges();
    match kind {
        0 => {}
        1 => {
            cli.combine_merges = true;
            cli.merges_need_diff = true;
        }
        2 => {
            cli.combine_merges = true;
            cli.dense_combined = true;
            cli.merges_need_diff = true;
        }
        _ => cli.merges_need_diff = true,
    }
    Ok(())
}

type Words = Vec<Vec<u8>>;

fn parse_args(cli: &mut Cli, arguments: &[OsString]) -> Result<(Words, Words)> {
    let words: Vec<&[u8]> = arguments.iter().map(|arg| arg.as_bytes()).collect();
    let dashdash = words.iter().position(|word| *word == b"--");
    let option_end = dashdash.unwrap_or(words.len());
    let mut paths = Vec::new();
    if let Some(at) = dashdash {
        for path in &words[at + 1..] {
            paths.push(path.to_vec());
        }
    }
    let next_at = |index: usize| -> Option<&[u8]> {
        if index + 1 < option_end {
            Some(words[index + 1])
        } else {
            None
        }
    };
    let mut i = 0usize;
    let mut seen_end_of_options = false;
    while i < option_end {
        let word = words[i];
        if options::end_of_options(word, &mut seen_end_of_options) {
            i += 1;
            continue;
        }
        if seen_end_of_options || word.len() <= 1 || word[0] != b'-' {
            break;
        }
        if word == b"-q" {
            i += 1;
            continue;
        }
        if word.starts_with(b"--") {
            let (name, value) = match word.iter().position(|&b| b == b'=') {
                Some(at) => (&word[..at], Some(&word[at + 1..])),
                None => (word, None),
            };
            let next = next_at(i);
            let mut consumed_next = false;
            match name {
                b"--base" if value.is_none() => cli.max_count = 1,
                b"--ours" if value.is_none() => cli.max_count = 2,
                b"--theirs" if value.is_none() => cli.max_count = 3,
                b"--diff-merges" => {
                    let arg = match value {
                        Some(value) => value,
                        None => match next {
                            Some(next) => {
                                consumed_next = true;
                                next
                            }
                            None => return Err(usage()),
                        },
                    };
                    parse_diff_merges(cli, arg)?;
                }
                b"--cc" if value.is_none() => {
                    cli.suppress_merges();
                    cli.combine_merges = true;
                    cli.dense_combined = true;
                    cli.merges_need_diff = true;
                    cli.merges_imply_patch = true;
                }
                b"--remerge-diff" if value.is_none() => {
                    cli.suppress_merges();
                    cli.merges_imply_patch = true;
                }
                b"--dd" if value.is_none() => {
                    cli.suppress_merges();
                    cli.merges_need_diff = true;
                    cli.merges_imply_patch = true;
                }
                b"--combined-all-paths" if value.is_none() => {
                    cli.combined_all_paths = true;
                }
                b"--no-diff-merges" if value.is_none() => cli.suppress_merges(),
                b"--ita-invisible-in-index" if value.is_none() => {
                    cli.ita_invisible_in_index = true;
                }
                b"--ita-visible-in-index" if value.is_none() => {
                    cli.ita_invisible_in_index = false;
                }
                b"--max-count" => {
                    let arg = match value {
                        Some(value) => value,
                        None => match next {
                            Some(next) => {
                                consumed_next = true;
                                next
                            }
                            None => return Err(usage()),
                        },
                    };
                    cli.max_count = parse_count(arg).ok_or_else(usage)?;
                }
                _ => match diff::options::parse_long(&mut cli.diff, &name[2..], value, next)? {
                    Some(consumed) => consumed_next = consumed,
                    None => return Err(usage()),
                },
            }
            if consumed_next {
                i += 1;
            }
            i += 1;
            continue;
        }
        if word[1].is_ascii_digit() {
            if !word[1..].iter().all(|byte| byte.is_ascii_digit()) {
                return Err(usage());
            }
            cli.max_count = parse_count(&word[1..]).ok_or_else(usage)?;
            i += 1;
            continue;
        }
        let bundle = &word[1..];
        let mut at = 0usize;
        let mut consumed_next = false;
        let next = next_at(i);
        while at < bundle.len() {
            let ch = bundle[at] as char;
            let rest = &bundle[at + 1..];
            match ch {
                'c' => {
                    cli.suppress_merges();
                    cli.combine_merges = true;
                    cli.merges_need_diff = true;
                    cli.merges_imply_patch = true;
                    at += 1;
                }
                'h' | 'q' => return Err(usage()),
                _ => match diff::options::parse_short(&mut cli.diff, ch, rest, next)? {
                    Some(diff::options::ShortOutcome::Consumed { took_rest, consumed_next: next_used }) => {
                        if next_used {
                            consumed_next = true;
                        }
                        if took_rest || next_used {
                            break;
                        }
                        at += 1;
                    }
                    None => return Err(usage()),
                },
            }
        }
        if consumed_next {
            i += 1;
        }
        i += 1;
    }
    let positional = words[i..option_end].iter().map(|word| word.to_vec()).collect();
    Ok((positional, paths))
}

fn looks_like_pathspec(word: &[u8]) -> bool {
    if word.starts_with(b":/") || matches!(word, b":!" | b":^") {
        return true;
    }
    let mut escaped = false;
    for &byte in word {
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if matches!(byte, b'*' | b'?' | b'[') {
            return true;
        }
    }
    false
}

fn path_exists(context: &Context<'_>, word: &[u8]) -> Result<bool> {
    let directory = context.directory()?;
    let path = directory.join(Path::new(std::ffi::OsStr::from_bytes(word)));
    Ok(path.symlink_metadata().is_ok())
}

fn ambiguous_argument(word: &[u8], first: bool) -> Error {
    let mut text = Vec::new();
    if first {
        text.extend_from_slice(b"ambiguous argument '");
        text.extend_from_slice(word);
        text.extend_from_slice(
            b"': unknown revision or path not in the working tree.\n\
              Use '--' to separate paths from revisions, like this:\n\
              'git <command> [<revision>...] -- [<file>...]'",
        );
    } else {
        text.extend_from_slice(word);
        text.extend_from_slice(
            b": no such path in the working tree.\n\
              Use 'git <command> -- <path>...' to specify paths that do not exist locally.",
        );
    }
    Error::Fatal(text)
}

fn apply_diff_opts_context(environment: &Environment, options: &mut DiffOptions) {
    let Some(value) = environment.get("GIT_DIFF_OPTS") else { return };
    let bytes = value.as_bytes();
    let rest = if let Some(rest) = bytes.strip_prefix(b"--unified=") {
        rest
    } else if let Some(rest) = bytes.strip_prefix(b"-u") {
        rest
    } else {
        return;
    };
    let end = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    let context = std::str::from_utf8(&rest[..end])
        .ok()
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(0);
    options.context = context;
}

fn collect_paths(
    cli: &mut Cli,
    context: &Context<'_>,
    names: &ObjectNames<'_>,
    positional: Vec<Vec<u8>>,
    after_dash: Vec<Vec<u8>>,
    seen_dashdash: bool,
) -> Result<()> {
    cli.paths = after_dash;
    let hint = object_name::Options { hint: Hint::Any, ..Default::default() };
    for (index, word) in positional.into_iter().enumerate() {
        if seen_dashdash {
            return Err(if matches!(names.resolve(&word, &hint)?, Answer::Found(_)) {
                usage()
            } else {
                Error::Fatal([b"bad revision '".as_slice(), word.as_slice(), b"'"].concat())
            });
        }
        if word.starts_with(b"-") {
            return Err(if matches!(names.resolve(&word, &hint)?, Answer::Found(_)) {
                usage()
            } else {
                options::option_must_precede(&word)
            });
        }
        if index == 0 && matches!(names.resolve(&word, &hint)?, Answer::Found(_)) {
            return Err(usage());
        }
        if looks_like_pathspec(&word) || path_exists(context, &word)? {
            cli.paths.push(word);
        } else {
            return Err(ambiguous_argument(&word, index == 0));
        }
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1
        && matches!(arguments[0].as_bytes(), b"-h" | b"--help-all")
    {
        return Err(usage_requested());
    }
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let arguments = precompose.arguments(arguments);
    let work_tree = repository.work_tree.as_deref().map(|path| precompose.path(path));
    let directory = context.directory()?.to_owned();
    let prefix = repository.prefix(&directory).map(|prefix| precompose.os_str(&prefix));
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let result = (|| -> Result<u8> {
        let names = ObjectNames::new(&repository, &context.environment, &directory, &refs, &odb);
        let mut cli = Cli::new();
        cli.diff.read_basic_config(&repository.config)?;
        if let Some(prefix) = &prefix {
            cli.diff.prefix = Some(prefix.as_bytes().to_vec());
        }
        let (positional, after_dash) = parse_args(&mut cli, &arguments)?;
        let seen_dashdash = arguments.iter().any(|word| word.as_bytes() == b"--");
        collect_paths(&mut cli, context, &names, positional, after_dash, seen_dashdash)?;
        if cli.combined_all_paths && !cli.combine_merges {
            return Err(Error::fatal("--combined-all-paths makes no sense without -c or --cc"));
        }
        if (cli.merges_imply_patch || cli.merges_need_diff) && cli.diff.output_format == 0 {
            cli.diff.output_format = diff::DIFF_FORMAT_PATCH;
        }
        if cli.diff.output_format == 0 {
            cli.diff.output_format = diff::DIFF_FORMAT_RAW;
        }
        if cli.max_count > 3 {
            return Err(usage());
        }
        cli.diff.rotate_to_strict = true;
        if cli.max_count == -1
            && cli.diff.output_format & diff::DIFF_FORMAT_PATCH != 0
            && !cli.combine_merges
        {
            cli.combine_merges = true;
            cli.dense_combined = true;
        }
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
            cli.diff.pathspec =
                pathspec::Pathspec::parse(&parse_options, Magic::NONE, &byte_args)?;
        }
        cli.diff.finalize(repository.format.hash, &repository.config)?;
        apply_diff_opts_context(&context.environment, &mut cli.diff);
        context.enter_work_tree(&repository)?;
        let directory = context.directory()?.to_owned();
        let index_path = Index::path(&repository, &context.environment, &directory);
        let index = Index::read_with_sparsity(
            &repository,
            &context.environment,
            &odb,
            &index_path,
            FullIndex::NotRequired,
        )?;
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
        if repository.work_tree.is_none() && !repository.config.flag("core.bare")?.unwrap_or(false)
        {
            attributes.set_direction(xgit_core::attributes::Direction::Index);
        }
        let env = diff::DiffEnv {
            odb: &odb,
            config: &repository.config,
            attributes: Some(&attributes),
            sources: Sources {
                repository: Some(&repository),
                odb: Some(&odb),
                index: Some(&index),
            },
            quote_path,
            ellipsis,
        };
        let flags = DiffFilesOptions {
            unmerged_stage: if cli.max_count < 0 { 2 } else { cli.max_count },
            ita_invisible_in_index: cli.ita_invisible_in_index,
            combine_merges: cli.combine_merges,
            dense_combined: cli.dense_combined,
            combined_all_paths: cli.combined_all_paths,
        };
        let mut out = Vec::new();
        diff_lib::run_diff_files(
            &repository,
            &context.environment,
            &odb,
            &index,
            &flags,
            &mut cli.diff,
            &env,
            &mut out,
        )?;
        if !out.is_empty() {
            context.write(&out)?;
        }
        let mut status = 0u8;
        if cli.diff.exit_with_status && cli.diff.has_changes {
            status |= 1;
        }
        if cli.diff.output_format & diff::DIFF_FORMAT_CHECKDIFF != 0 && cli.diff.check_failed {
            status |= 2;
        }
        Ok(status)
    })();
    let _ = odb.notices().write_to(&mut std::io::stderr().lock());
    result
}
