//! `git diff`: show changes between commits, commit and working tree, etc.
//! Ported from upstream `builtin/diff.c`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::attributes::{Attributes, Sources};
use xgit_core::config::Config;
use xgit_core::convert::Precompose;
use xgit_core::diff::{self, Options as DiffOptions};
use xgit_core::diff_lib::{self, DiffFilesOptions, DiffIndexOptions};
use xgit_core::diffcore;
use xgit_core::environment::Environment;
use xgit_core::index::{Index, Storage, Worktree};
use xgit_core::object::{self, ObjectKind};
use xgit_core::object_name::{self, Answer, Hint, Named, ObjectNames};
use xgit_core::odb::{Notices, Odb};
use xgit_core::oid::{HashKind, Oid};
use xgit_core::pathspec::{self, Global, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::refs::Refs;
use xgit_core::repository::{DEFAULT_HASH, Format, RefFormat, Repository, SetupPaths};
use xgit_core::tree::Mode;
use xgit_core::{Error, Result};
use std::io::Write as _;

use crate::context::Context;

const USAGE_HEAD: &str = "\
git diff [<options>] [<commit>] [--] [<path>...]
   or: git diff [<options>] --cached [--merge-base] [<commit>] [--] [<path>...]
   or: git diff [<options>] [--merge-base] <commit> [<commit>...] <commit> [--] [<path>...]
   or: git diff [<options>] <commit>...<commit> [--] [<path>...]
   or: git diff [<options>] <blob> <blob>
   or: git diff [<options>] --no-index [--] <path> <path> [<pathspec>...]
";

const COMMON_DIFF_OPTIONS_HELP: &str = "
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
  --name-status show only names and status of changed files.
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

const NO_INDEX_USAGE: &str = "git diff --no-index [<options>] <path> <path> [<pathspec>...]";

fn usage_text() -> Vec<u8> {
    let mut text = b"usage: ".to_vec();
    text.extend_from_slice(USAGE_HEAD.as_bytes());
    text.extend_from_slice(COMMON_DIFF_OPTIONS_HELP.as_bytes());
    text.push(b'\n');
    text
}

fn usage() -> Error {
    Error::Usage { text: usage_text(), requested: false }
}

fn usage_requested() -> Error {
    Error::Usage { text: usage_text(), requested: true }
}

fn no_index_usage() -> Error {
    let mut text = b"usage: ".to_vec();
    text.extend_from_slice(NO_INDEX_USAGE.as_bytes());
    text.push(b'\n');
    Error::Usage { text, requested: false }
}

fn invalid_option(option: &[u8]) -> Error {
    let mut text = b"error: invalid option: ".to_vec();
    text.extend_from_slice(option);
    text.push(b'\n');
    text.extend_from_slice(&usage_text());
    Error::Usage { text, requested: false }
}

fn unknown_option(name: &[u8]) -> Error {
    let mut text = b"error: unknown option `".to_vec();
    text.extend_from_slice(name);
    text.extend_from_slice(b"'\n");
    text.extend_from_slice(&usage_text());
    Error::Usage { text, requested: false }
}

fn unknown_switch(byte: u8) -> Error {
    let mut text = b"error: unknown switch `".to_vec();
    text.push(byte);
    text.extend_from_slice(b"'\n");
    text.extend_from_slice(&usage_text());
    Error::Usage { text, requested: false }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoIndex {
    None,
    Explicit,
    Implicit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Whence {
    Rev,
    MergeBase,
    Left,
    Right,
    ParentsOnly,
}

#[derive(Clone, Debug)]
struct PendingArg {
    oid: Oid,
    name: Vec<u8>,
    uninteresting: bool,
    whence: Whence,
    symmetric_left: bool,
    path: Option<Vec<u8>>,
    mode: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffMerges {
    None,
    Separate,
    FirstParent,
    Combined,
    DenseCombined,
}

impl DiffMerges {
    fn combine_merges(self) -> bool {
        matches!(self, Self::Combined | Self::DenseCombined)
    }
}

struct Cli {
    diff: DiffOptions,
    leftover: Vec<Vec<u8>>,
    pending: Vec<PendingArg>,
    paths: Vec<Vec<u8>>,
    diff_merges: DiffMerges,
    explicit_diff_merges: bool,
    combined_all_paths: bool,
    merges_imply_patch: bool,
    merges_need_diff: bool,
}

impl Cli {
    fn new() -> Self {
        Self {
            diff: DiffOptions::new(),
            leftover: Vec::new(),
            pending: Vec::new(),
            paths: Vec::new(),
            diff_merges: DiffMerges::None,
            explicit_diff_merges: false,
            combined_all_paths: false,
            merges_imply_patch: false,
            merges_need_diff: false,
        }
    }

    fn combine_merges(&self) -> bool {
        self.diff_merges.combine_merges()
    }

    fn dense_combined(&self) -> bool {
        self.diff_merges == DiffMerges::DenseCombined
    }
}

/// Upstream `fixup_paths` from `diff-no-index.c`, reused by the implicit no-index check.
fn path_inside_repo(repository: &Repository, prefix: &[u8], path: &[u8]) -> bool {
    xgit_core::path::prefix_path(repository, prefix, path).is_ok()
}

fn looks_like_pathspec(word: &[u8]) -> bool {
    if word.starts_with(b":(") {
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

/// Upstream `check_filename`: whether the argument names something that exists when a prefix
/// is applied, with `:/` meaning from the root.
fn check_filename(prefix: &[u8], word: &[u8]) -> Result<bool> {
    let mut path = word;
    let mut use_prefix = prefix;
    if let Some(rest) = path.strip_prefix(b":/") {
        if rest.is_empty() {
            return Ok(true);
        }
        path = rest;
        use_prefix = &[];
    } else if let Some(rest) = path.strip_prefix(b":!").or_else(|| path.strip_prefix(b":^")) {
        if rest.is_empty() {
            return Ok(true);
        }
        path = rest;
    }
    let joined = if use_prefix.is_empty() {
        path.to_vec()
    } else {
        [use_prefix, path].concat()
    };
    match fs::symlink_metadata(Path::new(OsStr::from_bytes(&joined))) {
        Ok(_) => Ok(true),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(false),
        Err(error) => {
            let mut text = b"failed to stat '".to_vec();
            text.extend_from_slice(&joined);
            text.extend_from_slice(b"': ");
            text.extend_from_slice(xgit_core::error::errno_text(&error).as_bytes());
            Err(Error::Fatal(text))
        }
    }
}

fn verify_filename(
    names: &ObjectNames<'_>,
    prefix: &[u8],
    word: &[u8],
    diagnose: bool,
) -> Result<()> {
    if word.first() == Some(&b'-') {
        let mut text = b"option '".to_vec();
        text.extend_from_slice(word);
        text.extend_from_slice(b"' must come before non-option arguments");
        return Err(Error::Fatal(text));
    }
    if looks_like_pathspec(word) || check_filename(prefix, word)? {
        return Ok(());
    }
    if !diagnose {
        let mut text = word.to_vec();
        text.extend_from_slice(
            b": no such path in the working tree.\nUse 'git <command> -- <path>...' to specify paths that do not exist locally.",
        );
        return Err(Error::Fatal(text));
    }
    let magic = word.first() == Some(&b':') && !word.get(1).is_some_and(u8::is_ascii_alphanumeric);
    if !magic {
        names.explain_failure(word)?;
    }
    Err(ambiguous_argument(word))
}

fn ambiguous_argument(word: &[u8]) -> Error {
    let mut text = b"ambiguous argument '".to_vec();
    text.extend_from_slice(word);
    text.extend_from_slice(
        b"': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'",
    );
    Error::Fatal(text)
}

fn verify_non_filename(prefix: &[u8], in_work_tree: bool, word: &[u8]) -> Result<()> {
    if !in_work_tree || word.first() == Some(&b'-') || word.is_empty() {
        return Ok(());
    }
    if !check_filename(prefix, word)? {
        return Ok(());
    }
    let mut text = b"ambiguous argument '".to_vec();
    text.extend_from_slice(word);
    text.extend_from_slice(
        b"': both revision and filename\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'",
    );
    Err(Error::Fatal(text))
}

fn resolve_named(names: &ObjectNames<'_>, word: &[u8], hint: Hint) -> Result<Option<Named>> {
    let options = object_name::Options { hint, ..Default::default() };
    match names.resolve(word, &options)? {
        Answer::Found(named) => Ok(Some(named)),
        _ => Ok(None),
    }
}

/// Upstream `add_parents_only`: queues the parents of a commit, or all but one.
fn add_parents_only(
    cli: &mut Cli,
    names: &ObjectNames<'_>,
    odb: &Odb,
    text: &[u8],
    uninteresting: bool,
    exclude_parent: i64,
) -> Result<bool> {
    let (flags_uninteresting, name) = match text.strip_prefix(b"^") {
        Some(rest) => (!uninteresting, rest),
        None => (uninteresting, text),
    };
    let Some(oid) = resolve_named(names, name, Hint::Committish)? else { return Ok(false) };
    let Some(commit) = names.peel_to_commit(&oid.oid)? else { return Ok(false) };
    let Some(data) = odb.commit(&commit)? else { return Ok(false) };
    let parents = data.parents;
    if exclude_parent != 0 && exclude_parent > parents.len() as i64 {
        return Ok(false);
    }
    for (index, parent) in parents.iter().enumerate() {
        let number = index as i64 + 1;
        if exclude_parent != 0 && number != exclude_parent {
            continue;
        }
        cli.pending.push(PendingArg {
            oid: *parent,
            name: name.to_vec(),
            uninteresting: flags_uninteresting,
            whence: Whence::ParentsOnly,
            symmetric_left: false,
            path: None,
            mode: None,
        });
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn add_object(
    cli: &mut Cli,
    names: &ObjectNames<'_>,
    prefix: &[u8],
    in_work_tree: bool,
    cant_be_filename: bool,
    named: &Named,
    name: Vec<u8>,
    uninteresting: bool,
    whence: Whence,
    symmetric_left: bool,
) -> Result<()> {
    if !cant_be_filename {
        verify_non_filename(prefix, in_work_tree, &name)?;
    }
    let _ = names;
    cli.pending.push(PendingArg {
        oid: named.oid,
        name,
        uninteresting,
        whence,
        symmetric_left,
        path: named.path.clone(),
        mode: named.mode.map(|mode| mode.bits()),
    });
    Ok(())
}

/// Upstream `handle_dotdot_1`. Returns `Ok(Some(true))` when consumed as a revision.
#[allow(clippy::too_many_arguments)]
fn handle_dotdot(
    cli: &mut Cli,
    names: &ObjectNames<'_>,
    prefix: &[u8],
    in_work_tree: bool,
    cant_be_filename: bool,
    word: &[u8],
) -> Result<Option<bool>> {
    let Some(at) = word.windows(2).position(|window| window == b"..") else {
        return Ok(None);
    };
    let mut right = &word[at + 2..];
    let symmetric = right.first() == Some(&b'.');
    if symmetric {
        right = &right[1..];
    }
    let left = if at == 0 { b"HEAD".as_slice() } else { &word[..at] };
    let right = if right.is_empty() { b"HEAD".as_slice() } else { right };
    let (Some(left_named), Some(right_named)) = (
        resolve_named(names, left, Hint::Committish)?,
        resolve_named(names, right, Hint::Committish)?,
    ) else {
        return Ok(Some(false));
    };
    if symmetric {
        let (Some(a), Some(b)) = (
            names.peel_to_commit(&left_named.oid)?,
            names.peel_to_commit(&right_named.oid)?,
        ) else {
            let mut text = b"Invalid symmetric difference expression ".to_vec();
            text.extend_from_slice(word);
            return Err(Error::Fatal(text));
        };
        let bases = names.merge_bases(&a, &b)?;
        for base in bases {
            cli.pending.push(PendingArg {
                oid: base,
                name: base.to_string().into_bytes(),
                uninteresting: true,
                whence: Whence::MergeBase,
                symmetric_left: false,
                path: None,
                mode: None,
            });
        }
        if !cant_be_filename {
            verify_non_filename(prefix, in_work_tree, word)?;
        }
        cli.pending.push(PendingArg {
            oid: left_named.oid,
            name: left.to_vec(),
            uninteresting: false,
            whence: Whence::Left,
            symmetric_left: true,
            path: left_named.path,
            mode: left_named.mode.map(|mode| mode.bits()),
        });
        cli.pending.push(PendingArg {
            oid: right_named.oid,
            name: right.to_vec(),
            uninteresting: false,
            whence: Whence::Right,
            symmetric_left: false,
            path: right_named.path,
            mode: right_named.mode.map(|mode| mode.bits()),
        });
    } else {
        if !cant_be_filename {
            verify_non_filename(prefix, in_work_tree, word)?;
        }
        cli.pending.push(PendingArg {
            oid: left_named.oid,
            name: left.to_vec(),
            uninteresting: true,
            whence: Whence::Left,
            symmetric_left: false,
            path: left_named.path,
            mode: left_named.mode.map(|mode| mode.bits()),
        });
        cli.pending.push(PendingArg {
            oid: right_named.oid,
            name: right.to_vec(),
            uninteresting: false,
            whence: Whence::Right,
            symmetric_left: false,
            path: right_named.path,
            mode: right_named.mode.map(|mode| mode.bits()),
        });
    }
    Ok(Some(true))
}

/// Upstream `handle_revision_arg`: resolves one word as a revision. `Ok(false)` when the word
/// is not one.
#[allow(clippy::too_many_arguments)]
fn add_revision_arg(
    cli: &mut Cli,
    names: &ObjectNames<'_>,
    odb: &Odb,
    prefix: &[u8],
    in_work_tree: bool,
    cant_be_filename: bool,
    word: &[u8],
) -> Result<bool> {
    if !cant_be_filename && word == b".." {
        return Ok(false);
    }
    if let Some(consumed) = handle_dotdot(cli, names, prefix, in_work_tree, cant_be_filename, word)? {
        return Ok(consumed);
    }
    let mut rest = word;
    if let Some(base) = rest.strip_suffix(b"^@")
        && add_parents_only(cli, names, odb, base, false, 0)?
    {
        return Ok(true);
    }
    if let Some(base) = rest.strip_suffix(b"^!")
        && add_parents_only(cli, names, odb, base, true, 0)?
    {
        rest = base;
    }
    if let Some(at) = rest.windows(2).position(|window| window == b"^-") {
        let base = &rest[..at];
        let suffix = &rest[at + 2..];
        let exclude_parent = if suffix.is_empty() {
            1
        } else {
            match std::str::from_utf8(suffix).ok().and_then(|text| text.parse::<i64>().ok()) {
                Some(number) if number >= 1 => number,
                _ => return Ok(false),
            }
        };
        if add_parents_only(cli, names, odb, base, true, exclude_parent)? {
            rest = base;
        }
    }
    let mut uninteresting = false;
    if let Some(base) = rest.strip_prefix(b"^") {
        uninteresting = true;
        rest = base;
    }
    let Some(named) = resolve_named(names, rest, Hint::Any)? else {
        return Ok(false);
    };
    add_object(
        cli,
        names,
        prefix,
        in_work_tree,
        cant_be_filename,
        &named,
        rest.to_vec(),
        uninteresting,
        Whence::Rev,
        false,
    )?;
    Ok(true)
}

fn parse_diff_merges_value(cli: &mut Cli, value: &[u8]) -> Result<()> {
    cli.explicit_diff_merges = true;
    match value {
        b"off" | b"none" => {
            cli.diff_merges = DiffMerges::None;
            cli.merges_need_diff = false;
            cli.merges_imply_patch = false;
        }
        b"separate" => {
            cli.diff_merges = DiffMerges::Separate;
            cli.merges_need_diff = true;
        }
        b"1" | b"first-parent" => {
            cli.diff_merges = DiffMerges::FirstParent;
            cli.merges_need_diff = true;
        }
        b"c" | b"combined" => {
            cli.diff_merges = DiffMerges::Combined;
            cli.merges_need_diff = true;
        }
        b"cc" | b"dense-combined" => {
            cli.diff_merges = DiffMerges::DenseCombined;
            cli.merges_need_diff = true;
        }
        b"m" | b"on" => {
            cli.diff_merges = DiffMerges::Separate;
            cli.merges_need_diff = true;
        }
        b"r" | b"remerge" => return Err(Error::unsupported("--diff-merges=remerge")),
        other => {
            let mut text = b"fatal: invalid value for '--diff-merges': '".to_vec();
            text.extend_from_slice(other);
            text.push(b'\'');
            return Err(Error::Fatal(text));
        }
    }
    Ok(())
}

struct ParseContext<'a> {
    names: &'a ObjectNames<'a>,
    odb: &'a Odb,
    prefix: &'a [u8],
    in_work_tree: bool,
}

/// Upstream `setup_revisions` for `git diff`: options, revisions and paths.
fn parse_arguments(cli: &mut Cli, words: &[Vec<u8>], context: &ParseContext<'_>) -> Result<()> {
    let dashdash = words.iter().position(|word| word.as_slice() == b"--");
    let (option_words, after_dashdash) = match dashdash {
        Some(at) => (&words[..at], &words[at + 1..]),
        None => (words, &[][..]),
    };
    let cant_be_filename = dashdash.is_some();
    let mut path_words: Vec<Vec<u8>> = after_dashdash.to_vec();
    let mut seen_end_of_options = false;
    let mut i = 0usize;
    while i < option_words.len() {
        let word = option_words[i].as_slice();
        if !seen_end_of_options && word.len() > 1 && word.first() == Some(&b'-') {
            if word == b"--end-of-options" {
                seen_end_of_options = true;
                i += 1;
                continue;
            }
            if word.starts_with(b"--") {
                let (name, value) = match word.iter().position(|&byte| byte == b'=') {
                    Some(at) => (&word[..at], Some(&word[at + 1..])),
                    None => (word, None),
                };
                let next = option_words.get(i + 1).map(Vec::as_slice);
                match &name[2..] {
                    b"cc" => {
                        cli.diff_merges = DiffMerges::DenseCombined;
                        cli.merges_imply_patch = true;
                        cli.explicit_diff_merges = true;
                    }
                    b"dd" => {
                        cli.diff_merges = DiffMerges::FirstParent;
                        cli.merges_imply_patch = true;
                        cli.explicit_diff_merges = true;
                    }
                    b"no-diff-merges" => {
                        cli.diff_merges = DiffMerges::None;
                        cli.explicit_diff_merges = true;
                    }
                    b"combined-all-paths" => cli.combined_all_paths = true,
                    b"remerge-diff" => return Err(Error::unsupported("--remerge-diff")),
                    b"find-object" => {
                        let (argument, consumed_next) = match (value, next) {
                            (Some(value), _) => (value, false),
                            (None, Some(next)) => (next, true),
                            (None, None) => {
                                let text = b"error: option `find-object' requires a value".to_vec();
                                return Err(Error::Failed { message: text, status: 129 });
                            }
                        };
                        if consumed_next {
                            i += 1;
                        }
                        let Some(named) = resolve_named(context.names, argument, Hint::Any)? else {
                            let mut message = b"unable to resolve '".to_vec();
                            message.extend_from_slice(argument);
                            message.push(b'\'');
                            return Err(Error::Failed { message, status: 128 });
                        };
                        cli.diff.find_object = Some(named.oid);
                        cli.diff.recursive = true;
                        cli.diff.tree_in_recursive = true;
                    }
                    b"diff-merges" => match value {
                        Some(value) => parse_diff_merges_value(cli, value)?,
                        None => match next {
                            Some(next) => {
                                parse_diff_merges_value(cli, next)?;
                                i += 1;
                            }
                            None => {
                                let text = b"error: option `diff-merges' requires a value".to_vec();
                                return Err(Error::Failed { message: text, status: 129 });
                            }
                        },
                    },
                    b"root" => {}
                    b"standard-notes" | b"no-standard-notes" | b"notes" | b"show-notes"
                    | b"no-notes" => {}
                    other => {
                        match diff::options::parse_long(&mut cli.diff, other, value, next)? {
                            Some(consumed_next) => {
                                if consumed_next {
                                    i += 1;
                                }
                            }
                            None => cli.leftover.push(word.to_vec()),
                        }
                    }
                }
                i += 1;
                continue;
            }
            let bundle = &word[1..];
            let mut at = 0usize;
            let mut unknown = false;
            while at < bundle.len() {
                let byte = bundle[at];
                let rest = &bundle[at + 1..];
                let next = option_words.get(i + 1).map(Vec::as_slice);
                match byte {
                    b'c' => {
                        cli.diff_merges = DiffMerges::Combined;
                        cli.merges_imply_patch = true;
                        cli.explicit_diff_merges = true;
                        at += 1;
                    }
                    b'm' => {
                        cli.diff_merges = DiffMerges::Separate;
                        cli.explicit_diff_merges = true;
                        at += 1;
                    }
                    b'r' => {
                        cli.diff.recursive = true;
                        at += 1;
                    }
                    b't' => {
                        cli.diff.recursive = true;
                        cli.diff.tree_in_recursive = true;
                        at += 1;
                    }
                    b'v' => at += 1,
                    b'O' => {
                        let value = if !rest.is_empty() {
                            rest.to_vec()
                        } else {
                            match next {
                                Some(next) => {
                                    i += 1;
                                    next.to_vec()
                                }
                                None => {
                                    let text =
                                        b"error: option `-O' requires a value".to_vec();
                                    return Err(Error::Failed { message: text, status: 129 });
                                }
                            }
                        };
                        let resolved = if value.first() == Some(&b'/') {
                            value
                        } else {
                            [context.prefix, value.as_slice()].concat()
                        };
                        cli.diff.orderfile = Some(resolved);
                        if !rest.is_empty() {
                            break;
                        }
                        at += 1;
                    }
                    _ => match diff::options::parse_short(
                        &mut cli.diff,
                        char::from(byte),
                        rest,
                        next,
                    )? {
                        Some(diff::options::ShortOutcome::Consumed { took_rest, consumed_next }) => {
                            if consumed_next {
                                i += 1;
                            }
                            if took_rest || consumed_next {
                                break;
                            }
                            at += 1;
                        }
                        None => {
                            unknown = true;
                            break;
                        }
                    },
                }
            }
            if unknown {
                cli.leftover.push(word.to_vec());
            }
            i += 1;
            continue;
        }
        if add_revision_arg(
            cli,
            context.names,
            context.odb,
            context.prefix,
            context.in_work_tree,
            cant_be_filename,
            word,
        )? {
            i += 1;
            continue;
        }
        for (offset, path) in option_words[i..].iter().enumerate() {
            verify_filename(context.names, context.prefix, path, offset == 0)?;
            path_words.push(path.clone());
        }
        break;
    }
    cli.paths = path_words;
    Ok(())
}

fn warn_rename_limit(options: &diff::Options, odb: &Odb) {
    let needed = options.needed_rename_limit;
    if options.degraded_cc_to_c {
        odb.notices().warning("only found copies from modified paths due to too many files.");
    } else if needed != 0 {
        odb.notices().warning("exhaustive rename detection was skipped due to too many files.");
    } else {
        return;
    }
    if needed > 0 {
        odb.notices().warning(format!(
            "you may want to set your diff.renameLimit variable to at least {needed} and retry the command."
        ));
    }
}

fn core_abbrev(config: &Config, hash: HashKind) -> Result<Option<usize>> {
    let Some(entry) = config.get("core.abbrev") else { return Ok(None) };
    let value = entry.string()?;
    if value.eq_ignore_ascii_case(b"auto") {
        return Ok(None);
    }
    if let Some(false) = xgit_core::config::parse_bool(value) {
        return Ok(Some(hash.hex_len()));
    }
    let number = entry.integer()?;
    if number < 4 {
        return Err(Error::fatal(format!("abbrev length out of range: {number}")));
    }
    Ok(Some(number as usize))
}

fn resolve_argv_pathspec(
    environment: &Environment,
    repository: &Repository,
    prefix: &[u8],
    paths: &[Vec<u8>],
) -> Result<Pathspec> {
    let precompose = Precompose::from_config(&repository.config)?;
    let work_tree = repository.work_tree.as_deref().map(|path| precompose.path(path));
    let arguments: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    let globals = Global::from_environment(environment)?;
    let parse_options = ParseOptions {
        flags: ParseFlags::default(),
        globals,
        prefix: if prefix.is_empty() { None } else { Some(prefix) },
        work_tree: work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    pathspec::Pathspec::parse(&parse_options, Magic::NONE, &arguments)
}

/// Upstream `diff_get_merge_base`.
fn diff_get_merge_base(
    cli: &Cli,
    names: &ObjectNames<'_>,
    odb: &Odb,
    notices: &Notices,
) -> Result<Oid> {
    for pending in &cli.pending {
        if pending.uninteresting {
            return Err(Error::fatal("--merge-base does not work with ranges"));
        }
    }
    if cli.pending.is_empty() || cli.pending.len() > 2 {
        return Err(Error::fatal("--merge-base only works with two commits"));
    }
    let mut children: Vec<Oid> = Vec::new();
    for pending in &cli.pending {
        match lookup_commit_reference(names, odb, &pending.oid, notices)? {
            Some(commit) => children.push(commit),
            None => return Err(Error::fatal("no merge base found")),
        }
    }
    if children.len() == 1 {
        let head = match resolve_named(names, b"HEAD", Hint::Any)? {
            Some(named) => named.oid,
            None => return Err(Error::fatal("unable to get HEAD")),
        };
        match lookup_commit_reference(names, odb, &head, notices)? {
            Some(commit) => children.push(commit),
            None => return Err(Error::fatal("unable to get HEAD")),
        }
    }
    let bases = names.merge_bases(&children[0], &children[1])?;
    if bases.is_empty() {
        return Err(Error::fatal("no merge base found"));
    }
    if bases.len() > 1 {
        return Err(Error::fatal("multiple merge bases found"));
    }
    Ok(bases[0])
}

fn lookup_commit_reference(
    names: &ObjectNames<'_>,
    odb: &Odb,
    oid: &Oid,
    notices: &Notices,
) -> Result<Option<Oid>> {
    if let Some(commit) = names.peel_to_commit(oid)? {
        return Ok(Some(commit));
    }
    let kind = match odb.read(oid)? {
        Some(object) => object.kind.name().to_owned(),
        None => "unknown".to_owned(),
    };
    notices.error(format!("object {oid} is a {kind}, not a commit"));
    Ok(None)
}

struct Ent {
    oid: Oid,
    name: Vec<u8>,
    uninteresting: bool,
}

struct BlobArg {
    oid: Oid,
    name: Vec<u8>,
    path: Option<Vec<u8>>,
    mode: Option<u16>,
}

impl BlobArg {
    fn blob_path(&self) -> Vec<u8> {
        self.path.clone().unwrap_or_else(|| self.name.clone())
    }
}

fn add_head_to_pending(cli: &mut Cli, names: &ObjectNames<'_>, odb: &Odb) -> Result<()> {
    if let Some(named) = resolve_named(names, b"HEAD", Hint::Any)? {
        cli.pending.push(PendingArg {
            oid: named.oid,
            name: b"HEAD".to_vec(),
            uninteresting: false,
            whence: Whence::Rev,
            symmetric_left: false,
            path: None,
            mode: None,
        });
        return Ok(());
    }
    let empty_tree = object::hash_object(odb.hash(), ObjectKind::Tree, b"")?;
    cli.pending.push(PendingArg {
        oid: empty_tree,
        name: b"HEAD".to_vec(),
        uninteresting: false,
        whence: Whence::Rev,
        symmetric_left: false,
        path: None,
        mode: None,
    });
    Ok(())
}

fn read_index(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    odb: &Odb,
) -> Result<Index> {
    let index_path = Index::path(repository, environment, directory);
    Index::read(&index_path, repository.format.hash, odb.notices())
}

fn load_attributes(
    environment: &Environment,
    repository: &Repository,
    with_index: bool,
) -> Result<Attributes> {
    let mut attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    if repository.work_tree.is_none() && !repository.config.flag("core.bare")?.unwrap_or(false) {
        attributes.set_direction(xgit_core::attributes::Direction::Index);
    }
    let _ = with_index;
    Ok(attributes)
}

fn quote_path_flag(config: &Config) -> Result<bool> {
    Ok(config.flag("core.quotepath")?.unwrap_or(true))
}

fn sha1_ellipsis(environment: &Environment) -> bool {
    environment
        .get("GIT_PRINT_SHA1_ELLIPSIS")
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"yes"))
}

/// The repository a `--no-index` run uses when there is none: an empty object database with no
/// refs, so that content held in memory is the only content there is.
fn detached_repository(environment: &Environment, directory: &Path) -> Result<Repository> {
    let git_dir = directory.join(".git");
    Ok(Repository {
        git_dir: git_dir.clone(),
        common_dir: git_dir.clone(),
        work_tree: None,
        worktree_config_is_bogus: false,
        format: Format {
            version: 0,
            hash: DEFAULT_HASH,
            compat: None,
            refs: RefFormat::Files,
            ref_location: None,
            object_location: None,
            worktree_config: false,
            precious_objects: false,
            partial_clone: None,
            relative_worktrees: false,
            submodule_path_config: false,
        },
        config: Config::load(environment, None)?,
        setup: SetupPaths {
            directory: directory.to_owned(),
            git_dir: Path::new(".git").to_owned(),
            common_dir: Path::new(".git").to_owned(),
        },
    })
}

fn worktree_file_side(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    index: &Index,
    path: &[u8],
    options: &mut DiffOptions,
) -> Result<(Mode, Oid)> {
    let worktree = Worktree::open(repository, environment, odb)?;
    let native = Path::new(OsStr::from_bytes(path));
    let metadata = worktree
        .lstat(path)
        .map_err(|error| Error::io("failed to stat", native, &error))?;
    let mode = worktree.mode(None, &metadata);
    let data = if mode == Mode::SYMLINK {
        fs::read_link(native).map_err(|error| Error::io("readlink", native, &error))?.as_os_str().as_bytes().to_vec()
    } else {
        let raw = fs::read(native).map_err(|error| Error::io("open", native, &error))?;
        let converter = xgit_core::convert::Converter::load(
            environment,
            &repository.config,
            Some(repository),
            odb.notices(),
        )?;
        let sources = Sources { repository: Some(repository), odb: Some(odb), index: Some(index) };
        converter.convert_to_git(sources, path, raw, Storage::HashOnly)?
    };
    let oid = object::hash_object(odb.hash(), ObjectKind::Blob, &data)?;
    options.remember_content(path, data, Some(oid));
    Ok((mode, oid))
}

struct Run<'r> {
    cli: &'r mut Cli,
    repository: &'r Repository,
    odb: &'r Odb,
    names: &'r ObjectNames<'r>,
    environment: &'r Environment,
    directory: &'r Path,
    prefix: &'r [u8],
    max_depth: i64,
    quote_path: bool,
    ellipsis: bool,
}

fn flush_out(context: &mut Context<'_>, options: &DiffOptions, out: &mut Vec<u8>) -> Result<()> {
    if out.is_empty() {
        return Ok(());
    }
    match &options.output_file {
        Some(path) => {
            let path = Path::new(OsStr::from_bytes(path));
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(path)
                .map_err(|error| Error::io("cannot open", path, &error))?;
            file.write_all(out)
                .map_err(|error| Error::io("cannot write", path, &error))?;
        }
        None => context.write(out)?,
    }
    out.clear();
    Ok(())
}

fn make_env<'e>(
    repository: &'e Repository,
    odb: &'e Odb,
    attributes: Option<&'e Attributes>,
    index: Option<&'e Index>,
    quote_path: bool,
    ellipsis: bool,
) -> diff::DiffEnv<'e> {
    diff::DiffEnv {
        odb,
        config: &repository.config,
        attributes,
        sources: Sources { repository: Some(repository), odb: Some(odb), index },
        quote_path,
        ellipsis,
    }
}

impl Run<'_> {
    /// Writes whatever was produced before an error, as upstream prints output before it dies.
    fn finish(&mut self, context: &mut Context<'_>, out: &mut Vec<u8>, result: Result<()>) -> Result<()> {
        let flushed = flush_out(context, &self.cli.diff, out);
        result?;
        flushed
    }

    fn diff_files(&mut self, context: &mut Context<'_>, out: &mut Vec<u8>) -> Result<()> {
        let mut unmerged_stage = 2i64;
        for word in &self.cli.leftover {
            match word.as_slice() {
                b"--base" => unmerged_stage = 1,
                b"--ours" => unmerged_stage = 2,
                b"--theirs" => unmerged_stage = 3,
                b"-q" => {}
                b"-h" => return Err(usage()),
                other => return Err(invalid_option(other)),
            }
        }
        if self.cli.diff.output_format & diff::DIFF_FORMAT_PATCH != 0 && !self.cli.combine_merges() {
            self.cli.diff_merges = DiffMerges::DenseCombined;
        }
        if self.repository.work_tree.is_none() {
            return Err(Error::fatal("this operation must be run in a work tree"));
        }
        if !self.cli.paths.is_empty() {
            self.cli.diff.pathspec =
                resolve_argv_pathspec(self.environment, self.repository, self.prefix, &self.cli.paths)?;
        }
        let index = read_index(self.repository, self.environment, self.directory, self.odb)?;
        let attributes = load_attributes(self.environment, self.repository, true)?;
        let env = make_env(self.repository, self.odb, Some(&attributes), Some(&index), self.quote_path, self.ellipsis);
        self.cli.diff.set_mnemonic_prefix(b"i/", b"w/");
        let flags = DiffFilesOptions {
            unmerged_stage,
            ita_invisible_in_index: true,
            combine_merges: self.cli.combine_merges(),
            dense_combined: self.cli.dense_combined(),
            combined_all_paths: self.cli.combined_all_paths,
        };
        let result = diff_lib::run_diff_files(
            self.repository,
            self.environment,
            self.odb,
            &index,
            &flags,
            &mut self.cli.diff,
            &env,
            out,
        );
        self.finish(context, out, result)
    }

    fn diff_index(&mut self, context: &mut Context<'_>, ent: &Ent, out: &mut Vec<u8>) -> Result<()> {
        let mut cached = false;
        let mut merge_base = false;
        for word in &self.cli.leftover {
            match word.as_slice() {
                b"--cached" | b"--staged" => cached = true,
                b"--merge-base" => merge_base = true,
                _ => return Err(usage()),
            }
        }
        if self.cli.pending.len() != 1 {
            return Err(usage());
        }
        if !self.cli.paths.is_empty() {
            self.cli.diff.pathspec =
                resolve_argv_pathspec(self.environment, self.repository, self.prefix, &self.cli.paths)?;
        }
        let (tree_oid, tree_label) = if merge_base {
            let base = diff_get_merge_base(self.cli, self.names, self.odb, self.odb.notices())?;
            (base, base.to_string().into_bytes())
        } else {
            (ent.oid, ent.name.clone())
        };
        if !cached && self.repository.work_tree.is_none() {
            return Err(Error::fatal("this operation must be run in a work tree"));
        }
        let index = read_index(self.repository, self.environment, self.directory, self.odb)?;
        let attributes = load_attributes(self.environment, self.repository, true)?;
        let env = make_env(self.repository, self.odb, Some(&attributes), Some(&index), self.quote_path, self.ellipsis);
        self.cli.diff.set_mnemonic_prefix(b"c/", if cached { b"i/" } else { b"w/" });
        let flags = DiffIndexOptions {
            cached,
            match_missing: false,
            ita_invisible_in_index: true,
            combine_merges: false,
        };
        let result = diff_lib::run_diff_index(
            self.repository,
            self.environment,
            self.odb,
            &index,
            &tree_oid,
            &tree_label,
            &flags,
            &mut self.cli.diff,
            &env,
            out,
        );
        self.finish(context, out, result)
    }

    fn tree(&mut self, context: &mut Context<'_>, old: Option<Oid>, new: Oid, out: &mut Vec<u8>) -> Result<()> {
        if !self.cli.paths.is_empty() {
            self.cli.diff.pathspec =
                resolve_argv_pathspec(self.environment, self.repository, self.prefix, &self.cli.paths)?;
        }
        let attributes = load_attributes(self.environment, self.repository, false)?;
        let env = make_env(self.repository, self.odb, Some(&attributes), None, self.quote_path, self.ellipsis);
        self.cli.diff.set_mnemonic_prefix(b"a/", b"b/");
        let mut pairs = Vec::new();
        let result = (|| -> Result<()> {
            diff::diff_trees(
                self.odb,
                &mut pairs,
                old,
                Some(new),
                b"",
                &mut self.cli.diff,
                self.max_depth,
            )?;
            diffcore::standard(&mut self.cli.diff, &mut pairs, self.odb)?;
            diff::flush(&mut self.cli.diff, &pairs, &env, out)
        })();
        self.finish(context, out, result)
    }

    fn diff_tree(&mut self, context: &mut Context<'_>, ent0: &Ent, ent1: &Ent, out: &mut Vec<u8>) -> Result<()> {
        let mut merge_base = false;
        for word in &self.cli.leftover {
            match word.as_slice() {
                b"--merge-base" => merge_base = true,
                _ => return Err(usage()),
            }
        }
        let (old, new) = if merge_base {
            let base = diff_get_merge_base(self.cli, self.names, self.odb, self.odb.notices())?;
            (base, self.cli.pending[1].oid)
        } else if ent1.uninteresting {
            (ent1.oid, ent0.oid)
        } else {
            (ent0.oid, ent1.oid)
        };
        self.tree(context, Some(old), new, out)
    }

    fn diff_combined(&mut self, context: &mut Context<'_>, first_non_parent: Option<usize>, ents: &[Ent], out: &mut Vec<u8>) -> Result<()> {
        if !self.cli.leftover.is_empty() {
            return Err(usage());
        }
        let Some(first_non_parent) = first_non_parent else {
            return Err(Error::fatal("no merge given, only parents."));
        };
        if !self.cli.combine_merges() {
            self.cli.diff_merges = DiffMerges::DenseCombined;
        }
        if !self.cli.paths.is_empty() {
            self.cli.diff.pathspec =
                resolve_argv_pathspec(self.environment, self.repository, self.prefix, &self.cli.paths)?;
        }
        let attributes = load_attributes(self.environment, self.repository, false)?;
        let env = make_env(self.repository, self.odb, Some(&attributes), None, self.quote_path, self.ellipsis);
        self.cli.diff.set_mnemonic_prefix(b"a/", b"b/");
        let parents: Vec<Oid> = ents
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != first_non_parent)
            .map(|(_, ent)| ent.oid)
            .collect();
        let result = ents[first_non_parent].oid;
        let request = xgit_core::combined_diff::CombinedDiff {
            parents: &parents,
            result,
            dense: self.cli.dense_combined(),
            combined_all_paths: self.cli.combined_all_paths,
            max_depth: self.max_depth,
        };
        let result = xgit_core::combined_diff::tree_combined(
            self.odb,
            &request,
            &mut self.cli.diff,
            &env,
            out,
        );
        self.finish(context, out, result)
    }

    fn stuff_change(
        &mut self,
        context: &mut Context<'_>,
        old_mode: u16,
        new_mode: u16,
        old_oid: Oid,
        new_oid: Oid,
        old_valid: bool,
        new_valid: bool,
        old_path: Vec<u8>,
        new_path: Vec<u8>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if !old_oid.is_null() && !new_oid.is_null() && old_oid == new_oid && old_mode == new_mode {
            return Ok(());
        }
        let mut fields = (old_mode, new_mode, old_oid, new_oid, old_path, new_path);
        if self.cli.diff.reverse {
            fields = (fields.1, fields.0, fields.3, fields.2, fields.5, fields.4);
        }
        let (old_mode, new_mode, old_oid, new_oid, old_path, new_path) = fields;
        if self.cli.diff.relative_name && self.cli.diff.prefix_length > 0 {
            let prefix = self.cli.diff.prefix.as_deref().unwrap_or_default();
            let matches = |path: &[u8]| {
                path.len() >= prefix.len() && &path[..prefix.len()] == prefix
            };
            if !matches(&old_path) || !matches(&new_path) {
                return Ok(());
            }
        }
        let spec = |path: Vec<u8>, mode: u16, oid: Oid, valid: bool| -> diff::FileSpec {
            if mode == 0 {
                return diff::FileSpec::absent(path, self.odb.hash());
            }
            diff::FileSpec {
                path,
                mode: Mode::from_bits(mode).bits(),
                oid,
                oid_valid: valid,
                rename_used: Default::default(),
            }
        };
        let one = spec(old_path, old_mode, old_oid, old_valid);
        let two = spec(new_path, new_mode, new_oid, new_valid);
        let mut pairs = vec![diff::FilePair::new(one, two)];
        let attributes = load_attributes(self.environment, self.repository, false)?;
        let env = make_env(self.repository, self.odb, Some(&attributes), None, self.quote_path, self.ellipsis);
        let result = (|| -> Result<()> {
            diffcore::standard(&mut self.cli.diff, &mut pairs, self.odb)?;
            diff::flush(&mut self.cli.diff, &pairs, &env, out)
        })();
        self.finish(context, out, result)
    }

    fn diff_blobs(&mut self, context: &mut Context<'_>, blobs: &[BlobArg], out: &mut Vec<u8>) -> Result<()> {
        if !self.cli.leftover.is_empty() {
            return Err(usage());
        }
        let default_mode = Mode::FILE.bits();
        let mode0 = blobs[0].mode.unwrap_or(default_mode);
        let mode1 = blobs[1].mode.unwrap_or(default_mode);
        self.cli.diff.set_mnemonic_prefix(b"a/", b"b/");
        let old_path = blobs[0].blob_path();
        let new_path = blobs[1].blob_path();
        self.stuff_change(
            context,
            mode0,
            mode1,
            blobs[0].oid,
            blobs[1].oid,
            true,
            true,
            old_path,
            new_path,
            out,
        )
    }

    fn diff_blob_file(&mut self, context: &mut Context<'_>, blob: &BlobArg, out: &mut Vec<u8>) -> Result<()> {
        if !self.cli.leftover.is_empty() {
            return Err(usage());
        }
        if self.cli.paths.len() != 1 {
            return Err(usage());
        }
        let path = self.cli.paths[0].clone();
        let root_relative = if self.prefix.is_empty() {
            path.clone()
        } else {
            xgit_core::path::prefix_path(self.repository, self.prefix, &path)?
        };
        let native = Path::new(OsStr::from_bytes(&root_relative));
        let metadata = fs::symlink_metadata(native)
            .map_err(|error| Error::io("failed to stat", native, &error))?;
        let file_type = metadata.file_type();
        if !(file_type.is_file() || file_type.is_symlink()) {
            let mut text = b"'".to_vec();
            text.extend_from_slice(&root_relative);
            text.extend_from_slice(b"': not a regular file or symlink");
            return Err(Error::Fatal(text));
        }
        let index = read_index(self.repository, self.environment, self.directory, self.odb)?;
        if !self.cli.paths.is_empty() {
            self.cli.diff.pathspec =
                resolve_argv_pathspec(self.environment, self.repository, self.prefix, &self.cli.paths)?;
        }
        let (file_mode, file_oid) =
            worktree_file_side(self.repository, self.environment, self.odb, &index, &root_relative, &mut self.cli.diff)?;
        let blob_mode = blob.mode.unwrap_or_else(|| file_mode.bits());
        let old_path = blob.path.clone().unwrap_or_else(|| root_relative.clone());
        self.cli.diff.set_mnemonic_prefix(b"o/", b"w/");
        self.stuff_change(
            context,
            blob_mode,
            file_mode.bits(),
            blob.oid,
            file_oid,
            true,
            true,
            old_path,
            root_relative,
            out,
        )
    }
}

fn parse_no_index_arguments(
    options: &mut DiffOptions,
    words: &[Vec<u8>],
    options_builtin: bool,
    names: Option<&ObjectNames<'_>>,
) -> Result<Vec<Vec<u8>>> {
    let mut paths = Vec::new();
    let mut i = 0usize;
    while i < words.len() {
        let word = words[i].as_slice();
        if word == b"--" {
            paths.extend(words[i + 1..].iter().cloned());
            break;
        }
        if word.len() > 1 && word.first() == Some(&b'-') {
            if word.starts_with(b"--") {
                let (name, value) = match word.iter().position(|&byte| byte == b'=') {
                    Some(at) => (&word[..at], Some(&word[at + 1..])),
                    None => (word, None),
                };
                match &name[2..] {
                    b"no-index" => {}
                    b"find-object" => {
                        let next = words.get(i + 1).map(Vec::as_slice);
                        let (argument, consumed_next) = match (value, next) {
                            (Some(value), _) => (value, false),
                            (None, Some(next)) => (next, true),
                            (None, None) => {
                                let text = b"error: option `find-object' requires a value".to_vec();
                                return Err(Error::Failed { message: text, status: 129 });
                            }
                        };
                        if consumed_next {
                            i += 1;
                        }
                        let Some(names) = names else {
                            return Err(Error::Failed {
                                message: b"--find-object requires a git repository".to_vec(),
                                status: 128,
                            });
                        };
                        let Some(named) = resolve_named(names, argument, Hint::Any)? else {
                            let mut message = b"unable to resolve '".to_vec();
                            message.extend_from_slice(argument);
                            message.push(b'\'');
                            return Err(Error::Failed { message, status: 128 });
                        };
                        options.find_object = Some(named.oid);
                        options.recursive = true;
                        options.tree_in_recursive = true;
                    }
                    other => {
                        let next = words.get(i + 1).map(Vec::as_slice);
                        match diff::options::parse_long(options, other, value, next)? {
                            Some(consumed_next) => {
                                if consumed_next {
                                    i += 1;
                                }
                            }
                            None => {
                                if options_builtin {
                                    return Err(unknown_option(other));
                                }
                                return Err(no_index_usage());
                            }
                        }
                    }
                }
                i += 1;
                continue;
            }
            let bundle = &word[1..];
            let mut at = 0usize;
            let mut unknown = None;
            while at < bundle.len() {
                let ch = char::from(bundle[at]);
                let rest = &bundle[at + 1..];
                let next = words.get(i + 1).map(Vec::as_slice);
                match diff::options::parse_short(options, ch, rest, next)? {
                    Some(diff::options::ShortOutcome::Consumed { took_rest, consumed_next }) => {
                        if consumed_next {
                            i += 1;
                        }
                        if took_rest || consumed_next {
                            break;
                        }
                        at += 1;
                    }
                    None => {
                        unknown = Some(ch);
                        break;
                    }
                }
            }
            if let Some(ch) = unknown {
                if options_builtin {
                    return Err(unknown_switch(ch as u8));
                }
                return Err(no_index_usage());
            }
            i += 1;
            continue;
        }
        paths.extend(words[i..].iter().cloned());
        break;
    }
    Ok(paths)
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1 && matches!(arguments[0].as_bytes(), b"-h" | b"--help-all") {
        return Err(usage_requested());
    }
    let original_directory = context.directory()?.to_owned();
    let found = context.repository_if_any()?;
    let precompose = match &found {
        Some(repository) => Precompose::from_config(&repository.config)?,
        None => {
            let config = Config::load(&context.environment, None)?;
            Precompose::from_config(&config)?
        }
    };
    let startup_prefix = found.as_ref().and_then(|repository| repository.prefix(&original_directory));
    let mut environment = context.environment.clone();
    let git_prefix = startup_prefix
        .as_ref()
        .map(|prefix| precompose.bytes(prefix.as_bytes()))
        .unwrap_or_default();
    environment.set("GIT_PREFIX", OsStr::from_bytes(&git_prefix));
    let words: Vec<Vec<u8>> = arguments.iter().map(|arg| precompose.bytes(arg.as_bytes())).collect();
    let mut no_index = NoIndex::None;
    let mut scan = 0usize;
    while scan < words.len() {
        if words[scan].as_slice() == b"--" {
            scan += 1;
            break;
        }
        if words[scan].as_slice() == b"--no-index" {
            no_index = NoIndex::Explicit;
        }
        if words[scan].first().copied() != Some(b'-') {
            break;
        }
        scan += 1;
    }
    let nongit = found.is_none();
    if no_index == NoIndex::None {
        let outside = match &found {
            None => true,
            Some(repository) => {
                let prefix_bytes =
                    startup_prefix.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default();
                words.len() == scan + 2
                    && (!path_inside_repo(repository, &prefix_bytes, &words[scan])
                        || !path_inside_repo(repository, &prefix_bytes, &words[scan + 1]))
            }
        };
        if outside {
            no_index = NoIndex::Implicit;
        }
    }
    let repository = match found {
        Some(repository) => repository,
        None => detached_repository(&environment, &original_directory)?,
    };
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &environment, &original_directory, &refs)?;
    let notices = odb.notices().clone();
    let mut cli = Cli::new();
    let result = if no_index != NoIndex::None {
        let hash = repository.format.hash;
        let read = cli.diff.read_config(&repository.config, &environment);
        cli.diff.report_pending(odb.notices());
        read?;
        cli.diff.set_runtime(&environment, &repository, odb.notices())?;
        cli.diff.init_stat_widths(&repository.config, &environment)?;
        cli.diff.allow_external = true;
        cli.diff.allow_textconv = true;
        let default_abbrev = core_abbrev(&repository.config, hash)?;
        let auto = if nongit { 7 } else { odb.default_digits().unwrap_or(7) };
        cli.diff.abbrev = default_abbrev.unwrap_or(auto);
        let explicit = no_index == NoIndex::Explicit;
        let no_index_names = if nongit {
            None
        } else {
            Some(ObjectNames::new(&repository, &environment, &original_directory, &refs, &odb))
        };
        let paths = parse_no_index_arguments(&mut cli.diff, &words, explicit, no_index_names.as_ref())?;
        let attributes = Some(load_attributes(&environment, &repository, false)?);
        let env = diff::DiffEnv {
            odb: &odb,
            config: &repository.config,
            attributes: attributes.as_ref(),
            sources: Sources { repository: Some(&repository), odb: Some(&odb), index: None },
            quote_path: quote_path_flag(&repository.config)?,
            ellipsis: sha1_ellipsis(&environment),
        };
        let mut out = Vec::new();
        let request = xgit_core::diff_noindex::Request {
            options: &mut cli.diff,
            environment: &environment,
            paths: &paths,
            implicit: no_index == NoIndex::Implicit,
        };
        let status = xgit_core::diff_noindex::run(request, &env, &mut out);
        let flushed = if let Some(path) = &cli.diff.output_file {
            let path = Path::new(OsStr::from_bytes(path));
            let previous = std::fs::read(path).unwrap_or_default();
            let mut file = std::fs::File::create(path)
                .map_err(|error| Error::io("cannot open", path, &error))?;
            let _ = previous;
            file.write_all(&out)
                .map_err(|error| Error::io("cannot write", path, &error))
                .map(|_| ())
        } else {
            flush_out(context, &cli.diff, &mut out)
        };
        match status {
            Ok(value) => {
                flushed?;
                Ok(value)
            }
            Err(error) => Err(error),
        }
    } else {
        run_in_repository(context, repository, refs, odb, cli, &words, &original_directory, &environment)
    };
    let _ = notices.write_to(&mut std::io::stderr().lock());
    result
}

