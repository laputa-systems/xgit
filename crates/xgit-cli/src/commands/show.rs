//! `git show`: show commits, tags, trees and blobs. Ported from upstream
//! `builtin/log.c` with the revision options of `revision.c`.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal as _, Read as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::attributes::{Attributes, Direction, Sources};
use xgit_core::color::ColorBool;
use xgit_core::config::Config;
use xgit_core::convert::Converter;
use xgit_core::date::{self, DateMode, DateModeType};
use xgit_core::diff::{self, Options as DiffOptions};
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::grep::{self, GrepOptions, HeaderField, PatternToken};
use xgit_core::graph::{Graph, GraphCommit, GraphOptions};
use xgit_core::ident;
use xgit_core::index::Index;
use xgit_core::log_tree::{self, DecorationFilter, LogTree, LogTreeOptions};
use xgit_core::mailmap::Mailmap;
use xgit_core::notes::{self, DisplayOptions, Notes};
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, BranchKind, Hint, ObjectNames, Options as NameOptions, copy_branchname};
use xgit_core::odb::{Odb, Tag};
use xgit_core::oid::Oid;
use xgit_core::pathspec::{self, Magic, ParseOptions, Pathspec};
use xgit_core::repository::Repository;
use xgit_core::pretty::{self, CommitFormat, FormatSpec, PrettyCommit, ReflogView};
use xgit_core::refs::{Refs, Resolution, Target};
use xgit_core::reflog::walk::{self, Selector};
use xgit_core::revwalk::{Revision, SortOrder, BOUNDARY, BOTTOM, UNINTERESTING};
use xgit_core::tree;
use xgit_core::userdiff::{Textconv, UserDiff};
use xgit_core::{Error, Result};

use crate::context::Context;

fn fatal(text: impl Into<Vec<u8>>) -> Error {
    Error::Fatal(text.into())
}

fn output_indicator_field(arg: &[u8]) -> Option<usize> {
    let key = match arg.iter().position(|&byte| byte == b'=') {
        Some(at) => &arg[..at],
        None => arg,
    };
    match key {
        b"--output-indicator-new" => Some(0),
        b"--output-indicator-old" => Some(1),
        b"--output-indicator-context" => Some(2),
        _ => None,
    }
}

fn usage_text(help_all: bool) -> Vec<u8> {
    let mut text = b"usage: git log [<options>] [<revision-range>] [[--] <path>...]\n   or: git show [<options>] <object>...\n\n    -q, --[no-]quiet      suppress diff output\n    --[no-]source         show source\n    --[no-]use-mailmap    use mail map file\n".to_vec();
    if help_all && !xgit_core::BREAKING_CHANGES {
        text.extend_from_slice(b"    --[no-]i-still-use-this\n                          <use this deprecated command>\n");
    }
    text.extend_from_slice(
        b"    --[no-]mailmap        alias of --use-mailmap\n    --clear-decorations   clear all previously-defined decoration filters\n    --[no-]decorate-refs <pattern>\n                          only decorate refs that match <pattern>\n    --[no-]decorate-refs-exclude <pattern>\n                          do not decorate refs that match <pattern>\n    --[no-]decorate[=...] decorate options\n    -L <range:file>       trace the evolution of line range <start>,<end> or function :<funcname> in <file>\n\n",
    );
    text
}

fn usage_if_asked(arguments: &[OsString]) -> Result<()> {
    match arguments {
        [word] if word == "-h" || word == "--help-all" => Err(Error::Usage {
            text: usage_text(word == "--help-all"),
            requested: true,
        }),
        _ => Ok(()),
    }
}

fn unrecognized(arg: &[u8]) -> Error {
    fatal(message([&"unrecognized argument: " as _, &arg as _]))
}

fn parse_count(text: &[u8]) -> Result<i64> {
    let text_str = String::from_utf8_lossy(text);
    match text_str.parse::<i64>() {
        Ok(value) => Ok(value),
        Err(_) => Err(fatal(format!("'{text_str}': not an integer"))),
    }
}

fn parse_age(text: &[u8]) -> Result<i64> {
    let text_str = String::from_utf8_lossy(text);
    match text_str.parse::<i64>() {
        Ok(value) => Ok(value),
        Err(_) => Err(fatal(format!("'{text_str}': not a number of seconds since epoch"))),
    }
}

