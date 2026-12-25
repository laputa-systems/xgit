//! `git rev-list`: list commits and objects in reverse chronological order. Ported from
//! upstream `builtin/rev-list.c` and `revision.c`.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read as _, Write};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::commit_object::Commit;
use xgit_core::config::Config;
use xgit_core::date::{self, DateMode, DateModeType};
use xgit_core::environment::Environment;
use xgit_core::list_objects::{self, TraversalSink};
use xgit_core::object::ObjectKind;
use xgit_core::odb::{Odb, ReadError};
use xgit_core::oid::Oid;
use xgit_core::pathspec::{self, Magic, ParseOptions, Pathspec};
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::revwalk::{
    RevCommit, Revision, SortOrder, BOTTOM, BOUNDARY, PATCHSAME, SYMMETRIC_LEFT, UNINTERESTING,
};
use xgit_core::{Error, Result};

use crate::context::{write_error, Context};

const REV_LIST_USAGE: &str = "\
git rev-list [<options>] <commit>... [--] [<path>...]

  limiting output:
    --max-count=<n>
    --max-age=<epoch>
    --min-age=<epoch>
    --sparse
    --no-merges
    --min-parents=<n>
    --no-min-parents
    --max-parents=<n>
    --no-max-parents
    --remove-empty
    --all
    --branches
    --tags
    --remotes
    --stdin
    --exclude-hidden=[fetch|receive|uploadpack]
    --quiet
  ordering output:
    --topo-order
    --date-order
    --reverse
  formatting output:
    --parents
    --children
    --objects | --objects-edge
    --disk-usage[=human]
    --unpacked
    --header | --pretty
    --[no-]object-names
    --abbrev=<n> | --no-abbrev
    --abbrev-commit
    --left-right
    --count
    -z
  special purpose:
    --bisect
    --bisect-vars
    --bisect-all";

fn usage() -> Error {
    Error::Usage { text: format!("usage: {REV_LIST_USAGE}\n").into_bytes(), requested: false }
}

