//! `git ls-files`: list information about files in the index and the worktree.
//!
//! Ported from upstream Git `builtin/ls-files.c`, with the tree overlay of `read-cache.c` and
//! directory traversal in `xgit_core::dir`.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config::Config;
use xgit_core::convert::{Converter, Precompose, cached_convert_stats_ascii, worktree_convert_stats_ascii};
use xgit_core::dir::{Dir, DirEntry, Flags, index_name_is_other};
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::ignore::Dtype;
use xgit_core::index::{Entry, FullIndex, Index, Stage, Worktree, expand_index};
use xgit_core::number;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{self, Answer, ObjectNames};
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::path::relative_path;
use xgit_core::attributes::Sources;
use xgit_core::pathspec::{AttrLookup, Global, Magic, Match, ParseFlags, ParseOptions, Pathspec};
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::submodule;
use xgit_core::tree::{self, Mode, Visit};
use xgit_core::{Error, Result};

use crate::context::{Context, write_error};
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    LineTerminator,
    ShowTag,
    ShowValidBit,
    ShowFsmonitorBit,
    Cached,
    Deleted,
    Modified,
    Others,
    Ignored,
    Stage,
    Killed,
    Directory,
    Eol,
    EmptyDirectory,
    Unmerged,
    ResolveUndo,
    Exclude,
    ExcludeFrom,
    ExcludePerDirectory,
    ExcludeStandard,
    FullName,
    RecurseSubmodules,
    ErrorUnmatch,
    WithTree,
    Abbrev,
    Debug,
    Deduplicate,
    Sparse,
    Format,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git ls-files [<options>] [<file>...]"],
    options: &[
        Opt::new(Id::LineTerminator, "z", "", "separate paths with the NUL character"),
        Opt::new(Id::ShowTag, "t", "", "identify the file status with tags"),
        Opt::new(Id::ShowValidBit, "v", "", "use lowercase letters for 'assume unchanged' files"),
        Opt::new(Id::ShowFsmonitorBit, "f", "", "use lowercase letters for 'fsmonitor clean' files"),
        Opt::new(Id::Cached, "c", "cached", "show cached files in the output (default)"),
        Opt::new(Id::Deleted, "d", "deleted", "show deleted files in the output"),
        Opt::new(Id::Modified, "m", "modified", "show modified files in the output"),
        Opt::new(Id::Others, "o", "others", "show other files in the output"),
        Opt::new(Id::Ignored, "i", "ignored", "show ignored files in the output"),
        Opt::new(Id::Stage, "s", "stage", "show staged contents' object name in the output"),
        Opt::new(Id::Killed, "k", "killed", "show files on the filesystem that need to be removed"),
        Opt::new(Id::Directory, "", "directory", "show 'other' directories' names only"),
        Opt::new(Id::Eol, "", "eol", "show line endings of files"),
        Opt::new(Id::EmptyDirectory, "", "empty-directory", "don't show empty directories"),
        Opt::new(Id::Unmerged, "u", "unmerged", "show unmerged files in the output"),
        Opt::new(Id::ResolveUndo, "", "resolve-undo", "show resolve-undo information"),
        Opt::new(Id::Exclude, "x", "exclude", "skip files matching pattern")
            .takes("pattern")
            .no_negation(),
        Opt::new(Id::ExcludeFrom, "X", "exclude-from", "read exclude patterns from <file>")
            .takes("file")
            .no_negation(),
        Opt::new(
            Id::ExcludePerDirectory,
            "",
            "exclude-per-directory",
            "read additional per-directory exclude patterns in <file>",
        )
        .takes("file"),
        Opt::new(Id::ExcludeStandard, "", "exclude-standard", "add the standard git exclusions")
            .no_negation(),
        Opt::new(Id::FullName, "", "full-name", "make the output relative to the project top directory")
            .no_negation(),
        Opt::new(Id::RecurseSubmodules, "", "recurse-submodules", "recurse through submodules"),
        Opt::new(
            Id::ErrorUnmatch,
            "",
            "error-unmatch",
            "report an error if any <file> matches no selected path",
        ),
        Opt::new(
            Id::WithTree,
            "",
            "with-tree",
            "pretend that paths removed since <tree-ish> are still present",
        )
        .takes("tree-ish"),
        Opt::new(Id::Abbrev, "", "abbrev", "use <n> digits to display object names").may_take("n"),
        Opt::new(Id::Debug, "", "debug", "show debugging data"),
        Opt::new(Id::Deduplicate, "", "deduplicate", "suppress duplicate entries"),
        Opt::new(Id::Sparse, "", "sparse", "show sparse directories in the presence of a sparse index"),
        Opt::new(Id::Format, "", "format", "format to use for the output").takes("format").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Debug)]
