//! `git bundle create`: write a bundle header and pack. Ported from upstream `bundle.c`.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{Read as _, Write};
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;

use crate::commit_object::Headers;
use crate::config::Config;
use crate::date;
use crate::environment::Environment;
use crate::error::message;
use crate::list_filter::{self, FilterOptions};
use crate::lockfile::{Lock, LockOptions};
use crate::object::ObjectKind;
use crate::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use crate::odb::Odb;
use crate::oid::Oid;
use crate::pretty::{self, CommitFormat, PrettyCommit, PrettyContext};
use crate::progress::Progress;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::revwalk::{BOTTOM, BOUNDARY, Revision, SHOWN, UNINTERESTING};
use crate::run_command::{ChildProcess, Stream};
use crate::wildmatch;
use crate::{Error, Result, ctype};

use super::{Output, V2_SIGNATURE, V3_SIGNATURE};

const BINARY: &str = "pack-objects";

struct PendingEntry {
    oid: Oid,
    name: Vec<u8>,
}

struct Create<'a> {
    repository: &'a Repository,
    environment: &'a Environment,
    directory: &'a Path,
    refs: &'a Refs,
    odb: &'a Odb,
    config: &'a Config,
    names: ObjectNames<'a>,
    revision: Revision<'a>,
    pending: Vec<PendingEntry>,
    uninteresting: HashMap<Oid, bool>,
    not_flags: u32,
    ignore_missing: bool,
    first_unknown: Option<Vec<u8>>,
    filter_spec: Option<Vec<u8>>,
    stdin_flags: u32,
}

fn fatal(text: impl Into<Vec<u8>>) -> Error {
    Error::Fatal(text.into())
}

fn unrecognized(word: &[u8]) -> Error {
    Error::Failed {
        message: message([&"unrecognized argument: " as _, &word as _]),
        status: 1,
    }
}

fn bad_revision(word: &[u8]) -> Error {
    fatal(message([&"bad revision '" as _, &word as _, &"'" as _]))
}

fn parse_count(text: &[u8]) -> Result<i64> {
    std::str::from_utf8(text)
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| fatal(message([&"'" as _, &text as _, &"': not an integer" as _])))
}

fn parse_age(text: &[u8]) -> Result<i64> {
    std::str::from_utf8(text)
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| fatal(message([&"'" as _, &text as _, &"': not a number of seconds since epoch" as _])))
}

fn expand_filter(filter: &FilterOptions) -> Vec<u8> {
    match filter {
        FilterOptions::BlobNone => b"blob:none".to_vec(),
        FilterOptions::BlobLimit(limit) => format!("blob:limit={limit}").into_bytes(),
        FilterOptions::TreeDepth(depth) => format!("tree:{depth}").into_bytes(),
        FilterOptions::SparseOid(oid) => [b"sparse:oid=".as_slice(), oid].concat(),
        FilterOptions::ObjectType(kind) => [b"object:type=".as_slice(), kind.name().as_bytes()].concat(),
        FilterOptions::Combine(parts) => {
            let mut spec = b"combine:".to_vec();
            for (index, part) in parts.iter().enumerate() {
                if index > 0 {
                    spec.push(b'+');
                }
                spec.extend_from_slice(&list_filter::url_encode(&expand_filter(part)));
            }
            spec
        }
    }
}

/// The long option name and its value when it is of the form `--name=value` or `--name value`.
fn long_value(argv: &[Vec<u8>], at: &mut usize, name: &str) -> Result<Option<Vec<u8>>> {
    let arg = &argv[*at];
    let Some(rest) = arg.strip_prefix(b"--") else { return Ok(None) };
    let Some(value) = rest.strip_prefix(name.as_bytes()) else { return Ok(None) };
    if value.is_empty() {
        if *at + 1 >= argv.len() {
            return Err(fatal(format!("option `{name}' requires a value")));
        }
        *at += 1;
        return Ok(Some(argv[*at].clone()));
    }
    Ok(value.strip_prefix(b"=").map(<[u8]>::to_vec))
}

