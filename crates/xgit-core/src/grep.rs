//! Content search: patterns, boolean expressions and the line matcher behind `git grep` and
//! `git log --grep`. Ported from upstream Git `grep.c` and `builtin/grep.c`.

mod driver;
mod pattern;
mod search;

use std::io::Write;

use crate::color::{self, ColorBool};
use crate::config::Config;
use crate::environment::Environment;
use crate::error::errno_text;
use crate::path::relative_path;
use crate::quote;
use crate::{Error, Result};

pub use driver::{DriverLookup, Drivers, Funcname};
pub use pattern::{check_hit_marker, clear_hit_marker, compile_patterns};
pub use search::{SearchEnvironment, SearchSource, SourceKind, grep_buffer, search_source};
#[doc(inline)]
pub use pattern::CompiledPattern;

/// One token of the pattern expression list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatternToken {
    Pattern,
    PatternHead,
    PatternBody,
    And,
    OpenParen,
    CloseParen,
    Not,
    Or,
}

/// Which commit header a `GREP_PATTERN_HEAD` pattern searches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderField {
    Author,
    Committer,
    Reflog,
}

impl HeaderField {
    pub fn label(self) -> (&'static [u8], usize) {
        match self {
            Self::Author => (b"author ", 7),
            Self::Committer => (b"committer ", 10),
            Self::Reflog => (b"reflog ", 7),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatternType {
    Unspecified,
    Bre,
    Ere,
    Fixed,
    Pcre,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryMode {
    Default,
    Nomatch,
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrepContext {
    Head,
    Body,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorSlot {
    Context,
    Filename,
    Function,
    LineNo,
    ColumnNo,
    MatchContext,
    MatchSelected,
    Selected,
    Separator,
}

impl ColorSlot {
    pub const COUNT: usize = 9;
    pub const ALL: [Self; Self::COUNT] = [
        Self::Context,
        Self::Filename,
        Self::Function,
        Self::LineNo,
        Self::ColumnNo,
        Self::MatchContext,
        Self::MatchSelected,
        Self::Selected,
        Self::Separator,
    ];

    pub fn index(self) -> usize {
        match self {
            Self::Context => 0,
            Self::Filename => 1,
            Self::Function => 2,
            Self::LineNo => 3,
            Self::ColumnNo => 4,
            Self::MatchContext => 5,
            Self::MatchSelected => 6,
            Self::Selected => 7,
            Self::Separator => 8,
        }
    }

    pub fn config_name(self) -> &'static [u8] {
        match self {
            Self::Context => b"context",
            Self::Filename => b"filename",
            Self::Function => b"function",
            Self::LineNo => b"linenumber",
            Self::ColumnNo => b"column",
            Self::MatchContext => b"matchcontext",
            Self::MatchSelected => b"matchselected",
            Self::Selected => b"selected",
            Self::Separator => b"separator",
        }
    }
}

/// One pattern atom, with the expression markers that upstream keeps in the same list.
#[derive(Clone, Debug)]
pub struct Pattern {
    pub token: PatternToken,
    pub origin: Option<Vec<u8>>,
    pub no: i32,
    pub field: HeaderField,
    pub text: Vec<u8>,
    pub word_regexp: bool,
    pub ignore_case: bool,
    pub fixed: bool,
    pub is_fixed: bool,
    pub(crate) compiled: Option<CompiledPattern>,
}

impl Pattern {
    pub(crate) fn new(
        token: PatternToken,
        origin: Option<Vec<u8>>,
        no: i32,
        field: HeaderField,
        text: Vec<u8>,
    ) -> Self {
        Self {
            token,
            origin,
            no,
            field,
            text,
            word_regexp: false,
            ignore_case: false,
            fixed: false,
            is_fixed: false,
            compiled: None,
        }
    }
}

/// The compiled boolean expression over the pattern list.
#[derive(Clone, Debug)]
pub struct Expr {
    pub node: ExprNode,
    pub hit: bool,
}

#[derive(Clone, Debug)]
pub enum ExprNode {
    Atom { header: bool, index: usize },
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    True,
}

/// Everything that drives one search. The fields correspond to upstream `struct grep_opt`.
pub struct GrepOptions {
    pub patterns: Vec<Pattern>,
    pub header_patterns: Vec<Pattern>,
    pub expression: Option<Expr>,
    pub header_expression: Option<Expr>,
    pub pattern_type: PatternType,
    pub extended_regexp: bool,
    pub ignore_case: bool,
    pub word_regexp: bool,
    pub invert: bool,
    pub status_only: bool,
    pub name_only: bool,
    pub unmatch_name_only: bool,
    pub count: bool,
    pub all_match: bool,
    pub no_body_match: bool,
    pub body_hit: bool,
    pub binary: BinaryMode,
    pub allow_textconv: bool,
    pub linenum: bool,
    pub columnnum: bool,
    pub pathname: bool,
    pub only_matching: bool,
    pub null_following_name: bool,
    pub relative: bool,
    pub max_count: i64,
    pub pre_context: u32,
    pub post_context: u32,
    pub file_break: bool,
    pub heading: bool,
    pub funcname: bool,
    pub funcbody: bool,
    pub color: Option<ColorBool>,
    pub default_color: Option<ColorBool>,
    pub colors: [Vec<u8>; ColorSlot::COUNT],
    pub last_shown: u32,
    pub show_hunk_mark: bool,
    pub quote_path: bool,
    pub utf8: bool,
    pub want_color: bool,
}

impl GrepOptions {
    pub fn new(environment: &Environment) -> Result<Self> {
        let slot = |name: &[u8]| color::parse(name).unwrap_or_default();
        Ok(Self {
            patterns: Vec::new(),
            header_patterns: Vec::new(),
            expression: None,
            header_expression: None,
            pattern_type: PatternType::Unspecified,
            extended_regexp: false,
            ignore_case: false,
            word_regexp: false,
            invert: false,
            status_only: false,
            name_only: false,
            unmatch_name_only: false,
            count: false,
            all_match: false,
            no_body_match: false,
            body_hit: false,
            binary: BinaryMode::Default,
            allow_textconv: false,
            linenum: false,
            columnnum: false,
            pathname: true,
            only_matching: false,
            null_following_name: false,
            relative: true,
            max_count: -1,
            pre_context: 0,
            post_context: 0,
            file_break: false,
            heading: false,
            funcname: false,
            funcbody: false,
            color: None,
            default_color: None,
            colors: [
                slot(b""),
                slot(b"magenta"),
                slot(b""),
                slot(b"green"),
                slot(b"green"),
                slot(b"bold red"),
                slot(b"bold red"),
                slot(b""),
                slot(b"cyan"),
            ],
            last_shown: 0,
            show_hunk_mark: false,
            quote_path: true,
            utf8: crate::regex::uses_utf8(environment),
            want_color: false,
        })
    }

    /// Reads the `grep.*`, `color.grep.*` and `color.ui` settings in order.
    pub fn apply_config(&mut self, config: &Config) -> Result<()> {
        for entry in config.entries() {
            let key = entry.key.as_slice();
            if key == b"grep.extendedregexp" {
                self.extended_regexp = entry.flag()?;
            } else if key == b"grep.patterntype" {
                let Some(value) = entry.value.as_deref() else {
                    return Err(Error::fatal("missing value for 'grep.patterntype'"));
                };
                self.pattern_type = parse_pattern_type(value)?;
            } else if key == b"grep.linenumber" {
                self.linenum = entry.flag()?;
            } else if key == b"grep.column" {
                self.columnnum = entry.flag()?;
            } else if key == b"grep.fullname" {
                self.relative = !entry.flag()?;
            } else if key == b"color.grep" {
                self.color = Some(ColorBool::from_entry(entry)?);
            } else if key == b"color.ui" {
                self.default_color = Some(ColorBool::from_entry(entry)?);
            } else if key == b"color.grep.match" {
                let value = entry.value.as_deref().unwrap_or(b"");
                let parsed = color::parse(value)
                    .ok_or_else(|| Error::fatal(format!("invalid color value: {}", String::from_utf8_lossy(value))))?;
                self.colors[ColorSlot::MatchContext.index()] = parsed.clone();
                self.colors[ColorSlot::MatchSelected.index()] = parsed;
            } else if let Some(slot) = key.strip_prefix(b"color.grep.") {
                let Some(which) =
                    ColorSlot::ALL.into_iter().find(|slot_name| slot_name.config_name() == slot)
                else {
                    return Err(Error::fatal(format!(
                        "bad config variable 'color.grep.{}'",
                        String::from_utf8_lossy(slot)
                    )));
                };
                let value = entry.value.as_deref().unwrap_or(b"");
                let parsed = color::parse(value)
                    .ok_or_else(|| Error::fatal(format!("invalid color value: {}", String::from_utf8_lossy(value))))?;
                self.colors[which.index()] = parsed;
            }
        }
        Ok(())
    }
}

pub fn parse_pattern_type(value: &[u8]) -> Result<PatternType> {
    if value == b"default" {
        Ok(PatternType::Unspecified)
    } else if value == b"basic" {
        Ok(PatternType::Bre)
    } else if value == b"extended" {
        Ok(PatternType::Ere)
    } else if value == b"fixed" {
        Ok(PatternType::Fixed)
    } else if value == b"perl" {
        Ok(PatternType::Pcre)
    } else {
        Err(Error::fatal(format!(
            "bad grep.patterntype argument: {}",
            String::from_utf8_lossy(value)
        )))
    }
}

/// Upstream `append_grep_pat`: splits on newlines before storing.
pub fn append_pat(
    options: &mut GrepOptions,
    text: &[u8],
    origin: Option<&[u8]>,
    no: i32,
    token: PatternToken,
) {
    let origin = origin.map(<[u8]>::to_vec);
    for piece in text.split(|&byte| byte == b'\n') {
        options.patterns.push(Pattern::new(token, origin.clone(), no, HeaderField::Author, piece.to_vec()));
    }
}

pub fn append_pattern(
    options: &mut GrepOptions,
    text: &[u8],
    origin: Option<&[u8]>,
    no: i32,
    token: PatternToken,
) {
    append_pat(options, text, origin, no, token);
}

pub fn append_header_pattern(options: &mut GrepOptions, field: HeaderField, text: &[u8]) {
    for piece in text.split(|&byte| byte == b'\n') {
        options
            .header_patterns
            .push(Pattern::new(PatternToken::PatternHead, Some(b"header".to_vec()), 0, field, piece.to_vec()));
    }
}

/// Upstream `grep_source_name`: formats one source's name for output.
#[allow(clippy::too_many_arguments)]
pub fn source_name(
    relative: bool,
    null_following_name: bool,
    quote_path: bool,
    prefix: &[u8],
    filename: &[u8],
    tree_name_len: usize,
) -> Vec<u8> {
    let tail = &filename[tree_name_len.min(filename.len())..];
    let mut out = Vec::new();
    if null_following_name {
        if relative && !prefix.is_empty() {
            let rel = relative_path(tail, prefix);
            out.extend_from_slice(&filename[..tree_name_len]);
            out.extend_from_slice(&rel);
        } else {
            out.extend_from_slice(filename);
        }
        return out;
    }
    let body = if relative && !prefix.is_empty() {
        let rel = relative_path(tail, prefix);
        let mut quoted = Vec::new();
        quote::quote_c_style(&rel, quote_path, &mut quoted);
        quoted
    } else {
        let mut quoted = Vec::new();
        quote::quote_c_style(tail, quote_path, &mut quoted);
        quoted
    };
    out.extend_from_slice(&filename[..tree_name_len]);
    out.extend_from_slice(&body);
    out
}

pub fn write_bytes(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    out.write_all(bytes).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            Error::ClosedOutput
        } else {
            Error::fatal(format!("write failure on standard output: {}", errno_text(&error)))
        }
    })
}