enum ExcludeAction {
    Pattern(Vec<u8>),
    File(Vec<u8>),
    Standard,
    PerDirectory(Option<Vec<u8>>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AbbrevChoice {
    /// No `--abbrev`: full object names, as upstream's zero.
    Full,
    /// `--abbrev` with no value: `core.abbrev`.
    ConfigDefault,
    Numeric(i64),
}

#[derive(Clone)]
struct Options {
    line_terminator: u8,
    show_tag: bool,
    show_valid_bit: bool,
    show_fsmonitor_bit: bool,
    show_cached: bool,
    show_deleted: bool,
    show_modified: bool,
    show_others: bool,
    show_ignored: bool,
    show_stage: bool,
    show_killed: bool,
    show_other_directories: bool,
    show_eol: bool,
    hide_empty_directories: bool,
    show_unmerged: bool,
    show_resolve_undo: bool,
    show_full_name: bool,
    recurse_submodules: bool,
    error_unmatch: bool,
    with_tree: Option<Vec<u8>>,
    abbrev: AbbrevChoice,
    debug_mode: bool,
    skipping_duplicates: bool,
    show_sparse_dirs: bool,
    format: Option<Vec<u8>>,
    exclude_actions: Vec<ExcludeAction>,
    exc_given: bool,
}

impl Options {
    fn fold(events: &[Event<Id>]) -> Result<Self> {
        let mut options = Self {
            line_terminator: b'\n',
            show_tag: false,
            show_valid_bit: false,
            show_fsmonitor_bit: false,
            show_cached: false,
            show_deleted: false,
            show_modified: false,
            show_others: false,
            show_ignored: false,
            show_stage: false,
            show_killed: false,
            show_other_directories: false,
            show_eol: false,
            hide_empty_directories: false,
            show_unmerged: false,
            show_resolve_undo: false,
            show_full_name: false,
            recurse_submodules: false,
            error_unmatch: false,
            with_tree: None,
            abbrev: AbbrevChoice::Full,
            debug_mode: false,
            skipping_duplicates: false,
            show_sparse_dirs: false,
            format: None,
            exclude_actions: Vec::new(),
            exc_given: false,
        };
        for event in events {
            let on = !event.negated;
            let value = || event.value.as_ref().map(|value| value.as_bytes().to_vec());
            match event.id {
                Id::LineTerminator => options.line_terminator = 0,
                Id::ShowTag => options.show_tag = on,
                Id::ShowValidBit => options.show_valid_bit = on,
                Id::ShowFsmonitorBit => options.show_fsmonitor_bit = on,
                Id::Cached => options.show_cached = on,
                Id::Deleted => options.show_deleted = on,
                Id::Modified => options.show_modified = on,
                Id::Others => options.show_others = on,
                Id::Ignored => options.show_ignored = on,
                Id::Stage => options.show_stage = on,
                Id::Killed => options.show_killed = on,
                Id::Directory => options.show_other_directories = on,
                Id::Eol => options.show_eol = on,
                Id::EmptyDirectory => options.hide_empty_directories = event.negated,
                Id::Unmerged => options.show_unmerged = on,
                Id::ResolveUndo => options.show_resolve_undo = on,
                Id::Exclude => {
                    options.exc_given = true;
                    options.exclude_actions.push(ExcludeAction::Pattern(value().unwrap_or_default()));
                }
                Id::ExcludeFrom => {
                    options.exc_given = true;
                    options.exclude_actions.push(ExcludeAction::File(value().unwrap_or_default()));
                }
                Id::ExcludePerDirectory => {
                    let name = if event.negated { None } else { value() };
                    options.exclude_actions.push(ExcludeAction::PerDirectory(name));
                }
                Id::ExcludeStandard => {
                    options.exc_given = true;
                    options.exclude_actions.push(ExcludeAction::Standard);
                }
                Id::FullName => options.show_full_name = on,
                Id::RecurseSubmodules => options.recurse_submodules = on,
                Id::ErrorUnmatch => options.error_unmatch = on,
                Id::WithTree => options.with_tree = if event.negated { None } else { value() },
                Id::Abbrev => options.abbrev = abbrev_choice(event)?,
                Id::Debug => options.debug_mode = on,
                Id::Deduplicate => options.skipping_duplicates = on,
                Id::Sparse => options.show_sparse_dirs = on,
                Id::Format => options.format = value(),
            }
        }
        Ok(options)
    }
}

fn abbrev_choice(event: &Event<Id>) -> Result<AbbrevChoice> {
    if event.negated {
        return Ok(AbbrevChoice::Full);
    }
    let Some(value) = &event.value else { return Ok(AbbrevChoice::ConfigDefault) };
    let bytes = value.as_bytes();
    let (number, consumed) = number::leading_decimal(bytes).unwrap_or_default();
    if bytes.is_empty() || consumed != bytes.len() {
        return Err(Error::Usage {
            text: b"error: option `abbrev' expects a numerical value\n".to_vec(),
            requested: false,
        });
    }
    Ok(AbbrevChoice::Numeric(if number != 0 && number < 4 { 4 } else { number }))
}

#[derive(Clone, Copy)]
struct Tags {
    cached: &'static [u8],
    unmerged: &'static [u8],
    removed: &'static [u8],
    other: &'static [u8],
    killed: &'static [u8],
    modified: &'static [u8],
    skip_worktree: &'static [u8],
    resolve_undo: &'static [u8],
}

impl Tags {
    fn empty() -> Self {
        Self {
            cached: b"",
            unmerged: b"",
            removed: b"",
            other: b"",
            killed: b"",
            modified: b"",
            skip_worktree: b"",
            resolve_undo: b"",
        }
    }

    fn marked() -> Self {
        Self {
            cached: b"H ",
            unmerged: b"M ",
            removed: b"R ",
            other: b"? ",
            killed: b"K ",
            modified: b"C ",
            skip_worktree: b"S ",
            resolve_undo: b"U ",
        }
    }
}

type ResolveRow = (Vec<u8>, Vec<(u32, Oid, u32)>);

struct EntryView {
    entry: Entry,
    hidden: bool,
}

struct Files<'a> {
    repository: &'a Repository,
    odb: &'a Odb,
    index: &'a Index,
    worktree: &'a Worktree<'a>,
    converter: &'a Converter,
    dir: Dir<'a>,
    pathspec: Pathspec,
    ps_matched: Option<Vec<Match>>,
    options: Options,
    tags: Tags,
    fsmonitor_valid: std::collections::HashSet<usize>,
    prefix: Vec<u8>,
    max_prefix: Option<Vec<u8>>,
    max_prefix_len: usize,
    submodule_prefix: Vec<u8>,
    abbrev: i64,
    quote_path: bool,
    environment: &'a Environment,
    directory: &'a std::path::Path,
    refs: &'a Refs,
}

impl Files<'_> {
    fn sources(&self) -> xgit_core::attributes::Sources<'_> {
        xgit_core::attributes::Sources {
            repository: Some(self.repository),
            odb: Some(self.odb),
            index: Some(self.index),
        }
    }

    fn write_record(&self, out: &mut dyn Write, record: &[u8]) -> Result<()> {
        out.write_all(record).map_err(|error| write_error(&error))
    }

    fn abbrev_oid(&self, oid: &Oid) -> Result<Vec<u8>> {
        abbreviate(self.odb, oid, self.abbrev)
    }

    fn match_path(&mut self, name: &[u8], prefix: usize, is_dir: bool) -> Result<Match> {
        let attributes = self.converter.attributes();
        let sources = Sources {
            repository: Some(self.repository),
            odb: Some(self.odb),
            index: Some(self.index),
        };
        self.pathspec.match_pathspec_with_attrs(
            name,
            prefix,
            self.ps_matched.as_deref_mut(),
            is_dir,
            Some(AttrLookup { attributes, sources }),
        )
    }

    fn write_name(&self, record: &mut Vec<u8>, name: &[u8]) {
        let relative = relative_path(name, &self.prefix);
        if self.options.line_terminator != 0 {
            quote::quote_c_style(&relative, self.quote_path, record);
        } else {
            record.extend_from_slice(&relative);
        }
        record.push(self.options.line_terminator);
    }

    fn format_path(&self, record: &mut Vec<u8>, name: &[u8]) {
        let relative = relative_path(name, &self.prefix);
        if self.options.line_terminator != 0 {
            quote::quote_c_style(&relative, self.quote_path, record);
        } else {
            record.extend_from_slice(&relative);
        }
    }

    fn write_eolinfo(&self, record: &mut Vec<u8>, entry: Option<&Entry>, path: &[u8]) -> Result<()> {
        if !self.options.show_eol {
            return Ok(());
        }
        let mut index_text = "";
        let mut worktree_text = "";
        let attr_text = self.converter.convert_attr_ascii(self.sources(), path)?;
        if let Some(entry) = entry
            && matches!(entry.mode, Mode::FILE | Mode::EXECUTABLE)
        {
            index_text = cached_convert_stats_ascii(self.index, self.odb, &entry.path);
        }
        if let Some(root) = &self.repository.work_tree {
            let full = root.join(std::ffi::OsStr::from_bytes(path));
            if fs::symlink_metadata(&full).is_ok_and(|meta| meta.is_file()) {
                worktree_text = worktree_convert_stats_ascii(&full);
            }
        }
        let text = format!("i/{index_text:<5} w/{worktree_text:<5} attr/{attr_text:<17}\t");
        record.extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn write_debug(&self, record: &mut Vec<u8>, entry: &Entry) {
        if !self.options.debug_mode {
            return;
        }
        let stat = &entry.stat;
        let flags = entry_flags(entry);
        record.extend_from_slice(
            format!("  ctime: {}:{}\n", stat.changed.0, stat.changed.1).as_bytes(),
        );
        record.extend_from_slice(
            format!("  mtime: {}:{}\n", stat.modified.0, stat.modified.1).as_bytes(),
        );
        record.extend_from_slice(format!("  dev: {}\tino: {}\n", stat.device, stat.inode).as_bytes());
        record.extend_from_slice(format!("  uid: {}\tgid: {}\n", stat.user, stat.group).as_bytes());
        record.extend_from_slice(format!("  size: {}\tflags: {flags:x}\n", stat.size).as_bytes());
    }

    fn fsmonitor_valid(&self, entry: &Entry) -> bool {
        if self.fsmonitor_valid.is_empty() {
            return false;
        }
        let entries = self.index.entries();
        let Ok(at) = entries
            .binary_search_by(|candidate| (candidate.path.as_slice(), candidate.stage).cmp(&(entry.path.as_slice(), entry.stage)))
        else {
            return false;
        };
        self.fsmonitor_valid.contains(&at)
    }

    fn get_tag(&self, entry: &Entry, tag: &'static [u8]) -> Vec<u8> {
        let marked = (self.options.show_valid_bit && entry.assume_valid)
            || (self.options.show_fsmonitor_bit && self.fsmonitor_valid(entry));
        if !tag.is_empty() && marked {
            let mut alt = tag.to_vec();
            if alt[0].is_ascii_alphabetic() {
                alt[0] = alt[0].to_ascii_lowercase();
            } else if alt[0] == b'?' {
                alt[0] = b'!';
            } else {
                return vec![b'v', alt[0], b' '];
            }
            return alt;
        }
        tag.to_vec()
    }

    fn show_ce(&mut self, out: &mut dyn Write, entry: &Entry, fullname: &[u8], tag: &'static [u8]) -> Result<()> {
        if self.max_prefix_len > fullname.len() {
            return Err(Error::fatal("git ls-files: internal error - cache entry not superset of prefix"));
        }
        if self.options.recurse_submodules
            && entry.mode == Mode::GITLINK
            && submodule::is_active(self.repository, self.environment, self.odb, self.refs, self.index, &entry.path)?
        {
            return self.show_submodule(out, &entry.path);
        }
        let is_dir = entry.mode.is_directory() || entry.mode == Mode::GITLINK;
        if !self.match_path(fullname, self.max_prefix_len, is_dir)?.is_matched() {
            return Ok(());
        }
        if let Some(format) = &self.options.format {
            let mut record = self.format_entry(entry, fullname, format)?;
            self.write_debug(&mut record, entry);
            return self.write_record(out, &record);
        }
        let tag = self.get_tag(entry, tag);
        let mut record = Vec::new();
        if !self.options.show_stage {
            record.extend_from_slice(&tag);
        } else {
            let oid = self.abbrev_oid(&entry.oid)?;
            let stage = stage_number(entry.stage);
            record.extend_from_slice(&tag);
            record.extend_from_slice(format!("{:06o} ", entry.mode.bits()).as_bytes());
            record.extend_from_slice(&oid);
            record.extend_from_slice(format!(" {stage}\t").as_bytes());
        }
        self.write_eolinfo(&mut record, Some(entry), fullname)?;
        self.write_name(&mut record, fullname);
        self.write_debug(&mut record, entry);
        self.write_record(out, &record)
    }

    fn show_dir_entry(&mut self, out: &mut dyn Write, tag: &'static [u8], name: &[u8]) -> Result<()> {
        if self.max_prefix_len > name.len() {
            return Err(Error::fatal(
                "git ls-files: internal error - directory entry not superset of prefix",
            ));
        }
        if self.ps_matched.is_some() {
            let has_trailing = name.last() == Some(&b'/');
            let len = name.len() - usize::from(has_trailing);
            self.match_path(&name[..len], self.max_prefix_len, has_trailing)?;
        }
        let mut record = Vec::new();
        record.extend_from_slice(tag);
        self.write_eolinfo(&mut record, None, name)?;
        self.write_name(&mut record, name);
        self.write_record(out, &record)
    }

    fn show_other_files(&mut self, out: &mut dyn Write) -> Result<()> {
        let names: Vec<Vec<u8>> = self.dir.entries().iter().map(|entry: &DirEntry| entry.name.clone()).collect();
        for name in names {
            if !index_name_is_other(self.index, &name)? {
                continue;
            }
            self.show_dir_entry(out, self.tags.other, &name)?;
        }
        Ok(())
    }

    fn show_killed_files(&mut self, out: &mut dyn Write) -> Result<()> {
        let names: Vec<Vec<u8>> = self.dir.entries().iter().map(|entry: &DirEntry| entry.name.clone()).collect();
        for name in names {
            let mut killed = false;
            let mut at = 0usize;
            while at < name.len() {
                let Some(offset) = name[at..].iter().position(|&byte| byte == b'/') else {
                    let mut position = match index_name_position(self.index, &name) {
                        Ok(_) => {
                            return Err(Error::fatal(message([
                                &"killed-file " as _,
                                &name as _,
                                &" not found" as _,
                            ])));
                        }
                        Err(position) => position,
                    };
                    let entries = self.index.entries();
                    while position < entries.len() && entries[position].stage != Stage::Merged {
                        position += 1;
                    }
                    if position >= entries.len() {
                        break;
                    }
                    let candidate = &entries[position];
                    if name.len() < candidate.path.len()
                        && candidate.path.starts_with(&name)
                        && candidate.path[name.len()] == b'/'
                    {
                        killed = true;
                    }
                    break;
                };
                let slash = at + offset;
                if self.index.find(&name[..slash], Stage::Merged)?.is_some() {
                    killed = true;
                    break;
                }
                at = slash + 1;
            }
            if killed {
                let tag = self.tags.killed;
                self.show_dir_entry(out, tag, &name)?;
            }
        }
        Ok(())
    }
}

