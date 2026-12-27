//! `setup_revisions` as `git fast-export` uses it: revision arguments, the common diff
//! options that change its output, pseudo refs and pathspecs. Ported from upstream
//! `revision.c` and `diff.c`.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::diff::{self, Options as DiffOptions};
use crate::environment::Environment;
use crate::object::ObjectKind;
use crate::object_name::{self, Answer, Hint, ObjectNames};
use crate::odb::{Odb, ReadError};
use crate::oid::Oid;
use crate::pathspec::{self, Magic, ParseOptions, Pathspec};
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::revwalk::{Revision, BOTTOM, UNINTERESTING};
use crate::{Error, Result};

use super::tag::{CmdlineEntry, PendingEntry};

fn long_diff_value<'x>(
    args: &'x [Vec<u8>],
    at: usize,
    arg: &'x [u8],
) -> (Option<&'x [u8]>, Option<&'x [u8]>, &'x [u8]) {
    match arg.iter().position(|&byte| byte == b'=') {
        Some(eq) => (Some(&arg[eq + 1..]), None, &arg[2..eq]),
        None => (None, args.get(at + 1).map(Vec::as_slice), &arg[2..]),
    }
}

pub(super) struct RevisionSetup {
    pub cmdline: Vec<CmdlineEntry>,
    pub pending: Vec<PendingEntry>,
    pub pathspec: Pathspec,
}

pub(super) struct Setup<'a, 'n> {
    pub environment: &'a Environment,
    pub repository: &'a Repository,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub directory: &'a Path,
    pub names: &'n ObjectNames<'a>,
}

struct Parser<'a, 'n, 'b> {
    setup: &'b Setup<'a, 'n>,
    revision: &'b mut Revision<'a>,
    diff: &'b mut DiffOptions,
    flags: u32,
    excluded: Vec<Vec<u8>>,
    cmdline: Vec<CmdlineEntry>,
    pending: Vec<PendingEntry>,
}

