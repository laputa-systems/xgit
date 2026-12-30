//! `git rev-list`: list commits and objects in reverse chronological order. Ported from
//! upstream `builtin/rev-list.c` and `revision.c`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{self, Read as _, Write};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::commit_object::Commit;
use xgit_core::config::Config;
use xgit_core::date::{self, DateMode, DateModeType};
use xgit_core::environment::Environment;
use xgit_core::fetch::connectivity::{self, ConnectivityCheckMode};
use xgit_core::gpg::{self, SignatureCheck, TrustLevel};
use xgit_core::list_objects::{self, TraversalSink};
use xgit_core::midx::RevindexState;
use xgit_core::object::ObjectKind;
use xgit_core::odb::{Notices, Odb, ReadError};
use xgit_core::oid::Oid;
use xgit_core::pathspec::{self, Magic, ParseOptions, Pathspec};
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::system::Iconv;
use xgit_core::revwalk::{
    RevCommit, Revision, SortOrder, BOTTOM, BOUNDARY, KEPT_PACK_IN_CORE, KEPT_PACK_ON_DISK,
    PATCHSAME, SYMMETRIC_LEFT, UNINTERESTING,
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
    test_bitmap: bool,
    bitmap_traversal: bool,
    show_progress: Option<Vec<u8>>,
    exclude_promisor_objects: bool,
    verify_objects: bool,
    graph: bool,
    print_parents_flag: bool,
    show_children_flag: bool,
    left_right_flag: bool,
    cherry_mark_flag: bool,
    count: bool,
    encoding: Option<Vec<u8>>,
    show_decorations: bool,
    filter_specs: Vec<Vec<u8>>,
    filter_root_is_combine: bool,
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
            test_bitmap: false,
            bitmap_traversal: false,
            show_progress: None,
            exclude_promisor_objects: false,
            verify_objects: false,
            graph: false,
            print_parents_flag: false,
            show_children_flag: false,
            left_right_flag: false,
            cherry_mark_flag: false,
            count: false,
            encoding: None,
            show_decorations: false,
            filter_specs: Vec::new(),
            filter_root_is_combine: false,
        }
    }
}

#[derive(Clone, Debug)]
struct Decoration {
    is_tag: bool,
    name: Vec<u8>,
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
        if let Some(entry) = self.entries.get_mut(&oid) {
            if entry.kind.is_none() && kind.is_some() {
                entry.kind = kind;
            }
            if entry.path.is_none() && path.is_some() {
                entry.path = path;
            }
            return;
        }
        self.order.push(oid);
        self.entries.insert(oid, MissingEntry { oid, path, kind });
    }
}

enum HashCheck {
    Intact,
    Mismatch,
    Missing,
}