fn long_value(argv: &[Vec<u8>], i: &mut usize, name: &str, arg: &[u8]) -> Result<Option<Vec<u8>>> {
    let prefix = format!("--{name}");
    if arg == prefix.as_bytes() {
        *i += 1;
        let Some(value) = argv.get(*i) else {
            return Err(Error::Failed {
                message: format!("error: option `--{name}' requires a value").into_bytes(),
                status: 129,
            });
        };
        return Ok(Some(value.clone()));
    }
    let with_eq = format!("--{name}=");
    if let Some(value) = arg.strip_prefix(with_eq.as_bytes()) {
        return Ok(Some(value.to_vec()));
    }
    Ok(None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DecorationStyle {
    None,
    Short,
    Full,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FollowMode {
    None,
    Renames,
    Merges,
}

fn parse_decoration_style(value: &[u8], interactive: bool) -> Option<DecorationStyle> {
    if let Some(flag) = xgit_core::config::parse_bool(value) {
        return Some(if flag { DecorationStyle::Short } else { DecorationStyle::None });
    }
    match value {
        b"full" => Some(DecorationStyle::Full),
        b"short" => Some(DecorationStyle::Short),
        b"auto" => Some(if interactive { DecorationStyle::Short } else { DecorationStyle::None }),
        _ => None,
    }
}

struct LogConfig {
    fmt_pretty: Option<Vec<u8>>,
    default_abbrev_commit: bool,
    default_show_root: bool,
    default_follow: FollowMode,
    default_show_signature: bool,
    use_mailmap: bool,
    decoration_style: DecorationStyle,
    default_date_mode: Option<Vec<u8>>,
    graph_indent: bool,
    diff_merges_default: DiffMergesDefault,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffMergesDefault {
    None,
    Separate,
    FirstParent,
    Combined,
    DenseCombined,
    Remerge,
}

fn read_log_config(config: &Config, interactive: bool) -> Result<LogConfig> {
    let mut cfg = LogConfig {
        fmt_pretty: None,
        default_abbrev_commit: false,
        default_show_root: true,
        default_follow: FollowMode::None,
        default_show_signature: false,
        use_mailmap: true,
        decoration_style: if interactive { DecorationStyle::Short } else { DecorationStyle::None },
        default_date_mode: None,
        graph_indent: true,
        diff_merges_default: DiffMergesDefault::Separate,
    };
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"format.pretty" => cfg.fmt_pretty = Some(entry.string()?.to_vec()),
            b"log.abbrevcommit" => cfg.default_abbrev_commit = entry.flag()?,
            b"log.showroot" => cfg.default_show_root = entry.flag()?,
            b"log.follow" => {
                let value = entry.value.as_deref();
                let Some(value) = value else {
                    return Err(Error::Failed {
                        message: b"missing value for 'log.follow'".to_vec(),
                        status: 128,
                    });
                };
                if let Some(flag) = xgit_core::config::parse_bool(value) {
                    cfg.default_follow = if flag { FollowMode::Renames } else { FollowMode::None };
                } else if value == b"merges" {
                    cfg.default_follow = FollowMode::Merges;
                } else {
                    let mut text = b"invalid value for 'log.follow': '".to_vec();
                    text.extend_from_slice(value);
                    text.push(b'\'');
                    return Err(Error::Failed { message: text, status: 128 });
                }
            }
            b"log.showsignature" => cfg.default_show_signature = entry.flag()?,
            b"log.mailmap" => cfg.use_mailmap = entry.flag()?,
            b"log.date" => cfg.default_date_mode = Some(entry.string()?.to_vec()),
            b"log.decorate" => {
                cfg.decoration_style = match entry.value.as_deref() {
                    None => DecorationStyle::Short,
                    Some(value) => parse_decoration_style(value, interactive)
                        .unwrap_or(DecorationStyle::None),
                };
            }
            b"log.graphindent" => cfg.graph_indent = entry.flag()?,
            b"log.diffmerges" => {
                let value = entry.string()?.to_vec();
                match value.as_slice() {
                    b"off" | b"none" => cfg.diff_merges_default = DiffMergesDefault::None,
                    b"separate" => cfg.diff_merges_default = DiffMergesDefault::Separate,
                    b"1" | b"first-parent" => cfg.diff_merges_default = DiffMergesDefault::FirstParent,
                    b"c" | b"combined" => cfg.diff_merges_default = DiffMergesDefault::Combined,
                    b"cc" | b"dense-combined" => cfg.diff_merges_default = DiffMergesDefault::DenseCombined,
                    b"r" | b"remerge" => cfg.diff_merges_default = DiffMergesDefault::Remerge,
                    b"m" | b"on" => {}
                    _ => return Err(Error::Fatal(entry.refusal())),
                }
            }
            _ => {}
        }
    }
    Ok(cfg)
}

struct Cli<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    refs: &'a Refs,
    odb: &'a Odb,
    names: &'a ObjectNames<'a>,
    config: &'a Config,
    revision: Revision<'a>,
    interactive: bool,
    flags: u32,
    format: FormatSpec,
    format_given: bool,
    abbrev: Option<usize>,
    abbrev_commit: bool,
    abbrev_commit_given: bool,
    date_mode: DateMode,
    date_mode_explicit: bool,
    expand_tabs: i64,
    expand_tabs_default: i64,
    encoding_explicit: Option<Vec<u8>>,
    color_choice: Option<ColorBool>,
    decoration_style: DecorationStyle,
    decoration_given: bool,
    decorate_include: Vec<Vec<u8>>,
    decorate_exclude: Vec<Vec<u8>>,
    use_default_decoration_filter: bool,
    follow: FollowMode,
    follow_explicit: bool,
    follow_disabled: bool,
    diff: DiffOptions,
    grep: GrepOptions,
    source: bool,
    use_mailmap: bool,
    show_signature: bool,
    graph: bool,
    graph_max_lanes: i64,
    graph_indent: Option<bool>,
    graph_indent_set: bool,
    track_linear: bool,
    break_bar: Vec<u8>,
    combine_merges: bool,
    dense_combined: bool,
    separate_merges: bool,
    first_parent_merges: bool,
    combined_all_paths: bool,
    explicit_diff_merges: bool,
    diff_merges_default: DiffMergesDefault,
    notes: DisplayOptions,
    show_notes: bool,
    show_notes_given: bool,
    show_notes_by_default: bool,
    use_reflog_filter: bool,
    merges_need_diff: bool,
    merges_imply_patch: bool,
    max_count_oldest: Option<i64>,
    max_count_type: u8,
    skip_given: bool,
    max_count_given: bool,
    diff_enabled: bool,
    log_size: bool,
    show_root_diff: bool,
    no_commit_id: bool,
    always_show_header: bool,
    full_diff: bool,
    quiet: bool,
    verbose_header: bool,
    saw_g: bool,
    saw_s: bool,
    find_object_set: bool,
    default_follow: FollowMode,
    graph_indent_config: bool,
    simplify_by_decoration: bool,
    source_map: HashMap<Oid, Vec<u8>>,
    ambiguous_args: Vec<Vec<u8>>,
    /// Upstream `is_inside_work_tree`: the starting directory is inside the worktree.
    inside_work_tree: bool,
    /// Upstream `is_inside_git_dir`: the starting directory is inside the git dir.
    inside_git_dir: bool,
    path_arguments: Vec<Vec<u8>>,
    seen_dashdash: bool,
    end_of_options: bool,
    walk_reflogs: bool,
    reflog_args: Vec<Vec<u8>>,
    show_merge: bool,
    read_stdin_done: bool,
    pending_names: Vec<Vec<u8>>,
    textconv_cmdline: bool,
}

impl<'a> Cli<'a> {
    fn peeled_oid(&self, oid: Oid) -> Oid {
        match self.odb.peel_tags(&oid) {
            Ok(Some((peeled, _))) => peeled,
            _ => oid,
        }
    }

    fn add_source(&mut self, arg: &[u8], flags: u32) {
        let _ = flags;
        if arg.contains(&b'.') {
            let bytes = arg;
            if let Some(at) = bytes.windows(2).position(|pair| pair == b"..") {
                let mut right = &bytes[at + 2..];
                let symmetric = right.first() == Some(&b'.');
                if symmetric {
                    right = &right[1..];
                }
                let left = if at == 0 { b"HEAD".as_slice() } else { &bytes[..at] };
                if let Ok(Some(oid)) = self.revision.resolve_committish(left) {
                    let oid = self.peeled_oid(oid);
                    self.source_map.insert(oid, left.to_vec());
                }
                let _ = symmetric;
                let right_name = if right.is_empty() { b"HEAD".as_slice() } else { right };
                if let Ok(Some(oid)) = self.revision.resolve_committish(right_name) {
                    let oid = self.peeled_oid(oid);
                    self.source_map.insert(oid, right_name.to_vec());
                }
                return;
            }
        }
        let name = if let Some(rest) = arg.strip_prefix(b"^") { rest } else { arg };
        if let Ok(Some(oid)) = self.revision.resolve_committish(name) {
            let oid = self.peeled_oid(oid);
            self.source_map.insert(oid, name.to_vec());
        }
    }

    fn add_revision_arg(&mut self, arg: &[u8]) -> Result<bool> {
        let accepted = self.revision.add_revision_arg(arg, self.flags)?;
        if accepted {
            self.pending_names.push(arg.to_vec());
            if !self.seen_dashdash
                && !self.end_of_options
                && self.inside_work_tree
                && !self.inside_git_dir
            {
                let check_name = if let Some(rest) = arg.strip_prefix(b"^") { rest } else { arg };
                if check_name.first() != Some(&b'-') && self.check_filename(check_name) {
                    self.ambiguous_args.push(arg.to_vec());
                }
            }
            self.add_source(arg, self.flags);
        }
        Ok(accepted)
    }

    fn check_filename(&self, arg: &[u8]) -> bool {
        let mut path = arg;
        if let Some(rest) = arg.strip_prefix(b":/") {
            if rest.is_empty() {
                return true;
            }
            path = rest;
        } else if let Some(rest) = arg.strip_prefix(b":!").or_else(|| arg.strip_prefix(b":^")) {
            if rest.is_empty() {
                return true;
            }
            path = rest;
        }
        let path = Path::new(std::ffi::OsStr::from_bytes(path));
        std::fs::symlink_metadata(path).is_ok()
    }

    fn looks_like_pathspec(arg: &[u8]) -> bool {
        let mut escaped = false;
        for &byte in arg {
            if escaped {
                escaped = false;
                continue;
            }
            match byte {
                b'\\' => escaped = true,
                b'*' | b'?' | b'[' => return true,
                _ => {}
            }
        }
        arg.starts_with(b":(")
    }

    fn verify_filename(&self, arg: &[u8], diagnose: bool) -> Result<()> {
        if arg.starts_with(b"-") {
            return Err(fatal(
                [b"option '".as_slice(), arg, b"' must come before non-option arguments"].concat(),
            ));
        }
        if Self::looks_like_pathspec(arg) || self.check_filename(arg) {
            return Ok(());
        }
        if !diagnose {
            return Err(fatal(
                [
                    arg,
                    b": no such path in the working tree.\nUse 'git <command> -- <path>...' to specify paths that do not exist locally.",
                ]
                .concat(),
            ));
        }
        let mut text = b"ambiguous argument '".to_vec();
        text.extend_from_slice(arg);
        text.extend_from_slice(
            b"': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'",
        );
        Err(Error::Fatal(text))
    }

    fn set_format(&mut self, arg: Option<&[u8]>) -> Result<()> {
        let spec = pretty::parse_format(arg, self.config)?;
        if arg.is_some_and(format_is_named) {
            self.expand_tabs_default = spec.expand_tabs_default as i64;
        }
        if let Some(kind) = spec.default_date_mode
            && !self.date_mode_explicit
        {
            self.date_mode = DateMode::from_type(kind);
        }
        self.format = spec;
        Ok(())
    }

    fn apply_diff_long(&mut self, name: &[u8], value: Option<&[u8]>, next: Option<&[u8]>, i: &mut usize) -> Result<bool> {
        let consumed = diff::options::parse_long(&mut self.diff, name, value, next)?;
        match consumed {
            Some(true) => {
                *i += 1;
                Ok(true)
            }
            Some(false) => Ok(true),
            None => Ok(false),
        }
    }

    fn parse_grep_value(&mut self, argv: &[Vec<u8>], i: &mut usize, name: &str, arg: &[u8]) -> Result<bool> {
        let Some(value) = long_value(argv, i, name, arg)? else { return Ok(false) };
        match name {
            "grep" => grep::append_pattern(&mut self.grep, &value, Some(b"command line"), 0, PatternToken::PatternBody),
            "grep-reflog" => {
                self.use_reflog_filter = true;
                grep::append_header_pattern(&mut self.grep, HeaderField::Reflog, &value);
            }
            "author" => grep::append_header_pattern(&mut self.grep, HeaderField::Author, &value),
            "committer" => grep::append_header_pattern(&mut self.grep, HeaderField::Committer, &value),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn revision_pseudo(&mut self, argv: &[Vec<u8>], i: &mut usize, arg: &[u8]) -> Result<bool> {
        if arg == b"--all" {
            self.revision.add_all_refs(self.flags)?;
            for reference in self.refs.list(b"refs/")? {
                let oid = self.peeled_oid(reference.oid);
                self.source_map.insert(oid, reference.name.clone());
            }
            if let Resolution::Found { oid, .. } = self.refs.resolve(b"HEAD")? {
                self.source_map.insert(oid, b"HEAD".to_vec());
            }
            return Ok(true);
        }
        if arg == b"--branches" {
            self.revision.add_branch_refs(None, self.flags)?;
            for reference in self.refs.list(b"refs/heads/")? {
                if let Some(short) = reference.name.strip_prefix(b"refs/heads/") {
                    let oid = self.peeled_oid(reference.oid);
                    self.source_map.insert(oid, short.to_vec());
                }
            }
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--branches=") {
            self.revision.add_branch_refs(Some(pattern), self.flags)?;
            for reference in self.refs.list(b"refs/heads/")? {
                if let Some(short) = reference.name.strip_prefix(b"refs/heads/") {
                    let oid = self.peeled_oid(reference.oid);
                    self.source_map.insert(oid, short.to_vec());
                }
            }
            return Ok(true);
        }
        if arg == b"--tags" {
            self.revision.add_tag_refs(None, self.flags)?;
            for reference in self.refs.list(b"refs/tags/")? {
                if let Some(short) = reference.name.strip_prefix(b"refs/tags/") {
                    let oid = self.peeled_oid(reference.oid);
                    self.source_map.insert(oid, short.to_vec());
                }
            }
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--tags=") {
            self.revision.add_tag_refs(Some(pattern), self.flags)?;
            return Ok(true);
        }
        if arg == b"--remotes" {
            self.revision.add_remote_refs(None, self.flags)?;
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--remotes=") {
            self.revision.add_remote_refs(Some(pattern), self.flags)?;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "glob", arg)? {
            self.revision.add_glob_refs(&value, self.flags)?;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "exclude", arg)? {
            self.revision.add_exclude(&value);
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "exclude-hidden", arg)? {
            self.revision.add_exclude_hidden(&value)?;
            return Ok(true);
        }
        if arg == b"--bisect" {
            self.revision.add_bisect_refs(self.flags)?;
            let terms_path = self.repository.git_dir.join("BISECT_TERMS");
            let (bad, good) = match std::fs::read(&terms_path) {
                Ok(data) => {
                    let mut lines = data.split(|&byte| byte == b'\n');
                    let bad = lines.next().unwrap_or_default().to_vec();
                    let good = lines.next().unwrap_or_default().to_vec();
                    (bad, good)
                }
                Err(_) => (b"bad".to_vec(), b"good".to_vec()),
            };
            for term in [bad, good] {
                let mut prefix = b"refs/bisect/".to_vec();
                prefix.extend_from_slice(&term);
                for reference in self.refs.list(&prefix)? {
                    let oid = match self.refs.resolve(&reference.name)? {
                        Resolution::Found { oid, .. } => oid,
                        _ => continue,
                    };
                    self.source_map.entry(oid).or_insert(reference.name.clone());
                }
            }
            return Ok(true);
        }
        if arg == b"--reflog" {
            self.revision.add_reflogs_to_pending(self.flags)?;
            return Ok(true);
        }
        if arg == b"--not" {
            self.flags ^= UNINTERESTING | BOTTOM;
            return Ok(true);
        }
        if arg == b"--no-walk" {
            self.revision.options_mut().no_walk = true;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--no-walk=") {
            self.revision.options_mut().no_walk = true;
            match value {
                b"sorted" => self.revision.options_mut().unsorted_input = false,
                b"unsorted" => self.revision.options_mut().unsorted_input = true,
                _ => {
                    return Err(Error::Failed {
                        message: b"invalid argument to --no-walk".to_vec(),
                        status: 129,
                    })
                }
            }
            return Ok(true);
        }
        if arg == b"--do-walk" {
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        Ok(false)
    }

    fn revision_option(&mut self, argv: &[Vec<u8>], i: &mut usize, arg: &[u8]) -> Result<bool> {
        if let Some(value) = long_value(argv, i, "max-count", arg)? {
            if self.max_count_type == 1 {
                return Err(fatal(
                    "options '--max-count' and '--max-count-oldest' cannot be used together",
                ));
            }
            let n = parse_count(&value)?;
            self.max_count_given = true;
            self.revision.options_mut().max_count = n;
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "max-count-oldest", arg)? {
            if self.max_count_given {
                return Err(fatal(
                    "options '--max-count' and '--max-count-oldest' cannot be used together",
                ));
            }
            if self.skip_given {
                return Err(fatal(
                    "options '--skip' and '--max-count-oldest' cannot be used together",
                ));
            }
            self.max_count_oldest = Some(parse_count(&value)?);
            self.max_count_type = 1;
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "skip", arg)? {
            if self.max_count_type == 1 {
                return Err(fatal(
                    "options '--skip' and '--max-count-oldest' cannot be used together",
                ));
            }
            self.skip_given = true;
            self.revision.options_mut().skip_count = parse_count(&value)?;
            return Ok(true);
        }
        if let Some(rest) = arg.strip_prefix(b"-")
            && !rest.is_empty()
            && rest[0].is_ascii_digit()
        {
            self.max_count_given = true;
            self.revision.options_mut().max_count = parse_count(rest)?;
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        if arg == b"-n" {
            if *i + 1 >= argv.len() {
                return Err(Error::Failed {
                    message: b"-n requires an argument".to_vec(),
                    status: 129,
                });
            }
            *i += 1;
            self.max_count_given = true;
            self.revision.options_mut().max_count = parse_count(&argv[*i])?;
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        if let Some(rest) = arg.strip_prefix(b"-n") {
            self.max_count_given = true;
            self.revision.options_mut().max_count = parse_count(rest)?;
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "max-age", arg)? {
            self.revision.options_mut().max_age = parse_age(&value)?;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "min-age", arg)? {
            self.revision.options_mut().min_age = parse_age(&value)?;
            return Ok(true);
        }
        for (name, field) in [("since", 0u8), ("after", 0u8), ("until", 1u8), ("before", 1u8), ("since-as-filter", 2u8)] {
            if let Some(value) = long_value(argv, i, name, arg)? {
                let now = date::now(self.environment);
                let time = date::approxidate(&value, now);
                match field {
                    0 => self.revision.options_mut().max_age = time,
                    1 => self.revision.options_mut().min_age = time,
                    _ => self.revision.options_mut().max_age_as_filter = time,
                }
                return Ok(true);
            }
        }
        if arg == b"--first-parent" {
            self.revision.options_mut().first_parent_only = true;
            return Ok(true);
        }
        if arg == b"--exclude-first-parent-only" {
            self.revision.options_mut().exclude_first_parent_only = true;
            return Ok(true);
        }
        if arg == b"--ancestry-path" {
            let options_mut = self.revision.options_mut();
            options_mut.ancestry_path = true;
            options_mut.simplify_history = false;
            options_mut.limited = true;
            options_mut.ancestry_path_implicit_bottoms = true;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--ancestry-path=") {
            let Some(oid) = self.revision.resolve_committish(value)? else {
                return Err(Error::Failed {
                    message: [b"could not get commit for --ancestry-path argument ".as_slice(), value].concat(),
                    status: 128,
                });
            };
            let options_mut = self.revision.options_mut();
            options_mut.ancestry_path = true;
            options_mut.simplify_history = false;
            options_mut.limited = true;
            options_mut.ancestry_path_bottoms.push(oid);
            return Ok(true);
        }
        if arg == b"--topo-order" {
            let options_mut = self.revision.options_mut();
            options_mut.sort_order = SortOrder::GraphOrder;
            options_mut.topo_order = true;
            return Ok(true);
        }
        if arg == b"--date-order" {
            let options_mut = self.revision.options_mut();
            options_mut.sort_order = SortOrder::CommitDate;
            options_mut.topo_order = true;
            return Ok(true);
        }
        if arg == b"--author-date-order" {
            let options_mut = self.revision.options_mut();
            options_mut.sort_order = SortOrder::AuthorDate;
            options_mut.topo_order = true;
            return Ok(true);
        }
        if arg == b"--simplify-merges" {
            let options_mut = self.revision.options_mut();
            options_mut.simplify_merges = true;
            options_mut.topo_order = true;
            options_mut.rewrite_parents = true;
            options_mut.simplify_history = false;
            options_mut.limited = true;
            return Ok(true);
        }
        if arg == b"--simplify-by-decoration" {
            self.simplify_by_decoration = true;
            let options_mut = self.revision.options_mut();
            options_mut.topo_order = true;
            options_mut.rewrite_parents = true;
            options_mut.simplify_history = false;
            options_mut.limited = true;
            return Ok(true);
        }
        if arg == b"--parents" {
            self.revision.options_mut().rewrite_parents = true;
            self.revision.options_mut().print_parents = true;
            return Ok(true);
        }
        if arg == b"--children" {
            let options_mut = self.revision.options_mut();
            options_mut.children = true;
            options_mut.limited = true;
            return Ok(true);
        }
        if arg == b"--dense" {
            self.revision.options_mut().dense = true;
            return Ok(true);
        }
        if arg == b"--sparse" {
            self.revision.options_mut().dense = false;
            return Ok(true);
        }
        if arg == b"--remove-empty" {
            self.revision.options_mut().remove_empty_trees = true;
            return Ok(true);
        }
        if arg == b"--merges" {
            self.revision.options_mut().min_parents = 2;
            return Ok(true);
        }
        if arg == b"--no-merges" {
            self.revision.options_mut().max_parents = 1;
            return Ok(true);
        }
        if arg == b"--no-min-parents" {
            self.revision.options_mut().min_parents = 0;
            return Ok(true);
        }
        if arg == b"--no-max-parents" {
            self.revision.options_mut().max_parents = -1;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--min-parents=") {
            self.revision.options_mut().min_parents = parse_count(value)?;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--max-parents=") {
            self.revision.options_mut().max_parents = parse_count(value)?;
            return Ok(true);
        }
        if arg == b"--boundary" {
            self.revision.options_mut().boundary = 1;
            return Ok(true);
        }
        if arg == b"--left-right" {
            self.revision.options_mut().left_right = true;
            return Ok(true);
        }
        if arg == b"--left-only" {
            if self.revision.options().right_only {
                return Err(fatal("options '--left-only' and '--right-only/--cherry' cannot be used together"));
            }
            let options_mut = self.revision.options_mut();
            options_mut.left_only = true;
            options_mut.limited = true;
            return Ok(true);
        }
        if arg == b"--right-only" {
            if self.revision.options().left_only {
                return Err(fatal("options '--right-only' and '--left-only' cannot be used together"));
            }
            let options_mut = self.revision.options_mut();
            options_mut.right_only = true;
            options_mut.limited = true;
            return Ok(true);
        }
        if arg == b"--cherry" {
            if self.revision.options().left_only {
                return Err(fatal("options '--cherry' and '--left-only' cannot be used together"));
            }
            let options_mut = self.revision.options_mut();
            options_mut.cherry_mark = true;
            options_mut.right_only = true;
            options_mut.max_parents = 1;
            options_mut.limited = true;
            return Ok(true);
        }
        if arg == b"--cherry-mark" {
            if self.revision.options().cherry_pick {
                return Err(fatal("options '--cherry-mark' and '--cherry-pick' cannot be used together"));
            }
            let options_mut = self.revision.options_mut();
            options_mut.cherry_mark = true;
            options_mut.limited = true;
            return Ok(true);
        }
        if arg == b"--cherry-pick" {
            if self.revision.options().cherry_mark {
                return Err(fatal("options '--cherry-pick' and '--cherry-mark' cannot be used together"));
            }
            let options_mut = self.revision.options_mut();
            options_mut.cherry_pick = true;
            options_mut.limited = true;
            return Ok(true);
        }
        if arg == b"--reverse" {
            let current = self.revision.options().reverse;
            self.revision.options_mut().reverse = !current;
            return Ok(true);
        }
        if arg == b"--full-history" {
            self.revision.options_mut().simplify_history = false;
            return Ok(true);
        }
        if arg == b"--show-pulls" {
            self.revision.options_mut().show_pulls = true;
            return Ok(true);
        }
        if arg == b"--ignore-missing" {
            self.revision.options_mut().ignore_missing = true;
            return Ok(true);
        }
        if arg == b"--exclude-promisor-objects" {
            return Err(unrecognized(arg));
        }
        if arg == b"--merge" {
            self.show_merge = true;
            return Ok(true);
        }
        if arg == b"--stdin" {
            if self.read_stdin_done {
                return Err(fatal("--stdin given twice?"));
            }
            self.read_stdin_done = true;
            let mut bytes = Vec::new();
            std::io::stdin()
                .read_to_end(&mut bytes)
                .map_err(|error| Error::io("cannot read", Path::new("<stdin>"), &error))?;
            let mut end = false;
            for line in bytes.split(|&byte| byte == b'\n') {
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if line.is_empty() {
                    break;
                }
                if line == b"--" {
                    end = true;
                    continue;
                }
                if end {
                    self.path_arguments.push(line.to_vec());
                    continue;
                }
                if line == b"--end-of-options" {
                    self.end_of_options = true;
                    continue;
                }
                if line.starts_with(b"-") {
                    return Err(fatal(
                        [b"invalid option '".as_slice(), line, b"' in --stdin mode"].concat(),
                    ));
                }
                if !self.add_revision_arg(line)? {
                    return Err(fatal([b"bad revision '".as_slice(), line, b"'"].concat()));
                }
            }
            return Ok(true);
        }
        if arg == b"--no-walk" {
            self.revision.options_mut().no_walk = true;
            return Ok(true);
        }
        Ok(false)
    }

    fn clear_merge_modes(&mut self) {
        self.separate_merges = false;
        self.first_parent_merges = false;
        self.combine_merges = false;
        self.dense_combined = false;
        self.combined_all_paths = false;
        self.merges_imply_patch = false;
        self.merges_need_diff = false;
        self.diff.remerge_diff = false;
    }

    fn select_remerge(&mut self) {
        self.clear_merge_modes();
        self.merges_need_diff = true;
        self.diff.remerge_diff = true;
        self.revision.options_mut().simplify_history = false;
    }

    fn select_separate(&mut self) {
        self.clear_merge_modes();
        self.merges_need_diff = true;
        self.separate_merges = true;
        self.revision.options_mut().simplify_history = false;
    }

    fn select_first_parent(&mut self) {
        self.select_separate();
        self.first_parent_merges = true;
    }

    fn select_combined(&mut self) {
        self.clear_merge_modes();
        self.merges_need_diff = true;
        self.combine_merges = true;
        self.dense_combined = false;
    }

    fn select_dense_combined(&mut self) {
        self.clear_merge_modes();
        self.merges_need_diff = true;
        self.combine_merges = true;
        self.dense_combined = true;
    }

    fn apply_diff_merges_default(&mut self) -> Result<()> {
        match self.diff_merges_default {
            DiffMergesDefault::None => self.clear_merge_modes(),
            DiffMergesDefault::Separate => self.select_separate(),
            DiffMergesDefault::FirstParent => self.select_first_parent(),
            DiffMergesDefault::Combined => self.select_combined(),
            DiffMergesDefault::DenseCombined => self.select_dense_combined(),
            DiffMergesDefault::Remerge => self.select_remerge(),
        }
        Ok(())
    }

    fn diff_merge_option(&mut self, argv: &[Vec<u8>], i: &mut usize, arg: &[u8]) -> Result<bool> {
        if arg == b"-m" {
            self.apply_diff_merges_default()?;
            self.merges_need_diff = false;
            self.explicit_diff_merges = true;
            return Ok(true);
        }
        if arg == b"-c" {
            self.select_combined();
            self.merges_imply_patch = true;
            self.explicit_diff_merges = true;
            return Ok(true);
        }
        if arg == b"--cc" {
            self.select_dense_combined();
            self.merges_imply_patch = true;
            self.explicit_diff_merges = true;
            return Ok(true);
        }
        if arg == b"--dd" {
            self.select_first_parent();
            self.merges_imply_patch = true;
            self.explicit_diff_merges = true;
            return Ok(true);
        }
        if arg == b"--remerge-diff" {
            self.select_remerge();
            self.merges_imply_patch = true;
            self.explicit_diff_merges = true;
            return Ok(true);
        }
        if arg == b"--no-diff-merges" {
            self.clear_merge_modes();
            self.explicit_diff_merges = true;
            return Ok(true);
        }
        if arg == b"--combined-all-paths" {
            self.combined_all_paths = true;
            self.explicit_diff_merges = true;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "diff-merges", arg)? {
            match value.as_slice() {
                b"off" | b"none" => self.clear_merge_modes(),
                b"separate" => self.select_separate(),
                b"1" | b"first-parent" => self.select_first_parent(),
                b"c" | b"combined" => self.select_combined(),
                b"cc" | b"dense-combined" => self.select_dense_combined(),
                b"m" | b"on" => self.apply_diff_merges_default()?,
                b"r" | b"remerge" => self.select_remerge(),
                other => {
                    let mut text = b"invalid value for '--diff-merges': '".to_vec();
                    text.extend_from_slice(other);
                    text.push(b'\'');
                    return Err(Error::Fatal(text));
                }
            }
            self.explicit_diff_merges = true;
            return Ok(true);
        }
        Ok(false)
    }

    fn parse_option(&mut self, argv: &[Vec<u8>], i: &mut usize, arg: &[u8]) -> Result<bool> {
        if self.revision_pseudo(argv, i, arg)? {
            return Ok(true);
        }
        if arg == b"--textconv" {
            self.textconv_cmdline = true;
            self.diff.allow_textconv = true;
            return Ok(true);
        }
        if arg == b"--no-textconv" {
            self.diff.allow_textconv = false;
            return Ok(true);
        }
        if arg == b"--source" {
            self.source = true;
            return Ok(true);
        }
        if arg == b"--use-mailmap" || arg == b"--mailmap" {
            self.use_mailmap = true;
            return Ok(true);
        }
        if arg == b"--no-use-mailmap" || arg == b"--no-mailmap" {
            self.use_mailmap = false;
            return Ok(true);
        }
        if arg == b"--clear-decorations" {
            self.decorate_include.clear();
            self.decorate_exclude.clear();
            self.use_default_decoration_filter = false;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "decorate-refs", arg)? {
            self.decorate_include.push(value);
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "decorate-refs-exclude", arg)? {
            self.decorate_exclude.push(value);
            return Ok(true);
        }
        if arg == b"--decorate" {
            self.decoration_style = DecorationStyle::Short;
            self.decoration_given = true;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--decorate=") {
            match parse_decoration_style(value, self.interactive) {
                Some(style) => {
                    self.decoration_style = style;
                    self.decoration_given = true;
                    return Ok(true);
                }
                None => {
                    return Err(fatal(
                        [b"invalid --decorate option: ".as_slice(), value].concat(),
                    ))
                }
            }
        }
        if arg == b"--no-decorate" {
            self.decoration_style = DecorationStyle::None;
            self.decoration_given = true;
            return Ok(true);
        }
        if arg == b"--oneline" {
            self.set_format(Some(b"oneline"))?;
            self.format_given = true;
            self.abbrev_commit = true;
            return Ok(true);
        }
        if arg == b"--pretty" {
            self.set_format(None)?;
            self.format_given = true;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--pretty=").or_else(|| arg.strip_prefix(b"--format=")) {
            self.set_format(Some(value))?;
            self.format_given = true;
            return Ok(true);
        }
        if arg == b"--abbrev-commit" {
            self.abbrev_commit = true;
            self.abbrev_commit_given = true;
            return Ok(true);
        }
        if arg == b"--no-abbrev-commit" {
            self.abbrev_commit = false;
            return Ok(true);
        }
        if arg == b"--no-abbrev" {
            self.abbrev = Some(0);
            return Ok(true);
        }
        if arg == b"--abbrev" {
            self.abbrev = None;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--abbrev=") {
            let parsed = std::str::from_utf8(value).ok().and_then(|text| text.parse::<i64>().ok()).unwrap_or(0);
            let hex = self.odb.hash().hex_len() as i64;
            self.abbrev = Some(parsed.clamp(4, hex) as usize);
            return Ok(true);
        }
        if arg == b"--color" {
            self.color_choice = Some(ColorBool::Always);
            return Ok(true);
        }
        if arg == b"--no-color" {
            self.color_choice = Some(ColorBool::Never);
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--color=") {
            self.color_choice = ColorBool::from_name(value);
            if self.color_choice.is_none() {
                return Err(Error::unsupported(format!(
                    "log --color={}",
                    String::from_utf8_lossy(value)
                )));
            }
            return Ok(true);
        }
        if arg == b"--relative-date" {
            self.date_mode = DateMode::from_type(DateModeType::Relative);
            self.date_mode_explicit = true;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, i, "date", arg)? {
            self.date_mode = date::parse_date_format(&value, false)?;
            self.date_mode_explicit = true;
            return Ok(true);
        }
        if arg == b"--encoding" {
            *i += 1;
            let Some(value) = argv.get(*i) else {
                return Err(Error::Failed {
                    message: b"error: option `--encoding' requires a value".to_vec(),
                    status: 129,
                });
            };
            self.encoding_explicit = Some(if value == b"none" { Vec::new() } else { value.clone() });
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--encoding=") {
            self.encoding_explicit = Some(if value == b"none" { Vec::new() } else { value.to_vec() });
            return Ok(true);
        }
        if arg == b"--expand-tabs" {
            self.expand_tabs = 8;
            return Ok(true);
        }
        if arg == b"--no-expand-tabs" {
            self.expand_tabs = 0;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--expand-tabs=") {
            let text = String::from_utf8_lossy(value);
            let value = text.parse::<i64>().map_err(|_| {
                fatal(format!("'{text}': not a non-negative integer"))
            })?;
            if value < 0 {
                return Err(fatal(format!("'{text}': not a non-negative integer")));
            }
            self.expand_tabs = value;
            return Ok(true);
        }
        if arg == b"--graph" {
            self.graph = true;
            return Ok(true);
        }
        if arg == b"--no-graph" {
            self.graph = false;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--graph-lane-limit=") {
            self.graph_max_lanes = parse_count(value)?;
            return Ok(true);
        }
        if arg == b"--graph-indent" {
            self.graph_indent = Some(true);
            self.graph_indent_set = true;
            return Ok(true);
        }
        if arg == b"--no-graph-indent" {
            self.graph_indent = Some(false);
            self.graph_indent_set = true;
            return Ok(true);
        }
        if arg == b"--show-linear-break" {
            self.break_bar = b"                    ..........".to_vec();
            self.track_linear = true;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--show-linear-break=") {
            self.break_bar = value.to_vec();
            self.track_linear = true;
            return Ok(true);
        }
        if arg == b"--show-signature" {
            self.show_signature = true;
            return Ok(true);
        }
        if arg == b"--no-show-signature" {
            self.show_signature = false;
            return Ok(true);
        }
        if arg == b"--no-notes" {
            self.notes.disable(&mut self.show_notes);
            self.show_notes_given = true;
            return Ok(true);
        }
        if arg == b"--standard-notes" {
            self.show_notes_given = true;
            self.notes.use_default_notes = 1;
            return Ok(true);
        }
        if arg == b"--no-standard-notes" {
            self.notes.use_default_notes = 0;
            return Ok(true);
        }
        if arg == b"--show-notes-by-default" {
            self.show_notes_by_default = true;
            return Ok(true);
        }
        if arg == b"--notes" || arg == b"--show-notes" {
            self.notes.enable_default(&mut self.show_notes);
            self.show_notes_given = true;
            return Ok(true);
        }
        if let Some(reference) = arg.strip_prefix(b"--notes=") {
            self.notes.enable_ref(&mut self.show_notes, reference);
            self.show_notes_given = true;
            return Ok(true);
        }
        if let Some(reference) = arg.strip_prefix(b"--show-notes=") {
            if self.notes.use_default_notes < 0 {
                self.notes.use_default_notes = 1;
            }
            self.notes.enable_ref(&mut self.show_notes, reference);
            self.show_notes_given = true;
            return Ok(true);
        }
        if arg == b"--log-size" {
            self.log_size = true;
            return Ok(true);
        }
        if arg == b"--root" {
            self.show_root_diff = true;
            return Ok(true);
        }
        if arg == b"--no-commit-id" {
            self.no_commit_id = true;
            return Ok(true);
        }
        if arg == b"--always" {
            self.always_show_header = true;
            return Ok(true);
        }
        if arg == b"--full-diff" {
            self.full_diff = true;
            return Ok(true);
        }
        if arg == b"--quiet" || arg == b"-q" {
            self.quiet = true;
            return Ok(true);
        }
        if arg == b"-g" || arg == b"--walk-reflogs" {
            self.walk_reflogs = true;
            return Ok(true);
        }
        if arg == b"--follow" {
            self.follow = FollowMode::Renames;
            self.follow_explicit = true;
            self.follow_disabled = false;
            return Ok(true);
        }
        if arg == b"--no-follow" {
            self.follow = FollowMode::None;
            self.follow_explicit = true;
            self.follow_disabled = true;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--follow=") {
            match value {
                b"merges" => self.follow = FollowMode::Merges,
                b"on" | b"true" | b"yes" => self.follow = FollowMode::Renames,
                b"off" | b"false" | b"no" => self.follow = FollowMode::None,
                other => {
                    let mut text = b"invalid argument to --follow: '".to_vec();
                    text.extend_from_slice(other);
                    text.push(b'\'');
                    return Err(Error::Failed { message: text, status: 129 });
                }
            }
            self.follow_explicit = true;
            self.follow_disabled = self.follow == FollowMode::None;
            return Ok(true);
        }
        if arg == b"--line-prefix" {
            *i += 1;
            let Some(value) = argv.get(*i) else {
                return Err(Error::Failed {
                    message: b"error: option `--line-prefix' requires a value".to_vec(),
                    status: 129,
                });
            };
            self.diff.line_prefix = value.clone();
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--line-prefix=") {
            self.diff.line_prefix = value.to_vec();
            return Ok(true);
        }
        if arg == b"-i" || arg == b"--regexp-ignore-case" {
            self.grep.ignore_case = true;
            self.diff.pickaxe_ignore_case = true;
            return Ok(true);
        }
        if arg == b"-E" || arg == b"--extended-regexp" {
            self.grep.pattern_type = grep::PatternType::Ere;
            return Ok(true);
        }
        if arg == b"-F" || arg == b"--fixed-strings" {
            self.grep.pattern_type = grep::PatternType::Fixed;
            return Ok(true);
        }
        if arg == b"-P" || arg == b"--perl-regexp" {
            self.grep.pattern_type = grep::PatternType::Pcre;
            return Ok(true);
        }
        if arg == b"--basic-regexp" {
            self.grep.pattern_type = grep::PatternType::Bre;
            return Ok(true);
        }
        if arg == b"--all-match" {
            self.grep.all_match = true;
            return Ok(true);
        }
        if arg == b"--invert-grep" {
            self.grep.no_body_match = true;
            return Ok(true);
        }
        for name in ["grep", "author", "committer", "grep-reflog"] {
            if self.parse_grep_value(argv, i, name, arg)? {
                return Ok(true);
            }
        }
        if arg == b"--no-pickaxe-regex" {
            return Err(unrecognized(arg));
        }
        if arg == b"--pickaxe-regex" {
            self.diff.pickaxe_regex = true;
            return Ok(true);
        }
        if arg == b"--pickaxe-all" {
            self.diff.pickaxe_all = true;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--find-object=").or_else(|| {
            if arg == b"--find-object" { Some(b"".as_slice()) } else { None }
        }) {
            let value = if value.is_empty() {
                *i += 1;
                argv.get(*i).cloned().ok_or_else(|| Error::Failed {
                    message: b"error: option `--find-object' requires a value".to_vec(),
                    status: 129,
                })?
            } else {
                value.to_vec()
            };
            let oid = match self.names.resolve(
                &value,
                &xgit_core::object_name::Options {
                    hint: xgit_core::object_name::Hint::Any,
                    ..Default::default()
                },
            )? {
                Answer::Found(named) => named.oid,
                _ => {
                    return Err(Error::Failed {
                        message: b"error: unable to resolve --find-object argument".to_vec(),
                        status: 129,
                    })
                }
            };
            self.diff.find_object = Some(oid);
            self.find_object_set = true;
            return Ok(true);
        }
        if let Some(field) = output_indicator_field(arg) {
            let (key, attached) = match arg.iter().position(|&byte| byte == b'=') {
                Some(at) => (&arg[..at], Some(&arg[at + 1..])),
                None => (arg, None),
            };
            let name = String::from_utf8_lossy(&key[2..]);
            let value = match attached {
                Some(value) => value.to_vec(),
                None => {
                    *i += 1;
                    let Some(value) = argv.get(*i) else {
                        return Err(Error::Failed {
                            message: format!("option `{name}' requires a value").into_bytes(),
                            status: 129,
                        });
                    };
                    value.clone()
                }
            };
            if value.len() != 1 {
                return Err(Error::Failed {
                    message: format!(
                        "{name} expects a character, got '{}'",
                        String::from_utf8_lossy(&value)
                    )
                    .into_bytes(),
                    status: 129,
                });
            }
            self.diff.output_indicators[field] = value[0];
            return Ok(true);
        }
        if self.diff_merge_option(argv, i, arg)? {
            return Ok(true);
        }
        if self.revision_option(argv, i, arg)? {
            return Ok(true);
        }
        if self.read_stdin_done && arg == b"--stdin" {
            return Ok(true);
        }
        if arg.starts_with(b"--") {
            let (name, value) = match arg.iter().position(|&byte| byte == b'=') {
                Some(at) => (&arg[..at], Some(&arg[at + 1..])),
                None => (arg, None),
            };
            let next = argv.get(*i + 1).map(Vec::as_slice);
            if self.apply_diff_long(&name[2..], value, next, i)? {
                return Ok(true);
            }
            return Err(unrecognized(arg));
        }
        let bundle = &arg[1..];
        let mut at = 0usize;
        while at < bundle.len() {
            let ch = bundle[at] as char;
            let rest = &bundle[at + 1..];
            match ch {
                'g' => {
                    self.walk_reflogs = true;
                    at += 1;
                }
                'i' => {
                    self.grep.ignore_case = true;
                    self.diff.pickaxe_ignore_case = true;
                    at += 1;
                }
                'E' => {
                    self.grep.pattern_type = grep::PatternType::Ere;
                    at += 1;
                }
                'F' => {
                    self.grep.pattern_type = grep::PatternType::Fixed;
                    at += 1;
                }
                'P' => {
                    self.grep.pattern_type = grep::PatternType::Pcre;
                    at += 1;
                }
                'q' => {
                    self.quiet = true;
                    at += 1;
                }
                'S' | 'G' => {
                    let (value, took_next) = if !rest.is_empty() {
                        (rest.to_vec(), false)
                    } else if let Some(next) = argv.get(*i + 1) {
                        (next.clone(), true)
                    } else {
                        return Err(Error::Failed {
                            message: format!("error: switch `{ch}' requires a value").into_bytes(),
                            status: 129,
                        });
                    };
                    if value.is_empty() {
                        return Err(Error::Failed {
                            message: format!("-{ch} requires a non-empty argument").into_bytes(),
                            status: 129,
                        });
                    }
                    if ch == 'S' {
                        self.saw_s = true;
                    } else {
                        self.saw_g = true;
                    }
                    self.diff.pickaxe = Some(diff::Pickaxe {
                        kind: if ch == 'S' { diff::PickaxeKind::String } else { diff::PickaxeKind::Regex },
                        pattern: value,
                    });
                    if took_next {
                        *i += 1;
                    }
                    break;
                }
                'n' => {
                    let value = if rest.is_empty() {
                        *i += 1;
                        argv.get(*i).cloned().ok_or_else(|| Error::Failed {
                            message: b"error: switch `n' requires a value".to_vec(),
                            status: 129,
                        })?
                    } else {
                        rest.to_vec()
                    };
                    self.max_count_given = true;
                    self.revision.options_mut().max_count = parse_count(&value)?;
                    self.revision.options_mut().no_walk = false;
                    break;
                }
                'L' => {
                    return Err(Error::Unsupported(b"log -L needs the line-log module".to_vec()));
                }
                'v' => {
                    self.verbose_header = true;
                    at += 1;
                }
                _ => {
                    let next = argv.get(*i + 1).map(Vec::as_slice);
                    match diff::options::parse_short(&mut self.diff, ch, rest, next)? {
                        Some(diff::options::ShortOutcome::Consumed { took_rest, consumed_next }) => {
                            if consumed_next {
                                *i += 1;
                            }
                            if took_rest || consumed_next {
                                break;
                            }
                            at += 1;
                        }
                        None => return Err(unrecognized(arg)),
                    }
                }
            }
        }
        Ok(true)
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    usage_if_asked(arguments)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let prefix = repository.prefix(&directory);
    let git_prefix = prefix.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default();
    let mut prefixed_environment = context.environment.clone();
    prefixed_environment.set("GIT_PREFIX", OsStr::from_bytes(&git_prefix));
    let interactive = std::io::stdout().is_terminal()
        || context.environment.flag("GIT_PAGER_IN_USE", false)?;
    let config = repository.config.clone();
    {
        let Context { out, .. } = context;
        let environment: &Environment = &prefixed_environment;
        let out: &mut dyn Write = &mut **out;
        let refs = Refs::open(&repository)?;
        let odb = Odb::open(&repository, environment, &directory, &refs)?;
        let names = ObjectNames::new(&repository, environment, &directory, &refs, &odb);
        let raw_args: Vec<Vec<u8>> = arguments.iter().map(|arg| arg.as_bytes().to_vec()).collect();
        let cfg = read_log_config(&config, interactive)?;
        let mut grep = GrepOptions::new(environment)?;
        grep.apply_config(&config)?;
        let mut diff = DiffOptions::new();
        diff.read_config(&config, environment)?;
        if config.string("diff.renames")?.is_none() {
            diff.detect_rename = 1;
        }
        diff.apply_stat_config(&config)?;
        diff.recursive = true;
        diff.allow_textconv = true;
        diff.set_runtime(environment, &repository, odb.notices())?;
        let mut date_mode = DateMode::default();
        let mut format = FormatSpec::default();
        let mut expand_tabs_default = 8i64;
        if let Some(fmt) = &cfg.fmt_pretty {
            format = pretty::parse_format(Some(fmt), &config)?;
            if format_is_named(fmt) {
                expand_tabs_default = format.expand_tabs_default as i64;
            }
            if let Some(kind) = format.default_date_mode {
                date_mode = DateMode::from_type(kind);
            }
        }
        if let Some(value) = &cfg.default_date_mode {
            date_mode = date::parse_date_format(value, false)?;
        }
        let mut revision = Revision::new(&odb, &repository, environment, &directory, &refs, &config);
        revision.options_mut().no_walk = true;
        let mut cli = Cli {
            repository: &repository,
            environment,
            refs: &refs,
            odb: &odb,
            names: &names,
            config: &config,
            revision,
            interactive,
            flags: 0,
            format,
            format_given: false,
            abbrev: None,
            abbrev_commit: cfg.default_abbrev_commit,
            abbrev_commit_given: false,
            date_mode,
            date_mode_explicit: false,
            expand_tabs: -1,
            expand_tabs_default,
            encoding_explicit: None,
            color_choice: None,
            decoration_style: cfg.decoration_style,
            decoration_given: false,
            decorate_include: Vec::new(),
            decorate_exclude: Vec::new(),
            use_default_decoration_filter: true,
            follow: FollowMode::None,
            follow_explicit: false,
            follow_disabled: false,
            diff,
            grep,
            source: false,
            use_mailmap: cfg.use_mailmap,
            show_signature: cfg.default_show_signature,
            graph: false,
            graph_max_lanes: 0,
            graph_indent: None,
            graph_indent_set: false,
            track_linear: false,
            break_bar: Vec::new(),
            combine_merges: false,
            dense_combined: false,
            separate_merges: false,
            first_parent_merges: false,
            combined_all_paths: false,
            explicit_diff_merges: false,
            diff_merges_default: cfg.diff_merges_default,
            notes: DisplayOptions::new(),
            show_notes: false,
            show_notes_given: false,
            show_notes_by_default: false,
            use_reflog_filter: false,
            merges_need_diff: false,
            merges_imply_patch: false,
            max_count_oldest: None,
            max_count_type: 0,
            skip_given: false,
            max_count_given: false,
            diff_enabled: false,
            log_size: false,
            show_root_diff: cfg.default_show_root,
            no_commit_id: false,
            always_show_header: true,
            full_diff: false,
            quiet: false,
            verbose_header: true,
            saw_g: false,
            saw_s: false,
            find_object_set: false,
            default_follow: cfg.default_follow,
            graph_indent_config: cfg.graph_indent,
            simplify_by_decoration: false,
            source_map: HashMap::new(),
            ambiguous_args: Vec::new(),
            inside_work_tree: repository
                .work_tree
                .as_deref()
                .is_some_and(|root| directory.starts_with(root)),
            inside_git_dir: directory.starts_with(&repository.git_dir),
            path_arguments: Vec::new(),
            seen_dashdash: false,
            end_of_options: false,
            walk_reflogs: false,
            reflog_args: Vec::new(),
            show_merge: false,
            read_stdin_done: false,
            pending_names: Vec::new(),
            textconv_cmdline: false,
        };
        let mut i = 0usize;
        while i < raw_args.len() {
            let arg = raw_args[i].clone();
            if !cli.end_of_options && arg == b"--end-of-options" {
                cli.end_of_options = true;
                i += 1;
                continue;
            }
            if !cli.end_of_options && arg == b"--" {
                cli.seen_dashdash = true;
                cli.end_of_options = true;
                i += 1;
                continue;
            }
            if !cli.end_of_options && arg.starts_with(b"-") && arg.len() > 1 {
                cli.parse_option(&raw_args, &mut i, &arg)?;
                i += 1;
                continue;
            }
            if cli.seen_dashdash {
                cli.path_arguments.push(arg);
                i += 1;
                continue;
            }
            if cli.walk_reflogs {
                cli.reflog_args.push(arg);
                i += 1;
                continue;
            }
            if cli.add_revision_arg(&arg)? {
                i += 1;
                continue;
            }
            if arg.starts_with(b"^") {
                return Err(fatal([b"bad revision '".as_slice(), &arg, b"'"].concat()));
            }
            let first = i;
            for (offset, path) in raw_args[first..].iter().enumerate() {
                cli.verify_filename(path, offset == 0)?;
                cli.path_arguments.push(path.clone());
            }
            break;
        }
        if cli.use_reflog_filter && !cli.walk_reflogs {
            return Err(fatal("the option '--grep-reflog' requires '--walk-reflogs'"));
        }
        if !cli.show_notes_given && cli.show_notes_by_default {
            cli.notes.enable_default(&mut cli.show_notes);
            cli.show_notes_given = true;
        }
        // Pathspec parsing and finishing.
        if !cli.seen_dashdash
            && !cli.end_of_options
            && let Some(arg) = cli.ambiguous_args.first()
        {
            let mut text = b"ambiguous argument '".to_vec();
            text.extend_from_slice(arg);
            text.extend_from_slice(
                b"': both revision and filename\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'",
            );
            return Err(Error::Fatal(text));
        }
        let parse_options = ParseOptions {
            flags: pathspec::ParseFlags::default(),
            globals: pathspec::Global::from_environment(environment)?,
            prefix: prefix.as_ref().map(|prefix| prefix.as_bytes()),
            work_tree: repository.work_tree.as_deref(),
            git_dir: Some(repository.git_dir.as_path()),
        };
        let path_refs: Vec<&[u8]> = cli.path_arguments.iter().map(Vec::as_slice).collect();
        let mut pathspec = if path_refs.is_empty() {
            Pathspec::default()
        } else {
            Pathspec::parse(&parse_options, Magic::NONE, &path_refs)?
        };
        pathspec.recursive = true;
        let has_paths = !pathspec.items.is_empty();
        // Follow defaults and validation.
        cli.follow = if cli.follow_disabled {
            FollowMode::None
        } else if cli.follow_explicit {
            cli.follow
        } else if cli.default_follow != FollowMode::None && follow_pathspec_ok(&pathspec) {
            cli.default_follow
        } else {
            FollowMode::None
        };
        if cli.follow_explicit && cli.follow != FollowMode::None {
            check_follow_pathspec(&pathspec)?;
        }
        let follow = cli.follow != FollowMode::None;
        if has_paths {
            if !cli.full_diff {
                cli.diff.pathspec = pathspec.clone();
            }
            if !follow && !cli.simplify_by_decoration {
                cli.revision.options_mut().prune = true;
            }
            cli.revision.set_prune_data(pathspec.clone());
        } else if cli.simplify_by_decoration {
            cli.revision.options_mut().prune = false;
        }
        if cli.walk_reflogs && cli.reflog_args.is_empty() {
            // no-op: default HEAD handled later
        }
        let log_max_count = cli.revision.options().max_count;
        let log_skip_count = cli.revision.options().skip_count;
        let log_reverse = cli.revision.options().reverse;
        cli.revision.options_mut().max_count = -1;
        cli.revision.options_mut().skip_count = -1;
        cli.revision.options_mut().reverse = false;
        if cli.graph {
            if cli.max_count_oldest.is_some() {
                // allowed
            }
            cli.revision.options_mut().topo_order = true;
            cli.revision.options_mut().rewrite_parents = true;
            cli.always_show_header = true;
        }
        if follow || cli.diff.filter.is_some() || cli.diff.pickaxe.is_some() || cli.diff.find_object.is_some() {
            cli.always_show_header = false;
        }
        if cli.quiet {
            cli.diff.output_format |= diff::DIFF_FORMAT_NO_OUTPUT;
        }
        if !cli.explicit_diff_merges {
            if cli.revision.options().first_parent_only {
                cli.separate_merges = true;
            } else {
                cli.select_dense_combined();
            }
        }
        if cli.diff.output_format == 0 {
            cli.diff.output_format = diff::DIFF_FORMAT_PATCH;
        }
        if cli.revision.options().first_parent_only && !cli.explicit_diff_merges {
            cli.separate_merges = true;
        }
        if cli.revision.options().first_parent_only && cli.separate_merges {
            cli.first_parent_merges = true;
        }
        if cli.diff.output_format & !diff::DIFF_FORMAT_NO_OUTPUT != 0 {
            cli.diff_enabled = true;
        }
        if cli.diff.pickaxe.is_some() || cli.diff.find_object.is_some() || cli.diff.filter.is_some() || follow {
            cli.diff_enabled = true;
        }
        // Merge diff defaults.
        if !cli.combine_merges {
            cli.dense_combined = false;
        }
        if !cli.separate_merges {
            cli.first_parent_merges = false;
        }
        if cli.combined_all_paths && !cli.combine_merges {
            return Err(fatal("--combined-all-paths makes no sense without -c or --cc"));
        }
        if cli.merges_imply_patch {
            cli.diff_enabled = true;
        }
        if (cli.merges_imply_patch || cli.merges_need_diff) && cli.diff.output_format == 0 {
            cli.diff.output_format = diff::DIFF_FORMAT_PATCH;
        }
        if cli.saw_g && cli.saw_s {
            return Err(fatal("options '-G', '-S', and '--find-object' cannot be used together"));
        }
        if cli.saw_g && cli.diff.pickaxe_regex {
            return Err(fatal(
                "options '-G' and '--pickaxe-regex' cannot be used together, use '--pickaxe-regex' with '-S'",
            ));
        }
        if cli.max_count_type == 1 && cli.max_count_given {
            return Err(fatal(
                "options '--max-count' and '--max-count-oldest' cannot be used together",
            ));
        }
        if cli.graph {
            if log_reverse {
                return Err(fatal("options '--reverse' and '--graph' cannot be used together"));
            }
            if cli.track_linear {
                return Err(fatal("options '--show-linear-break' and '--graph' cannot be used together"));
            }
            if cli.revision.options().no_walk {
                return Err(fatal("options '--no-walk' and '--graph' cannot be used together"));
            }
            if cli.walk_reflogs {
                return Err(fatal("options '--graph' and '--walk-reflogs' cannot be used together"));
            }
        }
        if cli.graph_max_lanes > 0 && !cli.graph {
            return Err(fatal("the option '--graph-lane-limit' requires '--graph'"));
        }
        if cli.graph_indent_set && !cli.graph {
            return Err(fatal("the option '--[no-]graph-indent' requires '--graph'"));
        }
        if cli.revision.options().rewrite_parents && cli.revision.options().children {
            return Err(fatal("options '--parents' and '--children' cannot be used together"));
        }
        if cli.revision.options().boundary != 0 && cli.revision.options().maximal_only {
            return Err(fatal("options '--boundary' and '--maximal-only' cannot be used together"));
        }
        if cli.graph {
            cli.revision.options_mut().graph = false;
        }
        let configured = pretty::configured_abbrev(&config, cli.abbrev)?;
        let hex_len = odb.hash().hex_len();
        cli.diff.abbrev = if configured < 0 {
            7
        } else if configured as usize >= hex_len {
            hex_len
        } else {
            configured as usize
        };
        let literal_icase = cli.diff.pickaxe_ignore_case
            && cli.diff.pickaxe.as_ref().is_some_and(|p| p.kind == diff::PickaxeKind::String)
            && !cli.diff.pickaxe_regex;
        if literal_icase
            && let Some(pickaxe) = cli.diff.pickaxe.as_mut()
        {
            pickaxe.pattern = regex_escape(&pickaxe.pattern);
        }
        let restore_pickaxe_regex = cli.diff.pickaxe_regex || literal_icase;
        cli.diff.pickaxe_regex = false;
        cli.diff.finalize(odb.hash(), &config)?;
        cli.diff.pickaxe_regex = restore_pickaxe_regex;
        if cli.expand_tabs < 0 {
            cli.expand_tabs = cli.expand_tabs_default;
        }
        grep::compile_patterns(&mut cli.grep)?;
        let output_encoding = pretty::output_encoding(&config, cli.encoding_explicit.as_deref())?;
        let use_color = match cli.color_choice {
            Some(choice) => choice.wants_color(environment, std::io::stdout().is_terminal())?,
            None => {
                let mut ui = ColorBool::Auto;
                let mut diff = None;
                for entry in config.entries() {
                    if entry.key == b"color.ui" {
                        ui = ColorBool::from_entry(entry)?;
                    }
                    if entry.key == b"color.diff" || entry.key == b"diff.color" {
                        diff = Some(ColorBool::from_entry(entry)?);
                    }
                }
                diff.unwrap_or(ui).wants_color(environment, std::io::stdout().is_terminal())?
            }
        };
        let mailmap = if cli.use_mailmap {
            Some(Mailmap::load(&repository, environment, &directory, &odb, &names)?)
        } else {
            None
        };
        // Decorations.
        let mut want = pretty::UserFormatWant::default();
        if cli.format.format == CommitFormat::UserFormat {
            want = pretty::userformat_find_requirements(&cli.format.user_format);
        }
        if !cli.show_notes_given && (!cli.format_given || want.notes) {
            cli.show_notes = true;
        }
        let mut decoration_style = cli.decoration_style;
        if cli.format_given && cli.format.format == CommitFormat::Raw {
            if !cli.decoration_given {
                decoration_style = DecorationStyle::None;
            }
            if !cli.abbrev_commit_given {
                cli.abbrev_commit = false;
            }
        }
        if cli.format.format == CommitFormat::UserFormat {
            if !want.decorate {
                decoration_style = DecorationStyle::None;
            } else if decoration_style == DecorationStyle::None && !cli.decoration_given {
                decoration_style = DecorationStyle::Short;
            }
        }
        let decorations = if decoration_style != DecorationStyle::None || cli.simplify_by_decoration {
            let mut filter = DecorationFilter {
                include: cli.decorate_include.clone(),
                exclude: cli.decorate_exclude.clone(),
                exclude_config: Vec::new(),
                use_default: cli.use_default_decoration_filter,
            };
            for entry in config.entries() {
                if entry.key == b"log.excludedecoration" {
                    let Some(value) = entry.value.as_deref() else {
                        let _ = std::io::stderr()
                            .lock()
                            .write_all(b"error: missing value for 'log.excludeDecoration'\n");
                        continue;
                    };
                    filter.exclude_config.push(value.to_vec());
                }
                if entry.key == b"log.initialdecorationset"
                    && entry.value.as_deref() == Some(b"all")
                {
                    filter.use_default = false;
                }
            }
            filter.fill_defaults(&xgit_core::replace::ref_base(environment));
            Some(log_tree::load_ref_decorations(&refs, &odb, &config, environment, &filter)?)
        } else {
            None
        };
        if !cli.walk_reflogs && !cli.revision.rev_input_given() && !cli.revision.has_pending() {
            let default_ok = cli.revision.add_revision_arg(b"HEAD", 0)?;
            if !default_ok {
                if let Some(Target::Symbolic(target)) = refs.read(b"HEAD")? {
                    let branch = target.strip_prefix(b"refs/heads/").unwrap_or(&target);
                    return Err(Error::fatal(
                        [
                            b"your current branch '".as_slice(),
                            branch,
                            b"' does not have any commits yet",
                        ]
                        .concat(),
                    ));
                }
                return Err(Error::fatal(
                    b"ambiguous argument 'HEAD': unknown revision or path not in the working tree.".to_vec(),
                ));
            }
            if let Ok(Some(oid)) = cli.revision.resolve_committish(b"HEAD") {
                let oid = cli.peeled_oid(oid);
                cli.source_map.insert(oid, b"HEAD".to_vec());
            }
            cli.pending_names.push(b"HEAD".to_vec());
        }
        let source_map = if cli.walk_reflogs { HashMap::new() } else { std::mem::take(&mut cli.source_map) };
        let show_source = cli.source || want.source;
        let sources = if show_source && !cli.walk_reflogs {
            Some(source_map)
        } else {
            None
        };
        if show_source {
            cli.source = true;
        }
        // Attributes and index for diff output.
        let mut attributes = Attributes::load(
            environment,
            &config,
            repository.work_tree.as_deref(),
            Some(&repository.common_dir),
        )?;
        if repository.work_tree.is_none() && !config.flag("core.bare")?.unwrap_or(false) {
            attributes.set_direction(Direction::Index);
        }
        let index = Index::read(
            &Index::path(&repository, environment, &directory),
            odb.hash(),
            odb.notices(),
        )?;
        if cli.show_merge {
            prepare_show_merge(&mut cli, &repository, environment, &directory, &refs, &odb, &index)?;
        }
        let notes = if cli.show_notes {
            Some(Notes::new(&repository, environment, &refs, &odb, &directory)?)
        } else {
            None
        };
        let display_notes = match notes.as_ref() {
            Some(notes) => Some(notes::load_display_notes(notes, Some(&cli.notes))?),
            None => None,
        };
        let show_decorations = decoration_style != DecorationStyle::None;
        let decoration_full = decoration_style == DecorationStyle::Full;
        let mut log_options = LogTreeOptions {
            format: cli.format.format,
            user_format: cli.format.user_format.clone(),
            use_terminator: cli.format.use_terminator,
            verbose_header: cli.verbose_header,
            abbrev_commit: cli.abbrev_commit,
            abbrev: cli.abbrev,
            print_parents: cli.revision.options().print_parents,
            children: cli.revision.options().children,
            show_decorations,
            decoration_full,
            show_source,
            show_signature: cli.show_signature,
            use_color,
            date_mode: cli.date_mode.clone(),
            date_mode_explicit: cli.date_mode_explicit,
            expand_tabs_in_log: cli.expand_tabs.max(0) as usize,
            output_encoding: output_encoding.clone(),
            line_termination: cli.diff.line_termination,
            always_show_header: cli.always_show_header,
            show_root_diff: cli.show_root_diff,
            diff: cli.diff.clone(),
            diff_enabled: cli.diff_enabled,
            no_commit_id: cli.no_commit_id,
            show_log_size: cli.log_size,
            left_right: cli.revision.options().left_right,
            cherry_mark: cli.revision.options().cherry_mark,
            graph: cli.graph,
            track_linear: cli.track_linear,
            break_bar: cli.break_bar.clone(),
            combine_merges: cli.combine_merges,
            dense_combined_merges: cli.dense_combined,
            separate_merges: cli.separate_merges,
            first_parent_merges: cli.first_parent_merges,
            combined_all_paths: cli.combined_all_paths,
            graph_indent: cli.graph_indent.unwrap_or(cli.graph_indent_config),
            graph_max_lanes: cli.graph_max_lanes,
            follow_renames: cli.follow != FollowMode::None,
            follow_merges: cli.follow == FollowMode::Merges,
            subject_prefix: config
                .string("format.subjectprefix")?
                .unwrap_or(b"PATCH")
                .to_vec(),
            show_notes: cli.show_notes,
            merges_need_diff: cli.merges_need_diff,
        };
        log_options.graph = cli.graph;
        let mut tree = LogTree::new(
            log_options,
            &repository,
            environment,
            &directory,
            &refs,
            &odb,
            &names,
            &config,
            mailmap.as_ref(),
            decorations.as_ref(),
            sources,
            Some(&cli.grep),
            notes.as_ref(),
            display_notes,
            &attributes,
            Some(&index),
            date::now(environment),
        )?;
        let mut out_bytes = Vec::new();
        let mut displayed = 0usize;
        let mut skipped = 0i64;
        let mut show_status = 0u8;
        if cli.revision.options().no_walk {
            let now = date::now(environment);
            let commit_color = log_tree::diff_color(&config, use_color, b"commit");
            let reset_color = log_tree::diff_color(&config, use_color, b"reset");
            let resolve_options = NameOptions { hint: Hint::Any, ..NameOptions::default() };
            let userdiff = if cli.textconv_cmdline && cli.diff.allow_textconv {
                Some(UserDiff::load(&config)?)
            } else {
                None
            };
            let converter = if userdiff.is_some() {
                Some(Converter::load(environment, &config, Some(&repository), odb.notices())?)
            } else {
                None
            };
            let pending = std::mem::take(&mut cli.pending_names);
            let mut graft_file_prepared = false;
            'objects: for name in pending {
                let named = match cli.names.resolve(&name, &resolve_options)? {
                    Answer::Found(named) => named,
                    _ => continue,
                };
                let mut oid = named.oid;
                loop {
                    let object = match odb.read(&oid)? {
                        Some(object) => object,
                        None => {
                            let mut text = b"error: could not read object ".to_vec();
                            text.extend_from_slice(oid.to_string().as_bytes());
                            text.push(b'\n');
                            let _ = std::io::stderr().write_all(&text);
                            show_status = 1;
                            break 'objects;
                        }
                    };
                    match object.kind {
                        ObjectKind::Blob => {
                            let mut converted = None;
                            let regular = named
                                .mode
                                .map_or(true, |mode| mode.bits() & 0o170_000 == 0o100_000);
                            if regular
                                && let (Some(userdiff), Some(converter), Some(path)) =
                                    (userdiff.as_ref(), converter.as_ref(), named.path.as_deref())
                            {
                                let sources = Sources {
                                    repository: Some(&repository),
                                    odb: Some(&odb),
                                    index: Some(&index),
                                };
                                let context = Textconv {
                                    attributes: &attributes,
                                    sources,
                                    environment,
                                    converter,
                                    notices: odb.notices(),
                                };
                                converted = userdiff.textconv(&context, path, oid, &object.data)?;
                            }
                            if let Some(content) = converted {
                                out_bytes.extend_from_slice(&content);
                            } else {
                                out_bytes.extend_from_slice(&object.data);
                            }
                            break;
                        }
                        ObjectKind::Tree => {
                            if tree.shown_one {
                                out_bytes.push(b'\n');
                            }
                            out_bytes.extend_from_slice(&commit_color);
                            out_bytes.extend_from_slice(b"tree ");
                            out_bytes.extend_from_slice(&name);
                            out_bytes.extend_from_slice(&reset_color);
                            out_bytes.extend_from_slice(b"\n\n");
                            for entry in tree::entries(&object.data, odb.hash()) {
                                let entry = entry?;
                                out_bytes.extend_from_slice(entry.name);
                                if entry.mode.is_directory() {
                                    out_bytes.push(b'/');
                                }
                                out_bytes.push(b'\n');
                            }
                            tree.shown_one = true;
                            break;
                        }
                        ObjectKind::Tag => {
                            let Some(tag) = Tag::parse(&oid, &object.data)? else {
                                return Err(Error::Fatal(
                                    format!("bad tag object {oid}").into_bytes(),
                                ));
                            };
                            if tree.shown_one {
                                out_bytes.push(b'\n');
                            }
                            out_bytes.extend_from_slice(&commit_color);
                            out_bytes.extend_from_slice(b"tag ");
                            out_bytes.extend_from_slice(&tag.name);
                            out_bytes.extend_from_slice(&reset_color);
                            out_bytes.push(b'\n');
                            show_tag_body(
                                &object.data,
                                &mut out_bytes,
                                cli.format.format,
                                &cli.date_mode,
                                now,
                            )?;
                            tree.shown_one = true;
                            oid = tag.target;
                            continue;
                        }
                        ObjectKind::Commit => {
                            if !graft_file_prepared {
                                xgit_core::revwalk::prepare_commit_graft(
                                    &repository,
                                    environment,
                                    &odb,
                                    &directory,
                                )?;
                                graft_file_prepared = true;
                            }
                            if !tree.commit_matches(&oid, None, &output_encoding)? {
                                break;
                            }
                            let pretty = PrettyCommit::load(&odb, oid, 0)?;
                            tree.show_commit(&pretty, &mut out_bytes)?;
                            break;
                        }
                    }
                }
            }
        } else if cli.walk_reflogs {
            let mut args = std::mem::take(&mut cli.reflog_args);
            if args.is_empty() {
                args.push(b"HEAD".to_vec());
            }
            let now = date::now(environment);
            let mut entries: Vec<(ReflogView, Oid)> = Vec::new();
            for arg in args {
                let arg = copy_branchname(&refs, &repository, &arg, BranchKind::Any)?;
                let split = walk::split_name(&arg, now);
                let log = walk::read_for_walk(&refs, &split.branch)?;
                let Some(start) = log.start(&split.selector) else { continue };
                let short = refs.shorten(&log.display, false)?;
                let selector_is_date = matches!(split.selector, Selector::Date { .. })
                    || (matches!(split.selector, Selector::None) && cli.date_mode_explicit);
                for index in (0..=start).rev() {
                    let entry = &log.entries[index];
                    let view = ReflogView {
                        display_ref: log.display.clone(),
                        short_ref: short.clone(),
                        selector_index: log.entries.len() - 1 - index,
                        selector_is_date,
                        entry: entry.clone(),
                    };
                    entries.push((view, entry.new));
                }
            }
            // Stable newest-first by reflog timestamp across logs.
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.0.entry.time));
            for (view, oid) in entries {
                if oid.is_null() {
                    continue;
                }
                let Some((_, object)) = odb.read_peeled(&oid, xgit_core::object::ObjectKind::Commit)? else {
                    continue;
                };
                if object.kind != xgit_core::object::ObjectKind::Commit {
                    continue;
                }
                let reflog_message = cli.use_reflog_filter.then_some(view.entry.message.as_slice());
                if !tree.commit_matches(&oid, reflog_message, &output_encoding)? {
                    continue;
                }
                let mut commit = PrettyCommit::load(&odb, oid, 0)?;
                commit.reflog = Some(view);
                if log_max_count >= 0 && displayed as i64 >= log_max_count {
                    break;
                }
                if log_skip_count > 0 && skipped < log_skip_count {
                    skipped += 1;
                    continue;
                }
                tree.show_commit(&commit, &mut out_bytes)?;
                displayed += 1;
            }
        } else {
            cli.revision.prepare()?;
            let mut commits = Vec::new();
            while let Some(commit) = cli.revision.next_commit()? {
                commits.push(commit);
            }
            if !cli.grep.patterns.is_empty() || !cli.grep.header_patterns.is_empty() {
                let mut kept = Vec::new();
                for commit in commits {
                    if tree.commit_matches(&commit.oid, None, &output_encoding)? {
                        kept.push(commit);
                    }
                }
                commits = kept;
            }
            if cli.simplify_by_decoration {
                simplify_by_decorations(&mut commits, decorations.as_ref(), &odb)?;
            }
            if show_source
                && let Some(map) = tree.sources.as_mut()
            {
                for commit in &commits {
                    let Some(source) = map.get(&commit.oid).cloned() else { continue };
                    for parent in &commit.parents {
                        map.entry(*parent).or_insert_with(|| source.clone());
                    }
                }
            }
            let reverse = log_reverse;
            if let Some(limit) = cli.max_count_oldest {
                commits = select_oldest(commits, limit);
            }
            let mut max_count = if cli.max_count_type == 1 { -1 } else { log_max_count };
            let skip_count = if cli.max_count_type == 1 { -1 } else { log_skip_count };
            let graph_interesting: Option<std::collections::HashSet<Oid>> = if cli.graph {
                Some(commits.iter().map(|commit| commit.oid).collect())
            } else {
                None
            };
            if reverse {
                if skip_count > 0 {
                    let drop = (skip_count as usize).min(commits.len());
                    commits.drain(..drop);
                }
                if max_count >= 0 && commits.len() > max_count as usize {
                    commits.truncate(max_count as usize);
                }
                commits.reverse();
                max_count = -1;
            } else if skip_count > 0 {
                let drop = (skip_count as usize).min(commits.len());
                commits.drain(..drop);
            }
            if cli.graph {
                if max_count >= 0 && commits.len() > max_count as usize {
                    commits.truncate(max_count as usize);
                }
                max_count = -1;
                let interesting = graph_interesting.unwrap_or_else(|| {
                    commits.iter().map(|commit| commit.oid).collect()
                });
                let mut child_shown = std::collections::HashSet::new();
                if cli.revision.options().boundary != 0 {
                    for commit in &commits {
                        if commit.flags & BOUNDARY != 0 {
                            continue;
                        }
                        for parent in &commit.parents {
                            child_shown.insert(*parent);
                        }
                    }
                }
                let graph_options = GraphOptions::from_config(
                    &config,
                    use_color,
                    cli.revision.options().left_right,
                    cli.revision.options().cherry_mark,
                    cli.revision.options().boundary != 0,
                    cli.revision.options().first_parent_only,
                    cli.graph_max_lanes,
                    cli.graph_indent.unwrap_or(cli.graph_indent_config),
                );
                tree.graph = Some(Graph::new(graph_options, interesting, child_shown));
            }
            let mut index = 0usize;
            while index < commits.len() {
                if max_count >= 0 && cli.max_count_type != 1 && (displayed as i64) >= max_count {
                    break;
                }
                let rev = &commits[index];
                index += 1;
                if let Some(graph) = tree.graph.as_mut() {
                    let current = GraphCommit {
                        oid: rev.oid,
                        date: rev.date,
                        author_date: 0,
                        flags: rev.flags,
                        parents: rev.parents.clone(),
                    };
                    let lookahead: Vec<GraphCommit> = commits[index..commits.len().min(index + 2)]
                        .iter()
                        .map(|next| GraphCommit {
                            oid: next.oid,
                            date: next.date,
                            author_date: 0,
                            flags: next.flags,
                            parents: next.parents.clone(),
                        })
                        .collect();
                    graph.update(&current, &lookahead);
                }
                let mut pretty = PrettyCommit::load(&odb, rev.oid, rev.flags)?;
                pretty.parents = rev.parents.clone();
                pretty.tree = rev.tree;
                pretty.children = rev.children.clone();
                let shown = tree.show_commit(&pretty, &mut out_bytes)?;
                if shown {
                    displayed += 1;
                    if max_count >= 0 && cli.max_count_type != 1 && (displayed as i64) >= max_count {
                        break;
                    }
                }
            }
        }
        out.write_all(&out_bytes).map_err(|error| crate::context::write_error(&error))?;
        let _ = refs.notices().write_to(&mut std::io::stderr().lock());
        if tree.options.diff.output_format & diff::DIFF_FORMAT_CHECKDIFF != 0
            && tree.options.diff.check_failed
        {
            return Ok(2);
        }
        if tree.options.diff.exit_with_status && tree.options.diff.has_changes {
            return Ok(1);
        }
        if show_status != 0 {
            return Ok(show_status);
        }
    }
    Ok(0)
}

fn prepare_show_merge(
    cli: &mut Cli,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    index: &Index,
) -> Result<()> {
    let head = cli
        .revision
        .resolve_committish(b"HEAD")?
        .ok_or_else(|| Error::fatal("--merge without HEAD?"))?;
    let mut other_name = None;
    let mut other = None;
    for candidate in [
        b"MERGE_HEAD".as_slice(),
        b"CHERRY_PICK_HEAD",
        b"REVERT_HEAD",
        b"REBASE_HEAD",
    ] {
        if let Some(Target::Symbolic(_)) = refs.read(candidate)? {
            let mut text = candidate.to_vec();
            text.extend_from_slice(b" exists but is a symbolic ref");
            return Err(Error::fatal(text));
        }
        if let Resolution::Found { oid, .. } = refs.resolve(candidate)? {
            other_name = Some(candidate.to_vec());
            other = Some(oid);
            break;
        }
    }
    let (Some(other_name), Some(other)) = (other_name, other) else {
        return Err(Error::fatal(
            "--merge requires an ongoing merge, cherry-pick, revert or rebase",
        ));
    };
    cli.revision.add_revision_arg(b"HEAD", 0)?;
    cli.revision.add_revision_arg(&other_name, 0)?;
    let mut walk = xgit_core::revwalk::Walk::new(odb, repository, environment, directory);
    for base in walk.merge_bases(head, other)? {
        let mut arg = b"^".to_vec();
        arg.extend_from_slice(base.to_string().as_bytes());
        cli.revision.add_revision_arg(&arg, 0)?;
    }
    cli.revision.set_flags(head, xgit_core::revwalk::SYMMETRIC_LEFT);
    let existing = cli.revision.prune_data().clone();
    let mut paths: Vec<Vec<u8>> = Vec::new();
    for entry in index.entries() {
        if entry.stage == xgit_core::index::Stage::Merged {
            continue;
        }
        if !existing.items.is_empty() && !existing.matches(&entry.path, false) {
            continue;
        }
        if paths.last().map(Vec::as_slice) != Some(entry.path.as_slice()) {
            paths.push(entry.path.clone());
        }
    }
    let refs: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
    let parse_options = ParseOptions {
        flags: pathspec::ParseFlags { literal_path: true, ..Default::default() },
        globals: pathspec::Global::from_environment(environment)?,
        prefix: None,
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    let mut pathspec = if refs.is_empty() {
        Pathspec::default()
    } else {
        Pathspec::parse(&parse_options, Magic::NONE, &refs)?
    };
    pathspec.recursive = true;
    cli.revision.set_prune_data(pathspec.clone());
    cli.revision.options_mut().prune = true;
    cli.revision.options_mut().limited = true;
    if !cli.full_diff {
        cli.diff.pathspec = pathspec;
    }
    Ok(())
}

fn ident_date(part: &ident::IdentSplit<'_>, mode: &DateMode, now: i64) -> Result<Vec<u8>> {
    let mut timestamp: i64 = 0;
    let mut tz: i32 = 0;
    if let (Some(date_bytes), Some(tz_bytes)) = (part.date, part.tz) {
        let text = std::str::from_utf8(date_bytes).unwrap_or("");
        let parsed = text.parse::<u128>().unwrap_or(u128::MAX);
        if parsed > i64::MAX as u128 || date::date_overflows(parsed as i64) {
            timestamp = 0;
        } else {
            timestamp = parsed as i64;
            tz = std::str::from_utf8(tz_bytes)
                .ok()
                .and_then(|text| text.parse::<i32>().ok())
                .unwrap_or(0);
        }
    }
    date::show_date(timestamp, tz, mode, now)
}

fn show_tag_body(
    data: &[u8],
    out: &mut Vec<u8>,
    format: CommitFormat,
    date_mode: &DateMode,
    now: i64,
) -> Result<()> {
    let mut offset = 0usize;
    while offset < data.len() && data[offset] != b'\n' {
        let mut new_offset = offset + 1;
        while new_offset < data.len() {
            let byte = data[new_offset];
            new_offset += 1;
            if byte == b'\n' {
                break;
            }
        }
        if let Some(rest) = data[offset..].strip_prefix(b"tagger ") {
            let line = &rest[..rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len())];
            show_tagger_line(out, line, format, date_mode, now)?;
        }
        offset = new_offset;
    }
    if offset < data.len() {
        out.extend_from_slice(&data[offset..]);
    }
    Ok(())
}

fn show_tagger_line(
    out: &mut Vec<u8>,
    line: &[u8],
    format: CommitFormat,
    date_mode: &DateMode,
    now: i64,
) -> Result<()> {
    if format == CommitFormat::Oneline {
        return Ok(());
    }
    let Some(ident) = ident::split_ident_line(line) else { return Ok(()) };
    if format.is_mail() {
        out.extend_from_slice(b"From: ");
        out.extend_from_slice(ident.name);
        out.extend_from_slice(b" <");
        out.extend_from_slice(ident.mail);
        out.extend_from_slice(b">\n");
    } else {
        out.extend_from_slice(b"Tagger: ");
        if format == CommitFormat::Fuller {
            out.extend_from_slice(b"    ");
        }
        out.extend_from_slice(ident.name);
        out.extend_from_slice(b" <");
        out.extend_from_slice(ident.mail);
        out.extend_from_slice(b">\n");
    }
    match format {
        CommitFormat::Medium => {
            out.extend_from_slice(b"Date:   ");
            out.extend_from_slice(&ident_date(&ident, date_mode, now)?);
            out.push(b'\n');
        }
        CommitFormat::Email | CommitFormat::Mboxrd => {
            out.extend_from_slice(b"Date: ");
            let mode = DateMode::from_type(DateModeType::Rfc2822);
            out.extend_from_slice(&ident_date(&ident, &mode, now)?);
            out.push(b'\n');
        }
        CommitFormat::Fuller => {
            out.extend_from_slice(b"Tagger Date: ");
            out.extend_from_slice(&ident_date(&ident, date_mode, now)?);
            out.push(b'\n');
        }
        _ => {}
    }
    Ok(())
}

fn follow_pathspec_ok(pathspec: &Pathspec) -> bool {
    if pathspec.items.len() != 1 {
        return false;
    }
    let allowed = Magic::FROM_TOP.union(Magic::LITERAL);
    pathspec.items[0].magic.without(allowed).is_empty()
}

fn check_follow_pathspec(pathspec: &Pathspec) -> Result<()> {
    if pathspec.items.len() != 1 {
        return Err(fatal("--follow requires exactly one pathspec"));
    }
    let allowed = Magic::FROM_TOP.union(Magic::LITERAL);
    let forbidden = pathspec.items[0].magic.without(allowed);
    if !forbidden.is_empty() {
        let mut names: Vec<Vec<u8>> = Vec::new();
        for (bit, name) in [
            (Magic::FROM_TOP, "top"),
            (Magic::LITERAL, "literal"),
            (Magic::GLOB, "glob"),
            (Magic::ICASE, "icase"),
            (Magic::EXCLUDE, "exclude"),
            (Magic::ATTR, "attr"),
        ] {
            if forbidden.contains(bit) {
                names.push(format!("'{name}'").into_bytes());
            }
        }
        let mut text = b"pathspec magic not supported by --follow: ".to_vec();
        for (index, name) in names.iter().enumerate() {
            if index > 0 {
                text.extend_from_slice(b", ");
            }
            text.extend_from_slice(name);
        }
        return Err(Error::fatal(text));
    }
    Ok(())
}

struct SimplifyNode {
    parents: Vec<Oid>,
    treesame: bool,
    treesame_vec: Option<Vec<bool>>,
    simplified: Option<Oid>,
}

fn simplify_by_decorations(
    commits: &mut Vec<xgit_core::revwalk::RevCommit>,
    decorations: Option<&pretty::Decorations>,
    odb: &Odb,
) -> Result<()> {
    let original_parents: HashMap<Oid, Vec<Oid>> =
        commits.iter().map(|commit| (commit.oid, commit.parents.clone())).collect();
    let mut nodes: HashMap<Oid, SimplifyNode> = HashMap::new();
    for commit in commits.iter() {
        let treesame = if commit.parents.is_empty() {
            pretty::tree_is_empty(odb, commit.tree)?
        } else {
            !decorations.is_some_and(|map| map.contains_key(&commit.oid))
        };
        nodes.insert(
            commit.oid,
            SimplifyNode {
                parents: commit.parents.clone(),
                treesame,
                treesame_vec: if commit.parents.len() > 1 {
                    Some(vec![treesame; commit.parents.len()])
                } else {
                    None
                },
                simplified: None,
            },
        );
    }
    let is_ancestor = |ancestor: Oid, descendant: Oid| -> bool {
        if ancestor == descendant {
            return true;
        }
        let mut stack = vec![descendant];
        let mut seen = std::collections::HashSet::new();
        while let Some(oid) = stack.pop() {
            if !seen.insert(oid) {
                continue;
            }
            let Some(parents) = original_parents.get(&oid) else { continue };
            for parent in parents {
                if *parent == ancestor {
                    return true;
                }
                stack.push(*parent);
            }
        }
        false
    };
    let mut order: Vec<Oid> = commits.iter().map(|commit| commit.oid).collect();
    order.reverse();
    for oid in order {
        let Some(node) = nodes.get(&oid) else { continue };
        if node.simplified.is_some() {
            continue;
        }
        let original = node.parents.clone();
        if original.is_empty() {
            if let Some(node) = nodes.get_mut(&oid) {
                node.simplified = Some(oid);
            }
            continue;
        }
        let mut parents: Vec<Oid> = Vec::new();
        let mut treesame_vec_values: Vec<bool> = Vec::new();
        let had_vec = node.treesame_vec.is_some();
        for (index, parent) in original.iter().enumerate() {
            let simplified = nodes.get(parent).and_then(|node| node.simplified).unwrap_or(*parent);
            if parents.contains(&simplified) {
                continue;
            }
            parents.push(simplified);
            if had_vec {
                treesame_vec_values.push(node.treesame);
            }
            let _ = index;
        }
        let mut treesame = node.treesame;
        let mut treesame_vec = had_vec.then_some(treesame_vec_values);
        let mut count = parents.len();
        if count > 1 {
            let mut marked_count = 0usize;
            let mut marked_parents = Vec::new();
            for (index, parent) in parents.iter().enumerate() {
                let redundant = parents.iter().enumerate().any(|(other_index, other)| {
                    other_index != index && is_ancestor(*parent, *other)
                });
                if redundant {
                    marked_count += 1;
                    marked_parents.push(*parent);
                }
            }
            for parent in &parents {
                let is_root_treesame = nodes
                    .get(parent)
                    .is_some_and(|node| node.parents.is_empty() && node.treesame);
                if is_root_treesame && !marked_parents.contains(parent) {
                    marked_count += 1;
                    marked_parents.push(*parent);
                }
            }
            if marked_count > 0 {
                if let Some(values) = &treesame_vec {
                    let mut unmarked_found = false;
                    for (index, parent) in parents.iter().enumerate() {
                        if values.get(index).copied().unwrap_or(false)
                            && !marked_parents.contains(parent)
                        {
                            unmarked_found = true;
                            break;
                        }
                    }
                    if !unmarked_found
                        && let Some((_, parent)) = parents.iter().enumerate().find(|(index, parent)| {
                            marked_parents.contains(*parent)
                                && values.get(*index).copied().unwrap_or(false)
                        })
                    {
                        let parent = *parent;
                        marked_parents.retain(|p| p != &parent);
                        marked_count -= 1;
                    }
                }
                if marked_count > 0 {
                    let mut kept = Vec::new();
                    let mut compact = Vec::new();
                    for (index, parent) in parents.iter().enumerate() {
                        if marked_parents.contains(parent) {
                            continue;
                        }
                        kept.push(*parent);
                        if let Some(values) = &treesame_vec {
                            compact.push(values.get(index).copied().unwrap_or(false));
                        }
                    }
                    parents = kept;
                    count = parents.len();
                    if treesame_vec.is_some() {
                        if compact.len() == 1 {
                            treesame = compact[0];
                            treesame_vec = None;
                        } else {
                            treesame_vec = Some(compact);
                        }
                    }
                }
            }
        }
        let chosen = if parents.len() == 1 { Some(parents[0]) } else { None };
        let keep = count == 0 || !treesame || chosen.is_none();
        let simplified = if keep {
            oid
        } else if let Some(parent) = chosen {
            nodes.get(&parent).and_then(|node| node.simplified).unwrap_or(parent)
        } else {
            oid
        };
        if let Some(node) = nodes.get_mut(&oid) {
            node.parents = parents;
            node.treesame = treesame;
            node.treesame_vec = treesame_vec;
            node.simplified = Some(simplified);
        }
    }
    let mut kept = Vec::new();
    for commit in commits.drain(..) {
        let Some(node) = nodes.get(&commit.oid) else { continue };
        if node.simplified != Some(commit.oid) {
            continue;
        }
        if node.treesame && node.parents.len() < 2 {
            continue;
        }
        let mut commit = commit;
        commit.parents = node.parents.clone();
        kept.push(commit);
    }
    *commits = kept;
    Ok(())
}

// Upstream `get_commit_format` leaves `rev->expand_tabs_in_log_default`
// unchanged for `--pretty` without a name and for user formats.
fn format_is_named(arg: &[u8]) -> bool {
    !arg.is_empty()
        && !arg.starts_with(b"format:")
        && !arg.starts_with(b"tformat:")
        && !arg.contains(&b'%')
}

fn regex_escape(pattern: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pattern.len());
    for &byte in pattern {
        if matches!(byte, b'.' | b'[' | b'\\' | b'*' | b'^' | b'$' | b'+' | b'?' | b'(' | b')' | b'{' | b'}' | b'|') {
            out.push(b'\\');
        }
        out.push(byte);
    }
    out
}

fn select_oldest(commits: Vec<xgit_core::revwalk::RevCommit>, limit: i64) -> Vec<xgit_core::revwalk::RevCommit> {
    let mut selected = vec![false; commits.len()];
    let mut counted = 0i64;
    for index in (0..commits.len()).rev() {
        if commits[index].flags & xgit_core::revwalk::BOUNDARY != 0 {
            continue;
        }
        if counted < limit {
            selected[index] = true;
            counted += 1;
        }
    }
    let mut boundary_parents = std::collections::HashSet::new();
    for (index, commit) in commits.iter().enumerate() {
        if selected[index] {
            for parent in &commit.parents {
                boundary_parents.insert(*parent);
            }
        }
    }
    for (index, commit) in commits.iter().enumerate() {
        if commit.flags & xgit_core::revwalk::BOUNDARY != 0 && boundary_parents.contains(&commit.oid)
        {
            selected[index] = true;
        }
    }
    commits
        .into_iter()
        .enumerate()
        .filter_map(|(index, commit)| selected[index].then_some(commit))
        .collect()
}

