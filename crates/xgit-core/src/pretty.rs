//! Commit formats and placeholders: upstream `pretty.c` and `utf8.c`.
//!
//! Formats are resolved once per invocation from built-in names, `pretty.<name>`
//! configuration aliases and explicit format strings. One commit is rendered with
//! [`pretty_print_commit`] or [`format_commit_message`].

mod encode;
mod format;
mod message;
mod trailers;
mod utf8;

use std::collections::HashMap;
use std::path::Path;

use crate::config::Config;
use crate::date::{DateMode, DateModeType};
use crate::environment::Environment;
use crate::grep::GrepOptions;
use crate::mailmap::Mailmap;
use crate::object_name::ObjectNames;
use crate::odb::Odb;
use crate::oid::Oid;
use crate::refs::Refs;
use crate::repository::Repository;
use crate::reflog::ReflogEntry;
use crate::tree;
use crate::{Error, Result};

#[doc(inline)]
pub use encode::{commit_output_encoding, is_utf8_encoding, logmsg_reencode, output_encoding};
pub use format::format_commit_message;
pub use message::{
    format_sanitized_subject, format_subject, pretty_print_commit, render_cover_letter,
    render_mail_commit, skip_blank_lines, MailRenderOptions, OwnedIdent,
};
pub use utf8::{
    display_mode_esc_sequence_len_counted, has_non_ascii, strbuf_utf8_replace, utf8_strnwidth,
    utf8_width, wrapped_bytes, wrapped_text,
};

/// Upstream `enum cmit_fmt`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CommitFormat {
    Raw,
    Oneline,
    Short,
    #[default]
    Medium,
    Full,
    Fuller,
    Email,
    Mboxrd,
    UserFormat,
}

impl CommitFormat {
    pub fn is_mail(self) -> bool {
        matches!(self, Self::Email | Self::Mboxrd)
    }
}

/// What `--pretty`, `--format`, `log.date` and `pretty.<alias>` resolve to.
#[derive(Clone, Debug)]
pub struct FormatSpec {
    pub format: CommitFormat,
    pub user_format: Vec<u8>,
    pub use_terminator: bool,
    pub expand_tabs_default: usize,
    pub default_date_mode: Option<DateModeType>,
}

impl Default for FormatSpec {
    fn default() -> Self {
        Self {
            format: CommitFormat::Medium,
            user_format: Vec::new(),
            use_terminator: false,
            expand_tabs_default: 0,
            default_date_mode: None,
        }
    }
}

impl FormatSpec {
    /// Upstream `commit_format_is_empty`.
    pub fn is_empty(&self) -> bool {
        self.format == CommitFormat::UserFormat && self.user_format.is_empty()
    }
}

struct FormatEntry {
    name: Vec<u8>,
    format: CommitFormat,
    is_tformat: bool,
    expand_tabs: usize,
    is_alias: bool,
    default_date_mode: Option<DateModeType>,
    user_format: Vec<u8>,
}

fn builtin_formats() -> Vec<FormatEntry> {
    let entry = |name: &[u8], format, is_tformat, expand_tabs| FormatEntry {
        name: name.to_vec(),
        format,
        is_tformat,
        expand_tabs,
        is_alias: false,
        default_date_mode: None,
        user_format: Vec::new(),
    };
    vec![
        entry(b"raw", CommitFormat::Raw, false, 0),
        entry(b"medium", CommitFormat::Medium, false, 8),
        entry(b"short", CommitFormat::Short, false, 0),
        entry(b"email", CommitFormat::Email, false, 0),
        entry(b"mboxrd", CommitFormat::Mboxrd, false, 0),
        entry(b"fuller", CommitFormat::Fuller, false, 8),
        entry(b"full", CommitFormat::Full, false, 8),
        entry(b"oneline", CommitFormat::Oneline, true, 0),
        FormatEntry {
            name: b"reference".to_vec(),
            format: CommitFormat::UserFormat,
            is_tformat: true,
            expand_tabs: 0,
            is_alias: false,
            default_date_mode: Some(DateModeType::Short),
            user_format: b"%C(auto)%h (%s, %ad)".to_vec(),
        },
    ]
}

fn ascii_lower(bytes: &[u8]) -> Vec<u8> {
    bytes.iter().map(u8::to_ascii_lowercase).collect()
}

