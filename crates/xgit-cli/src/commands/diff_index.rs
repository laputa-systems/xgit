//! `git diff-index`: compare a tree with the index or the worktree.
//! Ported from upstream `builtin/diff-index.c`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::attributes::{Attributes, Sources};
use xgit_core::convert::Precompose;
use xgit_core::diff::{self, Options as DiffOptions};
use xgit_core::diff_lib::{self, DiffIndexOptions};
use xgit_core::environment::Environment;
use xgit_core::index::Index;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{self, Answer, Hint, ObjectNames};
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::pathspec::{self, Magic, ParseFlags, ParseOptions};
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options;

const USAGE: &str = "\
git diff-index [-m] [--cached] [--merge-base] [<common-diff-options>] <tree-ish> [<path>...]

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
    cached: bool,
    merge_base: bool,
    match_missing: bool,
    ita_invisible_in_index: bool,
    combine_merges: bool,
    revision: Option<Vec<u8>>,
    paths: Vec<Vec<u8>>,
}

impl Cli {
    fn new() -> Self {
        Self {
            diff: DiffOptions::new(),
            cached: false,
            merge_base: false,
            match_missing: false,
            ita_invisible_in_index: false,
            combine_merges: false,
            revision: None,
            paths: Vec::new(),
        }
    }
}

fn parse_args(cli: &mut Cli, arguments: &[OsString], names: &ObjectNames<'_>) -> Result<()> {
    let words: Vec<&[u8]> = arguments.iter().map(|arg| arg.as_bytes()).collect();
    let seen_dashdash = words.iter().any(|word| *word == b"--");
    let mut seen_end_of_options = false;
    let mut i = 0usize;
    while i < words.len() {
        let word = words[i];
        if word == b"--" {
            if cli.revision.is_some() {
                for path in &words[i + 1..] {
                    cli.paths.push(path.to_vec());
                }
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
                match name {
                    b"--cached" => cli.cached = true,
                    b"--merge-base" => cli.merge_base = true,
                    b"--ita-invisible-in-index" => cli.ita_invisible_in_index = true,
                    b"--ita-visible-in-index" => cli.ita_invisible_in_index = false,
                    b"--cc" => cli.combine_merges = true,
                    b"--no-diff-merges" => cli.combine_merges = false,
                    b"--diff-merges" => {
                        match value {
                            Some(b"off") | Some(b"none") => cli.combine_merges = false,
                            Some(b"c") | Some(b"combined") => cli.combine_merges = true,
                            Some(_) => return Err(usage()),
                            None => return Err(usage()),
                        }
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
                            None => return Err(usage()),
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
                    'm' => {
                        cli.match_missing = true;
                        at += 1;
                    }
                    'c' => {
                        cli.combine_merges = true;
                        at += 1;
                    }
                    'h' => return Err(usage()),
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
                            None => return Err(usage()),
                        }
                    }
                }
            }
            i += 1;
            continue;
        }
        if seen_dashdash {
            let resolve_options =
                object_name::Options { hint: Hint::Any, ..Default::default() };
            if !matches!(names.resolve(word, &resolve_options)?, Answer::Found(_)) {
                return Err(Error::Fatal([b"bad revision '".as_slice(), word, b"'"].concat()));
            }
            if cli.revision.is_some() {
                return Err(usage());
            }
        } else if word.first() == Some(&b'-') {
            let resolve_options =
                object_name::Options { hint: Hint::Any, ..Default::default() };
            if !matches!(names.resolve(word, &resolve_options)?, Answer::Found(_)) {
                return Err(options::option_must_precede(word));
            }
            if cli.revision.is_some() {
                return Err(usage());
            }
        }
        if cli.revision.is_none() {
            cli.revision = Some(word.to_vec());
        } else {
            cli.paths.push(word.to_vec());
        }
        i += 1;
    }
    Ok(())
}

fn ambiguous_argument(name: &[u8]) -> Error {
    let mut message = b"ambiguous argument '".to_vec();
    message.extend_from_slice(name);
    message.extend_from_slice(
        b"': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'",
    );
    Error::Fatal(message)
}