fn fatal(text: impl Into<Vec<u8>>) -> Error {
    Error::Fatal(text.into())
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MissingAction {
    Error,
    AllowAny,
    Print,
    PrintInfo,
    AllowPromisor,
}

impl MissingAction {
    fn parse(value: &[u8]) -> Option<Self> {
        match value {
            b"error" => Some(Self::Error),
            b"allow-any" => Some(Self::AllowAny),
            b"print" => Some(Self::Print),
            b"print-info" => Some(Self::PrintInfo),
            b"allow-promisor" => Some(Self::AllowPromisor),
            _ => None,
        }
    }
    fn collects(self) -> bool {
        matches!(self, Self::Print | Self::PrintInfo)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitFormat {
    Unspecified,
    Raw,
    Oneline,
    Short,
    Medium,
    Full,
    Fuller,
    Email,
    UserFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiskUsageFormat {
    Bytes,
    Human,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BisectMode {
    One,
    Vars,
    All,
}

struct OutputOptions {
    line_term: u8,
    info_term: u8,
    show_timestamp: bool,
    header_prefix: Option<&'static str>,
    include_header: bool,
    hdr_termination: u8,
    commit_format: CommitFormat,
    format: Option<Vec<u8>>,
    verbose_header: bool,
    abbrev: i64,
    abbrev_commit: bool,
    date_mode: DateMode,
    date_mode_explicit: bool,
    use_color: bool,
    color_given: bool,
    quiet: bool,
    show_disk_usage: bool,
    disk_usage_format: DiskUsageFormat,
    object_names: bool,
    print_omitted: bool,
    filter_provided_objects: bool,
    missing_action: MissingAction,
    missing_only: bool,
    bisect_mode: Option<BisectMode>,
    use_bitmap_index: bool,
    show_progress: Option<Vec<u8>>,
    exclude_promisor_objects: bool,
    verify_objects: bool,
    graph: bool,
    print_parents_flag: bool,
    show_children_flag: bool,
    left_right_flag: bool,
    cherry_mark_flag: bool,
    count: bool,
}

impl Default for OutputOptions {
    fn default() -> Self {
        Self {
            line_term: b'\n',
            info_term: b' ',
            show_timestamp: false,
            header_prefix: None,
            include_header: true,
            hdr_termination: 0,
            commit_format: CommitFormat::Unspecified,
            format: None,
            verbose_header: false,
            abbrev: -1,
            abbrev_commit: false,
            date_mode: DateMode::default(),
            date_mode_explicit: false,
            use_color: false,
            color_given: false,
            quiet: false,
            show_disk_usage: false,
            disk_usage_format: DiskUsageFormat::Bytes,
            object_names: true,
            print_omitted: false,
            filter_provided_objects: false,
            missing_action: MissingAction::Error,
            missing_only: false,
            bisect_mode: None,
            use_bitmap_index: false,
            show_progress: None,
            exclude_promisor_objects: false,
            verify_objects: false,
            graph: false,
            print_parents_flag: false,
            show_children_flag: false,
            left_right_flag: false,
            cherry_mark_flag: false,
            count: false,
        }
    }
}

struct MissingEntry {
    oid: Oid,
    path: Option<Vec<u8>>,
    kind: Option<ObjectKind>,
}

struct MissingMap {
    order: Vec<Oid>,
    entries: HashMap<Oid, MissingEntry>,
}

impl MissingMap {
    fn new() -> Self {
        Self { order: Vec::new(), entries: HashMap::new() }
    }
    fn add(&mut self, oid: Oid, path: Option<Vec<u8>>, kind: Option<ObjectKind>) {
        if self.entries.contains_key(&oid) {
            return;
        }
        self.order.push(oid);
        self.entries.insert(oid, MissingEntry { oid, path, kind });
    }
}

struct Output<'a> {
    odb: &'a Odb,
    repository: &'a Repository,
    out: &'a mut dyn Write,
    options: OutputOptions,
    missing: MissingMap,
    disk_usage_total: u64,
    count_left: i64,
    count_right: i64,
    count_same: i64,
    now: i64,
}

impl Output<'_> {
    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes).map_err(|error| write_error(&error))
    }

    fn write_oid(&mut self, oid: &Oid) -> Result<()> {
        let text = oid.to_string();
        self.write(text.as_bytes())
    }

    fn abbrev_oid(&self, oid: &Oid, length: i64) -> Result<Vec<u8>> {
        let full = oid.to_string();
        let least = if length <= 0 {
            self.odb.default_digits().map_err(Error::from)?
        } else {
            usize::try_from(length).unwrap_or(0)
        };
        let digits = self.odb.unique_digits(oid, least).map_err(Error::from)?;
        Ok(full.as_bytes()[..digits.min(full.len())].to_vec())
    }

    fn finish_missing(&mut self, oid: Oid, kind: ObjectKind, path: Option<&[u8]>) -> Result<bool> {
        let present = match self.odb.info(&oid) {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        if present {
            if self.options.verify_objects && kind != ObjectKind::Commit {
                match self.odb.read_verified(&oid) {
                    Ok(Some(_)) => {}
                    Ok(None) => return Err(fatal(format!("missing {} object '{oid}'", kind.name()))),
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                }
            }
            return Ok(true);
        }
        self.missing_object(oid, kind, path)
    }

    fn missing_object(&mut self, oid: Oid, kind: ObjectKind, path: Option<&[u8]>) -> Result<bool> {
        match self.options.missing_action {
            MissingAction::Error => {
                if path.is_some() && kind == ObjectKind::Tree {
                    return Err(fatal(format!("missing tree object '{oid}'")));
                }
                Err(fatal(format!("missing {} object '{oid}'", kind.name())))
            }
            MissingAction::AllowAny => Ok(false),
            MissingAction::Print | MissingAction::PrintInfo => {
                self.missing.add(oid, path.map(|path| path.to_vec()), Some(kind));
                Ok(false)
            }
            MissingAction::AllowPromisor => {
                if self.repository.format.partial_clone.is_some() {
                    Ok(false)
                } else {
                    Err(fatal(format!("unexpected missing {} object '{oid}'", kind.name())))
                }
            }
        }
    }

    fn show_commit(&mut self, commit: &RevCommit) -> Result<()> {
        if self.options.missing_only {
            return Ok(());
        }
        if self.options.show_disk_usage {
            let size = self.disk_size(&commit.oid)?;
            self.disk_usage_total += size;
        }
        if self.options.quiet {
            return Ok(());
        }
        if self.options.count {
            if commit.flags & PATCHSAME != 0 {
                self.count_same += 1;
            } else if commit.flags & SYMMETRIC_LEFT != 0 {
                self.count_left += 1;
            } else {
                self.count_right += 1;
            }
            return Ok(());
        }
        if self.options.show_timestamp {
            let text = format!("{} ", commit.date);
            self.write(text.as_bytes())?;
        }
        if let Some(prefix) = self.options.header_prefix {
            self.write(prefix.as_bytes())?;
        }
        if self.options.include_header {
            if !self.options.graph && self.options.line_term != 0 {
                let mark = mark_of(commit.flags, &self.options);
                self.write(mark.as_bytes())?;
            }
            if self.options.abbrev_commit && self.options.abbrev != 0 {
                let short = self.abbrev_oid(&commit.oid, self.options.abbrev)?;
                self.write(&short)?;
            } else {
                self.write_oid(&commit.oid)?;
            }
            if self.options.line_term == 0 && commit.flags & BOUNDARY != 0 {
                let info = [self.options.info_term];
                self.write(&info)?;
                self.write(b"boundary=yes")?;
            }
        }
        if self.options.print_parents_flag {
            for parent in &commit.parents {
                self.write(b" ")?;
                self.write_oid(parent)?;
            }
        }
        if self.options.show_children_flag {
            for child in &commit.children {
                self.write(b" ")?;
                self.write_oid(child)?;
            }
        }
        if self.options.commit_format == CommitFormat::Oneline {
            self.write(b" ")?;
        } else if self.options.include_header {
            let term = [self.options.line_term];
            self.write(&term)?;
        }
        if self.options.verbose_header {
            let formatted = self.pretty_commit(&commit.oid)?;
            if !formatted.is_empty() {
                self.write(&formatted)?;
                if formatted.last() == Some(&b'\n') && self.options.hdr_termination != 0 {
                    // graph padding is nothing without --graph
                }
                if self.options.hdr_termination != 0 {
                    let term = [self.options.hdr_termination];
                    self.write(&term)?;
                }
            } else if self.options.commit_format == CommitFormat::Oneline {
                self.write(b"\n")?;
            }
        }
        Ok(())
    }

    fn disk_size(&self, oid: &Oid) -> Result<u64> {
        match self.odb.storage(oid) {
            Ok(Some(storage)) => Ok(storage.size),
            Ok(None) => Err(fatal(format!("unable to get disk usage of {oid}"))),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        }
    }

    fn show_object(&mut self, oid: Oid, kind: ObjectKind, path: &[u8]) -> Result<()> {
        if !self.finish_missing(oid, kind, Some(path))? {
            return Ok(());
        }
        if self.options.missing_only {
            return Ok(());
        }
        if self.options.show_disk_usage {
            let size = self.disk_size(&oid)?;
            self.disk_usage_total += size;
        }
        if self.options.quiet {
            return Ok(());
        }
        if self.options.count {
            self.count_right += 1;
            return Ok(());
        }
        self.write_oid(&oid)?;
        if self.options.object_names {
            if self.options.line_term != 0 {
                self.write(&[self.options.info_term])?;
                let end = path.iter().position(|&byte| byte == b'\n').unwrap_or(path.len());
                self.write(&path[..end])?;
            } else if !path.is_empty() {
                self.write(&[self.options.info_term])?;
                self.write(b"path=")?;
                self.write(path)?;
            }
        }
        self.write(&[self.options.line_term])
    }

    fn pretty_commit(&self, oid: &Oid) -> Result<Vec<u8>> {
        match self.options.commit_format {
            CommitFormat::Unspecified | CommitFormat::Medium => self.pretty_medium(oid),
            CommitFormat::Raw => self.pretty_raw(oid),
            CommitFormat::Oneline => self.pretty_oneline(oid),
            CommitFormat::Short => self.pretty_short(oid),
            CommitFormat::UserFormat => {
                let format = self.options.format.clone().unwrap_or_default();
                self.pretty_user(oid, &format)
            }
            _ => self.pretty_medium(oid),
        }
    }

    fn raw_commit(&self, oid: &Oid) -> Result<(Vec<u8>, Commit)> {
        let object = match self.odb.read(oid) {
            Ok(Some(object)) => object,
            Ok(None) => return Err(fatal(format!("missing commit {oid}"))),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        let parsed = Commit::parse(&object.data, oid.kind())?;
        Ok((object.data, parsed))
    }

    fn pretty_raw(&self, oid: &Oid) -> Result<Vec<u8>> {
        let (raw, _) = self.raw_commit(oid)?;
        Ok(raw)
    }

    fn pretty_oneline(&self, oid: &Oid) -> Result<Vec<u8>> {
        let (_, commit) = self.raw_commit(oid)?;
        let subject = subject_of(&commit.message);
        Ok(subject)
    }

    fn pretty_medium(&self, oid: &Oid) -> Result<Vec<u8>> {
        self.pretty_short(oid)
    }

    fn pretty_short(&self, oid: &Oid) -> Result<Vec<u8>> {
        let (_, commit) = self.raw_commit(oid)?;
        let author = parse_ident(&commit.author);
        let mut out = Vec::new();
        out.extend_from_slice(b"Author: ");
        out.extend_from_slice(&author.name);
        out.extend_from_slice(b" <");
        out.extend_from_slice(&author.email);
        out.extend_from_slice(b">\n\n");
        out.extend_from_slice(&subject_of(&commit.message));
        out.push(b'\n');
        Ok(out)
    }

    fn pretty_user(&self, oid: &Oid, format: &[u8]) -> Result<Vec<u8>> {
        let (_, commit) = self.raw_commit(oid)?;
        let author = parse_ident(&commit.author);
        let committer = parse_ident(&commit.committer);
        let mut out = Vec::new();
        let mut i = 0usize;
        while i < format.len() {
            if format[i] != b'%' {
                out.push(format[i]);
                i += 1;
                continue;
            }
            i += 1;
            if i >= format.len() {
                out.push(b'%');
                break;
            }
            match format[i] {
                b'%' => {
                    out.push(b'%');
                    i += 1;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 1;
                }
                b'H' => {
                    out.extend_from_slice(oid.to_string().as_bytes());
                    i += 1;
                }
                b'h' => {
                    out.extend_from_slice(&self.abbrev_oid(oid, self.options.abbrev)?);
                    i += 1;
                }
                b'T' => {
                    out.extend_from_slice(commit.tree.to_string().as_bytes());
                    i += 1;
                }
                b't' => {
                    out.extend_from_slice(&self.abbrev_oid(&commit.tree, self.options.abbrev)?);
                    i += 1;
                }
                b'P' => {
                    for (index, parent) in commit.parents.iter().enumerate() {
                        if index > 0 {
                            out.push(b' ');
                        }
                        out.extend_from_slice(parent.to_string().as_bytes());
                    }
                    i += 1;
                }
                b'p' => {
                    for (index, parent) in commit.parents.iter().enumerate() {
                        if index > 0 {
                            out.push(b' ');
                        }
                        out.extend_from_slice(&self.abbrev_oid(parent, self.options.abbrev)?);
                    }
                    i += 1;
                }
                b's' => {
                    out.extend_from_slice(&subject_of(&commit.message));
                    i += 1;
                }
                b'b' => {
                    out.extend_from_slice(&body_of(&commit.message));
                    i += 1;
                }
                b'B' => {
                    out.extend_from_slice(&commit.message);
                    i += 1;
                }
                b'e' => {
                    if let Some(encoding) = &commit.encoding {
                        out.extend_from_slice(encoding);
                    }
                    i += 1;
                }
                b'a' | b'c' => {
                    let prefix = format[i];
                    i += 1;
                    if i >= format.len() {
                        break;
                    }
                    let ident = if prefix == b'a' { &author } else { &committer };
                    match format[i] {
                        b'n' => out.extend_from_slice(&ident.name),
                        b'e' => out.extend_from_slice(&ident.email),
                        b'l' => out.extend_from_slice(local_part(&ident.email)),
                        b'd' => out.extend_from_slice(&date::show_date(
                            ident.timestamp,
                            ident.tz,
                            &self.options.date_mode,
                            self.now,
                        )?),
                        b'D' => out.extend_from_slice(
                            date::show_rfc2822(ident.timestamp, ident.tz).as_bytes(),
                        ),
                        b't' => out.extend_from_slice(ident.timestamp.to_string().as_bytes()),
                        other => {
                            out.push(b'%');
                            out.push(prefix);
                            out.push(other);
                        }
                    }
                    i += 1;
                }
                b'x' => {
                    if i + 2 < format.len() {
                        let text = std::str::from_utf8(&format[i + 1..i + 3]).ok();
                        if let Some(value) = text.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                            out.push(value);
                            i += 3;
                            continue;
                        }
                    }
                    out.push(b'%');
                    out.push(b'x');
                    i += 1;
                }
                other => {
                    out.push(b'%');
                    out.push(other);
                    i += 1;
                }
            }
        }
        Ok(out)
    }
}

fn mark_of(flags: u32, options: &OutputOptions) -> &'static str {
    if flags & BOUNDARY != 0 {
        "-"
    } else if flags & UNINTERESTING != 0 {
        "^"
    } else if flags & PATCHSAME != 0 {
        "="
    } else if options.left_right() {
        if flags & SYMMETRIC_LEFT != 0 { "<" } else { ">" }
    } else if options.cherry_mark() {
        "+"
    } else {
        ""
    }
}

impl OutputOptions {
    fn left_right(&self) -> bool {
        self.left_right_flag
    }
    fn cherry_mark(&self) -> bool {
        self.cherry_mark_flag
    }
}

struct Ident {
    name: Vec<u8>,
    email: Vec<u8>,
    timestamp: i64,
    tz: i32,
}

fn parse_ident(line: &[u8]) -> Ident {
    let gt = line.iter().position(|&byte| byte == b'>').unwrap_or(line.len());
    let before = &line[..gt];
    let (name_part, email_part) = match before.iter().position(|&byte| byte == b'<') {
        Some(at) => (trim_end_space(&before[..at]), &before[at + 1..]),
        None => (trim_end_space(before), b"".as_slice()),
    };
    let rest = line.get(gt + 1..).unwrap_or(b"").strip_prefix(b" ").unwrap_or(b"");
    let mut fields = rest.split(|&byte| byte == b' ');
    let timestamp = fields
        .next()
        .and_then(|text| std::str::from_utf8(text).ok())
        .and_then(|text| text.parse::<i64>().ok())
        .unwrap_or(0);
    let tz = fields
        .next()
        .and_then(|text| std::str::from_utf8(text).ok())
        .and_then(|text| text.parse::<i32>().ok())
        .unwrap_or(0);
    Ident { name: name_part.to_vec(), email: email_part.to_vec(), timestamp, tz }
}

fn trim_end_space(text: &[u8]) -> &[u8] {
    let mut end = text.len();
    while end > 0 && matches!(text[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    &text[..end]
}

fn local_part(email: &[u8]) -> &[u8] {
    match email.iter().position(|&byte| byte == b'@') {
        Some(at) => &email[..at],
        None => email,
    }
}

fn subject_of(message: &[u8]) -> Vec<u8> {
    let mut lines = Vec::new();
    for line in message.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            break;
        }
        lines.push(line);
    }
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(line);
    }
    while out.first() == Some(&b' ') {
        out.remove(0);
    }
    while out.last() == Some(&b' ') {
        out.pop();
    }
    out
}