impl Files<'_> {
    fn format_entry(&self, entry: &Entry, fullname: &[u8], format: &[u8]) -> Result<Vec<u8>> {
        let mut record = Vec::new();
        let mut at = 0usize;
        while at < format.len() {
            let Some(offset) = format[at..].iter().position(|&byte| byte == b'%') else {
                record.extend_from_slice(&format[at..]);
                break;
            };
            let percent = at + offset;
            record.extend_from_slice(&format[at..percent]);
            at = percent + 1;
            let rest = &format[at..];
            if rest.first() == Some(&b'%') {
                record.push(b'%');
                at += 1;
                continue;
            }
            if let Some(consumed) = expand_literal(rest, &mut record) {
                at += consumed;
                continue;
            }
            if let Some(consumed) = match_field(rest, b"(objectmode)") {
                record.extend_from_slice(format!("{:06o}", entry.mode.bits()).as_bytes());
                at += consumed;
            } else if let Some(consumed) = match_field(rest, b"(objectname)") {
                let oid = self.abbrev_oid(&entry.oid)?;
                record.extend_from_slice(&oid);
                at += consumed;
            } else if let Some(consumed) = match_field(rest, b"(objecttype)") {
                record.extend_from_slice(entry.mode.object_kind().name().as_bytes());
                at += consumed;
            } else if let Some(consumed) = match_field(rest, b"(objectsize:padded)") {
                self.expand_objectsize(&mut record, entry, true)?;
                at += consumed;
            } else if let Some(consumed) = match_field(rest, b"(objectsize)") {
                self.expand_objectsize(&mut record, entry, false)?;
                at += consumed;
            } else if let Some(consumed) = match_field(rest, b"(stage)") {
                record.extend_from_slice(stage_number(entry.stage).to_string().as_bytes());
                at += consumed;
            } else if let Some(consumed) = match_field(rest, b"(eolinfo:index)") {
                if matches!(entry.mode, Mode::FILE | Mode::EXECUTABLE) {
                    let text = cached_convert_stats_ascii(self.index, self.odb, &entry.path);
                    record.extend_from_slice(text.as_bytes());
                }
                at += consumed;
            } else if let Some(consumed) = match_field(rest, b"(eolinfo:worktree)") {
                if let Some(root) = &self.repository.work_tree {
                    let full = root.join(std::ffi::OsStr::from_bytes(fullname));
                    if fs::symlink_metadata(&full).is_ok_and(|meta| meta.is_file()) {
                        record.extend_from_slice(worktree_convert_stats_ascii(&full).as_bytes());
                    }
                }
                at += consumed;
            } else if let Some(consumed) = match_field(rest, b"(eolattr)") {
                let text = self.converter.convert_attr_ascii(self.sources(), fullname)?;
                record.extend_from_slice(text.as_bytes());
                at += consumed;
            } else if let Some(consumed) = match_field(rest, b"(path)") {
                self.format_path(&mut record, fullname);
                at += consumed;
            } else {
                return Err(bad_format(rest));
            }
        }
        record.push(self.options.line_terminator);
        Ok(record)
    }

    fn expand_objectsize(&self, record: &mut Vec<u8>, entry: &Entry, padded: bool) -> Result<()> {
        let mut text = if entry.mode.object_kind() == ObjectKind::Blob {
            match self.odb.info(&entry.oid) {
                Ok(Some(info)) => info.size.to_string().into_bytes(),
                _ => {
                    return Err(Error::fatal(message([
                        &"could not get object info about '" as _,
                        &entry.oid.to_string() as _,
                        &"'" as _,
                    ])));
                }
            }
        } else {
            b"-".to_vec()
        };
        if padded && text.len() < 7 {
            let mut pad = vec![b' '; 7 - text.len()];
            pad.extend_from_slice(&text);
            text = pad;
        }
        record.extend_from_slice(&text);
        Ok(())
    }

    fn overlay_tree(&self, entries: &mut Vec<Entry>, treeish: &[u8]) -> Result<()> {
        let names = ObjectNames::new(self.repository, self.environment, self.directory, self.refs, self.odb);
        let options = object_name::Options { any_hash: true, ..object_name::Options::default() };
        let resolved = names.resolve(treeish, &options)?;
        let oid = match resolved {
            Answer::Found(named) => named.oid,
            _ => {
                return Err(Error::fatal(message([
                    &"tree-ish " as _,
                    &treeish as _,
                    &" not found." as _,
                ])));
            }
        };
        let tree_oid = match self.odb.read_peeled(&oid, ObjectKind::Tree) {
            Ok(Some((tree_oid, _))) => tree_oid,
            Ok(None) => {
                return Err(Error::fatal(message([&"bad tree-ish " as _, &treeish as _])));
            }
            Err(error) => return Err(error.into()),
        };
        let tree_pathspec = match &self.max_prefix {
            Some(prefix) => {
                let globals = Global::from_environment(self.environment)?;
                let parse_options = ParseOptions {
                    flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
                    globals,
                    prefix: Some(prefix),
                    ..ParseOptions::default()
                };
                Pathspec::parse(&parse_options, Magic::NONE, &[])?
            }
            None => Pathspec::default(),
        };
        let mut added: Vec<Entry> = Vec::new();
        let mut visit = |entry: &tree::Entry<'_>, _base: &[u8], path: &[u8]| -> Result<Visit> {
            if entry.mode.is_directory() {
                return Ok(Visit::Recurse);
            }
            added.push(Entry::new(path.to_vec(), Stage::Base, entry.mode, entry.oid));
            Ok(Visit::Skip)
        };
        if tree::read_tree(self.odb, &tree_oid, &tree_pathspec, i64::MAX, &mut visit).is_err() {
            return Err(Error::fatal(message([
                &"unable to read tree entries " as _,
                &treeish as _,
            ])));
        }
        entries.extend(added);
        Ok(())
    }

    fn collect_entries(&self) -> Result<Vec<EntryView>> {
        let all = self.index.entries();
        let range = prune_range(self.index, self.max_prefix.as_deref(), self.max_prefix_len);
        let mut views: Vec<Entry> = all[range].to_vec();
        let Some(treeish) = &self.options.with_tree else {
            return Ok(views.into_iter().map(|entry| EntryView { entry, hidden: false }).collect());
        };
        for entry in &mut views {
            if entry.stage != Stage::Merged {
                entry.stage = Stage::Theirs;
            }
        }
        self.overlay_tree(&mut views, treeish)?;
        views.sort_by(|left, right| {
            (left.path.as_slice(), left.stage).cmp(&(right.path.as_slice(), right.stage))
        });
        let mut last_stage_zero: Option<Vec<u8>> = None;
        let mut result = Vec::with_capacity(views.len());
        for entry in views {
            let hidden = if entry.stage == Stage::Merged {
                last_stage_zero = Some(entry.path.clone());
                false
            } else if entry.stage == Stage::Base {
                last_stage_zero.as_deref() == Some(entry.path.as_slice())
            } else {
                false
            };
            result.push(EntryView { entry, hidden });
        }
        Ok(result)
    }

    fn show_files(&mut self, out: &mut dyn Write) -> Result<()> {
        if self.options.show_others || self.options.show_killed {
            if !self.options.show_others {
                self.dir.flags.insert(Flags::COLLECT_KILLED_ONLY);
            }
            let attributes = self.converter.attributes();
            let sources = Sources {
                repository: Some(self.repository),
                odb: Some(self.odb),
                index: Some(self.index),
            };
            let attrs = AttrLookup { attributes, sources };
            self.dir.fill_directory_with_attrs(&self.pathspec, Some(attrs))?;
            if self.options.show_others {
                self.show_other_files(out)?;
            }
            if self.options.show_killed {
                self.show_killed_files(out)?;
            }
        }
        if !(self.options.show_cached
            || self.options.show_stage
            || self.options.show_deleted
            || self.options.show_modified)
        {
            return Ok(());
        }
        let entries = self.collect_entries()?;
        let mut i = 0usize;
        while i < entries.len() {
            let entry = &entries[i].entry;
            let mut fullname = Vec::with_capacity(self.submodule_prefix.len() + entry.path.len());
            fullname.extend_from_slice(&self.submodule_prefix);
            fullname.extend_from_slice(&entry.path);
            if self.options.show_ignored {
                let dtype = Dtype::from_mode(entry.mode);
                if !self.dir.is_excluded(&fullname, dtype)? {
                    i += 1;
                    continue;
                }
            }
            if entries[i].hidden {
                i += 1;
                continue;
            }
            if (self.options.show_cached || self.options.show_stage)
                && (!self.options.show_unmerged || entry.stage != Stage::Merged)
            {
                let tag: &'static [u8] = if entry.stage != Stage::Merged {
                    self.tags.unmerged
                } else if entry.skip_worktree {
                    self.tags.skip_worktree
                } else {
                    self.tags.cached
                };
                self.show_ce(out, entry, &fullname, tag)?;
                if self.options.skipping_duplicates {
                    i = next_name(&entries, i);
                    continue;
                }
            }
            if !(self.options.show_deleted || self.options.show_modified) {
                i += 1;
                continue;
            }
            if entry.skip_worktree {
                i += 1;
                continue;
            }
            let is_dir = entry.mode.is_directory() || entry.mode == Mode::GITLINK;
            if self.pathspec.items.len() == 1
                && !self
                    .pathspec
                    .match_pathspec_with_attrs(
                        &fullname,
                        self.max_prefix_len,
                        None,
                        is_dir,
                        Some(AttrLookup {
                            attributes: self.converter.attributes(),
                            sources: Sources {
                                repository: Some(self.repository),
                                odb: Some(self.odb),
                                index: Some(self.index),
                            },
                        }),
                    )?
                    .is_matched()
            {
                i += 1;
                continue;
            }
            let meta = self.worktree.lstat(&fullname);
            let stat_err = match &meta {
                Ok(_) => false,
                Err(error) => {
                    if !xgit_core::index::is_missing(error) {
                        let reason = xgit_core::error::errno_text(error);
                        let mut text = b"error: cannot lstat '".to_vec();
                        text.extend_from_slice(&fullname);
                        text.extend_from_slice(b"': ");
                        text.extend_from_slice(reason.as_bytes());
                        text.push(b'\n');
                        write_stderr(&text);
                    }
                    true
                }
            };
            if stat_err && self.options.show_deleted {
                let tag: &'static [u8] = self.tags.removed;
                self.show_ce(out, entry, &fullname, tag)?;
                if self.options.skipping_duplicates {
                    i = next_name(&entries, i);
                    continue;
                }
            }
            let modified = match &meta {
                Err(_) => true,
                Ok(meta) => self.worktree.ie_modified(self.index, entry, meta)?,
            };
            if self.options.show_modified && modified {
                let tag: &'static [u8] = self.tags.modified;
                self.show_ce(out, entry, &fullname, tag)?;
                if self.options.skipping_duplicates {
                    i = next_name(&entries, i);
                    continue;
                }
            }
            i += 1;
        }
        Ok(())
    }

    fn show_resolve_undo(&mut self, out: &mut dyn Write) -> Result<()> {
        let Some(records) = self.index.resolved_conflicts() else { return Ok(()) };
        let rows: Vec<ResolveRow> = records
            .map(|(path, record)| {
                let stages = Stage::UNMERGED
                    .iter()
                    .enumerate()
                    .filter_map(|(index, stage)| {
                        record
                            .stage(*stage)
                            .map(|(mode, oid)| (mode, oid, (index + 1) as u32))
                    })
                    .collect();
                (path.to_vec(), stages)
            })
            .collect();
        for (path, stages) in rows {
            if path.len() < self.max_prefix_len {
                continue;
            }
            let matched = {
                let attributes = self.converter.attributes();
                let sources = Sources {
                    repository: Some(self.repository),
                    odb: Some(self.odb),
                    index: Some(self.index),
                };
                self.pathspec.match_pathspec_with_attrs(
                    &path,
                    self.max_prefix_len,
                    self.ps_matched.as_deref_mut(),
                    false,
                    Some(AttrLookup { attributes, sources }),
                )?
            };
            if !matched.is_matched() {
                continue;
            }
            for (mode, oid, stage) in stages {
                let oid = self.abbrev_oid(&oid)?;
                let mut record = Vec::new();
                record.extend_from_slice(self.tags.resolve_undo);
                record.extend_from_slice(format!("{mode:06o} ").as_bytes());
                record.extend_from_slice(&oid);
                record.extend_from_slice(format!(" {stage}\t").as_bytes());
                self.write_name(&mut record, &path);
                self.write_record(out, &record)?;
            }
        }
        Ok(())
    }

    fn show_submodule(&mut self, out: &mut dyn Write, path: &[u8]) -> Result<()> {
        let fallback = match submodule::submodule_from_path(
            self.repository,
            self.odb,
            self.refs,
            self.index,
            path,
        )? {
            Some(module) => Some(submodule::submodule_name_to_gitdir(self.repository, &module.name)?),
            None => None,
        };
        let Some(repository) = submodule::open_submodule_repository(
            self.environment,
            self.repository.work_tree.as_deref(),
            path,
            fallback.as_deref(),
        )? else {
            return Ok(());
        };
        let environment = submodule::submodule_env(self.environment);
        let directory = repository.work_tree.clone().unwrap_or_else(|| repository.git_dir.clone());
        let refs = Refs::open(&repository)?;
        let odb = Odb::open(&repository, &environment, &directory, &refs)?;
        let index_path = Index::path(&repository, &environment, &directory);
        let index = Index::read_with_sparsity(
            &repository,
            &environment,
            &odb,
            &index_path,
            FullIndex::NotRequired,
        )?;
        let worktree = Worktree::open(&repository, &environment, &odb)?;
        let converter = Converter::load(&environment, &repository.config, Some(&repository), odb.notices())?;
        let dir = make_dir(&environment, &repository, &index, &odb, &self.options)?;
        let mut submodule_prefix = self.submodule_prefix.clone();
        submodule_prefix.extend_from_slice(path);
        submodule_prefix.push(b'/');
        let fsmonitor_valid = if self.options.show_fsmonitor_bit {
            xgit_core::wt_status::fsmonitor_valid_positions(&repository, &environment, &odb, &index)?
        } else {
            std::collections::HashSet::new()
        };
        let mut child = Files {
            repository: &repository,
            odb: &odb,
            index: &index,
            worktree: &worktree,
            converter: &converter,
            dir,
            pathspec: self.pathspec.clone(),
            ps_matched: None,
            options: self.options.clone(),
            tags: self.tags,
            fsmonitor_valid,
            prefix: self.prefix.clone(),
            max_prefix: None,
            max_prefix_len: 0,
            submodule_prefix,
            abbrev: self.abbrev,
            quote_path: self.quote_path,
            environment: &environment,
            directory: &directory,
            refs: &refs,
        };
        child.show_files(out)
    }
}