fn resolve_revision(names: &ObjectNames<'_>, text: &[u8]) -> Result<Oid> {
    let options = object_name::Options { hint: Hint::Any, ..Default::default() };
    match names.resolve(text, &options)? {
        Answer::Found(named) => Ok(named.oid),
        _ => {
            names.explain_failure(text)?;
            Err(ambiguous_argument(text))
        }
    }
}

enum Peeled {
    Commit(Oid),
    Other(ObjectKind),
    Missing,
}

fn peel_to_commit(odb: &Odb, oid: &Oid) -> Result<Peeled> {
    let Some((peeled, object)) = odb.peel_tags(oid)? else { return Ok(Peeled::Missing) };
    if object.kind == ObjectKind::Commit {
        Ok(Peeled::Commit(peeled))
    } else {
        Ok(Peeled::Other(object.kind))
    }
}

fn merge_base_tree(
    names: &ObjectNames<'_>,
    odb: &Odb,
    revision: &[u8],
) -> Result<(Oid, Vec<u8>)> {
    let arg_oid = resolve_revision(names, revision)?;
    let arg_commit = match peel_to_commit(odb, &arg_oid)? {
        Peeled::Commit(oid) => oid,
        Peeled::Other(kind) => {
            odb.notices().error(format!(
                "object {arg_oid} is a {}, not a commit",
                kind.name()
            ));
            return Err(Error::fatal("no merge base found"));
        }
        Peeled::Missing => return Err(Error::fatal("no merge base found")),
    };
    let head_options = object_name::Options { hint: Hint::Committish, ..Default::default() };
    let head_oid = match names.resolve(b"HEAD", &head_options)? {
        Answer::Found(named) => named.oid,
        _ => return Err(Error::fatal("unable to get HEAD")),
    };
    let head_commit = match peel_to_commit(odb, &head_oid)? {
        Peeled::Commit(oid) => oid,
        _ => return Err(Error::fatal("unable to get HEAD")),
    };
    let bases = names.merge_bases(&head_commit, &arg_commit)?;
    if bases.is_empty() {
        return Err(Error::fatal("no merge base found"));
    }
    if bases.len() > 1 {
        return Err(Error::fatal("multiple merge bases found"));
    }
    let base = bases[0];
    Ok((base, base.to_string().into_bytes()))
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
    parse_args(&mut cli, &arguments, &names)?;
    let Some(revision) = cli.revision.clone() else { return Err(usage()) };
    if cli.diff.output_format == 0 {
        cli.diff.output_format = diff::DIFF_FORMAT_RAW;
    }
    cli.diff.rotate_to_strict = true;
    let (tree_oid, tree_label) = if cli.merge_base {
        merge_base_tree(&names, &odb, &revision)?
    } else {
        (resolve_revision(&names, &revision)?, revision.clone())
    };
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
        cli.diff.pathspec = pathspec::Pathspec::parse(&parse_options, Magic::NONE, &byte_args)?;
    }
    cli.diff.finalize(repository.format.hash, &repository.config)?;
    apply_diff_opts_context(&context.environment, &mut cli.diff);
    if !cli.cached {
        context.enter_work_tree(&repository)?;
    }
    let directory = context.directory()?.to_owned();
    let index_path = Index::path(&repository, &context.environment, &directory);
    let index = Index::read_with_sparsity(
        &repository,
        &context.environment,
        &odb,
        &index_path,
        xgit_core::index::FullIndex::NotRequired,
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
    if repository.work_tree.is_none() && !repository.config.flag("core.bare")?.unwrap_or(false) {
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
    let flags = DiffIndexOptions {
        cached: cli.cached,
        match_missing: cli.match_missing,
        ita_invisible_in_index: cli.ita_invisible_in_index,
        combine_merges: cli.combine_merges,
    };
    let mut out = Vec::new();
    diff_lib::run_diff_index(
        &repository,
        &context.environment,
        &odb,
        &index,
        &tree_oid,
        &tree_label,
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