fn body_of(message: &[u8]) -> Vec<u8> {
    let mut at = 0usize;
    while at < message.len() {
        let end = message[at..].iter().position(|&byte| byte == b'\n').map_or(message.len(), |offset| at + offset);
        let line = &message[at..end];
        let next = (end + 1).min(message.len());
        if line.is_empty() {
            return message[next..].to_vec();
        }
        at = next;
    }
    Vec::new()
}

struct Sink<'o, 'a> {
    output: &'o mut Output<'a>,
}

impl TraversalSink for Sink<'_, '_> {
    fn show_commit(&mut self, commit: &RevCommit) -> Result<()> {
        if !commit.present {
            match self.output.options.missing_action {
                MissingAction::AllowAny => return Ok(()),
                MissingAction::AllowPromisor
                    if self.output.repository.format.partial_clone.is_some() =>
                {
                    return Ok(())
                }
                MissingAction::Print | MissingAction::PrintInfo => {
                    self.output.missing.add(commit.oid, None, Some(xgit_core::object::ObjectKind::Commit));
                    return Ok(());
                }
                _ => {
                    return Err(fatal(format!(
                        "missing commit object '{}'",
                        commit.oid
                    )))
                }
            }
        }
        self.output.show_commit(commit)
    }

    fn show_object(&mut self, oid: Oid, kind: ObjectKind, path: &[u8]) -> Result<()> {
        self.output.show_object(oid, kind, path)
    }