#[allow(clippy::too_many_arguments)]
fn run_in_repository(
    context: &mut Context<'_>,
    repository: Repository,
    refs: Refs,
    odb: Odb,
    mut cli: Cli,
    words: &[Vec<u8>],
    original_directory: &Path,
    environment: &Environment,
) -> Result<u8> {
    let precompose = Precompose::from_config(&repository.config)?;
    let prefix_os = repository.prefix(original_directory);
    let mut prefix: Vec<u8> = Vec::new();
    let mut in_work_tree = false;
    if let Some(value) = prefix_os {
        if repository.work_tree.is_some() {
            context.enter_work_tree(&repository)?;
        }
        prefix = precompose.bytes(value.as_bytes());
        in_work_tree = true;
    }
    let directory = context.directory()?.to_owned();
    let names = ObjectNames::new(&repository, environment, &directory, &refs, &odb);
    let read = cli.diff.read_config(&repository.config, environment);
    cli.diff.report_pending(odb.notices());
    read?;
    cli.diff.set_runtime(environment, &repository, odb.notices())?;
    cli.diff.init_stat_widths(&repository.config, environment)?;
    cli.diff.allow_external = true;
    cli.diff.allow_textconv = true;
    let hash = repository.format.hash;
    let default_abbrev = core_abbrev(&repository.config, hash)?;
    let auto = odb.default_digits().unwrap_or(7);
    cli.diff.abbrev = default_abbrev.unwrap_or(auto);
    let parse_context = ParseContext {
        names: &names,
        odb: &odb,
        prefix: &prefix,
        in_work_tree,
    };
    parse_arguments(&mut cli, words, &parse_context)?;
    if !prefix.is_empty() {
        cli.diff.prefix = Some(prefix.clone());
    }
    if let Some(raw) = cli.diff.output_file.take() {
        let resolved = if raw.first() == Some(&b'/') {
            raw
        } else {
            [prefix.as_slice(), raw.as_slice()].concat()
        };
        let path = Path::new(OsStr::from_bytes(&resolved));
        std::fs::File::create(path).map_err(|error| Error::io("cannot open", path, &error))?;
        cli.diff.output_file = Some(resolved);
    }
    if cli.diff.output_format == 0 {
        cli.diff.output_format = diff::DIFF_FORMAT_PATCH;
    }
    cli.diff.finalize(hash, &repository.config)?;
    cli.diff.recursive = true;
    cli.diff.rotate_to_strict = true;
    if cli.merges_imply_patch && cli.diff.output_format & !diff::DIFF_FORMAT_NO_OUTPUT == 0 {
        cli.diff.output_format = diff::DIFF_FORMAT_PATCH;
    } else if cli.merges_need_diff && cli.diff.output_format == 0 {
        cli.diff.output_format = diff::DIFF_FORMAT_PATCH;
    }
    if cli.pending.is_empty() {
        let cached = cli.leftover.iter().any(|word| matches!(word.as_slice(), b"--cached" | b"--staged"));
        if cached {
            add_head_to_pending(&mut cli, &names, &odb)?;
        }
    }
    let (skip, warning) = symdiff_prepare(&cli)?;
    if let Some(text) = warning {
        odb.notices().warning(text);
    }
    let mut ent: Vec<Ent> = Vec::new();
    let mut blobs: Vec<BlobArg> = Vec::new();
    let mut first_non_parent: Option<usize> = None;
    for (index, pending) in cli.pending.iter().enumerate() {
        if skip.get(index).copied().unwrap_or(false) {
            continue;
        }
        let Some((peeled, object)) = odb.peel_tags(&pending.oid)? else {
            let mut text = b"invalid object '".to_vec();
            text.extend_from_slice(&pending.name);
            text.extend_from_slice(b"' given.");
            return Err(Error::Fatal(text));
        };
        match object.kind {
            ObjectKind::Commit => {
                let Some(commit) = odb.commit(&peeled)? else {
                    let mut text = b"unable to read tree object for commit '".to_vec();
                    text.extend_from_slice(&pending.name);
                    text.push(b'\'');
                    return Err(Error::Fatal(text));
                };
                if skip.get(index).copied().unwrap_or(false) {
                    continue;
                }
                ent.push(Ent { oid: commit.tree, name: pending.name.clone(), uninteresting: pending.uninteresting });
                if first_non_parent.is_none() && pending.whence != Whence::ParentsOnly {
                    first_non_parent = Some(ent.len() - 1);
                }
            }
            ObjectKind::Tree => {
                ent.push(Ent { oid: peeled, name: pending.name.clone(), uninteresting: pending.uninteresting });
                if first_non_parent.is_none() && pending.whence != Whence::ParentsOnly {
                    first_non_parent = Some(ent.len() - 1);
                }
            }
            ObjectKind::Blob => {
                if blobs.len() >= 2 {
                    let mut text = b"more than two blobs given: '".to_vec();
                    text.extend_from_slice(&pending.name);
                    text.extend_from_slice(b"'");
                    return Err(Error::Fatal(text));
                }
                blobs.push(BlobArg {
                    oid: peeled,
                    name: pending.name.clone(),
                    path: pending.path.clone(),
                    mode: pending.mode,
                });
            }
            other => {
                let mut text = b"unhandled object '".to_vec();
                text.extend_from_slice(&pending.name);
                text.extend_from_slice(b"' given.");
                let _ = other;
                return Err(Error::Fatal(text));
            }
        }
    }
    let max_depth = repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(diff::DEFAULT_MAX_TREE_DEPTH);
    let mut runner = Run {
        cli: &mut cli,
        repository: &repository,
        odb: &odb,
        names: &names,
        environment,
        directory: &directory,
        prefix: &prefix,
        max_depth,
        quote_path: quote_path_flag(&repository.config)?,
        ellipsis: sha1_ellipsis(environment),
    };
    let mut out = Vec::new();
    if ent.is_empty() {
        match blobs.len() {
            0 => runner.diff_files(context, &mut out)?,
            1 => runner.diff_blob_file(context, &blobs[0], &mut out)?,
            2 => {
                if !runner.cli.paths.is_empty() {
                    return Err(usage());
                }
                runner.diff_blobs(context, &blobs, &mut out)?;
            }
            _ => return Err(usage()),
        }
    } else if !blobs.is_empty() {
        return Err(usage());
    } else if ent.len() == 1 {
        runner.diff_index(context, &ent[0], &mut out)?;
    } else if ent.len() == 2 {
        runner.diff_tree(context, &ent[0], &ent[1], &mut out)?;
    } else {
        runner.diff_combined(context, first_non_parent, &ent, &mut out)?;
    }
    let mut status = 0u8;
    warn_rename_limit(&runner.cli.diff, &odb);
    if runner.cli.diff.exit_with_status && runner.cli.diff.has_changes {
        status |= 1;
    }
    if runner.cli.diff.output_format & diff::DIFF_FORMAT_CHECKDIFF != 0
        && runner.cli.diff.check_failed
    {
        status |= 2;
    }
    Ok(status)
}