struct Output<'a> {
    odb: &'a Odb,
    repository: &'a Repository,
    environment: &'a Environment,
    out: &'a mut dyn Write,
    options: OutputOptions,
    missing: MissingMap,
    disk_usage_total: u64,
    count_left: i64,
    count_right: i64,
    count_same: i64,
    now: i64,
    output_encoding: Vec<u8>,
    decorations: Option<HashMap<Oid, Vec<Decoration>>>,
    bitmap_lines: Vec<(ObjectKind, Oid)>,
    /// The objects a promisor remote promised, built on first use by `--missing=allow-promisor`.
    promised: Option<HashSet<Oid>>,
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
        let least = if length < 0 {
            let configured = xgit_core::pretty::configured_abbrev(&self.repository.config, None)?;
            if configured < 0 {
                self.odb.default_digits().map_err(Error::from)?
            } else {
                usize::try_from(configured).unwrap_or(usize::MAX)
            }
        } else if length == 0 {
            oid.kind().hex_len()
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
                self.verify_listed_object(&oid, kind)?;
            }
            return Ok(true);
        }
        self.missing_object(oid, kind, path)
    }

    /// Upstream `finish_object` reads a listed object with `parse_object`: a bad stream or
    /// hash prints `hash mismatch` but does not stop the walk.
    fn verify_listed_object(&self, oid: &Oid, kind: ObjectKind) -> Result<()> {
        match self.check_hash(oid)? {
            HashCheck::Intact | HashCheck::Mismatch => Ok(()),
            HashCheck::Missing => Err(fatal(format!("missing {} object '{oid}'", kind.name()))),
        }
    }

    /// Upstream `get_reference` parses a referenced object with its hash checked and dies
    /// `bad object <name>` when that fails under `--verify-objects`.
    fn verify_referenced_object(&self, oid: &Oid, name: &[u8]) -> Result<()> {
        match self.check_hash(oid)? {
            HashCheck::Intact => Ok(()),
            HashCheck::Mismatch | HashCheck::Missing => {
                let _ = self.odb.notices().write_to(&mut io::stderr().lock());
                Err(fatal([b"bad object ".as_slice(), name].concat()))
            }
        }
    }

    fn check_hash(&self, oid: &Oid) -> Result<HashCheck> {
        let earlier = self.odb.notices().take();
        let read = self.odb.read(oid);
        let produced = self.odb.notices().take();
        for notice in earlier {
            self.odb.notices().push(notice);
        }
        match read {
            Ok(Some(object)) => {
                for notice in produced {
                    self.odb.notices().push(notice);
                }
                Ok(if self.odb.is_intact(oid, &object)? {
                    HashCheck::Intact
                } else {
                    HashCheck::Mismatch
                })
            }
            Ok(None) => {
                for notice in produced {
                    self.odb.notices().push(notice);
                }
                Ok(HashCheck::Missing)
            }
            Err(ReadError::Corrupt(_)) => {
                self.odb.notices().error(format!("hash mismatch {oid}"));
                Ok(HashCheck::Mismatch)
            }
            Err(ReadError::Failed(error)) => {
                for notice in produced {
                    self.odb.notices().push(notice);
                }
                Err(error)
            }
        }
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
                if self.is_promised(&oid)? {
                    Ok(false)
                } else {
                    Err(fatal(format!("unexpected missing {} object '{oid}'", kind.name())))
                }
            }
        }
    }

    /// Upstream `is_promisor_object`: whether a promisor remote promised `oid`, so that it
    /// may be absent on purpose.
    fn is_promised(&mut self, oid: &Oid) -> Result<bool> {
        if self.promised.is_none() {
            self.promised = Some(xgit_core::promisor::promisor_objects(self.odb)?);
        }
        Ok(self.promised.as_ref().is_some_and(|promised| promised.contains(oid)))
    }

    fn show_commit(&mut self, commit: &RevCommit) -> Result<()> {
        if self.options.verify_objects {
            let label = commit.oid.to_string();
            self.verify_referenced_object(&commit.oid, label.as_bytes())?;
        }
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
        if self.options.bitmap_traversal {
            self.bitmap_lines.push((ObjectKind::Commit, commit.oid));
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
        if self.options.show_decorations {
            let text = self.format_commit_decorations(commit)?;
            self.write(&text)?;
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
                let term = [self.options.hdr_termination];
                self.write(&term)?;
            } else if self.options.commit_format == CommitFormat::Oneline {
                self.write(b"\n")?;
            }
        }
        Ok(())
    }

    fn load_decorations(&mut self) -> Result<()> {
        if self.decorations.is_some() {
            return Ok(());
        }
        let mut map: HashMap<Oid, Vec<Decoration>> = HashMap::new();
        let refs = Refs::open(self.repository)?;
        let mut add = |oid: Oid, is_tag: bool, name: Vec<u8>| {
            map.entry(oid).or_default().insert(0, Decoration { is_tag, name });
        };
        for reference in refs.list(b"refs/")? {
            let is_tag = reference.name.starts_with(b"refs/tags/");
            let short = prettify_refname(&reference.name);
            let mut target = reference.oid;
            add(target, is_tag, short.clone());
            loop {
                match self.odb.info(&target) {
                    Ok(Some(info)) if info.kind == ObjectKind::Tag => {}
                    _ => break,
                }
                match self.odb.peel_tags(&target) {
                    Ok(Some((peeled, _))) => {
                        target = peeled;
                        add(target, true, short.clone());
                    }
                    _ => break,
                }
            }
        }
        if let xgit_core::refs::Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
            add(oid, false, b"HEAD".to_vec());
        }
        self.decorations = Some(map);
        Ok(())
    }

    fn format_commit_decorations(&mut self, commit: &RevCommit) -> Result<Vec<u8>> {
        self.load_decorations()?;
        let Some(map) = &self.decorations else { return Ok(Vec::new()) };
        let mut parts: Vec<Vec<u8>> = Vec::new();
        if let Some(decorations) = map.get(&commit.oid) {
            for decoration in decorations {
                let mut entry = Vec::new();
                if decoration.is_tag {
                    entry.extend_from_slice(b"tag: ");
                }
                entry.extend_from_slice(&decoration.name);
                parts.push(entry);
            }
        }
        if let Some(distance) = commit.bisect_distance {
            parts.push(format!("dist={distance}").into_bytes());
        }
        if parts.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = b" (".to_vec();
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                out.extend_from_slice(b", ");
            }
            out.extend_from_slice(part);
        }
        out.push(b')');
        Ok(out)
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
        if self.options.bitmap_traversal {
            self.bitmap_lines.push((kind, oid));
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
            CommitFormat::Raw => self.pretty_raw(oid),
            CommitFormat::Oneline => self.pretty_oneline(oid),
            CommitFormat::Short => self.pretty_short(oid),
            CommitFormat::Medium => self.pretty_medium(oid),
            CommitFormat::UserFormat => {
                let format = self.options.format.clone().unwrap_or_default();
                self.pretty_user(oid, &format)
            }
            _ => self.pretty_medium(oid),
        }
    }

    fn read_raw_commit(&self, oid: &Oid) -> Result<Vec<u8>> {
        let object = match self.odb.read(oid) {
            Ok(Some(object)) => object,
            Ok(None) => return Err(fatal(format!("missing commit {oid}"))),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        };
        Ok(object.data)
    }

    fn reencoded_raw(&self, raw: &[u8]) -> Vec<u8> {
        let source = header_value(raw, b"encoding ").unwrap_or_else(|| b"UTF-8".to_vec());
        let target = self.output_encoding.clone();
        reencode_commit_raw(raw, &source, &target)
    }

    fn pretty_raw(&self, oid: &Oid) -> Result<Vec<u8>> {
        let raw = self.read_raw_commit(oid)?;
        let raw = self.reencoded_raw(&raw);
        let header_end = find_header_end(&raw).unwrap_or(raw.len());
        let headers = &raw[..header_end];
        let body = if header_end < raw.len() { &raw[header_end + 2..] } else { b"".as_slice() };
        let mut out = Vec::new();
        out.extend_from_slice(headers);
        out.push(b'\n');
        out.push(b'\n');
        for line in body.split(|&byte| byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            out.extend_from_slice(b"    ");
            out.extend_from_slice(line);
            out.push(b'\n');
        }
        while out.last().is_some_and(|byte| byte.is_ascii_whitespace()) {
            out.pop();
        }
        out.push(b'\n');
        Ok(out)
    }

    fn pretty_oneline(&self, oid: &Oid) -> Result<Vec<u8>> {
        let raw = self.read_raw_commit(oid)?;
        let raw = self.reencoded_raw(&raw);
        let message = commit_message(&raw);
        Ok(subject_of(message))
    }

    fn pretty_medium(&self, oid: &Oid) -> Result<Vec<u8>> {
        self.pretty_author(oid, true)
    }

    fn pretty_short(&self, oid: &Oid) -> Result<Vec<u8>> {
        self.pretty_author(oid, false)
    }

    fn pretty_author(&self, oid: &Oid, with_date: bool) -> Result<Vec<u8>> {
        let raw = self.read_raw_commit(oid)?;
        let raw = self.reencoded_raw(&raw);
        let author_raw = header_value(&raw, b"author ").unwrap_or_default();
        let author = parse_ident(&author_raw);
        let mut out = Vec::new();
        out.extend_from_slice(b"Author: ");
        out.extend_from_slice(&author.name);
        if !author.email.is_empty() {
            out.extend_from_slice(b" <");
            out.extend_from_slice(&author.email);
            out.extend_from_slice(b">");
        }
        out.push(b'\n');
        if with_date {
            out.extend_from_slice(b"Date:   ");
            out.extend_from_slice(&date::show_date(
                author.timestamp,
                author.tz,
                &self.options.date_mode,
                self.now,
            )?);
            out.push(b'\n');
        }
        out.push(b'\n');
        let message = commit_message(&raw);
        let mut first = true;
        for line in message.split(|&byte| byte == b'\n') {
            if line.iter().all(|byte| byte.is_ascii_whitespace()) {
                if first {
                    continue;
                }
                break;
            }
            first = false;
            out.extend_from_slice(b"    ");
            let trimmed = trim_end_space(line);
            out.extend_from_slice(trimmed);
            out.push(b'\n');
        }
        while out.last().is_some_and(|byte| byte.is_ascii_whitespace()) {
            out.pop();
        }
        out.push(b'\n');
        Ok(out)
    }

    fn pretty_user(&self, oid: &Oid, format: &[u8]) -> Result<Vec<u8>> {
        let original = self.read_raw_commit(oid)?;
        let original_encoding = header_value(&original, b"encoding ");
        let source = original_encoding.clone().unwrap_or_else(|| b"UTF-8".to_vec());
        let utf8_raw = reencode_commit_raw(&original, &source, b"UTF-8");
        let commit = Commit::parse(&utf8_raw, oid.kind())?;
        let author = parse_ident(&commit.author);
        let committer = parse_ident(&commit.committer);
        let message = commit_message(&utf8_raw);
        let context = FormatContext {
            oid: *oid,
            tree: commit.tree,
            parents: &commit.parents,
            author: &author,
            committer: &committer,
            encoding: original_encoding.as_deref(),
            message,
            raw: &original,
            signature: RefCell::new(None),
            options: &self.options,
            now: self.now,
            output: self,
            auto_color: self.options.use_color,
        };
        let mut out = Vec::new();
        context.expand(&mut out, format)?;
        let target = self.output_encoding.clone();
        if !same_encoding(b"UTF-8", &target) {
            let text = if is_utf8(&target) {
                Some(out.clone())
            } else {
                reencode_bytes(&out, b"UTF-8", &target)
            };
            if let Some(text) = text {
                let text = if is_utf8(&target) { out } else { text };
                out = text;
            }
        }
        Ok(out)
    }

}