fn object_kind(odb: &Odb, oid: &Oid) -> Result<Option<ObjectKind>> {
    match odb.info(oid) {
        Ok(info) => Ok(info.map(|info| info.kind)),
        Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

fn fatal_text(text: &[u8]) -> Error {
    Error::Fatal(text.to_vec())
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
        return Err(Error::fatal(format!(
            "option '{}' must come before non-option arguments",
            String::from_utf8_lossy(arg)
        )));
    }
    let path = Path::new(OsStr::from_bytes(arg));
    if looks_like_pathspec(arg) || std::fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    if !diagnose {
        return Err(Error::fatal([
            arg,
            b": no such path in the working tree.\nUse 'git <command> -- <path>...' to specify paths that do not exist locally.",
        ]
        .concat()));
    }
    let mut text = b"ambiguous argument '".to_vec();
    text.extend_from_slice(arg);
    text.extend_from_slice(
        b"': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'",
    );
    Err(Error::Fatal(text))
}

fn matches_pattern(name: &[u8], prefix: &[u8], pattern: Option<&[u8]>) -> bool {
    let Some(pattern) = pattern else { return name.starts_with(prefix) };
    if !name.starts_with(prefix) {
        return false;
    }
    let mut real = prefix.to_vec();
    real.extend_from_slice(pattern);
    let has_special = pattern.iter().any(|byte| matches!(byte, b'*' | b'?' | b'[' | b'\\'));
    if !has_special {
        if real.last() != Some(&b'/') {
            real.push(b'/');
        }
        real.push(b'*');
    }
    crate::wildmatch::matches(&real, name, crate::wildmatch::Flags::default())
}

impl<'a, 'n, 'b> Parser<'a, 'n, 'b> {
    fn record_ref_set(
        &mut self,
        prefix: &[u8],
        pattern: Option<&[u8]>,
        include_head: bool,
    ) -> Result<()> {
        let refs = self.setup.refs.list(prefix)?;
        for reference in refs {
            if !matches_pattern(&reference.name, prefix, pattern) {
                continue;
            }
            if self
                .excluded
                .iter()
                .any(|excluded| crate::wildmatch::matches(excluded, &reference.name, crate::wildmatch::Flags::default()))
            {
                continue;
            }
            let Some(kind) = object_kind(self.setup.odb, &reference.oid)? else { continue };
            self.cmdline.push(CmdlineEntry {
                name: reference.name.clone(),
                oid: reference.oid,
                kind,
                flags: self.flags,
            });
            self.pending.push(PendingEntry {
                name: reference.name,
                oid: reference.oid,
                kind,
            });
        }
        if include_head
            && !self
                .excluded
                .iter()
                .any(|excluded| crate::wildmatch::matches(excluded, b"HEAD", crate::wildmatch::Flags::default()))
            && let Resolution::Found { oid, .. } = self.setup.refs.resolve(b"HEAD")?
            && let Some(kind) = object_kind(self.setup.odb, &oid)?
        {
            self.cmdline.push(CmdlineEntry {
                name: b"HEAD".to_vec(),
                oid,
                kind,
                flags: self.flags,
            });
            self.pending.push(PendingEntry { name: b"HEAD".to_vec(), oid, kind });
        }
        Ok(())
    }

    fn record_revision_word(&mut self, word: &[u8]) -> Result<()> {
        if word == b".." {
            return Ok(());
        }
        if let Some(at) = word.windows(2).position(|pair| pair == b"..") {
            let mut right = &word[at + 2..];
            let symmetric = right.first() == Some(&b'.');
            if symmetric {
                return Err(Error::unsupported("fast-export symmetric revision ranges"));
            }
            let mut left = &word[..at];
            if left.is_empty() {
                left = b"HEAD";
            }
            if right.is_empty() {
                right = b"HEAD";
            }
            let flags_exclude = self.flags ^ (UNINTERESTING | BOTTOM);
            self.record_simple_arg(left, flags_exclude)?;
            self.record_simple_arg(right, self.flags)?;
            return Ok(());
        }
        let mut name = word;
        let mut entry_flags = self.flags;
        if let Some(rest) = name.strip_prefix(b"^") {
            entry_flags ^= UNINTERESTING | BOTTOM;
            name = rest;
        }
        if name.ends_with(b"^@") || name.ends_with(b"^!") || name.contains(&b'^') && name.windows(2).any(|w| w == b"^-") {
            return Err(Error::unsupported("fast-export parent-shorthand revision arguments"));
        }
        self.record_simple_arg_named(name, name, entry_flags)
    }

    fn record_simple_arg(&mut self, name: &[u8], flags: u32) -> Result<()> {
        self.record_simple_arg_named(name, name, flags)
    }

    fn record_simple_arg_named(&mut self, resolve_name: &[u8], entry_name: &[u8], flags: u32) -> Result<()> {
        let answer = self.setup.names.resolve(
            resolve_name,
            &object_name::Options { hint: Hint::Any, ..object_name::Options::default() },
        )?;
        let Answer::Found(named) = answer else { return Ok(()) };
        let Some(kind) = object_kind(self.setup.odb, &named.oid)? else { return Ok(()) };
        self.cmdline.push(CmdlineEntry {
            name: entry_name.to_vec(),
            oid: named.oid,
            kind,
            flags,
        });
        self.pending.push(PendingEntry { name: entry_name.to_vec(), oid: named.oid, kind });
        Ok(())
    }

    fn pseudo_opt(&mut self, args: &[Vec<u8>], at: &mut usize, arg: &[u8]) -> Result<bool> {
        if arg == b"--all" {
            self.revision.add_all_refs(self.flags)?;
            self.record_ref_set(b"refs/", None, true)?;
            self.excluded.clear();
            return Ok(true);
        }
        if arg == b"--branches" {
            self.revision.add_branch_refs(None, self.flags)?;
            self.record_ref_set(b"refs/heads/", None, false)?;
            self.excluded.clear();
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--branches=") {
            self.revision.add_branch_refs(Some(pattern), self.flags)?;
            self.record_ref_set(b"refs/heads/", Some(pattern), false)?;
            self.excluded.clear();
            return Ok(true);
        }
        if arg == b"--tags" {
            self.revision.add_tag_refs(None, self.flags)?;
            self.record_ref_set(b"refs/tags/", None, false)?;
            self.excluded.clear();
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--tags=") {
            self.revision.add_tag_refs(Some(pattern), self.flags)?;
            self.record_ref_set(b"refs/tags/", Some(pattern), false)?;
            self.excluded.clear();
            return Ok(true);
        }
        if arg == b"--remotes" {
            self.revision.add_remote_refs(None, self.flags)?;
            self.record_ref_set(b"refs/remotes/", None, false)?;
            self.excluded.clear();
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--remotes=") {
            self.revision.add_remote_refs(Some(pattern), self.flags)?;
            self.record_ref_set(b"refs/remotes/", Some(pattern), false)?;
            self.excluded.clear();
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--glob=") {
            self.revision.add_glob_refs(pattern, self.flags)?;
            self.record_ref_set(b"refs/", Some(pattern), false)?;
            self.excluded.clear();
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--exclude=") {
            self.revision.add_exclude(pattern);
            self.excluded.push(pattern.to_vec());
            return Ok(true);
        }
        if arg.starts_with(b"--exclude-hidden=") {
            return Err(Error::unsupported("fast-export --exclude-hidden"));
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
                _ => return Err(Error::failed("invalid argument to --no-walk")),
            }
            return Ok(true);
        }
        if arg == b"--do-walk" {
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        let _ = (args, at);
        Ok(false)
    }

    fn revision_opt(&mut self, args: &[Vec<u8>], at: &mut usize, arg: &[u8]) -> Result<bool> {
        let value = |args: &[Vec<u8>], at: &mut usize, prefix: &[u8]| -> Result<Option<Vec<u8>>> {
            if let Some(rest) = arg.strip_prefix(prefix) {
                if !rest.is_empty() {
                    return Ok(Some(rest.to_vec()));
                }
                *at += 1;
                return args.get(*at).cloned().map(Some).ok_or_else(|| {
                    Error::failed(format!(
                        "option `{}' requires a value",
                        String::from_utf8_lossy(&prefix[..prefix.len() - 1])
                    ))
                });
            }
            Ok(None)
        };
        if arg == b"--first-parent" {
            self.revision.options_mut().first_parent_only = true;
            return Ok(true);
        }
        if arg == b"--exclude-first-parent-only" {
            self.revision.options_mut().exclude_first_parent_only = true;
            return Ok(true);
        }
        if arg == b"--topo-order" {
            self.revision.options_mut().sort_order = crate::revwalk::SortOrder::GraphOrder;
            self.revision.options_mut().topo_order = true;
            return Ok(true);
        }
        if arg == b"--date-order" {
            self.revision.options_mut().sort_order = crate::revwalk::SortOrder::CommitDate;
            self.revision.options_mut().topo_order = true;
            return Ok(true);
        }
        if arg == b"--author-date-order" {
            self.revision.options_mut().sort_order = crate::revwalk::SortOrder::AuthorDate;
            self.revision.options_mut().topo_order = true;
            return Ok(true);
        }
        if arg == b"--reverse" {
            let current = self.revision.options().reverse;
            self.revision.options_mut().reverse = !current;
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
        if arg == b"--full-history" {
            self.revision.options_mut().simplify_history = false;
            return Ok(true);
        }
        if arg == b"--show-pulls" {
            return Err(Error::unsupported("fast-export --show-pulls"));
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
        if arg == b"--boundary" {
            return Err(Error::unsupported("fast-export --boundary"));
        }
        if arg == b"--parents" {
            self.revision.options_mut().rewrite_parents = true;
            return Ok(true);
        }
        if arg == b"--simplify-merges" {
            return Err(Error::unsupported("fast-export --simplify-merges"));
        }
        if arg == b"--ancestry-path" {
            let options = self.revision.options_mut();
            options.ancestry_path = true;
            options.simplify_history = false;
            options.limited = true;
            options.ancestry_path_implicit_bottoms = true;
            return Ok(true);
        }
        if let Some(value) = arg.strip_prefix(b"--ancestry-path=") {
            let Some(oid) = self.revision.resolve_committish(value)? else {
                return Err(Error::failed(format!(
                    "could not get commit for --ancestry-path argument {}",
                    String::from_utf8_lossy(value)
                )));
            };
            let options = self.revision.options_mut();
            options.ancestry_path = true;
            options.simplify_history = false;
            options.limited = true;
            options.ancestry_path_bottoms.push(oid);
            return Ok(true);
        }
        if arg == b"--stdin" {
            return Err(Error::unsupported("fast-export --stdin"));
        }
        for (name, field) in [
            (b"--max-count=".as_slice(), 0u8),
            (b"--skip=".as_slice(), 1),
            (b"--max-age=".as_slice(), 2),
            (b"--min-age=".as_slice(), 3),
            (b"--min-parents=".as_slice(), 4),
            (b"--max-parents=".as_slice(), 5),
        ] {
            if let Some(text) = value(args, at, name)? {
                let parsed: i64 = std::str::from_utf8(&text)
                    .ok()
                    .and_then(|text| text.parse().ok())
                    .ok_or_else(|| Error::failed(format!("invalid value for {}", String::from_utf8_lossy(name))))?;
                match field {
                    0 => {
                        self.revision.options_mut().max_count = parsed;
                        self.revision.options_mut().no_walk = false;
                    }
                    1 => self.revision.options_mut().skip_count = parsed,
                    2 => self.revision.options_mut().max_age = parsed,
                    3 => self.revision.options_mut().min_age = parsed,
                    4 => self.revision.options_mut().min_parents = parsed,
                    _ => self.revision.options_mut().max_parents = parsed,
                }
                return Ok(true);
            }
        }
        if arg == b"--max-count" || arg == b"--skip" || arg == b"--max-age" || arg == b"--min-age"
            || arg == b"--min-parents" || arg == b"--max-parents"
        {
            let mut with_eq = arg.to_vec();
            with_eq.push(b'=');
            return self.revision_opt(args, at, &with_eq);
        }
        if arg == b"-n" || arg.starts_with(b"-n") {
            let text = if arg == b"-n" {
                *at += 1;
                args.get(*at).cloned().ok_or_else(|| Error::failed("switch `n' requires a value"))?
            } else {
                arg[2..].to_vec()
            };
            let parsed: i64 = std::str::from_utf8(&text)
                .ok()
                .and_then(|text| text.parse().ok())
                .ok_or_else(|| Error::failed("invalid count"))?;
            self.revision.options_mut().max_count = parsed;
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        for (prefix, field) in [
            (b"--since=".as_slice(), 0u8),
            (b"--after=".as_slice(), 0u8),
            (b"--until=".as_slice(), 1u8),
            (b"--before=".as_slice(), 1u8),
            (b"--since-as-filter=".as_slice(), 2u8),
        ] {
            if let Some(text) = value(args, at, prefix)? {
                let now = crate::date::now(self.setup.environment);
                let time = crate::date::approxidate(&text, now);
                match field {
                    0 => self.revision.options_mut().max_age = time,
                    1 => self.revision.options_mut().min_age = time,
                    _ => self.revision.options_mut().max_age_as_filter = time,
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn option(&mut self, args: &[Vec<u8>], at: &mut usize, arg: &[u8]) -> Result<()> {
        if self.pseudo_opt(args, at, arg)? {
            return Ok(());
        }
        if self.revision_opt(args, at, arg)? {
            return Ok(());
        }
        if arg.starts_with(b"--") {
            let (value, next, name) = long_diff_value(args, *at, arg);
            if let Some(consumed_next) = diff::options::parse_long(self.diff, name, value, next)? {
                if consumed_next {
                    *at += 1;
                }
                return Ok(());
            }
            return Err(Error::failed(format!(
                "unknown option `{}'",
                String::from_utf8_lossy(&arg[2..])
            )));
        }
        let bundle = &arg[1..];
        if bundle.first().is_some_and(u8::is_ascii_digit) {
            let parsed: i64 = std::str::from_utf8(bundle)
                .ok()
                .and_then(|text| text.parse().ok())
                .ok_or_else(|| Error::failed("invalid count"))?;
            self.revision.options_mut().max_count = parsed;
            self.revision.options_mut().no_walk = false;
            return Ok(());
        }
        let mut index = 0usize;
        while index < bundle.len() {
            let ch = bundle[index] as char;
            let rest = &bundle[index + 1..];
            if ch == 'n' {
                let text = if rest.is_empty() {
                    *at += 1;
                    args.get(*at).cloned().ok_or_else(|| Error::failed("switch `n' requires a value"))?
                } else {
                    rest.to_vec()
                };
                let parsed: i64 = std::str::from_utf8(&text)
                    .ok()
                    .and_then(|text| text.parse().ok())
                    .ok_or_else(|| Error::failed("invalid count"))?;
                self.revision.options_mut().max_count = parsed;
                self.revision.options_mut().no_walk = false;
                break;
            }
            let next = args.get(*at + 1).map(Vec::as_slice);
            match diff::options::parse_short(self.diff, ch, rest, next)? {
                Some(diff::options::ShortOutcome::Consumed { took_rest, consumed_next }) => {
                    if consumed_next {
                        *at += 1;
                    }
                    if took_rest || consumed_next {
                        break;
                    }
                    index += 1;
                }
                None => {
                    return Err(Error::failed(format!(
                        "unknown switch `{}'",
                        String::from_utf8_lossy(&bundle[index..index + 1])
                    )));
                }
            }
        }
        Ok(())
    }

    fn run(&mut self, arguments: &[Vec<u8>]) -> Result<Pathspec> {
        let mut separation = arguments.len();
        for (index, word) in arguments.iter().enumerate() {
            if word == b"--" {
                separation = index;
                break;
            }
        }
        let paths_after = if separation < arguments.len() {
            arguments[separation + 1..].to_vec()
        } else {
            Vec::new()
        };
        let argv = &arguments[..separation];
        let seen_dashdash = separation < arguments.len();
        let mut seen_end_of_options = false;
        let mut path_arguments: Vec<Vec<u8>> = paths_after;
        let mut index = 0usize;
        while index < argv.len() {
            let arg = argv[index].clone();
            if !seen_end_of_options && arg == b"--end-of-options" {
                seen_end_of_options = true;
                index += 1;
                continue;
            }
            if !seen_end_of_options && arg.starts_with(b"-") && arg.len() > 1 {
                self.option(argv, &mut index, &arg)?;
                index += 1;
                continue;
            }
            if self.revision.add_revision_arg(&arg, self.flags)? {
                self.record_revision_word(&arg)?;
                index += 1;
                continue;
            }
            if seen_dashdash || arg.starts_with(b"^") {
                return Err(fatal_text(&[b"bad revision '".as_slice(), &arg, b"'"].concat()));
            }
            let first = index;
            for (offset, path) in argv[first..].iter().enumerate() {
                verify_filename(path, offset == 0)?;
            }
            path_arguments.extend_from_slice(&argv[first..]);
            break;
        }
        if path_arguments.is_empty() {
            return Ok(Pathspec::default());
        }
        let prefix = self.setup.repository.prefix(self.setup.directory);
        let parse_options = ParseOptions {
            flags: pathspec::ParseFlags::default(),
            globals: pathspec::Global::from_environment(self.setup.environment)?,
            prefix: prefix.as_ref().map(|prefix| prefix.as_os_str().as_bytes()),
            work_tree: self.setup.repository.work_tree.as_deref(),
            git_dir: Some(self.setup.repository.git_dir.as_path()),
        };
        let refs: Vec<&[u8]> = path_arguments.iter().map(Vec::as_slice).collect();
        let mut pathspec = Pathspec::parse(&parse_options, Magic::NONE, &refs)?;
        pathspec.recursive = true;
        if !pathspec.items.is_empty() {
            self.revision.set_prune_data(pathspec.clone());
            self.revision.options_mut().prune = true;
            self.diff.pathspec = pathspec.clone();
        }
        Ok(pathspec)
    }
}

pub(super) fn setup<'a, 'n, 'b>(
    setup: &'b Setup<'a, 'n>,
    revision: &'b mut Revision<'a>,
    diff: &'b mut DiffOptions,
    arguments: &[Vec<u8>],
) -> Result<RevisionSetup> {
    let mut parser = Parser {
        setup,
        revision,
        diff,
        flags: 0,
        excluded: Vec::new(),
        cmdline: Vec::new(),
        pending: Vec::new(),
    };
    let pathspec = parser.run(arguments)?;
    Ok(RevisionSetup { cmdline: parser.cmdline, pending: parser.pending, pathspec })
}
