//! Showing a reflog: the reflog walk and the formats `git reflog` reaches in this tree.

use std::collections::BTreeMap;

use crate::commit_object::Commit;
use crate::config::Config;
use crate::ctype;
use crate::date::{self, DateMode};
use crate::environment::Environment;
use crate::error::message;
use crate::grep::GrepOptions;
use crate::ident;
use crate::object::ObjectKind;
use crate::object_name::{Answer, ObjectNames, Options as NameOptions};
use crate::odb::Odb;
use crate::oid::{HashKind, Oid};
use crate::pathspec::{self, Magic, ParseFlags, ParseOptions, Pathspec};
use crate::refs::{Refs, Resolution};
use crate::repository::Repository;
use crate::tree;
use crate::{Error, Result};

use super::walk::{self, Selector};
use super::ReflogEntry;

/// How the commit id is shortened in the formats that show a header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Abbrev {
    /// `--no-abbrev-commit`.
    Full,
    /// The usual abbreviation, or `--abbrev=<n>`.
    Digits(Option<usize>),
}

/// The output format of a reflog walk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Format {
    Default,
    Oneline,
    Short,
    User(Vec<u8>),
}

/// What `git reflog [show]` was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShowOptions {
    pub date_mode: DateMode,
    pub date_explicit: bool,
    pub abbrev: Abbrev,
    pub format: Format,
    pub max_count: Option<usize>,
    pub pathspecs: Vec<Vec<u8>>,
    pub now: i64,
    /// The worktree prefix, ending in `/`, for pathspecs.
    pub prefix: Vec<u8>,
    /// Show the reflogs of every ref that has one, as `git reflog --all` does.
    pub all_refs: bool,
    /// Match the reflog message as a header, as `--grep-reflog` does.
    pub use_reflog_filter: bool,
}

impl ShowOptions {
    pub fn new(now: i64) -> Self {
        Self {
            date_mode: DateMode::default(),
            date_explicit: false,
            abbrev: Abbrev::Digits(None),
            format: Format::Default,
            max_count: None,
            pathspecs: Vec::new(),
            now,
            prefix: Vec::new(),
            all_refs: false,
            use_reflog_filter: false,
        }
    }
}

pub struct ShowContext<'a> {
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub refs: &'a Refs,
    pub odb: &'a Odb,
    pub config: &'a Config,
    pub mailmap: Option<&'a crate::mailmap::Mailmap>,
}

fn ambiguous(argument: &[u8]) -> Error {
    let text = "': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'";
    Error::Fatal(message([&"ambiguous argument '" as _, &argument as _, &text as _]))
}

fn unborn_branch(refs: &Refs) -> Result<Option<Vec<u8>>> {
    if matches!(refs.resolve(b"HEAD")?, Resolution::Found { .. }) {
        return Ok(None);
    }
    let Some(crate::refs::Target::Symbolic(target)) = refs.read(b"HEAD")? else { return Ok(None) };
    Ok(Some(target.strip_prefix(b"refs/heads/").unwrap_or(&target).to_vec()))
}

/// Resolves the revision the way `git log -g` does, for its diagnostics.
fn resolve_argument(
    refs: &Refs,
    names: &ObjectNames<'_>,
    argument: Option<&[u8]>,
) -> Result<()> {
    let Some(argument) = argument else {
        if let Some(branch) = unborn_branch(refs)? {
            return Err(Error::fatal(message([
                &"your current branch '" as _,
                &branch as _,
                &"' does not have any commits yet" as _,
            ])));
        }
        return match names.resolve(b"HEAD", &NameOptions::default())? {
            Answer::Found(_) => Ok(()),
            _ => Err(ambiguous(b"HEAD")),
        };
    };
    match names.resolve(argument, &NameOptions::default()) {
        Ok(Answer::Found(_)) => Ok(()),
        Ok(_) => Err(ambiguous(argument)),
        Err(error) => Err(error),
    }
}

fn read_commit(odb: &Odb, oid: &Oid, hash: HashKind) -> Option<Commit> {
    let Ok(Some(object)) = odb.read(oid) else { return None };
    if object.kind != ObjectKind::Commit {
        return None;
    }
    Commit::parse(&object.data, hash).ok()
}