    fn show_edge(&mut self, oid: Oid) -> Result<()> {
        let text = format!("-{oid}\n");
        self.output.write(text.as_bytes())
    }

    fn trace_skip_tree(&mut self, path: &[u8]) -> Result<()> {
        let _ = (path, &self.output);
        Ok(())
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let Context { environment, out, .. } = context;
    let environment: &Environment = environment;
    let out: &mut dyn Write = &mut **out;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, &directory, &refs)?;
    let config: &Config = &repository.config;
    let mut revision = Revision::new(&odb, &repository, environment, &directory, &refs, config);
    let mut options = OutputOptions::default();

    let raw_args: Vec<Vec<u8>> = arguments.iter().map(|arg| arg.as_bytes().to_vec()).collect();

    for arg in &raw_args {
        if *arg == b"-z" {
            options.line_term = 0;
            options.info_term = 0;
        } else if *arg == b"--missing-only" {
            options.missing_only = true;
        } else if let Some(value) = arg.strip_prefix(b"--missing=") {
            if let Some(action) = MissingAction::parse(value) {
                options.missing_action = action;
            }
        } else if *arg == b"--exclude-promisor-objects" {
            options.exclude_promisor_objects = true;
        }
    }
    if options.missing_only
        && !matches!(options.missing_action, MissingAction::Print | MissingAction::PrintInfo)
    {
        return Err(fatal("--missing-only requires --missing=print or --missing=print-info"));
    }
    if options.exclude_promisor_objects && options.missing_action != MissingAction::Error {
        return Err(fatal("options '--exclude_promisor_objects' and '--missing' cannot be used together"));
    }
    if options.missing_action != MissingAction::Error {
        revision.options_mut().do_not_die_on_missing_objects = true;
    }
    revision.options_mut().exclude_promisor_objects = options.exclude_promisor_objects;

    let dashdash = raw_args.iter().position(|arg| arg == b"--");
    let option_end = dashdash.unwrap_or(raw_args.len());
    let seen_dashdash = dashdash.is_some();
    let mut path_arguments: Vec<Vec<u8>> = Vec::new();
    if let Some(at) = dashdash {
        path_arguments.extend(raw_args[at + 1..].iter().cloned());
    }

    let mut flags: u32 = 0;
    let mut leftovers: Vec<Vec<u8>> = Vec::new();
    let mut seen_end_of_options = false;
    let mut read_from_stdin = false;
    let argv: Vec<Vec<u8>> = raw_args[..option_end].to_vec();
    let mut i = 0usize;
    while i < argv.len() {
        let arg = argv[i].clone();
        if !seen_end_of_options && arg.starts_with(b"-") {
            if let Some(outcome) = handle_pseudo(
                &mut revision,
                &argv,
                &mut i,
                &mut flags,
                &mut options,
                &arg,
            )? {
                if outcome {
                    i += 1;
                    continue;
                }
            }
            if arg == b"--stdin" {
                if read_from_stdin {
                    return Err(fatal("--stdin given twice?"));
                }
                read_from_stdin = true;
                let mut bytes = Vec::new();
                io::stdin().read_to_end(&mut bytes).map_err(|error| Error::io("cannot read", std::path::Path::new("<stdin>"), &error))?;
                let lines = split_stdin_lines(&bytes);
                let mut local_flags = flags;
                let mut local_end_of_options = false;
                let mut seen_stdin_dashdash = false;
                let mut index = 0usize;
                while index < lines.len() {
                    let line = &lines[index];
                    index += 1;
                    if line.is_empty() {
                        break;
                    }
                    if line == b"--" {
                        seen_stdin_dashdash = true;
                        break;
                    }
                    if !local_end_of_options && line.starts_with(b"-") {
                        if line == b"--end-of-options" {
                            local_end_of_options = true;
                            continue;
                        }
                        let one = vec![line.clone()];
                        let mut at = 0usize;
                        match handle_pseudo_stdin(
                            &mut revision,
                            &one,
                            &mut at,
                            &mut local_flags,
                            &mut options,
                            line,
                        )? {
                            true => continue,
                            false => {
                                return Err(Error::Failed {
                                    message: [
                                        b"invalid option '".as_slice(),
                                        line,
                                        b"' in --stdin mode",
                                    ]
                                    .concat(),
                                    status: 128,
                                })
                            }
                        }
                    }
                    if !revision.add_revision_arg(line, local_flags)? {
                        return Err(fatal([b"bad revision '".as_slice(), line, b"'"].concat()));
                    }
                }
                if seen_stdin_dashdash {
                    for line in lines.iter().skip(index) {
                        path_arguments.push(line.clone());
                    }
                }
                i += 1;
                continue;
            }
            if arg == b"--end-of-options" {
                seen_end_of_options = true;
                i += 1;
                continue;
            }
            if handle_revision_option(&mut revision, &argv, &mut i, &mut options, &arg)? {
                i += 1;
                continue;
            }
            leftovers.push(arg);
            i += 1;
            continue;
        }
        if !revision.add_revision_arg(&arg, flags)? {
            if seen_dashdash || arg.starts_with(b"^") {
                return Err(fatal([b"bad revision '".as_slice(), &arg, b"'"].concat()));
            }
            for rest in &argv[i..] {
                path_arguments.push(rest.clone());
            }
            break;
        }
        i += 1;
    }
    for arg in &leftovers {
        if arg == b"--header" {
            options.verbose_header = true;
            revision.options_mut().verbose_header = true;
            continue;
        }
        if arg == b"--timestamp" {
            options.show_timestamp = true;
            continue;
        }
        if arg == b"--bisect" {
            options.bisect_mode = Some(options.bisect_mode.unwrap_or(BisectMode::One));
            revision.options_mut().bisect = true;
            continue;
        }
        if arg == b"--bisect-all" {
            options.bisect_mode = Some(BisectMode::All);
            revision.options_mut().bisect = true;
            continue;
        }
        if arg == b"--bisect-vars" {
            options.bisect_mode = Some(BisectMode::Vars);
            revision.options_mut().bisect = true;
            continue;
        }
        if arg == b"--use-bitmap-index" {
            options.use_bitmap_index = true;
            continue;
        }
        if arg == b"--test-bitmap" {
            return Err(Error::unsupported("--test-bitmap"));
        }
        if let Some(value) = arg.strip_prefix(b"--progress=") {
            options.show_progress = Some(value.to_vec());
            continue;
        }
        if arg == b"--filter-provided-objects" {
            options.filter_provided_objects = true;
            continue;
        }
        if arg == b"--filter-print-omitted" {
            options.print_omitted = true;
            continue;
        }
        if arg == b"--exclude-promisor-objects"
            || arg.starts_with(b"--connectivity-check=")
            || arg.starts_with(b"--missing=")
            || arg == b"--missing-only"
        {
            continue;
        }
        if arg == b"--no-object-names" {
            options.object_names = false;
            continue;
        }
        if arg == b"--object-names" {
            options.object_names = true;
            continue;
        }
        if arg == b"--commit-header" {
            options.include_header = true;
            continue;
        }
        if arg == b"--no-commit-header" {
            options.include_header = false;
            continue;
        }
        if let Some(value) = arg.strip_prefix(b"--disk-usage") {
            if value.is_empty() {
                options.show_disk_usage = true;
                options.quiet = true;
                continue;
            }
            if let Some(format) = value.strip_prefix(b"=") {
                if format == b"human" {
                    options.disk_usage_format = DiskUsageFormat::Human;
                    options.show_disk_usage = true;
                    options.quiet = true;
                    continue;
                }
                return Err(fatal(format!(
                    "invalid value for '--disk-usage=<format>': '{}', the only allowed format is 'human'",
                    String::from_utf8_lossy(format)
                )));
            }
            return Err(usage());
        }
        return Err(usage());
    }