fn make_dir<'a>(
    environment: &Environment,
    repository: &Repository,
    index: &'a Index,
    odb: &'a Odb,
    options: &Options,
) -> Result<Dir<'a>> {
    let mut dir = Dir::new(environment, repository, index, Some(odb), odb.notices())?;
    for action in &options.exclude_actions {
        match action {
            ExcludeAction::Pattern(pattern) => dir.add_command_line_pattern(pattern),
            ExcludeAction::File(fname) => dir.add_exclude_file(fname)?,
            ExcludeAction::Standard => dir.setup_standard_excludes()?,
            ExcludeAction::PerDirectory(name) => dir.set_exclude_per_directory(name.clone()),
        }
    }
    dir.flags.set(Flags::SHOW_IGNORED, options.show_ignored);
    dir.flags.set(Flags::SHOW_OTHER_DIRECTORIES, options.show_other_directories);
    dir.flags.set(Flags::HIDE_EMPTY_DIRECTORIES, options.hide_empty_directories);
    Ok(dir)
}

fn configured_default_abbrev(config: &Config) -> Result<i64> {
    let Some(entry) = config.get("core.abbrev") else { return Ok(-1) };
    let value = entry.string()?;
    if value.eq_ignore_ascii_case(b"auto") {
        return Ok(-1);
    }
    let bool_text = if value.is_empty()
        || value.eq_ignore_ascii_case(b"false")
        || value.eq_ignore_ascii_case(b"no")
        || value.eq_ignore_ascii_case(b"off")
    {
        Some(false)
    } else if value.eq_ignore_ascii_case(b"true")
        || value.eq_ignore_ascii_case(b"yes")
        || value.eq_ignore_ascii_case(b"on")
    {
        Some(true)
    } else {
        None
    };
    if bool_text == Some(false) {
        return Ok(64);
    }
    let digits = entry.integer()?;
    if digits < 4 {
        return Err(Error::fatal(format!("abbrev length out of range: {digits}")));
    }
    Ok(digits)
}