fn tree_entries(
    odb: &Odb,
    oid: &Oid,
) -> Result<BTreeMap<Vec<u8>, (tree::Mode, Oid)>> {
    let mut found = BTreeMap::new();
    let Ok(Some(object)) = odb.read(oid) else { return Ok(found) };
    if object.kind != ObjectKind::Tree {
        return Ok(found);
    }
    for entry in tree::entries(&object.data, oid.kind()) {
        let entry = entry?;
        found.insert(entry.name.to_vec(), (entry.mode, entry.oid));
    }
    Ok(found)
}

fn tree_has_match(odb: &Odb, oid: &Oid, prefix: &[u8], pathspec: &Pathspec) -> Result<bool> {
    for (name, (mode, child)) in tree_entries(odb, oid)? {
        let mut path = prefix.to_vec();
        path.extend_from_slice(&name);
        if mode.is_directory() {
            let mut below = path.clone();
            below.push(b'/');
            if tree_has_match(odb, &child, &below, pathspec)? {
                return Ok(true);
            }
        } else if pathspec.matches(&path, false) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn trees_differ(
    odb: &Odb,
    left: Option<&Oid>,
    right: Option<&Oid>,
    prefix: &[u8],
    pathspec: &Pathspec,
) -> Result<bool> {
    if left == right {
        return Ok(false);
    }
    let left_entries = match left {
        Some(oid) => tree_entries(odb, oid)?,
        None => BTreeMap::new(),
    };
    let right_entries = match right {
        Some(oid) => tree_entries(odb, oid)?,
        None => BTreeMap::new(),
    };
    let mut names: Vec<&Vec<u8>> = left_entries.keys().chain(right_entries.keys()).collect();
    names.sort();
    names.dedup();
    for name in names {
        let old = left_entries.get(name);
        let new = right_entries.get(name);
        if old == new {
            continue;
        }
        let mut path = prefix.to_vec();
        path.extend_from_slice(name);
        let old_dir = old.filter(|(mode, _)| mode.is_directory());
        let new_dir = new.filter(|(mode, _)| mode.is_directory());
        if (old.is_some_and(|(mode, _)| !mode.is_directory()) || new.is_some_and(|(mode, _)| !mode.is_directory()))
            && pathspec.matches(&path, false)
        {
            return Ok(true);
        }
        if old_dir.is_some() || new_dir.is_some() {
            let mut below = path;
            below.push(b'/');
            let old_tree = old_dir.map(|(_, oid)| oid);
            let new_tree = new_dir.map(|(_, oid)| oid);
            if trees_differ(odb, old_tree, new_tree, &below, pathspec)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn commit_matches(odb: &Odb, commit: &Commit, pathspec: &Pathspec) -> Result<bool> {
    if commit.parents.is_empty() {
        return tree_has_match(odb, &commit.tree, b"", pathspec);
    }
    for parent in &commit.parents {
        let Some(parent) = read_commit(odb, parent, parent.kind()) else { continue };
        if trees_differ(odb, Some(&parent.tree), Some(&commit.tree), b"", pathspec)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Runs `git reflog [show]`: walks one log newest to oldest and formats what it shows.
pub fn show(
    context: &ShowContext<'_>,
    names: &ObjectNames<'_>,
    options: &ShowOptions,
    argument: Option<&[u8]>,
    grep: &GrepOptions,
) -> Result<Vec<u8>> {
    if options.all_refs {
        let mut out = Vec::new();
        let mut shown_total = 0usize;
        let mut with_logs: Vec<Vec<u8>> = Vec::new();
        for entry in context.refs.list_all(b"refs/")? {
            if let Ok(reference) = entry
                && context.refs.reflog(&reference.name)?.is_some_and(|log| !log.entries.is_empty())
            {
                with_logs.push(reference.name);
            }
        }
        if context.refs.reflog(b"HEAD")?.is_some_and(|log| !log.entries.is_empty()) {
            with_logs.push(b"HEAD".to_vec());
        }
        for name in with_logs {
            let remaining = options.max_count.map(|limit| limit.saturating_sub(shown_total));
            if remaining == Some(0) {
                break;
            }
            let options = ShowOptions { max_count: remaining, ..options.clone() };
            let (text, shown) = show_one(context, names, &options, Some(&name), grep)?;
            out.extend(text);
            shown_total += shown;
        }
        return Ok(out);
    }
    Ok(show_one(context, names, options, argument, grep)?.0)
}

fn show_one(
    context: &ShowContext<'_>,
    names: &ObjectNames<'_>,
    options: &ShowOptions,
    argument: Option<&[u8]>,
    grep: &GrepOptions,
) -> Result<(Vec<u8>, usize)> {
    resolve_argument(context.refs, names, argument)?;
    let text = argument.unwrap_or(b"HEAD");
    let split = walk::split_name(text, options.now);
    let log = walk::read_for_walk(context.refs, &split.branch)?;
    let Some(start) = log.start(&split.selector) else { return Ok((Vec::new(), 0)) };
    let pathspec = if options.pathspecs.is_empty() {
        None
    } else {
        let arguments: Vec<&[u8]> = options.pathspecs.iter().map(Vec::as_slice).collect();
        let globals = pathspec::Global::from_environment(context.environment)?;
        let parse = ParseOptions {
            flags: ParseFlags::default(),
            globals,
            prefix: Some(&options.prefix),
            work_tree: context.repository.work_tree.as_deref(),
            git_dir: Some(context.repository.git_dir.as_path()),
        };
        Some(Pathspec::parse(&parse, Magic::ALL, &arguments)?)
    };
    let mut out = Vec::new();
    let mut shown = 0usize;
    let output_encoding = crate::pretty::output_encoding(context.config, None)?;
    for index in (0..=start).rev() {
        let entry = &log.entries[index];
        let Some(commit) = read_commit(context.odb, &entry.new, context.odb.hash()) else { continue };
        if let Some(pathspec) = &pathspec
            && !commit_matches(context.odb, &commit, pathspec)?
        {
            continue;
        }
        if !crate::log_tree::commit_matches(
            Some(grep),
            context.odb,
            context.mailmap,
            false,
            None,
            None,
            context.environment,
            &entry.new,
            options.use_reflog_filter.then_some(entry.message.as_slice()),
            &output_encoding,
        )? {
            continue;
        }
        let shown_entry = ShownEntry {
            refs: context.refs,
            names,
            options,
            log: &log,
            selector_mode: &split.selector,
            index,
            entry,
            commit: &commit,
        };
        write_entry(&mut out, &shown_entry)?;
        shown += 1;
        if options.max_count.is_some_and(|limit| shown >= limit) {
            break;
        }
    }
    Ok((out, shown))
}

struct ShownEntry<'a> {
    refs: &'a Refs,
    names: &'a ObjectNames<'a>,
    options: &'a ShowOptions,
    log: &'a walk::WalkLog,
    selector_mode: &'a Selector,
    index: usize,
    entry: &'a ReflogEntry,
    commit: &'a Commit,
}

fn selector_text(shown: &ShownEntry<'_>, shorten: bool) -> Result<Vec<u8>> {
    let display = if shorten {
        shown.refs.shorten(&shown.log.display, false)?
    } else {
        shown.log.display.clone()
    };
    let mut out = display;
    out.extend_from_slice(b"@{");
    let as_date = matches!(shown.selector_mode, Selector::Date { .. })
        || (matches!(shown.selector_mode, Selector::None) && shown.options.date_explicit);
    if as_date {
        let text = date::show_date(
            shown.entry.time,
            shown.entry.zone,
            &shown.options.date_mode,
            shown.options.now,
        )?;
        out.extend_from_slice(&text);
    } else {
        let index = shown.log.entries.len().saturating_sub(1).saturating_sub(shown.index);
        out.extend_from_slice(index.to_string().as_bytes());
    }
    out.push(b'}');
    Ok(out)
}

fn header_hash(shown: &ShownEntry<'_>) -> Result<Vec<u8>> {
    match shown.options.abbrev {
        Abbrev::Full => Ok(shown.entry.new.to_string().into_bytes()),
        Abbrev::Digits(digits) => shown.names.abbreviate(&shown.entry.new, digits),
    }
}

fn subject(message: &[u8]) -> Vec<u8> {
    let mut lines = message.split(|&byte| byte == b'\n').map(ctype::trim_end);
    let mut subject = Vec::new();
    for line in lines.by_ref() {
        if line.is_empty() {
            continue;
        }
        if !subject.is_empty() {
            subject.push(b' ');
        }
        subject.extend_from_slice(line);
        break;
    }
    for line in lines {
        if line.is_empty() {
            break;
        }
        subject.push(b' ');
        subject.extend_from_slice(line);
    }
    subject
}

fn short_body(out: &mut Vec<u8>, message: &[u8]) {
    let mut lines = message.split(|&byte| byte == b'\n');
    for line in lines.by_ref() {
        if ctype::trim_end(line).is_empty() {
            continue;
        }
        out.extend_from_slice(b"    ");
        out.extend_from_slice(line);
        out.push(b'\n');
        break;
    }
    for line in lines {
        if ctype::trim_end(line).is_empty() {
            break;
        }
        out.extend_from_slice(b"    ");
        out.extend_from_slice(line);
        out.push(b'\n');
    }
}

fn expand_user_format(out: &mut Vec<u8>, shown: &ShownEntry<'_>, format: &[u8]) -> Result<()> {
    let mut at = 0;
    while at < format.len() {
        if format[at] != b'%' {
            out.push(format[at]);
            at += 1;
            continue;
        }
        let Some(&code) = format.get(at + 1) else {
            return Err(Error::unsupported("a format ending in %"));
        };
        at += 2;
        match code {
            b'%' => out.push(b'%'),
            b'n' => out.push(b'\n'),
            b'H' => out.extend_from_slice(shown.entry.new.to_string().as_bytes()),
            b'h' => {
                let digits = match shown.options.abbrev {
                    Abbrev::Digits(digits) => digits,
                    Abbrev::Full => None,
                };
                out.extend_from_slice(&shown.names.abbreviate(&shown.entry.new, digits)?);
            }
            b's' => out.extend_from_slice(&subject(&shown.commit.message)),
            b'g' => {
                let Some(&which) = format.get(at) else {
                    return Err(Error::unsupported("a format ending in %g"));
                };
                at += 1;
                match which {
                    b'D' => out.extend_from_slice(&selector_text(shown, false)?),
                    b'd' => out.extend_from_slice(&selector_text(shown, true)?),
                    b's' => out.extend_from_slice(&shown.entry.message),
                    other => {
                        return Err(Error::unsupported(format!("format placeholder %g{}", char::from(other))));
                    }
                }
            }
            other => {
                return Err(Error::unsupported(format!("format placeholder %{}", char::from(other))));
            }
        }
    }
    Ok(())
}

fn write_entry(out: &mut Vec<u8>, shown: &ShownEntry<'_>) -> Result<()> {
    match &shown.options.format {
        Format::Default | Format::Oneline => {
            out.extend_from_slice(&header_hash(shown)?);
            out.push(b' ');
            out.extend_from_slice(&selector_text(shown, false)?);
            out.extend_from_slice(b": ");
            out.extend_from_slice(&shown.entry.message);
            out.push(b'\n');
        }
        Format::Short => {
            out.extend_from_slice(b"commit ");
            out.extend_from_slice(&header_hash(shown)?);
            out.push(b'\n');
            out.extend_from_slice(b"Reflog: ");
            out.extend_from_slice(&selector_text(shown, false)?);
            out.extend_from_slice(b" (");
            out.extend_from_slice(&shown.entry.committer);
            out.extend_from_slice(b")\n");
            out.extend_from_slice(b"Reflog message: ");
            out.extend_from_slice(&shown.entry.message);
            out.push(b'\n');
            if let Some(split) = ident::split_ident_line(&shown.commit.author) {
                out.extend_from_slice(b"Author: ");
                out.extend_from_slice(split.name);
                out.extend_from_slice(b" <");
                out.extend_from_slice(split.mail);
                out.extend_from_slice(b">\n");
            }
            out.push(b'\n');
            short_body(out, &shown.commit.message);
        }
        Format::User(format) => {
            expand_user_format(out, shown, format)?;
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
    }
    Ok(())
}