/// Upstream `symdiff_prepare`: marks pending entries to skip and reports multiple bases.
fn symdiff_prepare(cli: &Cli) -> Result<(Vec<bool>, Option<Vec<u8>>)> {
    let mut skip = vec![false; cli.pending.len()];
    let mut is_symdiff = false;
    let mut basecount = 0usize;
    let mut othercount = 0usize;
    let mut lpos: Option<usize> = None;
    let mut rpos: Option<usize> = None;
    let mut basepos: Option<usize> = None;
    for (index, pending) in cli.pending.iter().enumerate() {
        match pending.whence {
            Whence::MergeBase => {
                if basepos.is_none() {
                    basepos = Some(index);
                }
                basecount += 1;
                skip[index] = true;
            }
            Whence::Left => {
                if lpos.is_some() {
                    return Err(usage());
                }
                lpos = Some(index);
                if pending.symmetric_left {
                    is_symdiff = true;
                    skip[index] = true;
                }
            }
            Whence::Right => {
                if rpos.is_some() {
                    return Err(usage());
                }
                rpos = Some(index);
            }
            Whence::Rev | Whence::ParentsOnly => othercount += 1,
        }
    }
    if lpos.is_some() && othercount > 0 {
        return Err(usage());
    }
    if !is_symdiff {
        return Ok((vec![false; cli.pending.len()], None));
    }
    let lpos = lpos.ok_or_else(usage)?;
    let rpos = rpos.ok_or_else(usage)?;
    let left = &cli.pending[lpos].name;
    let right = &cli.pending[rpos].name;
    if basecount == 0 {
        let mut text = left.clone();
        text.extend_from_slice(b"...");
        text.extend_from_slice(right);
        text.extend_from_slice(b": no merge base");
        return Err(Error::Fatal(text));
    }
    let basepos = basepos.ok_or_else(usage)?;
    skip[basepos] = false;
    let warning = if basecount > 1 {
        let mut text = left.clone();
        text.extend_from_slice(b"...");
        text.extend_from_slice(right);
        text.extend_from_slice(b": multiple merge bases, using ");
        text.extend_from_slice(&cli.pending[basepos].name);
        Some(text)
    } else {
        None
    };
    Ok((skip, warning))
}