fn abbreviate(odb: &Odb, oid: &Oid, abbrev: i64) -> Result<Vec<u8>> {
    let full = oid.to_string().into_bytes();
    if abbrev == 0 || (abbrev > 0 && abbrev as usize >= oid.kind().hex_len()) {
        return Ok(full);
    }
    let length = if abbrev < 0 {
        odb.unique_digits(oid, odb.default_digits()?)?
    } else {
        odb.unique_digits(oid, usize::try_from(abbrev).unwrap_or(usize::MAX))?
    };
    Ok(full[..length.min(full.len())].to_vec())
}

fn stage_number(stage: Stage) -> u32 {
    match stage {
        Stage::Merged => 0,
        Stage::Base => 1,
        Stage::Ours => 2,
        Stage::Theirs => 3,
    }
}

fn entry_flags(entry: &Entry) -> u32 {
    let mut flags = stage_number(entry.stage) << 12;
    if entry.assume_valid {
        flags |= 0x8000;
    }
    if entry.intent_to_add {
        flags |= 1 << 29;
    }
    if entry.skip_worktree {
        flags |= 1 << 30;
    }
    flags
}

fn index_name_position(index: &Index, path: &[u8]) -> std::result::Result<usize, usize> {
    let position = index
        .entries()
        .partition_point(|entry| (entry.path.as_slice(), entry.stage) < (path, Stage::Merged));
    if position < index.entries().len()
        && index.entries()[position].path.as_slice() == path
        && index.entries()[position].stage == Stage::Merged
    {
        Ok(position)
    } else {
        Err(position)
    }
}