impl<'a> Create<'a> {
    fn resolve_any(&self, name: &[u8]) -> Result<Option<Oid>> {
        match self.names.resolve(name, &NameOptions { hint: Hint::Any, ..NameOptions::default() })? {
            Answer::Found(found) => Ok(Some(found.oid)),
            _ => Ok(None),
        }
    }

    fn commit_parents(&self, name: &[u8]) -> Result<Option<Vec<Oid>>> {
        let Some(oid) = self.resolve_any(name)? else { return Ok(None) };
        let Some((peeled, object)) = self.odb.peel_tags(&oid)? else { return Ok(None) };
        if object.kind != ObjectKind::Commit {
            return Ok(None);
        }
        let headers = Headers::parse(&peeled, &object.data)?;
        Ok(Some(headers.parents))
    }

    fn mark(&mut self, oid: Oid, uninteresting: bool) {
        let entry = self.uninteresting.entry(oid).or_insert(false);
        if uninteresting {
            *entry = true;
        }
    }

    fn push_pending(&mut self, oid: Oid, name: &[u8], uninteresting: bool) {
        self.mark(oid, uninteresting);
        self.pending.push(PendingEntry { oid, name: name.to_vec() });
    }

    fn mirror_parents(&mut self, base: &[u8], uninteresting: bool, only: Option<i64>) -> Result<bool> {
        let Some(parents) = self.commit_parents(base)? else { return Ok(false) };
        if let Some(number) = only
            && number > parents.len() as i64
        {
            return Ok(false);
        }
        for (index, parent) in parents.iter().enumerate() {
            let number = index as i64 + 1;
            if let Some(wanted) = only
                && number != wanted
            {
                continue;
            }
            self.push_pending(*parent, base, uninteresting);
        }
        Ok(true)
    }

    fn mirror_plain(&mut self, rest: &[u8], flags: u32, extra_uninteresting: bool) -> Result<()> {
        let Some(oid) = self.resolve_any(rest)? else { return Ok(()) };
        let uninteresting = (flags & UNINTERESTING != 0) != extra_uninteresting;
        self.push_pending(oid, rest, uninteresting);
        Ok(())
    }

    fn mirror_argv(&mut self, word: &[u8], flags: u32) -> Result<()> {
        if let Some(dotdot) = word.windows(2).position(|pair| pair == b"..") {
            if word.get(dotdot + 2) == Some(&b'.') {
                return Err(Error::unsupported("a symmetric revision range in bundle create"));
            }
            let left = &word[..dotdot];
            let right = &word[dotdot + 2..];
            let left = if left.is_empty() { b"HEAD".as_slice() } else { left };
            let right = if right.is_empty() { b"HEAD".as_slice() } else { right };
            let Some(left_oid) = self.resolve_any(left)? else { return Ok(()) };
            let Some(right_oid) = self.resolve_any(right)? else { return Ok(()) };
            let left_uninteresting = flags & UNINTERESTING == 0;
            self.push_pending(left_oid, left, left_uninteresting);
            self.push_pending(right_oid, right, flags & UNINTERESTING != 0);
            return Ok(());
        }
        let mut rest = word;
        if let Some(base) = rest.strip_suffix(b"^@") {
            if self.mirror_parents(base, flags & UNINTERESTING != 0, None)? {
                return Ok(());
            }
        }
        if let Some(base) = rest.strip_suffix(b"^!") {
            let uninteresting = flags & UNINTERESTING == 0;
            if self.mirror_parents(base, uninteresting, None)? {
                rest = base;
            }
        }
        if let Some(at) = rest.windows(2).rposition(|pair| pair == b"^-") {
            let base = &rest[..at];
            let suffix = &rest[at + 2..];
            let exclude = if suffix.is_empty() {
                1
            } else {
                match std::str::from_utf8(suffix).ok().and_then(|text| text.parse::<i64>().ok()) {
                    Some(number) if number >= 1 => number,
                    _ => return Ok(()),
                }
            };
            let uninteresting = flags & UNINTERESTING == 0;
            if self.mirror_parents(base, uninteresting, Some(exclude))? {
                rest = base;
            }
        }
        let leading = rest.first() == Some(&b'^');
        let rest = if leading { &rest[1..] } else { rest };
        self.mirror_plain(rest, flags, leading)
    }

