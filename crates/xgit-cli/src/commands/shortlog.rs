//! `git shortlog`: summarize commit history by author or another field.

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal as _, Read as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::config::Config;
use xgit_core::date::{self, DateMode};
use xgit_core::diff::{self, Options as DiffOptions};
use xgit_core::environment::Environment;
use xgit_core::error::errno_text;
use xgit_core::mailmap::Mailmap;
use xgit_core::object_name::ObjectNames;
use xgit_core::odb::{Notices, Odb};
use xgit_core::pathspec::{self, Magic, ParseOptions, Pathspec};
use xgit_core::pretty::{self, CommitFormat, FormatSpec, PrettyCommit, PrettyContext};
use xgit_core::refs::Refs;
use xgit_core::revwalk::{Revision, SortOrder, BOTTOM, UNINTERESTING};
use xgit_core::shortlog::{
    self, GROUP_AUTHOR, GROUP_COMMITTER, GROUP_FORMAT, GROUP_TRAILER, Shortlog,
};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, PartialEq, Eq)]
enum OptionId {
    Committer,
    Numbered,
    Summary,
    Email,
    Wrap,
    Group,
}

static SYNTAX: Syntax<OptionId> = Syntax {
    usage: &[
        "git shortlog [<options>] [<revision-range>] [[--] <path>...]",
        "git log --pretty=short | git shortlog [<options>]",
    ],
    options: &[
        Opt::new(OptionId::Committer, "c", "committer", "group by committer rather than author"),
        Opt::new(OptionId::Numbered, "n", "numbered", "sort output according to the number of commits per author"),
        Opt::new(OptionId::Summary, "s", "summary", "suppress commit descriptions, only provides commit count"),
        Opt::new(OptionId::Email, "e", "email", "show the email address of each author"),
        Opt::new(OptionId::Wrap, "w", "", "linewrap output").may_take("<w>[,<i1>[,<i2>]]"),
        Opt::new(OptionId::Group, "", "group", "group by field").takes("field"),
    ],
    rules: Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: false },
};

const WRAP_USAGE: &[u8] = b"error: -w[<width>[,<indent1>[,<indent2>]]]\n";

fn usage_error(environment: &Environment, all: bool) -> Error {
    let word = if all { "--help-all" } else { "-h" };
    match SYNTAX.parse(environment, &[OsString::from(word)]) {
        Err(error) => error,
        Ok(_) => Error::Usage { text: Vec::new(), requested: true },
    }
}

fn unknown_option(arg: &[u8]) -> Error {
    let mut text = b"unknown option `".to_vec();
    text.extend_from_slice(arg);
    text.push(b'\'');
    SYNTAX.misuse(Some(text.as_slice()))
}

fn only_error(mut text: Vec<u8>) -> Error {
    let mut full = b"error: ".to_vec();
    full.append(&mut text);
    full.push(b'\n');
    Error::Usage { text: full, requested: false }
}

fn value_for(argv: &[Vec<u8>], i: &mut usize, name: &str, attached: Option<&[u8]>) -> Result<Vec<u8>> {
    if let Some(value) = attached {
        return Ok(value.to_vec());
    }
    if let Some(next) = argv.get(*i + 1) {
        *i += 1;
        return Ok(next.clone());
    }
    Err(only_error(format!("option `--{name}' requires a value").into_bytes()))
}

fn parse_count(text: &[u8]) -> Result<i64> {
    std::str::from_utf8(text)
        .ok()
        .and_then(|text| text.parse::<i64>().ok())
        .ok_or_else(|| Error::fatal(format!("'{}': not an integer", String::from_utf8_lossy(text))))
}

fn parse_age(text: &[u8], environment: &Environment) -> Result<i64> {
    std::str::from_utf8(text)
        .ok()
        .and_then(|text| text.parse::<i64>().ok())
        .ok_or_else(|| {
            let mut message = b"bad age: ".to_vec();
            message.extend_from_slice(text);
            let _ = environment;
            Error::Fatal(message)
        })
}