fn sparse_dir_in_range(index: &Index, max_prefix: Option<&[u8]>, max_prefix_len: usize) -> bool {
    let range = prune_range(index, max_prefix, max_prefix_len);
    index.entries()[range].iter().any(|entry| entry.mode.is_directory())
}

fn prune_range(index: &Index, max_prefix: Option<&[u8]>, max_prefix_len: usize) -> std::ops::Range<usize> {
    let entries = index.entries();
    let Some(prefix) = max_prefix else { return 0..entries.len() };
    if entries.is_empty() {
        return 0..0;
    }
    let key = &prefix[..max_prefix_len.min(prefix.len())];
    if key.is_empty() {
        return 0..entries.len();
    }
    let first = entries.partition_point(|entry| {
        (entry.path.as_slice(), entry.stage) < (key, Stage::Merged)
    });
    let end = first
        + entries[first..].partition_point(|entry| {
            entry.path.len() >= key.len() && &entry.path[..key.len()] == key
        });
    first..end
}

fn next_name(entries: &[EntryView], i: usize) -> usize {
    let name = entries[i].entry.path.as_slice();
    let mut j = i + 1;
    while j < entries.len() && entries[j].entry.path.as_slice() == name {
        j += 1;
    }
    j
}

fn match_field(rest: &[u8], field: &[u8]) -> Option<usize> {
    rest.starts_with(field).then_some(field.len())
}