fn starts_with_ignore_case(text: &[u8], prefix: &[u8]) -> bool {
    text.len() >= prefix.len() && text[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Reads the `pretty.<name>` settings after the built-in formats, as upstream
/// `git_pretty_formats_config`. A setting that names a built-in format is ignored.
fn collect_formats(config: &Config) -> Result<Vec<FormatEntry>> {
    let mut formats = builtin_formats();
    let builtin_len = formats.len();
    for entry in config.entries() {
        let key = entry.key.as_slice();
        let Some(name) = key.strip_prefix(b"pretty.") else { continue };
        if formats[..builtin_len].iter().any(|format| format.name == name) {
            continue;
        }
        let Some(value) = entry.value.as_deref() else {
            return Err(Error::Fatal(
                format!("missing value for 'pretty.{}'", String::from_utf8_lossy(name)).into_bytes(),
            ));
        };
        let index = match formats[builtin_len..].iter().position(|format| format.name == name) {
            Some(offset) => builtin_len + offset,
            None => {
                formats.push(FormatEntry {
                    name: name.to_vec(),
                    format: CommitFormat::UserFormat,
                    is_tformat: false,
                    expand_tabs: 0,
                    is_alias: false,
                    default_date_mode: None,
                    user_format: Vec::new(),
                });
                formats.len() - 1
            }
        };
        let slot = &mut formats[index];
        slot.format = CommitFormat::UserFormat;
        slot.is_alias = false;
        slot.is_tformat = false;
        if let Some(stripped) = value.strip_prefix(b"format:") {
            slot.user_format = stripped.to_vec();
        } else if let Some(stripped) = value.strip_prefix(b"tformat:") {
            slot.is_tformat = true;
            slot.user_format = stripped.to_vec();
        } else if value.contains(&b'%') {
            slot.is_tformat = true;
            slot.user_format = value.to_vec();
        } else {
            slot.is_alias = true;
            slot.user_format = value.to_vec();
        }
    }
    Ok(formats)
}

fn find_format(entries: &[FormatEntry], sought: &[u8], original: &[u8], redirections: usize) -> Result<Option<usize>> {
    if redirections >= entries.len() {
        let mut text = b"invalid --pretty format: '".to_vec();
        text.extend_from_slice(original);
        text.extend_from_slice(b"' references an alias which points to itself");
        return Err(Error::Fatal(text));
    }
    let mut found: Option<usize> = None;
    for (index, entry) in entries.iter().enumerate() {
        if !starts_with_ignore_case(&entry.name, sought) {
            continue;
        }
        match found {
            Some(current) if entries[current].name.len() <= entry.name.len() => {}
            _ => found = Some(index),
        }
    }
    let Some(index) = found else { return Ok(None) };
    if entries[index].is_alias {
        let target = entries[index].user_format.clone();
        return find_format(entries, &target, original, redirections + 1);
    }
    Ok(Some(index))
}

/// Upstream `get_commit_format`: resolves one `--pretty` argument.
pub fn parse_format(arg: Option<&[u8]>, config: &Config) -> Result<FormatSpec> {
    let Some(arg) = arg else { return Ok(FormatSpec::default()) };
    let mut spec = FormatSpec::default();
    if let Some(rest) = arg.strip_prefix(b"format:") {
        spec.format = CommitFormat::UserFormat;
        spec.user_format = rest.to_vec();
        return Ok(spec);
    }
    if arg.is_empty() {
        spec.format = CommitFormat::UserFormat;
        spec.use_terminator = true;
        return Ok(spec);
    }
    if let Some(rest) = arg.strip_prefix(b"tformat:") {
        spec.format = CommitFormat::UserFormat;
        spec.user_format = rest.to_vec();
        spec.use_terminator = true;
        return Ok(spec);
    }
    if arg.contains(&b'%') {
        spec.format = CommitFormat::UserFormat;
        spec.user_format = arg.to_vec();
        spec.use_terminator = true;
        return Ok(spec);
    }
    let entries = collect_formats(config)?;
    let Some(index) = find_format(&entries, &ascii_lower(arg), arg, 0)? else {
        let mut text = b"invalid --pretty format: ".to_vec();
        text.extend_from_slice(arg);
        return Err(Error::Fatal(text));
    };
    let entry = &entries[index];
    spec.format = entry.format;
    spec.use_terminator = entry.is_tformat;
    spec.expand_tabs_default = entry.expand_tabs;
    spec.default_date_mode = entry.default_date_mode;
    if entry.format == CommitFormat::UserFormat {
        spec.user_format = entry.user_format.clone();
        spec.use_terminator = entry.is_tformat;
    }
    Ok(spec)
}

/// What a user format asks the walk and command to prepare beyond plain text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UserFormatWant {
    pub notes: bool,
    pub source: bool,
    pub decorate: bool,
}

/// Upstream `userformat_find_requirements`.
pub fn userformat_find_requirements(format: &[u8]) -> UserFormatWant {
    let mut want = UserFormatWant::default();
    let mut at = 0usize;
    while at < format.len() {
        if format[at] != b'%' {
            at += 1;
            continue;
        }
        at += 1;
        if at >= format.len() {
            break;
        }
        if format[at] == b'%' {
            at += 1;
            continue;
        }
        if matches!(format[at], b'+' | b'-' | b' ') {
            at += 1;
            if at >= format.len() {
                break;
            }
        }
        match format[at] {
            b'N' => want.notes = true,
            b'S' => want.source = true,
            b'd' | b'D' => want.decorate = true,
            b'(' => {
                let rest = &format[at + 1..];
                if rest.starts_with(b"decorate") {
                    want.decorate = true;
                }
            }
            _ => {}
        }
        at += 1;
    }
    want
}

/// The decorations of one commit, as `log-tree.c` builds them for `%d`.
#[derive(Clone, Debug)]
pub struct DecorationEntry {
    pub name: Vec<u8>,
    pub kind: DecorationType,
}

/// Upstream `enum decoration_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecorationType {
    None,
    RefLocal,
    RefRemote,
    RefTag,
    RefStash,
    RefHead,
    Grafted,
}