struct State {
    format: FormatSpec,
    date_mode: DateMode,
    date_mode_explicit: bool,
    abbrev: Option<usize>,
    output_encoding: Option<Vec<u8>>,
    diff: DiffOptions,
    max_count: Option<i64>,
    skip_count: Option<i64>,
    max_age: Option<i64>,
    min_age: Option<i64>,
    max_age_as_filter: Option<i64>,
    first_parent: bool,
    exclude_first_parent: bool,
    min_parents: Option<i64>,
    max_parents: Option<i64>,
    reverse: bool,
    sort_order: Option<SortOrder>,
    topo_order: bool,
    simplify_history: Option<bool>,
    simplify_merges: bool,
    no_walk: Option<bool>,
    unsorted_input: bool,
    boundary: Option<u8>,
    left_right: bool,
    left_only: bool,
    right_only: bool,
    cherry_mark: bool,
    cherry_pick: bool,
    default_rev: Option<Vec<u8>>,
    unsupported_grep: Option<Vec<u8>>,
    show_pulls: bool,
    queued: Vec<Vec<u8>>,
}

impl State {
    fn new() -> Self {
        Self {
            format: FormatSpec::default(),
            date_mode: DateMode::default(),
            date_mode_explicit: false,
            abbrev: None,
            output_encoding: None,
            diff: DiffOptions::new(),
            max_count: None,
            skip_count: None,
            max_age: None,
            min_age: None,
            max_age_as_filter: None,
            first_parent: false,
            exclude_first_parent: false,
            min_parents: None,
            max_parents: None,
            reverse: false,
            sort_order: None,
            topo_order: false,
            simplify_history: None,
            simplify_merges: false,
            no_walk: None,
            unsorted_input: false,
            boundary: None,
            left_right: false,
            left_only: false,
            right_only: false,
            cherry_mark: false,
            cherry_pick: false,
            default_rev: None,
            unsupported_grep: None,
            show_pulls: false,
            queued: Vec::new(),
        }
    }
}

fn set_format(state: &mut State, config: &Config, arg: Option<&[u8]>) -> Result<()> {
    let spec = pretty::parse_format(arg, config)?;
    if let Some(kind) = spec.default_date_mode
        && !state.date_mode_explicit
    {
        state.date_mode = DateMode::from_type(kind);
    }
    state.format = spec;
    Ok(())
}