    if options.line_term == 0
        && (options.graph
            || options.verbose_header
            || options.show_disk_usage
            || options.show_timestamp
            || options.header_prefix.is_some()
            || options.bisect_mode.is_some()
            || options.use_bitmap_index
            || revision.options().edge_hint
            || revision.options().left_right
            || revision.options().cherry_mark)
    {
        return Err(fatal("-z option used with unsupported option"));
    }

    if options.commit_format != CommitFormat::UserFormat {
        options.include_header = true;
    }
    if options.commit_format != CommitFormat::Unspecified {
        options.hdr_termination = b'\n';
        if options.commit_format == CommitFormat::Oneline || !options.include_header {
            options.header_prefix = Some("");
        } else {
            options.header_prefix = Some("commit ");
        }
    } else if options.verbose_header {
        options.commit_format = CommitFormat::Raw;
    }

    {
        let opts = revision.options();
        if opts.boundary != 0 && opts.maximal_only {
            return Err(fatal("options '--boundary' and '--maximal-only' cannot be used together"));
        }
        if opts.rewrite_parents && opts.children {
            return Err(fatal("options '--parents' and '--children' cannot be used together"));
        }
        if opts.graph && opts.no_walk {
            return Err(fatal("options '--no-walk' and '--graph' cannot be used together"));
        }
        if opts.filter.is_some() && !opts.blob_objects {
            return Err(fatal("object filtering requires --objects"));
        }
        if opts.count
            && (opts.tag_objects || opts.tree_objects || opts.blob_objects)
            && (opts.left_right || opts.cherry_mark)
        {
            return Err(fatal("marked counting and '--objects' cannot be used together"));
        }
        if options.missing_only && opts.count {
            return Err(fatal("options '--missing-only' and '--count' cannot be used together"));
        }
        if options.missing_only && options.show_disk_usage {
            return Err(fatal("options '--missing-only' and '--disk-usage' cannot be used together"));
        }
    }

    let legacy = !revision.rev_input_given() && !revision.has_pending() && !read_from_stdin;
    if legacy {
        return Err(usage());
    }

    let prefix = repository.prefix(&directory);
    let parse_options = ParseOptions {
        flags: pathspec::ParseFlags::default(),
        globals: pathspec::Global::from_environment(environment)?,
        prefix: prefix.as_ref().map(|prefix| prefix.as_bytes()),
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    let path_refs: Vec<&[u8]> = path_arguments.iter().map(Vec::as_slice).collect();
    let pathspec = if path_refs.is_empty() {
        Pathspec::default()
    } else {
        Pathspec::parse(&parse_options, Magic::ALL, &path_refs)?
    };
    let has_paths = !pathspec.items.is_empty();
    revision.options_mut().prune = has_paths;
    revision.set_prune_data(pathspec);
    {
        let rev_opts = revision.options();
        options.print_parents_flag = rev_opts.print_parents;
        options.show_children_flag = rev_opts.children;
        options.left_right_flag = rev_opts.left_right;
        options.cherry_mark_flag = rev_opts.cherry_mark;
        options.count = rev_opts.count;
    }

    revision.prepare()?;
    if options.filter_provided_objects {
        revision.mark_provided_not_user_given();
    }
    if opts_display_notes(&revision) {
        return Err(fatal("rev-list does not support display of notes"));
    }

    let missing_from_prepare = revision.missing_commits().to_vec();
    let mut output = Output {
        odb: &odb,
        repository: &repository,
        out,
        options,
        missing: MissingMap::new(),
        disk_usage_total: 0,
        count_left: 0,
        count_right: 0,
        count_same: 0,
        now: date::now(environment),
    };
    if output.options.missing_action.collects() {
        for oid in missing_from_prepare {
            output.missing.add(oid, None, None);
        }
    }
    if revision.options().tree_objects {
        let mut sink = Sink { output: &mut output };
        list_objects::mark_edges_uninteresting(&mut revision, &mut sink)?;
    }
    let print_omitted = output.options.print_omitted;
    let omitted = {
        let mut sink = Sink { output: &mut output };
        list_objects::traverse_commit_list_filtered(
            &mut revision,
            &mut sink,
            print_omitted,
        )?
    };
    if output.options.print_omitted {
        for oid in omitted {
            output.write(format!("~{oid}\n").as_bytes())?;
        }
    }
    if output.options.missing_action.collects() {
        let order = output.missing.order.clone();
        let entries: Vec<(Oid, Option<Vec<u8>>, Option<ObjectKind>)> = order
            .iter()
            .map(|oid| {
                let entry = &output.missing.entries[oid];
                (entry.oid, entry.path.clone(), entry.kind)
            })
            .collect();
        for (oid, path, kind) in entries {
            print_missing(&mut output, oid, path.as_deref(), kind)?;
        }
    }
    if output_options_count(&revision) {
        print_count(&mut output, &revision)?;
    }
    if output.options.show_disk_usage {
        print_disk_usage(&mut output)?;
    }
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    Ok(0)
}

fn opts_display_notes(revision: &Revision<'_>) -> bool {
    revision.options().show_notes
}

fn output_options_count(revision: &Revision<'_>) -> bool {
    revision.options().count
}

fn print_count(output: &mut Output<'_>, _revision: &Revision<'_>) -> Result<()> {
    let text = if output.options.left_right() && output.options.cherry_mark() {
        format!("{}\t{}\t{}\n", output.count_left, output.count_right, output.count_same)
    } else if output.options.left_right() {
        format!("{}\t{}\n", output.count_left, output.count_right)
    } else if output.options.cherry_mark() {
        format!("{}\t{}\n", output.count_left + output.count_right, output.count_same)
    } else {
        format!("{}\n", output.count_left + output.count_right)
    };
    output.write(text.as_bytes())
}

fn print_disk_usage(output: &mut Output<'_>) -> Result<()> {
    let text = match output.options.disk_usage_format {
        DiskUsageFormat::Bytes => format!("{}\n", output.disk_usage_total),
        DiskUsageFormat::Human => format!("{}\n", humanise_bytes(output.disk_usage_total)),
    };
    output.write(text.as_bytes())
}

fn humanise_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[0])
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