pub type Decorations = HashMap<Oid, Vec<DecorationEntry>>;

/// The pretty printer's view of the repository and the walk.
pub struct PrettyContext<'a> {
    pub format: CommitFormat,
    pub user_format: &'a [u8],
    pub date_mode: DateMode,
    pub date_mode_explicit: bool,
    pub abbrev: i32,
    pub use_color: bool,
    pub expand_tabs_in_log: usize,
    pub output_encoding: Vec<u8>,
    pub graph_width: usize,
    pub mailmap: Option<&'a Mailmap>,
    pub decorations: Option<&'a Decorations>,
    pub decoration_full: bool,
    pub sources: Option<&'a HashMap<Oid, Vec<u8>>>,
    pub grep: Option<&'a GrepOptions>,
    pub config: &'a Config,
    pub repository: &'a Repository,
    pub environment: &'a Environment,
    pub directory: &'a Path,
    pub odb: &'a Odb,
    pub refs: &'a Refs,
    pub names: &'a ObjectNames<'a>,
    pub now: i64,
    pub rev_nr: Option<(usize, usize)>,
    pub subject_prefix: Vec<u8>,
}

/// One commit's raw content and whatever the walk attached to it.
#[derive(Clone, Debug)]
pub struct PrettyCommit {
    pub oid: Oid,
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub raw: Vec<u8>,
    pub flags: u32,
    pub reflog: Option<ReflogView>,
    pub notes_message: Option<Vec<u8>>,
    pub children: Vec<Oid>,
    pub parent_label: Option<Oid>,
    /// Parents to diff against when parent rewriting would hide elided commits.
    pub diff_parents: Option<Vec<Oid>>,
}

/// The reflog entry a commit is being shown through by `--walk-reflogs`.
#[derive(Clone, Debug)]
pub struct ReflogView {
    pub display_ref: Vec<u8>,
    pub short_ref: Vec<u8>,
    pub selector_index: usize,
    pub selector_is_date: bool,
    pub entry: ReflogEntry,
}

impl PrettyCommit {
    /// Reads a commit object from the database.
    pub fn load(odb: &Odb, oid: Oid, flags: u32) -> Result<Self> {
        let object = match odb.read(&oid) {
            Ok(Some(object)) => object,
            Ok(None) => return Err(Error::fatal(format!("missing commit {oid}"))),
            Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
            Err(crate::odb::ReadError::Failed(error)) => return Err(error),
        };
        let parsed = crate::commit_object::Commit::parse(&object.data, oid.kind())?;
        Ok(Self {
            oid,
            tree: parsed.tree,
            parents: parsed.parents,
            raw: object.data,
            flags,
            reflog: None,
            notes_message: None,
            children: Vec::new(),
            parent_label: None,
            diff_parents: None,
        })
    }

    pub fn message(&self) -> &[u8] {
        match find_header_end(&self.raw) {
            Some(at) => self.raw.get(at + 1..).unwrap_or_default(),
            None => b"",
        }
    }
}

/// Position of the blank line after the commit headers, as upstream
/// `find_commit_header`/`get_commit_buffer` locate the message.
pub fn find_header_end(raw: &[u8]) -> Option<usize> {
    let mut at = 0usize;
    while at < raw.len() {
        let end = raw[at..].iter().position(|&byte| byte == b'\n').map_or(raw.len(), |offset| at + offset);
        if end == at {
            return Some(at);
        }
        at = end + 1;
    }
    None
}