fn handle_revision_long(
    state: &mut State,
    config: &Config,
    environment: &Environment,
    argv: &[Vec<u8>],
    i: &mut usize,
    arg: &[u8],
) -> Result<bool> {
    if matches!(
        arg,
        b"--all"
            | b"--branches"
            | b"--tags"
            | b"--remotes"
            | b"--reflog"
            | b"--not"
            | b"--no-walk"
            | b"--do-walk"
            | b"--bisect"
            | b"--indexed-objects"
            | b"--alternate-refs"
    ) || arg.starts_with(b"--glob=")
        || arg.starts_with(b"--exclude=")
        || arg.starts_with(b"--exclude-hidden=")
        || arg.starts_with(b"--branches=")
        || arg.starts_with(b"--tags=")
        || arg.starts_with(b"--remotes=")
        || arg.starts_with(b"--no-walk=")
    {
        state.queued.push(arg.to_vec());
        return Ok(true);
    }
    let (name, attached) = match arg.iter().position(|&byte| byte == b'=') {
        Some(at) => (&arg[2..at], Some(&arg[at + 1..])),
        None => (&arg[2..], None),
    };
    match name {
        b"max-count" => {
            let value = value_for(argv, i, "max-count", attached)?;
            state.max_count = Some(parse_count(&value)?);
            state.no_walk = Some(false);
            Ok(true)
        }
        b"skip" => {
            let value = value_for(argv, i, "skip", attached)?;
            state.skip_count = Some(parse_count(&value)?);
            Ok(true)
        }
        b"max-age" => {
            let value = value_for(argv, i, "max-age", attached)?;
            state.max_age = Some(parse_age(&value, environment)?);
            Ok(true)
        }
        b"min-age" => {
            let value = value_for(argv, i, "min-age", attached)?;
            state.min_age = Some(parse_age(&value, environment)?);
            Ok(true)
        }
        b"since" | b"after" | b"until" | b"before" | b"since-as-filter" => {
            let value = value_for(argv, i, &String::from_utf8_lossy(name), attached)?;
            let time = date::approxidate(&value, date::now(environment));
            match name {
                b"until" | b"before" => state.min_age = Some(time),
                b"since-as-filter" => state.max_age_as_filter = Some(time),
                _ => state.max_age = Some(time),
            }
            Ok(true)
        }
        b"first-parent" => {
            state.first_parent = true;
            Ok(true)
        }
        b"exclude-first-parent-only" => {
            state.exclude_first_parent = true;
            Ok(true)
        }
        b"merges" => {
            state.min_parents = Some(2);
            Ok(true)
        }
        b"no-merges" => {
            state.max_parents = Some(1);
            Ok(true)
        }
        b"min-parents" => {
            let value = value_for(argv, i, "min-parents", attached)?;
            state.min_parents = Some(parse_count(&value)?);
            Ok(true)
        }
        b"no-min-parents" => {
            state.min_parents = Some(0);
            Ok(true)
        }
        b"max-parents" => {
            let value = value_for(argv, i, "max-parents", attached)?;
            state.max_parents = Some(parse_count(&value)?);
            Ok(true)
        }
        b"no-max-parents" => {
            state.max_parents = Some(-1);
            Ok(true)
        }
        b"boundary" => {
            state.boundary = Some(1);
            Ok(true)
        }
        b"left-right" => {
            state.left_right = true;
            Ok(true)
        }
        b"left-only" => {
            state.left_only = true;
            Ok(true)
        }
        b"right-only" => {
            state.right_only = true;
            Ok(true)
        }
        b"cherry" => {
            state.cherry_mark = true;
            state.right_only = true;
            state.max_parents = Some(1);
            Ok(true)
        }
        b"cherry-mark" => {
            state.cherry_mark = true;
            Ok(true)
        }
        b"cherry-pick" => {
            state.cherry_pick = true;
            Ok(true)
        }
        b"reverse" => {
            state.reverse = !state.reverse;
            Ok(true)
        }
        b"topo-order" => {
            state.sort_order = Some(SortOrder::GraphOrder);
            state.topo_order = true;
            Ok(true)
        }
        b"date-order" => {
            state.sort_order = Some(SortOrder::CommitDate);
            state.topo_order = true;
            Ok(true)
        }
        b"author-date-order" => {
            state.sort_order = Some(SortOrder::AuthorDate);
            state.topo_order = true;
            Ok(true)
        }
        b"full-history" => {
            state.simplify_history = Some(false);
            Ok(true)
        }
        b"simplify-merges" => {
            state.simplify_merges = true;
            state.topo_order = true;
            state.simplify_history = Some(false);
            Ok(true)
        }
        b"show-pulls" => {
            state.show_pulls = true;
            Ok(true)
        }
        b"quiet" => Ok(true),
        b"pretty" => {
            if attached.is_some() {
                return Ok(false);
            }
            set_format(state, config, None)?;
            Ok(true)
        }
        b"format" => {
            let Some(value) = attached else { return Ok(false) };
            set_format(state, config, Some(value))?;
            Ok(true)
        }
        b"oneline" => {
            set_format(state, config, Some(b"oneline"))?;
            Ok(true)
        }
        b"date" => {
            let value = value_for(argv, i, "date", attached)?;
            state.date_mode = date::parse_date_format(&value, false)?;
            state.date_mode_explicit = true;
            Ok(true)
        }
        b"relative-date" => {
            state.date_mode = DateMode::from_type(date::DateModeType::Relative);
            state.date_mode_explicit = true;
            Ok(true)
        }
        b"abbrev" => {
            if let Some(value) = attached {
                let digits: usize = std::str::from_utf8(value).ok().and_then(|text| text.parse().ok()).unwrap_or(0);
                state.abbrev = Some(digits.max(4));
            }
            Ok(true)
        }
        b"no-abbrev" => {
            state.abbrev = Some(0);
            Ok(true)
        }
        b"abbrev-commit" | b"no-abbrev-commit" => Ok(true),
        b"encoding" => {
            let value = value_for(argv, i, "encoding", attached)?;
            state.output_encoding = Some(if value == b"none" { Vec::new() } else { value });
            Ok(true)
        }
        b"author" | b"committer" | b"grep" | b"grep-reflog" => {
            let _ = value_for(argv, i, &String::from_utf8_lossy(name), attached)?;
            let mut option = b"--".to_vec();
            option.extend_from_slice(name);
            state.unsupported_grep.get_or_insert(option);
            Ok(true)
        }
        b"basic-regexp" | b"extended-regexp" | b"regexp-ignore-case" | b"fixed-strings"
        | b"perl-regexp" | b"all-match" | b"invert-grep" => Ok(true),
        b"default" if arg == b"--default" => {
            if let Some(next) = argv.get(*i + 1) {
                *i += 1;
                state.default_rev = Some(next.clone());
                Ok(true)
            } else {
                Err(SYNTAX.misuse(Some(b"bad --default argument")))
            }
        }
        _ => {
            let next = argv.get(*i + 1).map(Vec::as_slice);
            match diff::options::parse_long(&mut state.diff, name, attached, next)? {
                Some(true) => {
                    *i += 1;
                    Ok(true)
                }
                Some(false) => Ok(true),
                None => Ok(false),
            }
        }
    }
}