fn print_missing(
    output: &mut Output<'_>,
    oid: Oid,
    path: Option<&[u8]>,
    kind: Option<ObjectKind>,
) -> Result<()> {
    let line_term = output.options.line_term;
    let info_term = output.options.info_term;
    if output.options.missing_only && line_term != 0 {
        output.write(oid.to_string().as_bytes())?;
    } else if line_term != 0 {
        output.write(format!("?{oid}").as_bytes())?;
    } else {
        let mut text = oid.to_string().into_bytes();
        text.push(info_term);
        text.extend_from_slice(b"missing=yes");
        output.write(&text)?;
    }
    if output.options.missing_action != MissingAction::PrintInfo {
        output.write(&[line_term])?;
        return Ok(());
    }
    let mut extra = Vec::new();
    if let Some(path) = path.filter(|path| !path.is_empty()) {
        extra.push(info_term);
        extra.extend_from_slice(b"path=");
        if line_term != 0 {
            quote_path(path, &mut extra);
        } else {
            extra.extend_from_slice(path);
        }
    }
    if let Some(kind) = kind {
        extra.push(info_term);
        extra.extend_from_slice(b"type=");
        extra.extend_from_slice(kind.name().as_bytes());
    }
    output.write(&extra)?;
    output.write(&[line_term])
}

fn quote_path(path: &[u8], out: &mut Vec<u8>) {
    xgit_core::quote::quote_c_style(path, true, out);
}

fn split_stdin_lines(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < bytes.len() {
        let end = bytes[start..].iter().position(|&byte| byte == b'\n').map_or(bytes.len(), |at| start + at);
        let mut line = &bytes[start..end];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        lines.push(line.to_vec());
        if end == bytes.len() {
            break;
        }
        start = end + 1;
    }
    lines
}

fn long_value(argv: &[Vec<u8>], i: &mut usize, name: &str, arg: &[u8]) -> Result<Option<Vec<u8>>> {
    let prefix = format!("--{name}=").into_bytes();
    if let Some(value) = arg.strip_prefix(prefix.as_slice()) {
        return Ok(Some(value.to_vec()));
    }
    if arg == format!("--{name}").as_bytes() {
        if *i + 1 >= argv.len() {
            return Err(fatal(format!("Option '--{name}' requires a value")));
        }
        *i += 1;
        return Ok(Some(argv[*i].clone()));
    }
    Ok(None)
}


fn handle_pseudo(
    revision: &mut Revision<'_>,
    argv: &[Vec<u8>],
    i: &mut usize,
    flags: &mut u32,
    options: &mut OutputOptions,
    arg: &[u8],
) -> Result<Option<bool>> {
    if arg == b"--all" {
        revision.add_all_refs(*flags)?;
        return Ok(Some(true));
    }
    if arg == b"--branches" {
        revision.add_branch_refs(None, *flags)?;
        return Ok(Some(true));
    }
    if let Some(pattern) = arg.strip_prefix(b"--branches=") {
        revision.add_branch_refs(Some(pattern), *flags)?;
        return Ok(Some(true));
    }
    if arg == b"--tags" {
        revision.add_tag_refs(None, *flags)?;
        return Ok(Some(true));
    }
    if let Some(pattern) = arg.strip_prefix(b"--tags=") {
        revision.add_tag_refs(Some(pattern), *flags)?;
        return Ok(Some(true));
    }
    if arg == b"--remotes" {
        revision.add_remote_refs(None, *flags)?;
        return Ok(Some(true));
    }
    if let Some(pattern) = arg.strip_prefix(b"--remotes=") {
        revision.add_remote_refs(Some(pattern), *flags)?;
        return Ok(Some(true));
    }
    if let Some(value) = long_value(argv, i, "glob", arg)? {
        revision.add_glob_refs(&value, *flags)?;
        return Ok(Some(true));
    }
    if let Some(value) = long_value(argv, i, "exclude", arg)? {
        revision.add_exclude(&value);
        return Ok(Some(true));
    }
    if let Some(value) = long_value(argv, i, "exclude-hidden", arg)? {
        revision.add_exclude_hidden(&value)?;
        return Ok(Some(true));
    }
    if arg == b"--reflog" {
        return Err(Error::unsupported("--reflog"));
    }
    if arg == b"--indexed-objects" {
        revision.add_indexed_objects(*flags)?;
        return Ok(Some(true));
    }
    if arg == b"--alternate-refs" {
        return Err(Error::unsupported("--alternate-refs"));
    }
    if arg == b"--not" {
        *flags ^= UNINTERESTING | BOTTOM;
        return Ok(Some(true));
    }
    if arg == b"--no-walk" {
        revision.options_mut().no_walk = true;
        return Ok(Some(true));
    }
    if let Some(value) = arg.strip_prefix(b"--no-walk=") {
        revision.options_mut().no_walk = true;
        match value {
            b"sorted" => revision.options_mut().unsorted_input = false,
            b"unsorted" => revision.options_mut().unsorted_input = true,
            _ => {
                return Err(Error::Failed {
                    message: b"invalid argument to --no-walk".to_vec(),
                    status: 129,
                })
            }
        }
        return Ok(Some(true));
    }
    if arg == b"--do-walk" {
        revision.options_mut().no_walk = false;
        return Ok(Some(true));
    }
    if arg == b"--single-worktree" {
        return Ok(Some(true));
    }
    if let Some(value) = arg.strip_prefix(b"--filter=") {
        let options_mut = revision.options_mut();
        let mut existing = options_mut.filter.take();
        list_objects::parse_filter(&mut existing, value)?;
        options_mut.filter = existing;
        options_mut.filter_given = true;
        return Ok(Some(true));
    }
    if arg == b"--no-filter" {
        revision.options_mut().filter = None;
        return Ok(Some(true));
    }
    if arg == b"--hidden-disabled" {
        let _ = (options,);
        return Ok(Some(true));
    }
    Ok(None)
}

fn handle_pseudo_stdin(
    revision: &mut Revision<'_>,
    argv: &[Vec<u8>],
    i: &mut usize,
    flags: &mut u32,
    options: &mut OutputOptions,
    line: &[u8],
) -> Result<bool> {
    match handle_pseudo(revision, argv, i, flags, options, line) {
        Ok(Some(true)) => Ok(true),
        Ok(_) => Ok(false),
        Err(Error::Failed { message, .. }) if message == b"invalid argument to --no-walk" => {
            let combined = [
                b"invalid argument to --no-walk\nfatal: invalid option '".as_slice(),
                line,
                b"' in --stdin mode",
            ]
            .concat();
            Err(Error::Failed { message: combined, status: 128 })
        }
        Err(error) => Err(error),
    }
}