    /// Adds one revision argument to the walk and its local pending entry. Returns whether the
    /// word was accepted as a revision.
    fn add_rev(&mut self, word: &[u8], flags: u32) -> Result<bool> {
        if word.windows(3).any(|pair| pair == b"...") {
            return Err(Error::unsupported("a symmetric revision range in bundle create"));
        }
        let accepted = self.revision.add_revision_arg(word, flags)?;
        if !accepted {
            if self.ignore_missing {
                return Ok(true);
            }
            if word.first() == Some(&b'^') {
                return Err(bad_revision(word));
            }
            return Err(bad_revision(word));
        }
        self.mirror_argv(word, flags)?;
        Ok(true)
    }

    fn add_ref_pending(&mut self, oid: Oid, name: &[u8], flags: u32) {
        self.push_pending(oid, name, flags & UNINTERESTING != 0);
    }

    fn pseudo(&mut self, arg: &[u8], flags: &mut u32) -> Result<bool> {
        if arg == b"--all" {
            self.revision.add_all_refs(*flags)?;
            let all = self.refs.list(b"refs/")?;
            for reference in all {
                self.add_ref_pending(reference.oid, &reference.name, *flags);
            }
            if let crate::refs::Resolution::Found { oid, .. } = self.refs.resolve(b"HEAD")? {
                self.add_ref_pending(oid, b"HEAD", *flags);
            }
            return Ok(true);
        }
        for (name, prefix) in [
            (b"--branches".as_slice(), b"refs/heads/".as_slice()),
            (b"--tags", b"refs/tags/"),
            (b"--remotes", b"refs/remotes/"),
        ] {
            let pattern = if arg == name {
                None
            } else if let Some(rest) = arg.strip_prefix(name).and_then(|rest| rest.strip_prefix(b"=")) {
                Some(rest.to_vec())
            } else {
                continue;
            };
            match name {
                b"--branches" => self.revision.add_branch_refs(pattern.as_deref(), *flags)?,
                b"--tags" => self.revision.add_tag_refs(pattern.as_deref(), *flags)?,
                _ => self.revision.add_remote_refs(pattern.as_deref(), *flags)?,
            }
            let all = self.refs.list(prefix)?;
            for reference in all {
                let short = &reference.name[prefix.len()..];
                if let Some(pattern) = &pattern
                    && !wildmatch::matches(pattern, short, wildmatch::Flags::default())
                {
                    continue;
                }
                self.add_ref_pending(reference.oid, short, *flags);
            }
            return Ok(true);
        }
        if let Some(pattern) = arg.strip_prefix(b"--glob=") {
            self.revision.add_glob_refs(pattern, *flags)?;
            let all = self.refs.list(b"refs/")?;
            for reference in all {
                if wildmatch::matches(pattern, &reference.name, wildmatch::Flags::default()) {
                    self.add_ref_pending(reference.oid, &reference.name, *flags);
                }
            }
            return Ok(true);
        }
        if arg == b"--not" {
            *flags ^= UNINTERESTING | BOTTOM;
            return Ok(true);
        }
        if let Some(spec) = arg.strip_prefix(b"--filter=") {
            let mut filter = self.revision.options().filter.clone();
            list_filter::parse_filter(&mut filter, spec)?;
            self.revision.options_mut().filter = filter.clone();
            self.revision.options_mut().filter_given = true;
            self.filter_spec = filter.as_ref().map(expand_filter);
            return Ok(true);
        }
        if arg == b"--no-filter" {
            self.revision.options_mut().filter = None;
            self.filter_spec = None;
            return Ok(true);
        }
        Ok(false)
    }