impl State {
    fn handle_revision_short(
        &mut self,
        config: &Config,
        argv: &[Vec<u8>],
        i: &mut usize,
        bundle: &[u8],
    ) -> Result<bool> {
        if !bundle.is_empty() && bundle.iter().all(|byte| byte.is_ascii_digit()) {
            self.max_count = Some(parse_count(bundle)?);
            self.no_walk = Some(false);
            return Ok(true);
        }
        let mut at = 0usize;
        while at < bundle.len() {
            let ch = bundle[at];
            let rest = &bundle[at + 1..];
            match ch {
                b'E' | b'i' | b'F' | b'P' | b'q' => at += 1,
                b'n' => {
                    if rest.is_empty() {
                        return Err(only_error(b"-n requires an argument".to_vec()));
                    }
                    if rest.iter().all(|byte| byte.is_ascii_digit()) {
                        self.max_count = Some(parse_count(rest)?);
                        self.no_walk = Some(false);
                        return Ok(true);
                    }
                    return Ok(false);
                }
                _ => {
                    let next = argv.get(*i + 1).map(Vec::as_slice);
                    match diff::options::parse_short(&mut self.diff, ch as char, rest, next)? {
                        Some(diff::options::ShortOutcome::Consumed { took_rest, consumed_next }) => {
                            if consumed_next {
                                *i += 1;
                            }
                            if took_rest {
                                return Ok(true);
                            }
                            at += 1;
                        }
                        None => return Ok(false),
                    }
                }
            }
        }
        let _ = config;
        Ok(true)
    }
}

fn split_long(arg: &[u8]) -> (&[u8], Option<&[u8]>) {
    let body = &arg[2..];
    match body.iter().position(|&byte| byte == b'=') {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    }
}

fn lookup_shortlog_long(name: &[u8]) -> std::result::Result<Option<(OptionId, bool)>, String> {
    let (negated, stem) = match name.strip_prefix(b"no-") {
        Some(stem) => (true, stem),
        None => (false, name),
    };
    let options = [
        (OptionId::Committer, b"committer" as &[u8]),
        (OptionId::Numbered, b"numbered"),
        (OptionId::Summary, b"summary"),
        (OptionId::Email, b"email"),
        (OptionId::Group, b"group"),
    ];
    for (id, long) in options {
        if long == stem {
            return Ok(Some((id, negated)));
        }
    }
    let mut candidates: Vec<(&[u8], OptionId)> = Vec::new();
    for (id, long) in options {
        if !stem.is_empty() && long.starts_with(stem) {
            candidates.push((long, id));
        }
    }
    match candidates.as_slice() {
        [] => Ok(None),
        [(_, id)] => Ok(Some((*id, negated))),
        [first, second, ..] => Err(format!(
            "ambiguous option: {} (could be --{} or --{})",
            String::from_utf8_lossy(name),
            String::from_utf8_lossy(first.0),
            String::from_utf8_lossy(second.0)
        )),
    }
}

fn apply_group(log: &mut Shortlog, value: &[u8]) -> Result<()> {
    if value.eq_ignore_ascii_case(b"author") {
        log.groups |= GROUP_AUTHOR;
    } else if value.eq_ignore_ascii_case(b"committer") {
        log.groups |= GROUP_COMMITTER;
    } else if let Some(field) = value.strip_prefix(b"trailer:") {
        log.groups |= GROUP_TRAILER;
        log.trailers.push(field.to_vec());
    } else if let Some(field) = value.strip_prefix(b"format:") {
        log.groups |= GROUP_FORMAT;
        log.format.push(field.to_vec());
    } else if value.contains(&b'%') {
        log.groups |= GROUP_FORMAT;
        log.format.push(value.to_vec());
    } else {
        let mut text = b"unknown group type: ".to_vec();
        text.extend_from_slice(value);
        return Err(only_error(text));
    }
    Ok(())
}