fn expand_literal(rest: &[u8], out: &mut Vec<u8>) -> Option<usize> {
    match rest.first().copied()? {
        b'n' => {
            out.push(b'\n');
            Some(1)
        }
        b'x' => {
            let high = rest.get(1).copied().and_then(hex_value)?;
            let low = rest.get(2).copied().and_then(hex_value)?;
            out.push((high << 4) | low);
            Some(3)
        }
        _ => None,
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn bad_format(rest: &[u8]) -> Error {
    if rest.first() != Some(&b'(') {
        let mut text = b"bad ls-files format: element '".to_vec();
        text.extend_from_slice(rest);
        text.extend_from_slice(b"' does not start with '('");
        return Error::Fatal(text);
    }
    let Some(end) = rest[1..].iter().position(|&byte| byte == b')') else {
        let mut text = b"bad ls-files format: element '".to_vec();
        text.extend_from_slice(rest);
        text.extend_from_slice(b"' does not end in ')'");
        return Error::Fatal(text);
    };
    let mut text = b"bad ls-files format: %".to_vec();
    text.extend_from_slice(&rest[..=end + 1]);
    Error::Fatal(text)
}

fn write_stderr(text: &[u8]) {
    let _ = io::stderr().lock().write_all(text);
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options::fold(&parsed.events)?;
    let require_work_tree = options.show_modified
        || options.show_others
        || options.show_deleted
        || options.show_ignored
        || options.show_killed;
    let repository = context.repository()?;
    let precompose = Precompose::from_config(&repository.config)?;
    let original_directory = context.directory()?.to_owned();
    let inside_work_tree = repository
        .work_tree
        .as_ref()
        .is_some_and(|root| original_directory.starts_with(root));
    let mut prefix_bytes = Vec::new();
    if inside_work_tree
        && let Some(root) = repository.work_tree.as_ref()
    {
        let relative = repository.prefix(&original_directory).unwrap_or_default();
        prefix_bytes = precompose.bytes(relative.as_os_str().as_bytes());
        context.change_directory(root)?;
    }
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let index_path = Index::path(&repository, &context.environment, &directory);
    let mut index = Index::read_with_sparsity(
        &repository,
        &context.environment,
        &odb,
        &index_path,
        FullIndex::NotRequired,
    )?;
    if require_work_tree && !inside_work_tree {
        context.enter_work_tree(&repository)?;
    }
    let worktree = Worktree::open(&repository, &context.environment, &odb)?;
    let converter = Converter::load(&context.environment, &repository.config, Some(&repository), odb.notices())?;
    let prefix_opt: Option<&[u8]> = if prefix_bytes.is_empty() { None } else { Some(&prefix_bytes) };
    let globals = Global::from_environment(&context.environment)?;
    let precomposed_arguments: Vec<Vec<u8>> = parsed
        .arguments
        .iter()
        .map(|argument| precompose.bytes(argument.as_bytes()))
        .collect();
    let byte_arguments: Vec<&[u8]> = precomposed_arguments.iter().map(Vec::as_slice).collect();
    let work_tree = repository.work_tree.as_deref().map(|path| precompose.path(path));
    let parse_options = ParseOptions {
        flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
        globals,
        prefix: prefix_opt,
        work_tree: work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    let pathspec = Pathspec::parse_with_attrs(&parse_options, Magic::NONE, &byte_arguments)?;
    let max_prefix = if options.recurse_submodules {
        None
    } else {
        pathspec.common_prefix().map(<[u8]>::to_vec)
    };
    let max_prefix_len = max_prefix.as_ref().map_or(0, |prefix| {
        let len = prefix.len();
        if prefix.last() == Some(&b'/') { len - 1 } else { len }
    });
    if options.format.is_some()
        && (options.show_stage
            || options.show_others
            || options.show_killed
            || options.show_resolve_undo
            || options.skipping_duplicates
            || options.show_eol
            || options.show_tag)
    {
        return Err(SYNTAX.misuse(Some(
            b"--format cannot be used with -s, -o, -k, -t, --resolve-undo, --deduplicate, --eol",
        )));
    }
    let tags = if options.show_tag || options.show_valid_bit || options.show_fsmonitor_bit {
        Tags::marked()
    } else {
        Tags::empty()
    };
    if options.show_unmerged {
        options.show_stage = true;
    }
    if options.show_tag || options.show_stage {
        options.skipping_duplicates = false;
    }
    if options.recurse_submodules
        && (options.show_deleted
            || options.show_others
            || options.show_unmerged
            || options.show_killed
            || options.show_modified
            || options.show_resolve_undo
            || options.with_tree.is_some())
    {
        return Err(Error::fatal("ls-files --recurse-submodules unsupported mode"));
    }
    if options.recurse_submodules && options.error_unmatch {
        return Err(Error::fatal(
            "ls-files --recurse-submodules does not support --error-unmatch",
        ));
    }

    let ps_matched = if !pathspec.items.is_empty() && options.error_unmatch {
        Some(vec![Match::NONE; pathspec.items.len()])
    } else {
        None
    };

    if options.show_ignored && !options.show_others && !options.show_cached {
        return Err(Error::fatal("ls-files -i must be used with either -o or -c"));
    }
    if options.show_ignored && !options.exc_given {
        return Err(Error::fatal("ls-files --ignored needs some exclude pattern"));
    }
    if !(options.show_stage
        || options.show_deleted
        || options.show_others
        || options.show_unmerged
        || options.show_killed
        || options.show_modified
        || options.show_resolve_undo)
    {
        options.show_cached = true;
    }
    if options.with_tree.is_some() && (options.show_stage || options.show_unmerged) {
        return Err(Error::fatal(
            "options 'ls-files --with-tree' and '-s/-u' cannot be used together",
        ));
    }
    let abbrev = match options.abbrev {
        AbbrevChoice::Full => 0,
        AbbrevChoice::ConfigDefault => configured_default_abbrev(&repository.config)?,
        AbbrevChoice::Numeric(value) => value,
    };
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let prefix = if options.show_full_name { Vec::new() } else { prefix_bytes };

    if !options.show_sparse_dirs
        && (options.show_cached || options.show_stage || options.show_deleted || options.show_modified)
        && sparse_dir_in_range(&index, max_prefix.as_deref(), max_prefix_len)
    {
        expand_index(&mut index, &repository, &context.environment, &odb, None)?;
    }
    let dir = make_dir(&context.environment, &repository, &index, &odb, &options)?;
    if dir.exclude_per_directory().is_some() {
        options.exc_given = true;
    }

    let fsmonitor_valid = if options.show_fsmonitor_bit {
        xgit_core::wt_status::fsmonitor_valid_positions(
            &repository,
            &context.environment,
            &odb,
            &index,
        )?
    } else {
        std::collections::HashSet::new()
    };
    let mut files = Files {
        repository: &repository,
        odb: &odb,
        index: &index,
        worktree: &worktree,
        converter: &converter,
        dir,
        pathspec,
        ps_matched,
        options,
        tags,
        fsmonitor_valid,
        prefix,
        max_prefix,
        max_prefix_len,
        submodule_prefix: Vec::new(),
        abbrev,
        quote_path,
        environment: &context.environment,
        directory: &directory,
        refs: &refs,
    };
    let out = &mut *context.out;
    let result = (|| -> Result<u8> {
        files.show_files(out)?;
        if files.options.show_resolve_undo {
            files.show_resolve_undo(out)?;
        }
        let mut status = 0u8;
        if let Some(seen) = files.ps_matched.as_ref() {
            let unmatched: Vec<Vec<u8>> =
                files.pathspec.unmatched(seen).iter().map(|path| path.to_vec()).collect();
            if !unmatched.is_empty() {
                for original in unmatched {
                    let mut text = b"error: pathspec '".to_vec();
                    text.extend_from_slice(&original);
                    text.extend_from_slice(b"' did not match any file(s) known to git\n");
                    write_stderr(&text);
                }
                write_stderr(b"Did you forget to 'git add'?\n");
                status = 1;
            }
        }
        Ok(status)
    })();
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    result
}