fn handle_revision_option(
    revision: &mut Revision<'_>,
    argv: &[Vec<u8>],
    i: &mut usize,
    options: &mut OutputOptions,
    arg: &[u8],
) -> Result<bool> {
    if let Some(value) = long_value(argv, i, "max-count", arg)? {
        let number = parse_count(&value)?;
        revision.options_mut().max_count = number;
        revision.options_mut().no_walk = false;
        return Ok(true);
    }
    if let Some(value) = long_value(argv, i, "skip", arg)? {
        revision.options_mut().skip_count = parse_count(&value)?;
        return Ok(true);
    }
    if let Some(rest) = arg.strip_prefix(b"-") {
        if !rest.is_empty() && rest[0].is_ascii_digit() {
            revision.options_mut().max_count = parse_count(rest)?;
            revision.options_mut().no_walk = false;
            return Ok(true);
        }
    }
    if arg == b"-n" {
        if *i + 1 >= argv.len() {
            return Err(Error::Failed { message: b"-n requires an argument".to_vec(), status: 129 });
        }
        *i += 1;
        revision.options_mut().max_count = parse_count(&argv[*i])?;
        return Ok(true);
    }
    if let Some(rest) = arg.strip_prefix(b"-n") {
        revision.options_mut().max_count = parse_count(rest)?;
        return Ok(true);
    }
    if let Some(value) = long_value(argv, i, "max-age", arg)? {
        revision.options_mut().max_age = parse_age(&value)?;
        return Ok(true);
    }
    if let Some(value) = long_value(argv, i, "min-age", arg)? {
        revision.options_mut().min_age = parse_age(&value)?;
        return Ok(true);
    }
    for (name, field) in [("since", 0u8), ("after", 0u8), ("until", 1u8), ("before", 1u8), ("since-as-filter", 2u8)] {
        if let Some(value) = long_value(argv, i, name, arg)? {
            let now = date::now(revision.environment());
            let time = date::approxidate(&value, now);
            match field {
                0 => revision.options_mut().max_age = time,
                1 => revision.options_mut().min_age = time,
                _ => revision.options_mut().max_age_as_filter = time,
            }
            return Ok(true);
        }
    }
    if arg == b"--maximal-only" {
        revision.options_mut().maximal_only = true;
        return Ok(true);
    }
    if arg == b"--first-parent" {
        revision.options_mut().first_parent_only = true;
        return Ok(true);
    }
    if arg == b"--exclude-first-parent-only" {
        revision.options_mut().exclude_first_parent_only = true;
        return Ok(true);
    }
    if arg == b"--ancestry-path" {
        let options_mut = revision.options_mut();
        options_mut.ancestry_path = true;
        options_mut.simplify_history = false;
        options_mut.limited = true;
        options_mut.ancestry_path_implicit_bottoms = true;
        return Ok(true);
    }
    if let Some(value) = arg.strip_prefix(b"--ancestry-path=") {
        let Some(oid) = revision.resolve_committish(value)? else {
            return Err(Error::Failed {
                message: [
                    b"could not get commit for --ancestry-path argument ".as_slice(),
                    value,
                ]
                .concat(),
                status: 128,
            });
        };
        let options_mut = revision.options_mut();
        options_mut.ancestry_path = true;
        options_mut.simplify_history = false;
        options_mut.limited = true;
        options_mut.ancestry_path_bottoms.push(oid);
        return Ok(true);
    }
    if arg == b"--topo-order" {
        let options_mut = revision.options_mut();
        options_mut.sort_order = SortOrder::GraphOrder;
        options_mut.topo_order = true;
        return Ok(true);
    }
    if arg == b"--date-order" {
        let options_mut = revision.options_mut();
        options_mut.sort_order = SortOrder::CommitDate;
        options_mut.topo_order = true;
        return Ok(true);
    }
    if arg == b"--author-date-order" {
        let options_mut = revision.options_mut();
        options_mut.sort_order = SortOrder::AuthorDate;
        options_mut.topo_order = true;
        return Ok(true);
    }
    if arg == b"--simplify-merges" {
        let options_mut = revision.options_mut();
        options_mut.simplify_merges = true;
        options_mut.topo_order = true;
        options_mut.rewrite_parents = true;
        options_mut.simplify_history = false;
        options_mut.limited = true;
        return Ok(true);
    }
    if arg == b"--simplify-by-decoration" {
        return Err(Error::unsupported("--simplify-by-decoration"));
    }
    if arg == b"--parents" {
        let options_mut = revision.options_mut();
        options_mut.rewrite_parents = true;
        options_mut.print_parents = true;
        return Ok(true);
    }
    if arg == b"--dense" {
        revision.options_mut().dense = true;
        return Ok(true);
    }
    if arg == b"--sparse" {
        revision.options_mut().dense = false;
        return Ok(true);
    }
    if arg == b"--in-commit-order" {
        revision.options_mut().tree_blobs_in_commit_order = true;
        return Ok(true);
    }
    if arg == b"--remove-empty" {
        revision.options_mut().remove_empty_trees = true;
        return Ok(true);
    }
    if arg == b"--merges" {
        revision.options_mut().min_parents = 2;
        return Ok(true);
    }
    if arg == b"--no-merges" {
        revision.options_mut().max_parents = 1;
        return Ok(true);
    }
    if let Some(value) = arg.strip_prefix(b"--min-parents=") {
        revision.options_mut().min_parents = parse_count(value)?;
        return Ok(true);
    }
    if arg == b"--no-min-parents" {
        revision.options_mut().min_parents = 0;
        return Ok(true);
    }
    if let Some(value) = arg.strip_prefix(b"--max-parents=") {
        revision.options_mut().max_parents = parse_count(value)?;
        return Ok(true);
    }
    if arg == b"--no-max-parents" {
        revision.options_mut().max_parents = -1;
        return Ok(true);
    }
    if arg == b"--boundary" {
        revision.options_mut().boundary = 1;
        return Ok(true);
    }
    if arg == b"--left-right" {
        revision.options_mut().left_right = true;
        return Ok(true);
    }
    if arg == b"--left-only" {
        if revision.options().right_only {
            return Err(fatal("options '--left-only' and '--right-only/--cherry' cannot be used together"));
        }
        let options_mut = revision.options_mut();
        options_mut.left_only = true;
        options_mut.limited = true;
        return Ok(true);
    }
    if arg == b"--right-only" {
        if revision.options().left_only {
            return Err(fatal("options '--right-only' and '--left-only' cannot be used together"));
        }
        let options_mut = revision.options_mut();
        options_mut.right_only = true;
        options_mut.limited = true;
        return Ok(true);
    }
    if arg == b"--cherry" {
        if revision.options().left_only {
            return Err(fatal("options '--cherry' and '--left-only' cannot be used together"));
        }
        let options_mut = revision.options_mut();
        options_mut.cherry_mark = true;
        options_mut.right_only = true;
        options_mut.max_parents = 1;
        options_mut.limited = true;
        return Ok(true);
    }
    if arg == b"--count" {
        revision.options_mut().count = true;
        return Ok(true);
    }
    if arg == b"--cherry-mark" {
        if revision.options().cherry_pick {
            return Err(fatal("options '--cherry-mark' and '--cherry-pick' cannot be used together"));
        }
        let options_mut = revision.options_mut();
        options_mut.cherry_mark = true;
        options_mut.limited = true;
        return Ok(true);
    }
    if arg == b"--cherry-pick" {
        if revision.options().cherry_mark {
            return Err(fatal("options '--cherry-pick' and '--cherry-mark' cannot be used together"));
        }
        let options_mut = revision.options_mut();
        options_mut.cherry_pick = true;
        options_mut.limited = true;
        return Ok(true);
    }
    if arg == b"--objects" {
        let options_mut = revision.options_mut();
        options_mut.tag_objects = true;
        options_mut.tree_objects = true;
        options_mut.blob_objects = true;
        return Ok(true);
    }
    if arg == b"--objects-edge" {
        let options_mut = revision.options_mut();
        options_mut.tag_objects = true;
        options_mut.tree_objects = true;
        options_mut.blob_objects = true;
        options_mut.edge_hint = true;
        return Ok(true);
    }
    if arg == b"--objects-edge-aggressive" {
        let options_mut = revision.options_mut();
        options_mut.tag_objects = true;
        options_mut.tree_objects = true;
        options_mut.blob_objects = true;
        options_mut.edge_hint = true;
        options_mut.edge_hint_aggressive = true;
        return Ok(true);
    }
    if arg == b"--verify-objects" {
        let options_mut = revision.options_mut();
        options_mut.tag_objects = true;
        options_mut.tree_objects = true;
        options_mut.blob_objects = true;
        options_mut.verify_objects = true;
        options.verify_objects = true;
        return Ok(true);
    }
    if arg == b"--unpacked" {
        revision.options_mut().unpacked = true;
        return Ok(true);
    }
    if arg.starts_with(b"--unpacked=") {
        return Err(fatal("--unpacked=<packfile> no longer supported"));
    }
    if arg == b"--reverse" {
        let value = revision.options().reverse;
        revision.options_mut().reverse = !value;
        return Ok(true);
    }
    if arg == b"--children" {
        let options_mut = revision.options_mut();
        options_mut.children = true;
        options_mut.limited = true;
        return Ok(true);
    }
    if arg == b"--ignore-missing" {
        revision.options_mut().ignore_missing = true;
        return Ok(true);
    }
    if arg == b"--exclude-promisor-objects" {
        revision.options_mut().exclude_promisor_objects = true;
        return Ok(true);
    }
    if arg == b"--full-history" {
        revision.options_mut().simplify_history = false;
        return Ok(true);
    }
    if arg == b"--show-pulls" {
        revision.options_mut().show_pulls = true;
        return Ok(true);
    }
    if arg == b"--quiet" || arg == b"-q" {
        options.quiet = true;
        return Ok(true);
    }
    if arg == b"--abbrev" {
        options.abbrev = -1;
        return Ok(true);
    }
    if arg == b"--no-abbrev" {
        options.abbrev = 0;
        return Ok(true);
    }
    if let Some(value) = arg.strip_prefix(b"--abbrev=") {
        let number: i64 = std::str::from_utf8(value).ok().and_then(|text| text.parse().ok()).unwrap_or(0);
        let hex = odb_hex_len(revision);
        options.abbrev = if number < 4 {
            4
        } else if number > hex as i64 {
            hex as i64
        } else {
            number
        };
        return Ok(true);
    }
    if arg == b"--abbrev-commit" {
        options.abbrev_commit = true;
        return Ok(true);
    }
    if arg == b"--no-abbrev-commit" {
        options.abbrev_commit = false;
        return Ok(true);
    }
    if arg == b"--oneline" {
        options.verbose_header = true;
        options.commit_format = CommitFormat::Oneline;
        options.abbrev_commit = true;
        revision.options_mut().verbose_header = true;
        return Ok(true);
    }
    if arg == b"--pretty" {
        options.verbose_header = true;
        options.commit_format = CommitFormat::Medium;
        revision.options_mut().verbose_header = true;
        return Ok(true);
    }
    if let Some(value) = arg.strip_prefix(b"--pretty=").or_else(|| arg.strip_prefix(b"--format=")) {
        options.verbose_header = true;
        revision.options_mut().verbose_header = true;
        parse_commit_format(value, options);
        return Ok(true);
    }
    if arg == b"--format" {
        return Err(fatal("Option '--format' requires a value"));
    }
    if arg == b"--no-commit-header" {
        options.include_header = false;
        return Ok(true);
    }
    if arg == b"--commit-header" {
        options.include_header = true;
        return Ok(true);
    }
    if arg == b"--color" {
        options.use_color = true;
        options.color_given = true;
        return Ok(true);
    }
    if arg == b"--no-color" {
        options.use_color = false;
        options.color_given = true;
        return Ok(true);
    }
    if let Some(value) = arg.strip_prefix(b"--color=") {
        options.use_color = value != b"never";
        options.color_given = true;
        return Ok(true);
    }
    if let Some(value) = arg.strip_prefix(b"--date=") {
        options.date_mode = date::parse_date_format(value, false)?;
        options.date_mode_explicit = true;
        return Ok(true);
    }
    if arg == b"--graph" {
        options.graph = true;
        revision.options_mut().graph = true;
        return Ok(true);
    }
    if arg == b"--no-graph" {
        options.graph = false;
        revision.options_mut().graph = false;
        return Ok(true);
    }
    if arg == b"--no-notes" || arg == b"--no-show-signature" || arg == b"--no-expand-tabs" {
        return Ok(true);
    }
    if arg == b"--expand-tabs" || arg == b"--show-signature" {
        return Ok(true);
    }
    if arg == b"--relative-date" {
        options.date_mode = DateMode::from_type(DateModeType::Relative);
        options.date_mode_explicit = true;
        return Ok(true);
    }
    if arg == b"-z" {
        return Ok(true);
    }
    if arg == b"--encoding" || arg == b"--encoding=none" {
        return Ok(true);
    }
    Ok(false)
}

fn odb_hex_len(revision: &Revision<'_>) -> usize {
    revision.odb().hash().hex_len()
}

fn parse_commit_format(value: &[u8], options: &mut OutputOptions) {
    match value {
        b"oneline" => options.commit_format = CommitFormat::Oneline,
        b"short" => options.commit_format = CommitFormat::Short,
        b"medium" => options.commit_format = CommitFormat::Medium,
        b"full" => options.commit_format = CommitFormat::Full,
        b"fuller" => options.commit_format = CommitFormat::Fuller,
        b"raw" => options.commit_format = CommitFormat::Raw,
        b"email" => options.commit_format = CommitFormat::Email,
        b"" => options.commit_format = CommitFormat::Medium,
        _ => {
            if let Some(format) = value.strip_prefix(b"format:") {
                options.commit_format = CommitFormat::UserFormat;
                options.format = Some(format.to_vec());
            } else if let Some(format) = value.strip_prefix(b"tformat:") {
                options.commit_format = CommitFormat::UserFormat;
                options.format = Some(format.to_vec());
            } else {
                options.commit_format = CommitFormat::UserFormat;
                options.format = Some(value.to_vec());
            }
        }
    }
}