fn wrap_error() -> Error {
    Error::Usage { text: WRAP_USAGE.to_vec(), requested: false }
}

fn apply_wrap(log: &mut Shortlog, value: Option<&[u8]>) -> Result<()> {
    log.wrap_lines = true;
    let Some(value) = value else {
        log.wrap = shortlog::DEFAULT_WRAPLEN;
        log.in1 = shortlog::DEFAULT_INDENT1;
        log.in2 = shortlog::DEFAULT_INDENT2;
        return Ok(());
    };
    let Some(wrap) = shortlog::parse_wrap(value) else {
        return Err(wrap_error());
    };
    log.wrap = wrap.wrap;
    log.in1 = wrap.in1;
    log.in2 = wrap.in2;
    Ok(())
}

fn check_filename(arg: &[u8]) -> bool {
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
    std::fs::symlink_metadata(Path::new(OsStr::from_bytes(path))).is_ok()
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

fn verify_filename(arg: &[u8], diagnose: bool) -> Result<()> {
    if arg.starts_with(b"-") {
        let mut text = b"option '".to_vec();
        text.extend_from_slice(arg);
        text.extend_from_slice(b"' must come before non-option arguments");
        return Err(Error::Fatal(text));
    }
    if looks_like_pathspec(arg) || check_filename(arg) {
        return Ok(());
    }
    if !diagnose {
        let mut text = arg.to_vec();
        text.extend_from_slice(b": no such path in the working tree.\nUse 'git <command> -- <path>...' to specify paths that do not exist locally.");
        return Err(Error::Fatal(text));
    }
    let mut text = b"ambiguous argument '".to_vec();
    text.extend_from_slice(arg);
    text.extend_from_slice(b"': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'");
    Err(Error::Fatal(text))
}

fn apply_pseudo(revision: &mut Revision<'_>, arg: &[u8], flags: &mut u32) -> Result<bool> {
    if arg == b"--all" {
        revision.add_all_refs(*flags)?;
        Ok(true)
    } else if arg == b"--branches" {
        revision.add_branch_refs(None, *flags)?;
        Ok(true)
    } else if let Some(pattern) = arg.strip_prefix(b"--branches=") {
        revision.add_branch_refs(Some(pattern), *flags)?;
        Ok(true)
    } else if arg == b"--tags" {
        revision.add_tag_refs(None, *flags)?;
        Ok(true)
    } else if let Some(pattern) = arg.strip_prefix(b"--tags=") {
        revision.add_tag_refs(Some(pattern), *flags)?;
        Ok(true)
    } else if arg == b"--remotes" {
        revision.add_remote_refs(None, *flags)?;
        Ok(true)
    } else if let Some(pattern) = arg.strip_prefix(b"--remotes=") {
        revision.add_remote_refs(Some(pattern), *flags)?;
        Ok(true)
    } else if let Some(pattern) = arg.strip_prefix(b"--glob=") {
        revision.add_glob_refs(pattern, *flags)?;
        Ok(true)
    } else if let Some(pattern) = arg.strip_prefix(b"--exclude=") {
        revision.add_exclude(pattern);
        Ok(true)
    } else if let Some(section) = arg.strip_prefix(b"--exclude-hidden=") {
        revision.add_exclude_hidden(section)?;
        Ok(true)
    } else if arg == b"--not" {
        *flags ^= UNINTERESTING | BOTTOM;
        Ok(true)
    } else if arg == b"--no-walk" {
        revision.options_mut().no_walk = true;
        Ok(true)
    } else if arg == b"--do-walk" {
        revision.options_mut().no_walk = false;
        Ok(true)
    } else if let Some(mode) = arg.strip_prefix(b"--no-walk=") {
        if mode == b"unsorted" {
            revision.options_mut().no_walk = true;
            revision.options_mut().unsorted_input = true;
            Ok(true)
        } else if mode == b"sorted" {
            revision.options_mut().no_walk = true;
            Ok(true)
        } else {
            let mut text = b"invalid argument to --no-walk: ".to_vec();
            text.extend_from_slice(mode);
            Err(Error::Fatal(text))
        }
    } else if arg == b"--bisect" {
        revision.add_bisect_refs(*flags)?;
        Ok(true)
    } else if arg == b"--indexed-objects" {
        revision.add_indexed_objects(*flags)?;
        Ok(true)
    } else if arg == b"--alternate-refs" {
        revision.add_alternate_refs(*flags)?;
        Ok(true)
    } else if arg == b"--reflog" {
        revision.add_reflogs_to_pending(*flags)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

fn apply_revision_settings(revision: &mut Revision<'_>, state: &State) {
    let options = revision.options_mut();
    if let Some(value) = state.max_count {
        options.max_count = value;
        options.no_walk = false;
    }
    if let Some(value) = state.skip_count {
        options.skip_count = value;
    }
    if let Some(value) = state.max_age {
        options.max_age = value;
    }
    if let Some(value) = state.min_age {
        options.min_age = value;
    }
    if let Some(value) = state.max_age_as_filter {
        options.max_age_as_filter = value;
    }
    if state.first_parent {
        options.first_parent_only = true;
    }
    if state.exclude_first_parent {
        options.exclude_first_parent_only = true;
    }
    if let Some(value) = state.min_parents {
        options.min_parents = value;
    }
    if let Some(value) = state.max_parents {
        options.max_parents = value;
    }
    if state.reverse {
        options.reverse = true;
    }
    if let Some(order) = state.sort_order {
        options.sort_order = order;
    }
    if state.topo_order {
        options.topo_order = true;
    }
    if state.simplify_merges {
        options.simplify_merges = true;
        options.topo_order = true;
        options.rewrite_parents = true;
    }
    if let Some(value) = state.simplify_history {
        options.simplify_history = value;
    }
    if state.show_pulls {
        options.show_pulls = true;
    }
    if let Some(value) = state.no_walk {
        options.no_walk = value;
    }
    if state.unsorted_input {
        options.unsorted_input = true;
    }
    if let Some(value) = state.boundary {
        options.boundary = value;
    }
    if state.left_right {
        options.left_right = true;
    }
    if state.left_only {
        options.left_only = true;
        options.limited = true;
    }
    if state.right_only {
        options.right_only = true;
        options.limited = true;
    }
    if state.cherry_mark {
        options.cherry_mark = true;
        options.limited = true;
    }
    if state.cherry_pick {
        options.cherry_pick = true;
        options.limited = true;
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let directory = context.directory()?.to_owned();
    let environment_ref = &context.environment;
    if matches!(arguments, [word] if word == "-h" || word == "--help-all") {
        let all = arguments[0] == "--help-all";
        return Err(usage_error(environment_ref, all));
    }
    let repository = context.repository_if_any()?;
    let config = match &repository {
        Some(repository) => repository.config.clone(),
        None => Config::load(&context.environment, None)?,
    };
    let Context { environment, out, .. } = context;
    let environment: &Environment = environment;
    let out: &mut dyn Write = &mut **out;
    let refs = match &repository {
        Some(repository) => Some(Refs::open(repository)?),
        None => None,
    };
    let odb = match (&repository, &refs) {
        (Some(repository), Some(refs)) => Some(Odb::open(repository, environment, &directory, refs)?),
        _ => None,
    };
    let names = match (&repository, &refs, &odb) {
        (Some(repository), Some(refs), Some(odb)) => {
            Some(ObjectNames::new(repository, environment, &directory, refs, odb))
        }
        _ => None,
    };
    let notices = Notices::default();
    let mailmap = match (&repository, &odb, &names) {
        (Some(repository), Some(odb), Some(names)) => {
            let map = Mailmap::load(repository, environment, &directory, odb, names)?;
            let _ = odb.notices().write_to(&mut std::io::stderr().lock());
            map
        }
        _ => {
            let mut map = Mailmap::default();
            map.load_file(&directory, Path::new(".mailmap"), &notices);
            if let Some(entry) = config.get("mailmap.file")
                && let Some(path) = entry.path(environment)?
            {
                map.load_file(&directory, &path, &notices);
            }
            let _ = notices.write_to(&mut std::io::stderr().lock());
            map
        }
    };
    let raw_args: Vec<Vec<u8>> = arguments.iter().map(|arg| arg.as_bytes().to_vec()).collect();
    let mut log = Shortlog::new();
    let mut state = State::new();
    let mut index = 0usize;
    let mut after_dashdash = false;
    let mut end_of_options = false;
    while index < raw_args.len() {
        let arg = raw_args[index].clone();
        if after_dashdash {
            state.queued.push(arg);
            index += 1;
            continue;
        }
        if !end_of_options && arg == b"--" {
            state.queued.push(arg);
            after_dashdash = true;
            index += 1;
            continue;
        }
        if !end_of_options && arg == b"--end-of-options" {
            end_of_options = true;
            index += 1;
            continue;
        }
        if !end_of_options && arg.starts_with(b"-") && arg.len() > 1 {
            if arg.starts_with(b"--") {
                let (name, attached) = split_long(&arg);
                let looked_up = lookup_shortlog_long(name)
                    .map_err(|text| SYNTAX.misuse(Some(text.as_bytes())))?;
                if let Some((id, negated)) = looked_up {
                    if negated && attached.is_some() {
                        return Err(only_error(b"option takes no value".to_vec()));
                    }
                    match id {
                        OptionId::Committer => {
                            if negated {
                                log.groups &= !GROUP_COMMITTER;
                            } else {
                                log.groups |= GROUP_COMMITTER;
                            }
                        }
                        OptionId::Numbered => log.sort_by_number = !negated,
                        OptionId::Summary => log.summary = !negated,
                        OptionId::Email => log.email = !negated,
                        OptionId::Group => {
                            if negated {
                                log.groups = 0;
                                log.trailers.clear();
                                log.format.clear();
                            } else {
                                let value = value_for(&raw_args, &mut index, "group", attached)?;
                                apply_group(&mut log, &value)?;
                            }
                        }
                        OptionId::Wrap => {}
                    }
                } else if !handle_revision_long(&mut state, &config, environment, &raw_args, &mut index, &arg)? {
                    return Err(unknown_option(&arg));
                }
            } else {
                let bundle = &arg[1..];
                let mut at = 0usize;
                while at < bundle.len() {
                    let ch = bundle[at];
                    let rest = &bundle[at + 1..];
                    match ch {
                        b'c' => {
                            log.groups |= GROUP_COMMITTER;
                            at += 1;
                        }
                        b'n' => {
                            log.sort_by_number = true;
                            at += 1;
                        }
                        b's' => {
                            log.summary = true;
                            at += 1;
                        }
                        b'e' => {
                            log.email = true;
                            at += 1;
                        }
                        b'h' => return Err(usage_error(environment, false)),
                        b'w' => {
                            let value = if rest.is_empty() { None } else { Some(rest) };
                            apply_wrap(&mut log, value)?;
                            at = bundle.len();
                        }
                        _ => {
                            if at == 0 {
                                if state.handle_revision_short(&config, &raw_args, &mut index, bundle)? {
                                    at = bundle.len();
                                } else {
                                    return Err(unknown_option(&arg));
                                }
                            } else if state.handle_revision_short(&config, &raw_args, &mut index, &bundle[at..])? {
                                at = bundle.len();
                            } else {
                                let mut remaining = b"-".to_vec();
                                remaining.extend_from_slice(&bundle[at..]);
                                return Err(unknown_option(&remaining));
                            }
                        }
                    }
                }
            }
            index += 1;
            continue;
        }
        state.queued.push(arg);
        index += 1;
    }
    if repository.is_none() && !state.queued.is_empty() {
        return Err(SYNTAX.misuse(Some(b"too many arguments given outside repository")));
    }
    if repository.is_some()
        && let Some(option) = &state.unsupported_grep
    {
        return Err(Error::unsupported(option.clone()));
    }
    log.user_format = state.format.format == CommitFormat::UserFormat;
    if log.groups == 0 {
        log.groups = GROUP_AUTHOR;
    }
    log.finish_setup();
    let mut use_stdin = repository.is_none();
    if let (Some(repository), Some(refs), Some(odb), Some(names)) =
        (&repository, &refs, &odb, &names)
    {
        let mut revision = Revision::new(odb, repository, environment, &directory, refs, &config);
        apply_revision_settings(&mut revision, &state);
        let inside_work_tree = repository
            .work_tree
            .as_deref()
            .is_some_and(|root| directory.starts_with(root));
        let inside_git_dir = directory.starts_with(&repository.git_dir);
        let mut flags = 0u32;
        let mut path_arguments: Vec<Vec<u8>> = Vec::new();
        let mut ambiguous: Option<Vec<u8>> = None;
        let mut queued_index = 0usize;
        while queued_index < state.queued.len() {
            let word = state.queued[queued_index].clone();
            queued_index += 1;
            if word == b"--" {
                for (offset, path) in state.queued[queued_index..].iter().enumerate() {
                    verify_filename(path, offset == 0)?;
                    path_arguments.push(path.clone());
                }
                break;
            }
            if apply_pseudo(&mut revision, &word, &mut flags)? {
                continue;
            }
            if revision.add_revision_arg(&word, flags)? {
                let checked = word.strip_prefix(b"^").unwrap_or(word.as_slice());
                if ambiguous.is_none()
                    && inside_work_tree
                    && !inside_git_dir
                    && checked.first() != Some(&b'-')
                    && check_filename(checked)
                {
                    ambiguous = Some(word.clone());
                }
                continue;
            }
            verify_filename(&word, true)?;
            path_arguments.push(word);
        }
        if let Some(word) = ambiguous {
            let mut text = b"ambiguous argument '".to_vec();
            text.extend_from_slice(&word);
            text.extend_from_slice(
                b"': both revision and filename\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'",
            );
            return Err(Error::Fatal(text));
        }
        if !revision.has_pending()
            && !revision.rev_input_given()
            && let Some(default) = &state.default_rev
        {
            revision.add_revision_arg(default, flags)?;
        }
        if !path_arguments.is_empty() {
            let prefix = repository.prefix(&directory);
            let parse_options = ParseOptions {
                flags: pathspec::ParseFlags::default(),
                globals: pathspec::Global::from_environment(environment)?,
                prefix: prefix.as_ref().map(|prefix| prefix.as_bytes()),
                work_tree: repository.work_tree.as_deref(),
                git_dir: Some(repository.git_dir.as_path()),
            };
            let path_refs: Vec<&[u8]> = path_arguments.iter().map(Vec::as_slice).collect();
            let pathspec = Pathspec::parse(&parse_options, Magic::NONE, &path_refs)?;
            if !pathspec.items.is_empty() {
                revision.set_prune_data(pathspec);
                revision.options_mut().prune = true;
            }
        }
        if !revision.has_pending() && std::io::stdin().is_terminal() {
            revision.add_revision_arg(b"HEAD", flags)?;
        }
        if revision.has_pending() {
            let output_encoding = pretty::output_encoding(&config, state.output_encoding.as_deref())?;
            let mut abbrev = pretty::configured_abbrev(&config, state.abbrev)?;
            let hex_len = odb.hash().hex_len();
            if abbrev > 0 && abbrev as usize > hex_len {
                abbrev = hex_len as i32;
            }
            let user_format = state.format.user_format.clone();
            let now = date::now(environment);
            let pretty_context = PrettyContext {
                format: CommitFormat::UserFormat,
                user_format: &user_format,
                date_mode: state.date_mode.clone(),
                date_mode_explicit: state.date_mode_explicit,
                abbrev,
                use_color: false,
                expand_tabs_in_log: 0,
                output_encoding: output_encoding.clone(),
                graph_width: 0,
                mailmap: Some(&mailmap),
                decorations: None,
                decoration_full: false,
                sources: None,
                grep: None,
                config: &config,
                repository,
                environment,
                directory: &directory,
                odb,
                refs,
                names,
                now,
                rev_nr: None,
                subject_prefix: Vec::new(),
            };
            revision.prepare()?;
            while let Some(commit) = revision.next_commit()? {
                let object = PrettyCommit::load(odb, commit.oid, commit.flags)?;
                log.add_commit(&pretty_context, &mailmap, &object)?;
            }
        } else {
            use_stdin = true;
        }
    }
    if use_stdin {
        if std::io::stdin().is_terminal() {
            let _ = std::io::stderr().lock().write_all(b"(reading log message from standard input)\n");
        }
        let mut input = Vec::new();
        std::io::stdin()
            .read_to_end(&mut input)
            .map_err(|error| Error::fatal(format!("could not read the input: {}", errno_text(&error))))?;
        log.read_stdin(&mailmap, &input)?;
    }
    let mut output = Vec::new();
    log.output(&mut output);
    match state.diff.output_file.as_deref() {
        Some(path) if path != b"-" => {
            let path = Path::new(OsStr::from_bytes(path));
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)
                .map_err(|error| Error::io("could not open", path, &error))?;
            file.write_all(&output).map_err(|error| Error::io("could not write", path, &error))?;
        }
        _ => out.write_all(&output).map_err(|error| crate::context::write_error(&error))?,
    }
    Ok(0)
}