    fn revision_option(&mut self, arg: &[u8], argv: &[Vec<u8>], at: &mut usize) -> Result<bool> {
        let now = date::now(self.environment);
        if arg == b"--end-of-options" {
            return Ok(false);
        }
        if arg == b"--ignore-missing" {
            self.ignore_missing = true;
            self.revision.options_mut().ignore_missing = true;
            return Ok(true);
        }
        if arg == b"--objects" || arg == b"--boundary" {
            return Ok(true);
        }
        if arg == b"--no-walk" || arg.starts_with(b"--no-walk=") {
            return Err(Error::unsupported("--no-walk in bundle create"));
        }
        match arg {
            b"--reflog" | b"--indexed-objects" | b"--alternate-refs" | b"--bisect" | b"--do-walk"
            | b"--single-worktree" => {
                return Err(Error::unsupported(message([&arg as _, &" in bundle create" as _])));
            }
            _ => {}
        }
        if let Some(value) = long_value(argv, at, "max-count")? {
            self.revision.options_mut().max_count = parse_count(&value)?;
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, at, "skip")? {
            self.revision.options_mut().skip_count = parse_count(&value)?;
            return Ok(true);
        }
        if let Some(rest) = arg.strip_prefix(b"-")
            && !rest.is_empty()
            && rest[0].is_ascii_digit()
        {
            self.revision.options_mut().max_count = parse_count(rest)?;
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        if arg == b"-n" {
            *at += 1;
            let Some(value) = argv.get(*at) else { return Err(fatal("-n requires an argument")) };
            self.revision.options_mut().max_count = parse_count(value)?;
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        if let Some(rest) = arg.strip_prefix(b"-n")
            && !rest.is_empty()
        {
            self.revision.options_mut().max_count = parse_count(rest)?;
            self.revision.options_mut().no_walk = false;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, at, "max-age")? {
            self.revision.options_mut().max_age = parse_age(&value)?;
            return Ok(true);
        }
        if let Some(value) = long_value(argv, at, "min-age")? {
            self.revision.options_mut().min_age = parse_age(&value)?;
            return Ok(true);
        }
        for (name, which) in [
            ("since", 0u8), ("after", 0u8), ("until", 1u8), ("before", 1u8), ("since-as-filter", 2u8),
        ] {
            if let Some(value) = long_value(argv, at, name)? {
                let time = date::approxidate(&value, now);
                match which {
                    0 => self.revision.options_mut().max_age = time,
                    1 => self.revision.options_mut().min_age = time,
                    _ => self.revision.options_mut().max_age_as_filter = time,
                }
                return Ok(true);
            }
        }
        if arg == b"--filter" {
            *at += 1;
            let Some(value) = argv.get(*at) else {
                return Err(fatal("option `filter' requires a value"));
            };
            let mut text = b"--filter=".to_vec();
            text.extend_from_slice(value);
            let mut flags = 0u32;
            let _ = self.pseudo(&text, &mut flags)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn stdin_lines(&self) -> Result<Vec<Vec<u8>>> {
        let mut bytes = Vec::new();
        std::io::stdin()
            .read_to_end(&mut bytes)
            .map_err(|error| Error::io("cannot read", Path::new("<stdin>"), &error))?;
        let mut lines = Vec::new();
        let mut start = 0usize;
        while start < bytes.len() {
            let end = bytes[start..].iter().position(|&byte| byte == b'\n').map_or(bytes.len(), |offset| start + offset);
            let mut line = &bytes[start..end];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            lines.push(line.to_vec());
            start = end + 1;
        }
        Ok(lines)
    }

    fn read_stdin(&mut self) -> Result<()> {
        let mut flags = 0u32;
        let mut end_of_options = false;
        self.stdin_flags = flags;
        for line in self.stdin_lines()? {
            if line.is_empty() {
                break;
            }
            if line == b"--" {
                break;
            }
            if !end_of_options && line.first() == Some(&b'-') {
                if line == b"--end-of-options" {
                    end_of_options = true;
                    continue;
                }
                flags = self.stdin_flags;
                let handled = self.stdin_pseudo(&line, &mut flags)?;
                self.stdin_flags = flags;
                if !handled {
                    return Err(fatal(message([
                        &"invalid option '" as _,
                        &line as _,
                        &"' in --stdin mode" as _,
                    ])));
                }
                continue;
            }
            flags = self.stdin_flags;
            if !self.add_rev(&line, flags)? {
                return Err(bad_revision(&line));
            }
        }
        Ok(())
    }

    fn stdin_pseudo(&mut self, line: &[u8], flags: &mut u32) -> Result<bool> {
        match line {
            b"--reflog" | b"--indexed-objects" | b"--alternate-refs" | b"--bisect" | b"--no-walk"
            | b"--do-walk" | b"--single-worktree" | b"--exclude-hidden" => Err(Error::unsupported(message([
                &line as _,
                &" in bundle create --stdin" as _,
            ]))),
            _ if line.starts_with(b"--exclude-hidden=") || line == b"--exclude" || line.starts_with(b"--exclude=") || line.starts_with(b"--no-walk=") => {
                Err(Error::unsupported(message([&line as _, &" in bundle create --stdin" as _])))
            }
            _ => self.pseudo(line, flags),
        }
    }

    fn parse(&mut self, args: &[Vec<u8>]) -> Result<()> {
        let mut seen_end = false;
        let mut at = 0usize;
        while at < args.len() {
            let arg = args[at].clone();
            if !seen_end && arg.starts_with(b"-") {
                if arg == b"--end-of-options" {
                    seen_end = true;
                    at += 1;
                    continue;
                }
                if arg == b"--stdin" {
                    self.read_stdin()?;
                    at += 1;
                    continue;
                }
                let mut flags = self.not_flags;
                if self.pseudo(&arg, &mut flags)? {
                    self.not_flags = flags;
                    at += 1;
                    continue;
                }
                if self.revision_option(&arg, args, &mut at)? {
                    at += 1;
                    continue;
                }
                if self.first_unknown.is_none() {
                    self.first_unknown = Some(arg);
                }
                at += 1;
                continue;
            }
            let flags = self.not_flags;
            self.add_rev(&arg, flags)?;
            at += 1;
        }
        Ok(())
    }

    fn tag_in_date_range(&self, oid: &Oid, max_age: i64, min_age: i64) -> Result<bool> {
        if max_age == -1 && min_age == -1 {
            return Ok(true);
        }
        let Some(object) = self.odb.read(oid).map_err(Error::from)? else { return Ok(true) };
        let data = &object.data;
        let Some(at) = data.windows(8).position(|w| w == b"\ntagger ") else { return Ok(true) };
        let line = &data[at + 1..];
        let line_end = line.iter().position(|&b| b == b'\n').unwrap_or(line.len());
        let Some(gt) = line[..line_end].iter().position(|&b| b == b'>') else { return Ok(true) };
        let mut date_text = &line[gt + 1..line_end];
        while date_text.first().is_some_and(|b| ctype::is_space(*b)) {
            date_text = &date_text[1..];
        }
        let digits = date_text.iter().take_while(|b| b.is_ascii_digit()).count();
        let value: i64 = std::str::from_utf8(&date_text[..digits])
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(0);
        Ok((max_age == -1 || max_age < value) && (min_age == -1 || min_age > value))
    }

    fn subject(&self, oid: Oid) -> Result<Vec<u8>> {
        let output_encoding = pretty::output_encoding(self.config, None)?;
        let context = PrettyContext {
            format: CommitFormat::Oneline,
            user_format: b"",
            date_mode: date::DateMode::default(),
            date_mode_explicit: false,
            abbrev: -1,
            use_color: false,
            expand_tabs_in_log: 0,
            output_encoding,
            graph_width: 0,
            mailmap: None,
            decorations: None,
            decoration_full: false,
            sources: None,
            grep: None,
            config: self.config,
            repository: self.repository,
            environment: self.environment,
            directory: self.directory,
            odb: self.odb,
            refs: self.refs,
            names: &self.names,
            now: date::now(self.environment),
            rev_nr: None,
            subject_prefix: Vec::new(),
        };
        let commit = PrettyCommit::load(self.odb, oid, 0)?;
        let mut out = Vec::new();
        pretty::pretty_print_commit(&context, &commit, &mut out)?;
        Ok(ctype::trim(&out).to_vec())
    }
}

fn create_pack(
    create: &Create<'_>,
    exe: &OsString,
    progress: bool,
    sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    stderr: &mut dyn Write,
) -> Result<()> {
    let mut arguments: Vec<OsString> = vec![
        exe.clone(),
        OsString::from("pack-objects"),
        OsString::from("--revs"),
        OsString::from("--stdout"),
        OsString::from("--thin"),
        OsString::from("--delta-base-offset"),
        // The sparse boundary walk omits the preferred bases that a thin pack deltas against.
        OsString::from("--no-sparse"),
    ];
    if progress {
        arguments.push(OsString::from("--all-progress"));
    } else {
        arguments.push(OsString::from("--quiet"));
    }
    if let Some(spec) = &create.filter_spec {
        arguments.push(OsString::from_vec([b"--filter=".as_slice(), spec].concat()));
    }
    let mut process = ChildProcess::new(create.environment, arguments);
    process.directory = Some(create.directory);
    process.stdin = Stream::Pipe;
    process.stdout = Stream::Pipe;
    process.stderr = Stream::Inherit;
    process.class = Some(BINARY);
    let notices = crate::odb::Notices::default();
    let mut running = match process.start(&notices) {
        Ok(running) => running,
        Err(_) => {
            let _ = notices.write_to(stderr);
            return Err(Error::Failed { message: b"Could not spawn pack-objects".to_vec(), status: 1 });
        }
    };
    let mut feed = Vec::new();
    for entry in &create.pending {
        if create.uninteresting.get(&entry.oid).copied().unwrap_or(false) {
            continue;
        }
        feed.extend_from_slice(entry.oid.to_string().as_bytes());
        feed.push(b'\n');
    }
    feed.extend_from_slice(b"--not\n");
    for entry in &create.pending {
        if !create.uninteresting.get(&entry.oid).copied().unwrap_or(false) {
            continue;
        }
        feed.extend_from_slice(entry.oid.to_string().as_bytes());
        feed.push(b'\n');
    }
    feed.push(b'\n');
    if let Some(mut input) = running.stdin.take() {
        let _ = input.write_all(&feed);
    }
    let mut meter: Option<Progress> = None;
    let mut head = Vec::new();
    if let Some(mut output) = running.stdout.take() {
        let mut buffer = vec![0u8; 65536];
        loop {
            let count = match output.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let _ = running.finish();
                    return Err(Error::fatal(format!("read error from pack-objects: {error}")));
                }
            };
            let mut start = 0usize;
            if meter.is_none() && progress {
                if head.len() < 12 {
                    let need = 12 - head.len();
                    let take = need.min(count);
                    head.extend_from_slice(&buffer[..take]);
                    start = take;
                }
                if head.len() == 12 {
                    let objects = u32::from_be_bytes([head[8], head[9], head[10], head[11]]);
                    let mut new_meter = Progress::start_delayed(
                        create.environment,
                        "Writing objects",
                        Some(u64::from(objects)),
                    )?;
                    new_meter.update(stderr, u64::from(objects));
                    meter = Some(new_meter);
                }
            }
            if start < count {
                sink(&buffer[start..count])?;
            }
        }
    }
    let status = running.finish();
    let _ = notices.write_to(stderr);
    if status != 0 {
        return Err(Error::Failed { message: b"pack-objects died".to_vec(), status: 1 });
    }
    if let Some(meter) = meter {
        meter.stop(stderr);
    }
    Ok(())
}

/// Creates a bundle at `path` from the revision arguments. `path` of `-` writes standard output.
///
/// # Errors
///
/// Fails when the revisions or options are invalid, the bundle would be empty, or the pack
/// cannot be written.
pub fn create_bundle(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    path: &Path,
    args: &[Vec<u8>],
    version: i32,
    progress: bool,
    out: Output<'_>,
) -> Result<()> {
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, directory, &refs)?;
    let config = &repository.config;
    let names = ObjectNames::new(repository, environment, directory, &refs, &odb);
    let revision = Revision::new(&odb, repository, environment, directory, &refs, config);
    let mut create = Create {
        repository,
        environment,
        directory,
        refs: &refs,
        odb: &odb,
        config,
        names,
        revision,
        pending: Vec::new(),
        uninteresting: HashMap::new(),
        not_flags: 0,
        ignore_missing: false,
        first_unknown: None,
        filter_spec: None,
        stdin_flags: 0,
    };
    create.parse(args)?;
    let min_version = if repository.format.hash != crate::oid::HashKind::Sha1 || create.filter_spec.is_some() {
        3
    } else {
        2
    };
    if let Some(word) = &create.first_unknown {
        return Err(unrecognized(word));
    }
    let version = if version == -1 { min_version } else { version };
    if !(2..=3).contains(&version) {
        return Err(fatal(format!("unsupported bundle version {version}")));
    }
    if version < min_version {
        return Err(fatal(format!(
            "cannot write bundle version {version} with algorithm {}",
            repository.format.hash.name()
        )));
    }

    create.revision.options_mut().boundary = 1;
    create.revision.options_mut().tree_objects = false;
    create.revision.options_mut().blob_objects = false;
    create.revision.options_mut().tag_objects = false;
    create.revision.prepare()?;
    let mut boundary = Vec::new();
    while let Some(commit) = create.revision.next_commit()? {
        if commit.flags & BOUNDARY != 0 {
            boundary.push(commit.oid);
            create.pending.push(PendingEntry { oid: commit.oid, name: Vec::new() });
            create.mark(commit.oid, true);
        }
    }
    let mut header = Vec::new();
    if version == 2 {
        header.extend_from_slice(V2_SIGNATURE);
    } else {
        header.extend_from_slice(V3_SIGNATURE);
        header.extend_from_slice(b"@object-format=");
        header.extend_from_slice(repository.format.hash.name().as_bytes());
        header.push(b'\n');
        if let Some(spec) = &create.filter_spec {
            header.extend_from_slice(b"@filter=");
            header.extend_from_slice(spec);
            header.push(b'\n');
        }
    }
    for oid in &boundary {
        header.push(b'-');
        header.extend_from_slice(oid.to_string().as_bytes());
        header.push(b' ');
        header.extend_from_slice(&create.subject(*oid)?);
        header.push(b'\n');
    }
    let options = create.revision.options().clone();
    let mut ref_count = 0usize;
    let mut seen = HashSet::new();
    for index in 0..create.pending.len() {
        let oid = create.pending[index].oid;
        let name = create.pending[index].name.clone();
        if create.uninteresting.get(&oid).copied().unwrap_or(false) {
            continue;
        }
        if name.is_empty() {
            continue;
        }
        let found = create.names.dwim_ref(&name)?;
        if found.len() != 1 {
            continue;
        }
        let (resolved, _) = &found[0];
        let is_symbolic = matches!(create.refs.read(&name)?, Some(crate::refs::Target::Symbolic(_)));
        let display = if is_symbolic { name.clone() } else { resolved.clone() };
        if seen.contains(&display) {
            continue;
        }
        let info = create.odb.info(&oid)?;
        if info.is_some_and(|info| info.kind == ObjectKind::Tag)
            && !create.tag_in_date_range(&oid, options.max_age, options.min_age)?
        {
            create.uninteresting.insert(oid, true);
            continue;
        }
        if info.is_some_and(|info| info.kind == ObjectKind::Commit)
            && create.revision.flags_of(&oid) & SHOWN == 0
        {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(b"warning: ref '");
            let _ = stderr.write_all(&name);
            let _ = stderr.write_all(b"' is excluded by the rev-list options\n");
            continue;
        }
        seen.insert(display.clone());
        ref_count += 1;
        header.extend_from_slice(oid.to_string().as_bytes());
        header.push(b' ');
        header.extend_from_slice(&display);
        header.push(b'\n');
    }
    if ref_count == 0 {
        return Err(fatal("Refusing to create empty bundle."));
    }
    header.push(b'\n');

    let exe = crate::run_command::git_executable()
        .map_err(|error| fatal(format!("cannot locate xgit: {error}")))?
        .into_os_string();
    if path.as_os_str() == "-" {
        out(&header)?;
        let mut sink = |bytes: &[u8]| out(bytes);
        let mut stderr = std::io::stderr().lock();
        return create_pack(&create, &exe, progress, &mut sink, &mut stderr);
    }
    let mut lock = Lock::acquire(path, LockOptions::default())?;
    lock.write_all(&header).map_err(|error| Error::io("cannot create", path, &error))?;
    {
        let mut sink = |bytes: &[u8]| {
            lock.write_all(bytes).map_err(|error| Error::io("cannot create", path, &error))
        };
        let mut stderr = std::io::stderr().lock();
        create_pack(&create, &exe, progress, &mut sink, &mut stderr)?;
    }
    lock.commit().map_err(|error| Error::io("cannot create", path, &error))?;
    Ok(())
}