/// Renders a commit in the non-user formats (`pretty_print_commit`).
pub fn render_commit(
    context: &PrettyContext<'_>,
    commit: &PrettyCommit,
    out: &mut Vec<u8>,
) -> Result<()> {
    if context.format == CommitFormat::UserFormat {
        return format_commit_message(context, commit, context.user_format, out);
    }
    pretty_print_commit(context, commit, out)
}

/// The mark in front of a commit id, upstream `get_revision_mark`.
pub fn revision_mark(flags: u32, graph: bool, left_right: bool, cherry_mark: bool) -> &'static [u8] {
    if flags & crate::revwalk::BOUNDARY != 0 {
        b"-"
    } else if flags & crate::revwalk::UNINTERESTING != 0 {
        b"^"
    } else if flags & crate::revwalk::PATCHSAME != 0 {
        b"="
    } else if left_right {
        if flags & crate::revwalk::SYMMETRIC_LEFT != 0 { b"<" } else { b">" }
    } else if graph {
        b"*"
    } else if cherry_mark {
        b"+"
    } else {
        b""
    }
}

/// Shortest unique abbreviation of `oid` with at least `min` digits (or
/// `core.abbrev` when `None`), clamped as upstream does.
pub fn abbrev_oid(names: &ObjectNames<'_>, oid: Oid, min: Option<usize>) -> Result<Vec<u8>> {
    names.abbreviate(&oid, min)
}

/// Upstream `repo_find_unique_abbrev` length rules: negative is automatic, zero is full.
pub fn abbreviate_for(
    names: &ObjectNames<'_>,
    oid: &Oid,
    abbrev: i32,
) -> Result<Vec<u8>> {
    if abbrev == 0 {
        return Ok(oid.to_string().into_bytes());
    }
    if abbrev > 0 && abbrev as usize >= oid.kind().hex_len() {
        return Ok(oid.to_string().into_bytes());
    }
    if abbrev < 0 {
        names.abbreviate(oid, None)
    } else {
        names.abbreviate(oid, Some(abbrev as usize))
    }
}

/// The value of `DEFAULT_ABBREV` after `core.abbrev` and `--abbrev` options.
pub fn configured_abbrev(config: &Config, chosen: Option<usize>) -> Result<i32> {
    if let Some(digits) = chosen {
        return Ok(digits as i32);
    }
    let Some(entry) = config.get("core.abbrev") else { return Ok(-1) };
    let value = entry.string()?;
    if value.eq_ignore_ascii_case(b"auto") {
        return Ok(-1);
    }
    if [b"no".as_slice(), b"off", b"false", b""]
        .iter()
        .any(|no| value.eq_ignore_ascii_case(no))
    {
        return Ok(64);
    }
    let digits = entry.integer()?;
    if digits < 4 {
        return Err(Error::fatal(format!("abbrev length out of range: {digits}")));
    }
    Ok(digits as i32)
}

/// Whether a tree is the empty tree for its hash.
pub fn tree_is_empty(odb: &Odb, tree: Oid) -> Result<bool> {
    let object = match odb.read(&tree) {
        Ok(Some(object)) => object,
        Ok(None) => return Ok(true),
        Err(crate::odb::ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        Err(crate::odb::ReadError::Failed(error)) => return Err(error),
    };
    Ok(tree::entries(&object.data, tree.kind()).next().is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_formats_and_aliases_resolve() {
        let config = Config::default();
        let oneline = parse_format(Some(b"oneline"), &config).unwrap();
        assert_eq!(oneline.format, CommitFormat::Oneline);
        assert!(oneline.use_terminator);
        let format = parse_format(Some(b"format:%s"), &config).unwrap();
        assert_eq!(format.format, CommitFormat::UserFormat);
        assert!(!format.use_terminator);
        assert_eq!(format.user_format, b"%s");
        let raw = parse_format(Some(b"%H"), &config).unwrap();
        assert_eq!(raw.user_format, b"%H");
        assert!(raw.use_terminator);
        let reference = parse_format(Some(b"reference"), &config).unwrap();
        assert_eq!(reference.default_date_mode, Some(DateModeType::Short));
        assert!(parse_format(Some(b"missing-format"), &config).is_err());
    }

    #[test]
    fn wants_are_found_in_user_formats() {
        let want = userformat_find_requirements(b"%h %d %S %N");
        assert!(want.decorate && want.source && want.notes);
        let want = userformat_find_requirements(b"%(decorate:prefix=)");
        assert!(want.decorate);
    }
}