struct FormatContext<'a, 'b> {
    oid: Oid,
    tree: Oid,
    parents: &'a [Oid],
    author: &'a Ident,
    committer: &'a Ident,
    encoding: Option<&'a [u8]>,
    message: &'a [u8],
    raw: &'a [u8],
    signature: RefCell<Option<std::result::Result<SignatureCheck, Error>>>,
    options: &'a OutputOptions,
    now: i64,
    output: &'a Output<'b>,
    auto_color: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flush {
    Right,
    Left,
    Both,
    LeftAndSteal,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Trunc {
    None,
    Left,
    Middle,
    Right,
}

impl FormatContext<'_, '_> {
    fn expand(&self, out: &mut Vec<u8>, format: &[u8]) -> Result<()> {
        let mut i = 0usize;
        let mut pending: Option<(i32, Flush, Trunc)> = None;
        while i < format.len() {
            if format[i] != b'%' {
                out.push(format[i]);
                i += 1;
                continue;
            }
            let mut placeholder = i + 1;
            if placeholder >= format.len() {
                out.push(b'%');
                break;
            }
            let mut magic = 0u8;
            if matches!(format[placeholder], b'-' | b'+' | b' ') {
                magic = format[placeholder];
                placeholder += 1;
                if placeholder >= format.len() {
                    out.push(b'%');
                    out.push(magic);
                    break;
                }
            }
            if format[placeholder] == b'%' {
                if magic == 0 {
                    out.push(b'%');
                } else {
                    out.push(b'%');
                    out.push(magic);
                }
                i = placeholder + 1;
                continue;
            }
            if matches!(format[placeholder], b'<' | b'>')
                && let Some((consumed, pad, flush, trunc)) = parse_padding(&format[placeholder..])
            {
                pending = Some((pad, flush, trunc));
                i = placeholder + consumed;
                continue;
            }
            let mut local = Vec::new();
            let (consumed, _) = self.format_item(&mut local, &format[placeholder..], &mut 0)?;
            if consumed == 0 {
                out.push(b'%');
                if magic != 0 {
                    out.push(magic);
                }
                out.push(format[placeholder]);
                i = placeholder + 1;
                continue;
            }
            let orig_len = out.len();
            if magic == b'-' && local.is_empty() {
                while out.last() == Some(&b'\n') {
                    out.pop();
                }
            } else if !local.is_empty() && magic == b'+' {
                out.push(b'\n');
            } else if !local.is_empty() && magic == b' ' {
                out.push(b' ');
            }
            if let Some((pad, flush, trunc)) = pending.take() {
                self.pad(out, &local, pad, flush, trunc);
            } else {
                let _ = orig_len;
                out.extend_from_slice(&local);
            }
            i = placeholder + consumed;
        }
        Ok(())
    }

    fn pad(&self, out: &mut Vec<u8>, local: &[u8], mut pad: i32, flush: Flush, trunc: Trunc) {
        if pad < 0 {
            let line_start = out.iter().rposition(|&byte| byte == b'\n').map_or(0, |at| at + 1);
            let occupied = display_width(&out[line_start..]);
            pad = -pad - occupied;
        }
        let mut local = local.to_vec();
        let len = display_width(&local);
        if len > pad {
            match trunc {
                Trunc::Left => replace_chars(&mut local, 0, len - (pad - 2), b".."),
                Trunc::Middle => replace_chars(&mut local, pad / 2 - 1, len - (pad - 2), b".."),
                Trunc::Right => replace_chars(&mut local, pad - 2, len - (pad - 2), b".."),
                Trunc::None => {}
            }
            out.extend_from_slice(&local);
        } else {
            let spaces = (pad - len).max(0) as usize;
            let (offset, after) = match flush {
                Flush::Left => (spaces, 0),
                Flush::Both => (spaces / 2, spaces - spaces / 2),
                Flush::LeftAndSteal => (spaces, 0),
                _ => (0, spaces),
            };
            for _ in 0..offset {
                out.push(b' ');
            }
            out.extend_from_slice(&local);
            for _ in 0..after {
                out.push(b' ');
            }
        }
    }

    fn format_item(&self, out: &mut Vec<u8>, placeholder: &[u8], _depth: &mut u8) -> Result<(usize, bool)> {
        if placeholder.is_empty() {
            return Ok((0, false));
        }
        if placeholder[0] == b'C' {
            if placeholder.starts_with(b"C(auto)") {
                return Ok((7, true));
            }
            if placeholder.get(1) == Some(&b'(') {
                let Some(end) = placeholder.iter().position(|&byte| byte == b')') else {
                    return Ok((0, false));
                };
                let content = &placeholder[2..end];
                let mut body = content;
                if let Some(rest) = content.strip_prefix(b"auto,") {
                    body = rest;
                    if !self.options.use_color {
                        return Ok((end + 1, true));
                    }
                } else if let Some(rest) = content.strip_prefix(b"always,") {
                    body = rest;
                } else if !self.options.use_color {
                    return Ok((end + 1, true));
                }
                if let Some(bytes) = color_bytes(body) {
                    out.extend_from_slice(&bytes);
                }
                return Ok((end + 1, true));
            }
            let rest = &placeholder[1..];
            let (name, color) = if rest.starts_with(b"red") {
                (3, Some(b"\x1b[31m".as_slice()))
            } else if rest.starts_with(b"green") {
                (5, Some(b"\x1b[32m".as_slice()))
            } else if rest.starts_with(b"blue") {
                (4, Some(b"\x1b[34m".as_slice()))
            } else if rest.starts_with(b"reset") {
                (5, Some(b"\x1b[m".as_slice()))
            } else {
                (0, None)
            };
            if let Some(color) = color {
                if self.options.use_color {
                    out.extend_from_slice(color);
                }
                return Ok((1 + name, true));
            }
            return Ok((0, false));
        }
        match placeholder[0] {
            b'x' => {
                if placeholder.len() >= 3
                    && let Some(value) = std::str::from_utf8(&placeholder[1..3])
                        .ok()
                        .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                {
                    out.push(value);
                    return Ok((3, true));
                }
                Ok((0, false))
            }
            b'n' => {
                out.push(b'\n');
                Ok((1, true))
            }
            b'H' => {
                self.maybe_auto_color(out);
                out.extend_from_slice(self.oid.to_string().as_bytes());
                self.maybe_auto_reset(out);
                Ok((1, true))
            }
            b'h' => {
                self.maybe_auto_color(out);
                out.extend_from_slice(&self.output.abbrev_oid(&self.oid, self.options.abbrev)?);
                self.maybe_auto_reset(out);
                Ok((1, true))
            }
            b'T' => {
                out.extend_from_slice(self.tree.to_string().as_bytes());
                Ok((1, true))
            }
            b't' => {
                out.extend_from_slice(&self.output.abbrev_oid(&self.tree, self.options.abbrev)?);
                Ok((1, true))
            }
            b'P' => {
                for (index, parent) in self.parents.iter().enumerate() {
                    if index > 0 {
                        out.push(b' ');
                    }
                    out.extend_from_slice(parent.to_string().as_bytes());
                }
                Ok((1, true))
            }
            b'p' => {
                for (index, parent) in self.parents.iter().enumerate() {
                    if index > 0 {
                        out.push(b' ');
                    }
                    out.extend_from_slice(&self.output.abbrev_oid(parent, self.options.abbrev)?);
                }
                Ok((1, true))
            }
            b's' => {
                out.extend_from_slice(&subject_of(self.message));
                Ok((1, true))
            }
            b'b' => {
                out.extend_from_slice(&body_of(self.message));
                Ok((1, true))
            }
            b'B' => {
                out.extend_from_slice(self.message);
                Ok((1, true))
            }
            b'e' => {
                if let Some(encoding) = self.encoding {
                    out.extend_from_slice(encoding);
                }
                Ok((1, true))
            }
            b'a' | b'c' => {
                let prefix = placeholder[0];
                if placeholder.len() < 2 {
                    return Ok((0, false));
                }
                let ident = if prefix == b'a' { self.author } else { self.committer };
                match placeholder[1] {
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
                    _ => return Ok((0, false)),
                }
                Ok((2, true))
            }
            b'G' => self.expand_signature(out, placeholder),
            b'm' => {
                let flags = self.output_commit_flags(self.oid);
                let mark = if flags & xgit_core::revwalk::BOUNDARY != 0 {
                    "-"
                } else if flags & xgit_core::revwalk::UNINTERESTING != 0 {
                    "^"
                } else if flags & xgit_core::revwalk::PATCHSAME != 0 {
                    "="
                } else if flags & xgit_core::revwalk::SYMMETRIC_LEFT != 0 {
                    "<"
                } else {
                    ">"
                };
                out.extend_from_slice(mark.as_bytes());
                Ok((1, true))
            }
            _ => Ok((0, false)),
        }
    }

    fn expand_signature(&self, out: &mut Vec<u8>, placeholder: &[u8]) -> Result<(usize, bool)> {
        let Some(&second) = placeholder.get(1) else {
            return Ok((0, false));
        };
        let check = self.signature_check()?;
        match second {
            b'G' => {
                if let Some(output) = &check.output {
                    out.extend_from_slice(output);
                }
            }
            b'?' => match check.result {
                b'G' => {
                    let grade = if matches!(check.trust_level, TrustLevel::Undefined | TrustLevel::Never)
                    {
                        b'U'
                    } else {
                        b'G'
                    };
                    out.push(grade);
                }
                b'B' | b'E' | b'N' | b'X' | b'Y' | b'R' => out.push(check.result),
                _ => {}
            },
            b'S' => {
                if let Some(signer) = &check.signer {
                    out.extend_from_slice(signer);
                }
            }
            b'K' => {
                if let Some(key) = &check.key {
                    out.extend_from_slice(key);
                }
            }
            b'F' => {
                if let Some(fingerprint) = &check.fingerprint {
                    out.extend_from_slice(fingerprint);
                }
            }
            b'P' => {
                if let Some(fingerprint) = &check.primary_key_fingerprint {
                    out.extend_from_slice(fingerprint);
                }
            }
            b'T' => out.extend_from_slice(check.trust_level.name().as_bytes()),
            _ => return Ok((0, false)),
        }
        Ok((2, true))
    }

    fn signature_check(&self) -> Result<SignatureCheck> {
        if let Some(computed) = self.signature.borrow().as_ref() {
            return match computed {
                Ok(check) => Ok(check.clone()),
                Err(error) => Err(error.clone()),
            };
        }
        let notices = Notices::default();
        let computed = gpg::check_commit_signature(
            self.raw,
            self.oid.kind(),
            &self.output.repository.config,
            self.output.environment,
            &notices,
        );
        let _ = notices.write_to(&mut io::stderr().lock());
        let outcome = match &computed {
            Ok(check) => Ok(check.clone()),
            Err(error) => Err(error.clone()),
        };
        *self.signature.borrow_mut() = Some(computed);
        outcome
    }

    fn maybe_auto_color(&self, out: &mut Vec<u8>) {
        if self.options.use_color && self.auto_color {
            out.extend_from_slice(b"\x1b[33m");
        }
    }

    fn maybe_auto_reset(&self, out: &mut Vec<u8>) {
        if self.options.use_color && self.auto_color {
            out.extend_from_slice(b"\x1b[m");
        }
    }

    fn output_commit_flags(&self, _oid: Oid) -> u32 {
        0
    }
}

fn color_bytes(body: &[u8]) -> Option<Vec<u8>> {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed == "reset" {
        return Some(b"\x1b[m".to_vec());
    }
    xgit_core::color::parse(trimmed.as_bytes())
}

fn parse_padding(placeholder: &[u8]) -> Option<(usize, i32, Flush, Trunc)> {
    let mut at = 0usize;
    let flush = match placeholder[at] {
        b'<' => {
            at += 1;
            Flush::Right
        }
        b'>' => {
            at += 1;
            if placeholder.get(at) == Some(&b'<') {
                at += 1;
                Flush::Both
            } else if placeholder.get(at) == Some(&b'>') {
                at += 1;
                Flush::LeftAndSteal
            } else {
                Flush::Left
            }
        }
        _ => return None,
    };
    let mut to_column = false;
    if placeholder.get(at) == Some(&b'|') {
        to_column = true;
        at += 1;
    }
    if placeholder.get(at) != Some(&b'(') {
        return None;
    }
    let start = at + 1;
    let end = placeholder[start..].iter().position(|&byte| byte == b',' || byte == b')')? + start;
    if end == start {
        return None;
    }
    let width_text = std::str::from_utf8(&placeholder[start..end]).ok()?;
    let mut width: i32 = width_text.parse().ok()?;
    if width == 0 {
        return None;
    }
    if width < 0 {
        if to_column {
            width += 80;
        }
        if width < 0 {
            return None;
        }
    }
    let padding = if to_column { -width } else { width };
    let mut trunc = Trunc::None;
    let mut end_at = end;
    if placeholder.get(end) == Some(&b',') {
        let tstart = end + 1;
        let tend = placeholder[tstart..].iter().position(|&byte| byte == b')')? + tstart;
        match &placeholder[tstart..tend] {
            b"trunc" => trunc = Trunc::Right,
            b"ltrunc" => trunc = Trunc::Left,
            b"mtrunc" => trunc = Trunc::Middle,
            _ => return None,
        }
        end_at = tend;
    }
    if placeholder.get(end_at) != Some(&b')') {
        return None;
    }
    Some((end_at + 1, padding, flush, trunc))
}

fn display_width(bytes: &[u8]) -> i32 {
    let mut width = 0i32;
    let mut at = 0usize;
    while at < bytes.len() {
        let byte = bytes[at];
        if byte < 0x80 {
            width += 1;
            at += 1;
        } else if byte & 0xe0 == 0xc0 && at + 1 < bytes.len() && bytes[at + 1] & 0xc0 == 0x80 {
            width += 1;
            at += 2;
        } else if byte & 0xf0 == 0xe0
            && at + 2 < bytes.len()
            && bytes[at + 1] & 0xc0 == 0x80
            && bytes[at + 2] & 0xc0 == 0x80
        {
            width += 1;
            at += 3;
        } else if byte & 0xf8 == 0xf0
            && at + 3 < bytes.len()
            && bytes[at + 1] & 0xc0 == 0x80
            && bytes[at + 2] & 0xc0 == 0x80
            && bytes[at + 3] & 0xc0 == 0x80
        {
            width += 1;
            at += 4;
        } else {
            width += 1;
            at += 1;
        }
    }
    width
}

fn char_boundaries(bytes: &[u8]) -> Vec<usize> {
    let mut positions = vec![0usize];
    let mut at = 0usize;
    while at < bytes.len() {
        let byte = bytes[at];
        let step = if byte < 0x80 {
            1
        } else if byte & 0xe0 == 0xc0 && at + 1 < bytes.len() && bytes[at + 1] & 0xc0 == 0x80 {
            2
        } else if byte & 0xf0 == 0xe0
            && at + 2 < bytes.len()
            && bytes[at + 1] & 0xc0 == 0x80
            && bytes[at + 2] & 0xc0 == 0x80
        {
            3
        } else if byte & 0xf8 == 0xf0
            && at + 3 < bytes.len()
            && bytes[at + 1] & 0xc0 == 0x80
            && bytes[at + 2] & 0xc0 == 0x80
            && bytes[at + 3] & 0xc0 == 0x80
        {
            4
        } else {
            1
        };
        at += step;
        positions.push(at);
    }
    positions
}

fn replace_chars(bytes: &mut Vec<u8>, start_column: i32, count: i32, replacement: &[u8]) {
    let boundaries = char_boundaries(bytes);
    let total = boundaries.len() - 1;
    let start_col = start_column.max(0) as usize;
    let start = boundaries[start_col.min(total)];
    let end_col = (start_col as i32 + count.max(0)) as usize;
    let end = boundaries[end_col.min(total)];
    bytes.splice(start..end, replacement.iter().copied());
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(2).position(|pair| pair == b"\n\n")
}

fn commit_message(raw: &[u8]) -> &[u8] {
    match find_header_end(raw) {
        Some(at) => &raw[at + 2..],
        None => b"",
    }
}

fn header_value(raw: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    let end = find_header_end(raw).unwrap_or(raw.len());
    let headers = &raw[..end];
    for line in headers.split(|&byte| byte == b'\n') {
        if let Some(value) = line.strip_prefix(key) {
            return Some(value.to_vec());
        }
    }
    None
}

fn is_utf8(name: &[u8]) -> bool {
    let lower: Vec<u8> = name.iter().map(|byte| byte.to_ascii_lowercase()).collect();
    let normalized: Vec<u8> = lower.into_iter().filter(|&byte| byte != b'-' && byte != b'_').collect();
    normalized == b"utf8"
}

fn same_encoding(a: &[u8], b: &[u8]) -> bool {
    if is_utf8(a) && is_utf8(b) {
        return true;
    }
    let al: Vec<u8> = a.iter().map(|byte| byte.to_ascii_lowercase()).collect();
    let bl: Vec<u8> = b.iter().map(|byte| byte.to_ascii_lowercase()).collect();
    al == bl
}

fn reencode_bytes(data: &[u8], from: &[u8], to: &[u8]) -> Option<Vec<u8>> {
    let mut converter = Iconv::open(from, to).or_else(|| {
        let official = |name: &[u8]| -> Vec<u8> {
            let mut text = String::from_utf8_lossy(name).to_uppercase();
            if text.starts_with("ISO") && !text.starts_with("ISO-") {
                text.insert(3, '-');
            }
            text.into_bytes()
        };
        Iconv::open(&official(from), &official(to))
    })?;
    converter.convert(data)
}

fn reencode_commit_raw(raw: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let converted = if same_encoding(from, to) {
        raw.to_vec()
    } else {
        reencode_bytes(raw, from, to).unwrap_or_else(|| raw.to_vec())
    };
    replace_encoding_header(converted, to)
}

fn replace_encoding_header(raw: Vec<u8>, output: &[u8]) -> Vec<u8> {
    let Some(end) = find_header_end(&raw) else {
        return raw;
    };
    let headers = &raw[..end];
    let mut offset = 0usize;
    for line in headers.split_inclusive(|&byte| byte == b'\n') {
        if line.starts_with(b"encoding ") {
            let skip_newline = usize::from(!line.ends_with(b"\n"));
            let rest = raw.get(offset + line.len() + skip_newline..).unwrap_or_default();
            let mut out = raw[..offset].to_vec();
            if !is_utf8(output) {
                out.extend_from_slice(b"encoding ");
                out.extend_from_slice(output);
                out.push(b'\n');
            }
            out.extend_from_slice(rest);
            return out;
        }
        offset += line.len();
    }
    raw
}

fn trace_write(environment: &Environment, message: &[u8]) {
    let Some(value) = environment.get("GIT_TRACE") else { return };
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes == b"0" || bytes == b"false" || bytes == b"no" {
        return;
    }
    if matches!(bytes, b"1" | b"2" | b"true" | b"yes") {
        let _ = io::stderr().lock().write_all(message);
        return;
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(value) {
        let _ = file.write_all(message);
    }
}

fn url_encode_filter(raw: &[u8]) -> Vec<u8> {
    const RESERVED: &[u8] = b"~`!@#$^&*()[]{}\\;'\",<>?";
    let mut out = Vec::new();
    for &byte in raw {
        let allowed = byte > b' ' && byte != b'%' && byte != b'+' && !RESERVED.contains(&byte);
        if allowed {
            out.push(byte);
        } else {
            out.extend_from_slice(format!("%{byte:02x}").as_bytes());
        }
    }
    out
}

fn prettify_refname(name: &[u8]) -> Vec<u8> {
    for prefix in [b"refs/heads/".as_slice(), b"refs/tags/", b"refs/remotes/"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            return rest.to_vec();
        }
    }
    name.to_vec()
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

fn is_blank(line: &[u8]) -> bool {
    line.iter().all(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c))
}

fn skip_blank_lines(message: &[u8]) -> usize {
    let mut at = 0usize;
    while at < message.len() {
        let end = message[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(message.len(), |offset| at + offset);
        let line = &message[at..end];
        if !is_blank(line) {
            break;
        }
        at = (end + 1).min(message.len());
    }
    at
}

fn subject_end(message: &[u8], start: usize) -> (usize, Vec<u8>) {
    let mut at = start;
    let mut out = Vec::new();
    let mut first = true;
    while at < message.len() {
        let end = message[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(message.len(), |offset| at + offset);
        let line = &message[at..end];
        if is_blank(line) {
            break;
        }
        let trimmed = trim_line_end(line);
        if !first {
            out.push(b' ');
        }
        out.extend_from_slice(trimmed);
        first = false;
        at = (end + 1).min(message.len());
    }
    (at, out)
}

fn trim_line_end(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && matches!(line[end - 1], b' ' | b'\t' | b'\r' | 0x0b | 0x0c) {
        end -= 1;
    }
    &line[..end]
}

fn subject_of(message: &[u8]) -> Vec<u8> {
    let start = skip_blank_lines(message);
    subject_end(message, start).1
}

fn body_of(message: &[u8]) -> Vec<u8> {
    let start = skip_blank_lines(message);
    let (after_subject, _) = subject_end(message, start);
    let body_start = skip_blank_lines(&message[after_subject..]) + after_subject;
    message.get(body_start..).unwrap_or_default().to_vec()
}

struct Sink<'o, 'a> {
    output: &'o mut Output<'a>,
}

impl TraversalSink for Sink<'_, '_> {
    fn show_commit(&mut self, commit: &RevCommit) -> Result<()> {
        if !commit.present {
            match self.output.options.missing_action {
                MissingAction::AllowAny => return Ok(()),
                MissingAction::AllowPromisor => {
                    if !self.output.is_promised(&commit.oid)? {
                        return Err(fatal(format!(
                            "unexpected missing commit object '{}'",
                            commit.oid
                        )));
                    }
                    return Ok(());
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
        let message = [b"Skipping contents of tree ".as_slice(), path, b"...\n"].concat();
        trace_write(self.output.environment, &message);
        Ok(())
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if matches!(arguments, [word] if word == "-h" || word == "--help-all") {
        let text = format!("usage: {REV_LIST_USAGE}\n");
        context.out.write_all(text.as_bytes()).map_err(|error| write_error(&error))?;
        return Ok(0);
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let Context { environment, out, .. } = context;
    let environment: &Environment = environment;
    let out: &mut dyn Write = &mut **out;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, &directory, &refs)?;
    let raw_args: Vec<Vec<u8>> = arguments.iter().map(|arg| arg.as_bytes().to_vec()).collect();
    let no_lazy_fetch = raw_args.iter().any(|arg| {
        arg == b"--exclude-promisor-objects"
            || arg.strip_prefix(b"--missing=").is_some_and(|value| value != b"error")
    });
    let mut connectivity_mode = ConnectivityCheckMode::Full;
    let mut connectivity_check = false;
    for arg in &raw_args {
        if let Some(value) = arg.strip_prefix(b"--connectivity-check=") {
            connectivity_check = true;
            connectivity_mode = ConnectivityCheckMode::parse(value).ok_or_else(|| {
                fatal(format!(
                    "unknown --connectivity-check mode '{}'",
                    String::from_utf8_lossy(value)
                ))
            })?;
        }
    }
    let odb = if no_lazy_fetch { odb.without_lazy_fetch() } else { odb };
    let odb = if connectivity_check { odb.without_replacements() } else { odb };
    let config: &Config = &repository.config;
    let mut revision = Revision::new(&odb, &repository, environment, &directory, &refs, config);
    let mut options = OutputOptions::default();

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
            if let Some(true) = handle_pseudo(
                &mut revision,
                &argv,
                &mut i,
                &mut flags,
                &mut options,
                &arg,
            )? {
                i += 1;
                continue;
            }
            if arg == b"--stdin" {
                if read_from_stdin {
                    return Err(fatal("--stdin given twice?"));
                }
                read_from_stdin = true;
                let mut bytes = Vec::new();
                io::stdin().read_to_end(&mut bytes).map_err(|error| Error::io("cannot read", std::path::Path::new("<stdin>"), &error))?;
                let lines = xgit_core::revwalk::stdin_lines(&bytes);
                let mut local_flags: u32 = 0;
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
                                return Err(Error::Fatal(
                                    [b"invalid option '".as_slice(), line, b"' in --stdin mode"]
                                        .concat(),
                                ))
                            }
                        }
                    }
                    if revision.walk_reflogs() {
                        revision.add_reflog_argument(line, false)?;
                    } else if !revision.add_revision_arg(line, local_flags)? {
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
        if revision.walk_reflogs() {
            revision.add_reflog_argument(&arg, false)?;
            i += 1;
            continue;
        }
        if !revision.add_revision_arg(&arg, flags)? {
            if seen_dashdash || arg.starts_with(b"^") {
                return Err(fatal([b"bad revision '".as_slice(), &arg, b"'"].concat()));
            }
            if arg.starts_with(b"-") {
                return Err(crate::options::option_must_precede(&arg));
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
            revision.options_mut().show_decorations = true;
            options.show_decorations = true;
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
            options.test_bitmap = true;
            continue;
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

    let legacy = {
        let opts = revision.options();
        let objects = opts.tag_objects || opts.tree_objects || opts.blob_objects;
        !revision.rev_input_given() && !revision.has_pending() && !read_from_stdin && !objects
    };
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
        Pathspec::parse(&parse_options, Magic::NONE, &path_refs)?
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
    if options.test_bitmap {
        return run_test_bitmap(&odb, &repository, &revision, &refs);
    }
    options.bitmap_traversal = options.use_bitmap_index
        && options.commit_format == CommitFormat::Unspecified
        && !options.verbose_header
        && !options.graph
        && !options.print_parents_flag
        && !options.show_children_flag
        && !options.show_timestamp
        && !options.show_decorations
        && options.header_prefix.is_none()
        && !revision.options().left_right
        && !revision.options().cherry_pick
        && !revision.options().cherry_mark
        && revision.options().max_count < 0
        && !has_paths
        && bitmap_filter_compatible(revision.options().filter.as_ref())
        && bitmap_index_usable(&odb, &repository.config)?;
    let mut bitmap_region: Option<&'static str> = None;
    let mut bitmap_for_walk = None;
    if options.bitmap_traversal {
        let pending = revision.pending_oids();
        let has_haves = pending
            .iter()
            .any(|oid| revision.flags_of(oid) & UNINTERESTING != 0);
        // Upstream tries the bitmap once each for `--count`, `--disk-usage`, and the
        // traversal, so a broken bitmap reports its diagnostics once per attempted walk.
        let attempts = 1 + usize::from(options.count) + usize::from(options.show_disk_usage);
        let mut bitmap = None;
        for _ in 0..attempts {
            bitmap = xgit_core::bitmap::open_bitmap(&odb, &repository)?;
            if bitmap.is_some() {
                break;
            }
        }
        if bitmap.is_none() {
            let _ = odb.notices().write_to(&mut io::stderr().lock());
            options.bitmap_traversal = false;
        } else if has_haves {
            bitmap_region = Some(if xgit_core::bitmap::boundary_traversal(environment, &repository.config)? {
                "haves/boundary"
            } else {
                "haves/classic"
            });
        }
        bitmap_for_walk = bitmap;
    }
    if let Some(bitmap) = &bitmap_for_walk {
        let pending: Vec<(Oid, bool)> = revision
            .pending_oids()
            .into_iter()
            .map(|oid| {
                let uninteresting = revision.flags_of(&oid) & UNINTERESTING != 0;
                (oid, uninteresting)
            })
            .collect();
        let boundary = xgit_core::bitmap::boundary_traversal(environment, &repository.config)?;
        if let Some(counters) =
            xgit_core::bitmap::bitmap_walk_counters(&odb, bitmap, &pending, boundary)?
        {
            counters.trace(&repository);
        }
    }

    revision.prepare()?;
    if connectivity_check {
        match connectivity::verify_incremental_revision(
            &repository,
            &odb,
            &mut revision,
            connectivity_mode,
        ) {
            Ok(Some(true)) => {
                while revision.next_commit()?.is_some() {}
            }
            Ok(Some(false)) => {
                let _ = odb.notices().write_to(&mut io::stderr().lock());
                return Err(fatal("connectivity check failed"));
            }
            Ok(None) => {}
            Err(error) => {
                let _ = odb.notices().write_to(&mut io::stderr().lock());
                return Err(error);
            }
        }
    }
    if options.filter_provided_objects {
        revision.mark_provided_not_user_given();
    }
    if opts_display_notes(&revision) {
        return Err(fatal("rev-list does not support display of notes"));
    }

    let missing_from_prepare = revision.missing_commits().to_vec();
    let output_encoding = match &options.encoding {
        Some(encoding) => encoding.clone(),
        None => {
            if let Some(value) = repository.config.string("i18n.logoutputencoding")? {
                value.to_vec()
            } else if let Some(value) = repository.config.string("i18n.commitencoding")? {
                value.to_vec()
            } else {
                b"UTF-8".to_vec()
            }
        }
    };
    let mut output = Output {
        odb: &odb,
        repository: &repository,
        environment,
        out,
        options,
        missing: MissingMap::new(),
        disk_usage_total: 0,
        count_left: 0,
        count_right: 0,
        count_same: 0,
        now: date::now(environment),
        output_encoding,
        decorations: None,
        bitmap_lines: Vec::new(),
        promised: None,
    };
    if output.options.missing_action.collects() {
        for oid in missing_from_prepare {
            output.missing.add(oid, None, None);
        }
    }
    if output.options.verify_objects {
        let pending: Vec<(Oid, Vec<u8>)> = revision
            .object_pending()
            .iter()
            .map(|entry| (entry.oid, entry.name.clone()))
            .collect();
        for (oid, name) in pending {
            output.verify_referenced_object(&oid, &name)?;
        }
    }
    if revision.options().tree_objects {
        let mut sink = Sink { output: &mut output };
        list_objects::mark_edges_uninteresting(&mut revision, &mut sink)?;
    }
    if let Some(mode) = output.options.bisect_mode {
        let find_all = mode == BisectMode::All;
        let first_parent = revision.options().first_parent_only;
        let outcome = revision.find_bisection(find_all, first_parent)?;
        if mode == BisectMode::Vars {
            if outcome.entries.is_empty() {
                let _ = refs.notices().write_to(&mut io::stderr().lock());
                return Ok(1);
            }
            let reaches = outcome.reaches;
            let all = outcome.all;
            let mut cnt = all - reaches;
            if cnt < reaches {
                cnt = reaches;
            }
            let oid = outcome.entries[0].oid;
            let mut text = format!("bisect_rev='{oid}'\n");
            text.push_str(&format!("bisect_nr={}\n", cnt - 1));
            text.push_str(&format!("bisect_good={}\n", all - reaches - 1));
            text.push_str(&format!("bisect_bad={}\n", reaches - 1));
            text.push_str(&format!("bisect_all={all}\n"));
            text.push_str(&format!(
                "bisect_steps={}\n",
                xgit_core::bisect::estimate_bisect_steps(all)
            ));
            output.write(text.as_bytes())?;
            let _ = refs.notices().write_to(&mut io::stderr().lock());
            return Ok(0);
        }
    }
    let print_omitted = output.options.print_omitted;
    let repository_id = xgit_core::trace2::RepositoryId::of(&repository);
    if let Some(label) = bitmap_region {
        xgit_core::trace2::region_enter(&xgit_core::trace2::Region::new(
            "pack-bitmap",
            label,
            Some(repository_id),
        ));
    }
    let traversal = {
        let mut sink = Sink { output: &mut output };
        list_objects::traverse_commit_list_filtered(
            &mut revision,
            &mut sink,
            print_omitted,
        )
    };
    if let Some(label) = bitmap_region {
        xgit_core::trace2::region_leave(&xgit_core::trace2::Region::new(
            "pack-bitmap",
            label,
            Some(repository_id),
        ));
    }
    let omitted = traversal?;
    if output.options.bitmap_traversal {
        let line_term = output.options.line_term;
        let mut lines = std::mem::take(&mut output.bitmap_lines);
        lines.sort_by(|a, b| {
            let rank = |kind: ObjectKind| match kind {
                ObjectKind::Commit => 0,
                ObjectKind::Tree => 1,
                ObjectKind::Blob => 2,
                ObjectKind::Tag => 3,
            };
            rank(a.0).cmp(&rank(b.0)).then_with(|| a.1.to_string().cmp(&b.1.to_string()))
        });
        for (_, oid) in lines {
            output.write_oid(&oid)?;
            output.write(&[line_term])?;
        }
    }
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
    if bytes > (1 << 30) {
        let value = bytes >> 30;
        let hundredths = (bytes & ((1 << 30) - 1)) / 10_737_419;
        format!("{value}.{hundredths:02} GiB")
    } else if bytes > (1 << 20) {
        let x = bytes + 5243;
        let value = x >> 20;
        let hundredths = ((x & ((1 << 20) - 1)) * 100) >> 20;
        format!("{value}.{hundredths:02} MiB")
    } else if bytes > (1 << 10) {
        let x = bytes + 5;
        let value = x >> 10;
        let hundredths = ((x & ((1 << 10) - 1)) * 100) >> 10;
        format!("{value}.{hundredths:02} KiB")
    } else {
        let unit = if bytes == 1 { "byte" } else { "bytes" };
        format!("{bytes} {unit}")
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
    let mut quoted = Vec::new();
    xgit_core::quote::quote_c_style(path, true, &mut quoted);
    if path.contains(&b' ') && quoted.first() != Some(&b'"') {
        out.push(b'"');
        out.extend_from_slice(&quoted);
        out.push(b'"');
    } else {
        out.extend_from_slice(&quoted);
    }
}

fn run_test_bitmap(
    odb: &Odb,
    repository: &xgit_core::repository::Repository,
    revision: &Revision<'_>,
    refs: &Refs,
) -> Result<u8> {
    let pending = revision.pending_oids();
    if pending.len() != 1 {
        return Err(fatal("you must specify exactly one commit to test"));
    }
    let mut commit = pending[0];
    loop {
        match odb.info(&commit) {
            Ok(Some(info)) if info.kind == ObjectKind::Commit => break,
            Ok(Some(info)) if info.kind == ObjectKind::Tag => {
                match odb.peel_tags(&commit) {
                    Ok(Some((peeled, object))) if object.kind == ObjectKind::Commit => {
                        commit = peeled;
                    }
                    Ok(_) => return Err(fatal(format!("commit '{commit}' doesn't have an indexed bitmap"))),
                    Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
                    Err(ReadError::Failed(error)) => return Err(error),
                }
            }
            Ok(_) => return Err(fatal(format!("commit '{commit}' doesn't have an indexed bitmap"))),
            Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => return Err(error),
        }
    }
    let Some(bitmap) = xgit_core::bitmap::open_bitmap(odb, repository)? else {
        let mut err = io::stderr().lock();
        let _ = refs.notices().write_to(&mut err);
        return Err(fatal("failed to load bitmap indexes"));
    };
    let summary = xgit_core::bitmap::test_bitmap_walk(&bitmap, odb, commit)?;
    let mut err = io::stderr().lock();
    let loaded = if summary.table_lookup { "" } else { " loaded" };
    writeln!(
        err,
        "Bitmap v{} test ({} entries{}, {} total)",
        summary.version, summary.entry_count, loaded, summary.total_entries
    )
    .map_err(|error| write_error(&error))?;
    writeln!(
        err,
        "Found bitmap for '{}'. {} bits / {:08x} checksum",
        summary.commit, summary.bit_size, summary.checksum
    )
    .map_err(|error| write_error(&error))?;
    if let Some(checksum) = summary.located_midx {
        writeln!(err, "Located via MIDX '{checksum}'.").map_err(|error| write_error(&error))?;
    } else if let Some(path) = &summary.located_pack {
        writeln!(err, "Located via pack '{}'.", path.display()).map_err(|error| write_error(&error))?;
    }
    writeln!(err, "OK!").map_err(|error| write_error(&error))?;
    let _ = refs.notices().write_to(&mut err);
    Ok(0)
}

fn bitmap_filter_compatible(filter: Option<&xgit_core::list_objects::FilterOptions>) -> bool {
    let Some(filter) = filter else { return true };
    fn compatible(filter: &xgit_core::list_objects::FilterOptions) -> bool {
        use xgit_core::list_objects::FilterOptions;
        match filter {
            FilterOptions::BlobNone | FilterOptions::BlobLimit(_) | FilterOptions::ObjectType(_) => true,
            FilterOptions::TreeDepth(depth) => *depth == 0,
            FilterOptions::Combine(list) => list.iter().all(compatible),
            FilterOptions::SparseOid(_) => false,
        }
    }
    compatible(filter)
}

fn bitmap_index_usable(odb: &Odb, config: &Config) -> Result<bool> {
    let mut pack_bitmap = false;
    let mut midx_bitmap = false;
    let mut dirs = vec![odb.directory().0.to_path_buf()];
    dirs.extend(odb.alternates());
    for objects in dirs {
        let pack = objects.join("pack");
        let Ok(entries) = std::fs::read_dir(&pack) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let bytes = name.as_encoded_bytes();
            if !bytes.ends_with(b".bitmap") {
                continue;
            }
            if bytes.starts_with(b"multi-pack-index-") {
                midx_bitmap = true;
            } else {
                pack_bitmap = true;
            }
        }
    }
    if pack_bitmap {
        return Ok(true);
    }
    if !midx_bitmap {
        return Ok(false);
    }
    if !config.flag("core.multipackindex")?.unwrap_or(true) {
        return Ok(false);
    }
    match odb.midx_revindex_state() {
        Some(RevindexState::Usable) => Ok(true),
        Some(RevindexState::WrongSize) => {
            odb.notices().error("multi-pack-index reverse-index chunk is the wrong size");
            odb.notices().warning("multi-pack bitmap is missing required reverse index");
            Ok(false)
        }
        Some(RevindexState::Missing) => {
            odb.notices().warning("multi-pack bitmap is missing required reverse index");
            Ok(false)
        }
        None => Ok(false),
    }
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
    if arg == b"--bisect" {
        revision.add_bisect_refs(*flags)?;
        if options.bisect_mode.is_none() {
            options.bisect_mode = Some(BisectMode::One);
        }
        return Ok(Some(true));
    }
    if arg == b"--reflog" {
        revision.add_reflogs_to_pending(*flags)?;
        return Ok(Some(true));
    }
    if arg == b"--indexed-objects" {
        revision.add_indexed_objects(*flags)?;
        return Ok(Some(true));
    }
    if arg == b"--alternate-refs" {
        revision.add_alternate_refs(*flags)?;
        return Ok(Some(true));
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
        let had = revision.options().filter.is_some();
        if had {
            if !options.filter_root_is_combine {
                let first = options.filter_specs.first().cloned().unwrap_or_default();
                let encoded = url_encode_filter(&first);
                let message = [b"Add to combine filter-spec: ".as_slice(), &encoded, b"\n"].concat();
                trace_write(revision.environment(), &message);
                options.filter_root_is_combine = true;
            }
            let encoded = url_encode_filter(value);
            let message = [b"Add to combine filter-spec: ".as_slice(), &encoded, b"\n"].concat();
            trace_write(revision.environment(), &message);
        } else {
            options.filter_root_is_combine = value.starts_with(b"combine:");
            options.filter_specs.push(value.to_vec());
        }
        let options_mut = revision.options_mut();
        let mut existing = options_mut.filter.take();
        xgit_core::list_filter::parse_filter(&mut existing, value)?;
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
    if arg == b"-g" || arg == b"--walk-reflogs" {
        revision.start_reflog_walk();
        return Ok(true);
    }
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
    if let Some(rest) = arg.strip_prefix(b"-")
        && !rest.is_empty()
        && rest[0].is_ascii_digit()
    {
        revision.options_mut().max_count = parse_count(rest)?;
        revision.options_mut().no_walk = false;
        return Ok(true);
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
    if arg == b"--no-kept-objects" {
        let options_mut = revision.options_mut();
        options_mut.no_kept_objects = true;
        options_mut.keep_pack_cache_flags |= KEPT_PACK_IN_CORE | KEPT_PACK_ON_DISK;
        return Ok(true);
    }
    if let Some(mode) = arg.strip_prefix(b"--no-kept-objects=") {
        let options_mut = revision.options_mut();
        options_mut.no_kept_objects = true;
        if mode == b"in-core" {
            options_mut.keep_pack_cache_flags |= KEPT_PACK_IN_CORE;
        }
        if mode == b"on-disk" {
            options_mut.keep_pack_cache_flags |= KEPT_PACK_ON_DISK;
        }
        return Ok(true);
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
    if let Some(value) = long_value(argv, i, "encoding", arg)? {
        options.encoding = Some(if value == b"none" { Vec::new() } else { value });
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
