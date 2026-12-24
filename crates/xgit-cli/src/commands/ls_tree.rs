//! `git ls-tree`: list the contents of a tree object. Ported from upstream
//! `builtin/ls-tree.c`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config::Config;
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{self, Answer, ObjectNames};
use xgit_core::odb::Odb;
use xgit_core::pathspec::{self, Magic, ParseFlags, ParseOptions, Pathspec};
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::tree::{self, Entry, Visit};
use xgit_core::{Error, Result};

use crate::context::{write_error, Context};
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    TreeOnly,
    Recursive,
    ShowTrees,
    NullTermination,
    Long,
    NameOnly,
    NameStatus,
    ObjectOnly,
    FullName,
    FullTree,
    Format,
    Abbrev,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git ls-tree [<options>] <tree-ish> [<path>...]"],
    options: &[
        Opt::new(Id::TreeOnly, "d", "", "only show trees"),
        Opt::new(Id::Recursive, "r", "", "recurse into subtrees"),
        Opt::new(Id::ShowTrees, "t", "", "show trees when recursing"),
        Opt::new(Id::NullTermination, "z", "", "terminate entries with NUL byte"),
        Opt::new(Id::Long, "l", "long", "include object size").mode(),
        Opt::new(Id::NameOnly, "", "name-only", "list only filenames").mode(),
        Opt::new(Id::NameStatus, "", "name-status", "list only filenames").mode(),
        Opt::new(Id::ObjectOnly, "", "object-only", "list only objects").mode(),
        Opt::new(Id::FullName, "", "full-name", "use full path names"),
        Opt::new(
            Id::FullTree,
            "",
            "full-tree",
            "list entire tree; not just current directory (implies --full-name)",
        ),
        Opt::new(Id::Format, "", "format", "format to use for the output")
            .takes("format")
            .no_negation(),
        Opt::new(Id::Abbrev, "", "abbrev", "use <n> digits to display object names").may_take("n"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

const LS_RECURSIVE: u32 = 1 << 0;
const LS_TREE_ONLY: u32 = 1 << 1;
const LS_SHOW_TREES: u32 = 1 << 2;

const DEFAULT_FORMAT: &[u8] = b"%(objectmode) %(objecttype) %(objectname)%x09%(path)";
const LONG_FORMAT: &[u8] = b"%(objectmode) %(objecttype) %(objectname) %(objectsize:padded)%x09%(path)";
const NAME_ONLY_FORMAT: &[u8] = b"%(path)";
const OBJECT_ONLY_FORMAT: &[u8] = b"%(objectname)";

const MINIMUM_ABBREV: i64 = 4;
const DEFAULT_MAX_TREE_DEPTH: i64 = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeKind {
    Default,
    Long,
    NameOnly,
    NameStatus,
    ObjectOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AbbrevChoice {
    Full,
    ConfigDefault,
    Numeric(i64),
}

struct Flags {
    ls_options: u32,
    null_termination: bool,
    mode: Option<ModeKind>,
    full_name: Option<bool>,
    full_tree: bool,
    format: Option<Vec<u8>>,
    abbrev: AbbrevChoice,
}

impl Flags {
    fn read(events: &[Event<Id>]) -> Result<Self> {
        let mut flags = Self {
            ls_options: 0,
            null_termination: false,
            mode: None,
            full_name: None,
            full_tree: false,
            format: None,
            abbrev: AbbrevChoice::Full,
        };
        for event in events {
            let on = !event.negated;
            match event.id {
                Id::TreeOnly => flags.bit(LS_TREE_ONLY, on),
                Id::Recursive => flags.bit(LS_RECURSIVE, on),
                Id::ShowTrees => flags.bit(LS_SHOW_TREES, on),
                Id::NullTermination => flags.null_termination = on,
                Id::Long => flags.mode = Some(ModeKind::Long),
                Id::NameOnly => flags.mode = Some(ModeKind::NameOnly),
                Id::NameStatus => flags.mode = Some(ModeKind::NameStatus),
                Id::ObjectOnly => flags.mode = Some(ModeKind::ObjectOnly),
                Id::FullName => flags.full_name = Some(on),
                Id::FullTree => flags.full_tree = on,
                Id::Format => {
                    if let Some(value) = &event.value {
                        flags.format = Some(value.as_bytes().to_vec());
                    }
                }
                Id::Abbrev => {
                    flags.abbrev = if event.negated {
                        AbbrevChoice::Full
                    } else if let Some(value) = &event.value {
                        let bytes = value.as_bytes();
                        let (value, consumed) = decimal(bytes);
                        if bytes.is_empty() || consumed != bytes.len() {
                            return Err(Error::Usage {
                                text: b"error: option `abbrev' expects a numerical value\n".to_vec(),
                                requested: false,
                            });
                        }
                        let value = if value != 0 && value < MINIMUM_ABBREV {
                            MINIMUM_ABBREV
                        } else {
                            value
                        };
                        AbbrevChoice::Numeric(value)
                    } else {
                        AbbrevChoice::ConfigDefault
                    };
                }
            }
        }
        if flags.ls_options & (LS_TREE_ONLY | LS_RECURSIVE) == (LS_TREE_ONLY | LS_RECURSIVE) {
            flags.ls_options |= LS_SHOW_TREES;
        }
        if flags.mode == Some(ModeKind::NameStatus) {
            flags.mode = Some(ModeKind::NameOnly);
        }
        Ok(flags)
    }

    fn bit(&mut self, bit: u32, on: bool) {
        if on {
            self.ls_options |= bit;
        } else {
            self.ls_options &= !bit;
        }
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let flags = Flags::read(&parsed.events)?;
    if flags.mode.is_some() && flags.format.is_some() {
        return Err(SYNTAX.misuse(Some(
            b"--format can't be combined with other format-altering options",
        )));
    }
    if parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }

    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let prefix = repository.prefix(&directory);
    let configured_abbrev = configured_default_abbrev(&repository.config)?;
    let abbrev = match flags.abbrev {
        AbbrevChoice::Full => 0,
        AbbrevChoice::ConfigDefault => configured_abbrev,
        AbbrevChoice::Numeric(value) => value,
    };
    let quote_path = repository.config.flag("core.quotepath")?.unwrap_or(true);
    let max_depth = repository
        .config
        .integer("core.maxtreedepth")?
        .unwrap_or(DEFAULT_MAX_TREE_DEPTH);
    let full_name = flags
        .full_name
        .unwrap_or_else(|| prefix.as_ref().is_none_or(|prefix| prefix.is_empty()));
    let output_prefix = if full_name || flags.full_tree {
        None
    } else {
        prefix.as_ref().map(|prefix| prefix.as_bytes())
    };

    let Context { environment, out, .. } = context;
    let environment: &Environment = environment;
    let out: &mut dyn std::io::Write = &mut **out;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, &directory, &refs)?;
    let names = ObjectNames::new(&repository, environment, &directory, &refs, &odb);

    let treeish = parsed.arguments[0].as_bytes();
    let oid = match names.resolve(treeish, &object_name::Options::default())? {
        Answer::Found(named) => named.oid,
        _ => return Err(Error::Fatal(message([&"Not a valid object name " as _, &treeish as _]))),
    };

    let path_arguments: Vec<&[u8]> =
        parsed.arguments[1..].iter().map(|argument| argument.as_bytes()).collect();
    let prefix_for_pathspec = if flags.full_tree {
        None
    } else {
        prefix.as_ref().map(|prefix| prefix.as_bytes())
    };
    let parse_options = ParseOptions {
        flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
        globals: pathspec::Global::from_environment(environment)?,
        prefix: prefix_for_pathspec,
        work_tree: repository.work_tree.as_deref(),
        git_dir: Some(repository.git_dir.as_path()),
    };
    let mut pathspec = Pathspec::parse(
        &parse_options,
        Magic::ALL.without(Magic::FROM_TOP | Magic::LITERAL),
        &path_arguments,
    )?;
    pathspec.ignore_wildcards();

    let Some((tree_oid, _)) = odb.read_peeled(&oid, ObjectKind::Tree)? else {
        return Err(Error::fatal("not a tree object"));
    };

    let (format, fast_long) = match &flags.format {
        Some(format) => {
            let fast_long = format.as_slice() == LONG_FORMAT;
            (format.clone(), fast_long)
        }
        None => {
            let (format, fast_long) = match flags.mode.unwrap_or(ModeKind::Default) {
                ModeKind::Default => (DEFAULT_FORMAT, false),
                ModeKind::Long => (LONG_FORMAT, true),
                ModeKind::NameOnly | ModeKind::NameStatus => (NAME_ONLY_FORMAT, false),
                ModeKind::ObjectOnly => (OBJECT_ONLY_FORMAT, false),
            };
            (format.to_vec(), fast_long)
        }
    };
    let mut show = Show {
        ls_options: flags.ls_options,
        null_termination: flags.null_termination,
        format,
        fast_long,
        prefix: output_prefix,
        quote_path,
        abbrev,
        pathspec: &pathspec,
        odb: &odb,
        out,
    };
    tree::read_tree(&odb, &tree_oid, &pathspec, max_depth, &mut |entry, base, path| {
        show.show(entry, base, path)
    })?;
    Ok(0)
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
    if digits < MINIMUM_ABBREV {
        return Err(Error::fatal(format!("abbrev length out of range: {digits}")));
    }
    Ok(digits)
}

/// `strtol` in base ten: leading blanks, an optional sign, then digits.
fn decimal(text: &[u8]) -> (i64, usize) {
    let mut index = 0;
    while text
        .get(index)
        .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r'))
    {
        index += 1;
    }
    let negative = match text.get(index) {
        Some(b'-') => {
            index += 1;
            true
        }
        Some(b'+') => {
            index += 1;
            false
        }
        _ => false,
    };
    let digits = index;
    let mut magnitude: i128 = 0;
    while let Some(&byte) = text.get(index) {
        if !byte.is_ascii_digit() {
            break;
        }
        magnitude = magnitude.saturating_mul(10).saturating_add(i128::from(byte - b'0'));
        index += 1;
    }
    if index == digits {
        return (0, 0);
    }
    let value = if negative { -magnitude } else { magnitude };
    let value = i64::try_from(value).unwrap_or(if negative { i64::MIN } else { i64::MAX });
    (value, index)
}

struct Show<'a> {
    ls_options: u32,
    null_termination: bool,
    format: Vec<u8>,
    fast_long: bool,
    prefix: Option<&'a [u8]>,
    quote_path: bool,
    abbrev: i64,
    pathspec: &'a Pathspec,
    odb: &'a Odb,
    out: &'a mut dyn std::io::Write,
}

impl Show<'_> {
    fn show(&mut self, entry: &Entry<'_>, base: &[u8], path: &[u8]) -> Result<Visit> {
        let kind = entry.mode.object_kind();
        let mut recurse = false;
        if entry.mode.is_directory() && self.show_recursive(base, entry.name) {
            recurse = true;
            if self.ls_options & LS_SHOW_TREES == 0 {
                return Ok(Visit::Recurse);
            }
        }
        if kind == ObjectKind::Blob && self.ls_options & LS_TREE_ONLY != 0 {
            return Ok(Visit::Skip);
        }
        let mut line = Vec::new();
        self.format_entry(&mut line, entry, path)?;
        line.push(if self.null_termination { 0 } else { b'\n' });
        self.out.write_all(&line).map_err(|error| write_error(&error))?;
        Ok(if recurse { Visit::Recurse } else { Visit::Skip })
    }

    fn show_recursive(&self, base: &[u8], name: &[u8]) -> bool {
        if self.ls_options & LS_RECURSIVE != 0 {
            return true;
        }
        if self.pathspec.items.is_empty() {
            return false;
        }
        for item in &self.pathspec.items {
            let pattern = &item.pattern;
            let baselen = base.len();
            if pattern.len() < baselen || pattern[..baselen] != *base {
                continue;
            }
            let len = name.len();
            let rest = &pattern[baselen..];
            if rest.len() <= len {
                continue;
            }
            if rest[len] != b'/' {
                continue;
            }
            if rest[..len] != *name {
                continue;
            }
            return true;
        }
        false
    }

    fn format_entry(&self, out: &mut Vec<u8>, entry: &Entry<'_>, path: &[u8]) -> Result<()> {
        let format = &self.format;
        let mut at = 0usize;
        loop {
            let Some(relative) = format[at..].iter().position(|&byte| byte == b'%') else {
                out.extend_from_slice(&format[at..]);
                return Ok(());
            };
            let percent = at + relative;
            out.extend_from_slice(&format[at..percent]);
            at = percent + 1;
            let rest = &format[at..];
            if rest.first() == Some(&b'%') {
                out.push(b'%');
                at += 1;
                continue;
            }
            if let Some(consumed) = expand_literal(rest, out) {
                at += consumed;
                continue;
            }
            if rest.starts_with(b"(objectmode)") {
                out.extend_from_slice(entry.mode.to_string().as_bytes());
                at += "(objectmode)".len();
                continue;
            }
            if rest.starts_with(b"(objecttype)") {
                out.extend_from_slice(entry.mode.object_kind().name().as_bytes());
                at += "(objecttype)".len();
                continue;
            }
            if rest.starts_with(b"(objectsize:padded)") {
                self.expand_objectsize(out, entry, true)?;
                at += "(objectsize:padded)".len();
                continue;
            }
            if rest.starts_with(b"(objectsize)") {
                self.expand_objectsize(out, entry, false)?;
                at += "(objectsize)".len();
                continue;
            }
            if rest.starts_with(b"(objectname)") {
                out.extend_from_slice(&abbreviate(self.odb, &entry.oid, self.abbrev)?);
                at += "(objectname)".len();
                continue;
            }
            if rest.starts_with(b"(path)") {
                let display = relative_path(path, self.prefix);
                if self.null_termination {
                    out.extend_from_slice(&display);
                } else {
                    quote::quote_c_style(&display, self.quote_path, out);
                }
                at += "(path)".len();
                continue;
            }
            return Err(bad_format(rest));
        }
    }

    fn expand_objectsize(&self, out: &mut Vec<u8>, entry: &Entry<'_>, padded: bool) -> Result<()> {
        let mut text = if entry.mode.object_kind() == ObjectKind::Blob {
            match self.odb.info(&entry.oid) {
                Ok(Some(info)) => info.size.to_string().into_bytes(),
                _ if self.fast_long => b"BAD".to_vec(),
                _ => {
                    return Err(Error::fatal(format!(
                        "could not get object info about '{}'",
                        entry.oid
                    )));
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
        out.extend_from_slice(&text);
        Ok(())
    }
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
        let mut text = b"bad ls-tree format: element '".to_vec();
        text.extend_from_slice(rest);
        text.extend_from_slice(b"' does not start with '('");
        return Error::Fatal(text);
    }
    let Some(end) = rest[1..].iter().position(|&byte| byte == b')') else {
        let mut text = b"bad ls-tree format: element '".to_vec();
        text.extend_from_slice(rest);
        text.extend_from_slice(b"' does not end in ')'");
        return Error::Fatal(text);
    };
    let mut text = b"bad ls-tree format: %".to_vec();
    text.extend_from_slice(&rest[..=end + 1]);
    Error::Fatal(text)
}

fn abbreviate(odb: &Odb, oid: &xgit_core::oid::Oid, abbrev: i64) -> Result<Vec<u8>> {
    let full = oid.to_string();
    let len = if abbrev < 0 {
        let least = odb.default_digits()?;
        odb.unique_digits(oid, least)?
    } else {
        let least = usize::try_from(abbrev).unwrap_or(usize::MAX);
        odb.unique_digits(oid, least)?
    };
    Ok(full.as_bytes()[..len.min(full.len())].to_vec())
}

/// Upstream `relative_path`: `in` relative to `prefix`.
fn relative_path(input: &[u8], prefix: Option<&[u8]>) -> Vec<u8> {
    let prefix = prefix.unwrap_or_default();
    if input.is_empty() {
        return b"./".to_vec();
    }
    if prefix.is_empty() {
        return input.to_vec();
    }
    if (input.first() == Some(&b'/')) != (prefix.first() == Some(&b'/')) {
        return input.to_vec();
    }
    let in_len = input.len();
    let prefix_len = prefix.len();
    let mut in_off = 0usize;
    let mut prefix_off = 0usize;
    let mut i = 0usize;
    let mut j = 0usize;
    while i < prefix_len && j < in_len && prefix[i] == input[j] {
        if prefix[i] == b'/' {
            while i < prefix_len && prefix[i] == b'/' {
                i += 1;
            }
            while j < in_len && input[j] == b'/' {
                j += 1;
            }
            prefix_off = i;
            in_off = j;
        } else {
            i += 1;
            j += 1;
        }
    }
    if i >= prefix_len && prefix_off < prefix_len {
        if j >= in_len {
            in_off = in_len;
        } else if input[j] == b'/' {
            while j < in_len && input[j] == b'/' {
                j += 1;
            }
            in_off = j;
        } else {
            i = prefix_off;
        }
    } else if j >= in_len && in_off < in_len && prefix.get(i) == Some(&b'/') {
        while i < prefix_len && prefix[i] == b'/' {
            i += 1;
        }
        in_off = in_len;
    }
    if i >= prefix_len {
        if in_off >= in_len {
            return b"./".to_vec();
        }
        return input[in_off..].to_vec();
    }
    let mut out = Vec::new();
    while i < prefix_len {
        if prefix[i] == b'/' {
            out.extend_from_slice(b"../");
            while i < prefix_len && prefix[i] == b'/' {
                i += 1;
            }
            continue;
        }
        i += 1;
    }
    if prefix.last() != Some(&b'/') {
        out.extend_from_slice(b"../");
    }
    out.extend_from_slice(&input[in_off..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_match_upstream() {
        assert_eq!(relative_path(b"a/b", None), b"a/b");
        assert_eq!(relative_path(b"path0/a", Some(b"path0/")), b"a");
        assert_eq!(relative_path(b"a[a]/three", Some(b"aa/")), b"../a[a]/three");
        assert_eq!(relative_path(b"path0", Some(b"path0/")), b"./");
        assert_eq!(relative_path(b"", None), b"./");
    }

    #[test]
    fn literals_and_hex_expand() {
        let mut out = Vec::new();
        assert_eq!(expand_literal(b"n", &mut out), Some(1));
        assert_eq!(expand_literal(b"x09", &mut out), Some(3));
        assert_eq!(expand_literal(b"xZZ", &mut out), None);
        assert_eq!(out, b"\n\t");
    }
}
