//! `git blame` and `git annotate`: line origins with the output formats of upstream
//! `builtin/blame.c`.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::attributes::Attributes;
use xgit_core::blame::{
    self, Entry, IgnoreFile, LineLookup, Scoreboard, World, METAINFO_SHOWN,
    MORE_THAN_ONE_PATH, PICKAXE_BLAME_COPY, PICKAXE_BLAME_COPY_HARDER, PICKAXE_BLAME_COPY_HARDEST,
    PICKAXE_BLAME_MOVE,
};
use xgit_core::color;
use xgit_core::config::Config;
use xgit_core::date::{self, DateMode, DateModeType};
use xgit_core::environment::Environment;
use xgit_core::index::{FullIndex, Index};
use xgit_core::mailmap::Mailmap;
use xgit_core::number;
use xgit_core::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::revwalk;
use xgit_core::system::Iconv;
use xgit_core::userdiff::{Funcname, UserDiff};
use xgit_core::xdiff;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

const USAGE: &str = "git blame [<options>] [<rev-opts>] [<rev>] [--] <file>";
const ANNOTATE_USAGE: &str = "git annotate [<options>] [<rev-opts>] [<rev>] [--] <file>";

const OPTION_HELP: &str = "\n<rev-opts> are documented in git-rev-list(1)";

const OUTPUT_ANNOTATE_COMPAT: u32 = 1 << 0;
const OUTPUT_LONG_OBJECT_NAME: u32 = 1 << 1;
const OUTPUT_RAW_TIMESTAMP: u32 = 1 << 2;
const OUTPUT_PORCELAIN: u32 = 1 << 3;
const OUTPUT_SHOW_NAME: u32 = 1 << 4;
const OUTPUT_SHOW_NUMBER: u32 = 1 << 5;
const OUTPUT_SHOW_SCORE: u32 = 1 << 6;
const OUTPUT_NO_AUTHOR: u32 = 1 << 7;
const OUTPUT_SHOW_EMAIL: u32 = 1 << 8;
const OUTPUT_LINE_PORCELAIN: u32 = 1 << 9;
const OUTPUT_COLOR_LINE: u32 = 1 << 10;
const OUTPUT_SHOW_AGE_WITH_COLOR: u32 = 1 << 11;

const MINIMUM_ABBREV: i64 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Incremental,
    BlankBoundary,
    ShowRoot,
    ShowStats,
    Progress,
    ScoreDebug,
    ShowName,
    ShowNumber,
    Porcelain,
    LinePorcelain,
    AnnotateCompat,
    RawTimestamp,
    LongObjectName,
    NoAuthor,
    ShowEmail,
    IgnoreWhitespace,
    DiffAlgorithm,
    IgnoreRev,
    IgnoreRevsFile,
    ColorLines,
    ColorByAge,
    Minimal,
    RevisionsFile,
    Contents,
    Copy,
    Move,
    Range,
    Abbrev,
}

static OPTIONS: [Opt<Id>; 28] = [
    Opt::new(Id::Incremental, "", "incremental", "show blame entries as we find them, incrementally"),
    Opt::new(Id::BlankBoundary, "b", "", "do not show object names of boundary commits (Default: off)"),
    Opt::new(Id::ShowRoot, "", "root", "do not treat root commits as boundaries (Default: off)"),
    Opt::new(Id::ShowStats, "", "show-stats", "show work cost statistics"),
    Opt::new(Id::Progress, "", "progress", "force progress reporting"),
    Opt::new(Id::ScoreDebug, "", "score-debug", "show output score for blame entries"),
    Opt::new(Id::ShowName, "f", "show-name", "show original filename (Default: auto)"),
    Opt::new(Id::ShowNumber, "n", "show-number", "show original linenumber (Default: off)"),
    Opt::new(Id::Porcelain, "p", "porcelain", "show in a format designed for machine consumption"),
    Opt::new(Id::LinePorcelain, "", "line-porcelain", "show porcelain format with per-line commit information"),
    Opt::new(Id::AnnotateCompat, "c", "", "use the same output mode as git-annotate (Default: off)"),
    Opt::new(Id::RawTimestamp, "t", "", "show raw timestamp (Default: off)"),
    Opt::new(Id::LongObjectName, "l", "", "show long commit SHA1 (Default: off)"),
    Opt::new(Id::NoAuthor, "s", "", "suppress author name and timestamp (Default: off)"),
    Opt::new(Id::ShowEmail, "e", "show-email", "show author email instead of name (Default: off)"),
    Opt::new(Id::IgnoreWhitespace, "w", "", "ignore whitespace differences"),
    Opt::new(Id::DiffAlgorithm, "", "diff-algorithm", "choose a diff algorithm")
        .takes("<algorithm>")
        .no_negation(),
    Opt::new(Id::IgnoreRev, "", "ignore-rev", "ignore <rev> when blaming").takes("rev"),
    Opt::new(Id::IgnoreRevsFile, "", "ignore-revs-file", "ignore revisions from <file>").takes("file"),
    Opt::new(Id::ColorLines, "", "color-lines", "color redundant metadata from previous line differently"),
    Opt::new(Id::ColorByAge, "", "color-by-age", "color lines by age"),
    Opt::new(Id::Minimal, "", "minimal", "spend extra cycles to find a better match").hidden(),
    Opt::new(Id::RevisionsFile, "S", "", "use revisions from <file> instead of calling git-rev-list")
        .takes("file"),
    Opt::new(Id::Contents, "", "contents", "use <file>'s contents as the final image").takes("file"),
    Opt::new(Id::Copy, "C", "", "find line copies within and across files").may_take("score"),
    Opt::new(Id::Move, "M", "", "find line movements within and across files").may_take("score"),
    Opt::new(Id::Range, "L", "", "process only line range <start>,<end> or function :<funcname>")
        .takes("range"),
    Opt::new(Id::Abbrev, "", "abbrev", "use <n> digits to display object names").may_take("n"),
];

const RULES: Rules = Rules { keep_dashdash: true, stop_at_non_option: false, keep_unknown: true };

static SYNTAX: Syntax<Id> = Syntax { usage: &[USAGE, "", OPTION_HELP], options: &OPTIONS, rules: RULES };
static ANNOTATE_SYNTAX: Syntax<Id> =
    Syntax { usage: &[ANNOTATE_USAGE, "", OPTION_HELP], options: &OPTIONS, rules: RULES };

fn completion(all: bool) -> Vec<u8> {
    let mut words = Vec::new();
    for option in &OPTIONS {
        if option.hidden && !all {
            continue;
        }
        if let Some(long) = option.long {
            let mut word = format!("--{long}");
            if !matches!(option.argument, crate::options::Argument::None) {
                word.push('=');
            }
            words.push(word);
        }
    }
    let mut out = words.join(" ").into_bytes();
    out.push(b'\n');
    out
}

/// Upstream `blame.coloring` values.
#[derive(Clone, Debug)]
struct Settings {
    output_option: u32,
    xdl_opts: u32,
    show_root: bool,
    blank_boundary: bool,
    incremental: bool,
    show_stats: bool,
    show_progress: i64,
    abbrev: i64,
    default_abbrev: i64,
    reverse: bool,
    first_parent: bool,
    output_encoding: Option<Vec<u8>>,
    allow_textconv: bool,
    no_whole_file_rename: bool,
    contents_from: Option<Vec<u8>>,
    opt: u32,
    move_score: u32,
    copy_score: u32,
    ranges: Vec<Vec<u8>>,
    ignore_revs: Vec<Vec<u8>>,
    ignore_files: Vec<IgnoreFile>,
    date_mode: DateMode,
    repeated_meta_color: Vec<u8>,
    coloring_mode: u32,
    mark_unblamable_lines: bool,
    mark_ignored_lines: bool,
    colorfields: Vec<ColorField>,
}

#[derive(Clone, Debug)]
struct ColorField {
    hop: i64,
    color: Vec<u8>,
}

impl Settings {
    fn new() -> Self {
        Self {
            output_option: 0,
            xdl_opts: xdiff::XDF_INDENT_HEURISTIC,
            show_root: false,
            blank_boundary: false,
            incremental: false,
            show_stats: false,
            show_progress: -1,
            abbrev: -1,
            default_abbrev: -1,
            reverse: false,
            first_parent: false,
            output_encoding: None,
            allow_textconv: true,
            no_whole_file_rename: false,
            contents_from: None,
            opt: 0,
            move_score: 0,
            copy_score: 0,
            ranges: Vec::new(),
            ignore_revs: Vec::new(),
            ignore_files: Vec::new(),
            date_mode: DateMode::from_type(DateModeType::Iso8601),
            repeated_meta_color: Vec::new(),
            coloring_mode: 0,
            mark_unblamable_lines: false,
            mark_ignored_lines: false,
            colorfields: Vec::new(),
        }
    }
}

fn parse_algorithm_value(value: &[u8]) -> Option<u32> {
    if value.eq_ignore_ascii_case(b"myers") || value.eq_ignore_ascii_case(b"default") {
        Some(0)
    } else if value.eq_ignore_ascii_case(b"minimal") {
        Some(xdiff::XDF_NEED_MINIMAL)
    } else if value.eq_ignore_ascii_case(b"patience") {
        Some(xdiff::XDF_PATIENCE_DIFF)
    } else if value.eq_ignore_ascii_case(b"histogram") {
        Some(xdiff::XDF_HISTOGRAM_DIFF)
    } else {
        None
    }
}

fn parse_color_fields(text: &[u8], now: i64) -> Result<Vec<ColorField>> {
    let mut fields: Vec<ColorField> = Vec::new();
    let mut expect_color = true;
    for item in text.split(|&byte| byte == b',') {
        if expect_color {
            let Some(parsed) = color::parse(item) else {
                return Err(Error::fatal(xgit_core::error::message([
                    &"expecting a color: " as _,
                    &item as _,
                ])));
            };
            fields.push(ColorField { hop: 0, color: parsed });
            expect_color = false;
        } else {
            let last = fields.last_mut().expect("color precedes date");
            last.hop = date::approxidate(item, now);
            expect_color = true;
        }
    }
    if expect_color {
        return Err(Error::fatal("must end with a color"));
    }
    if let Some(last) = fields.last_mut() {
        last.hop = i64::MAX;
    }
    Ok(fields)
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

fn apply_config(
    config: &Config,
    environment: &Environment,
    settings: &mut Settings,
    warnings: &mut Vec<Vec<u8>>,
) -> Result<()> {
    let now = date::now(environment);
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"blame.showroot" => settings.show_root = entry.flag()?,
            b"blame.blankboundary" => settings.blank_boundary = entry.flag()?,
            b"blame.showemail" => {
                if entry.flag()? {
                    settings.output_option |= OUTPUT_SHOW_EMAIL;
                } else {
                    settings.output_option &= !OUTPUT_SHOW_EMAIL;
                }
            }
            b"blame.date" => {
                let value = entry.string()?;
                settings.date_mode = date::parse_date_format(value, false)?;
            }
            b"blame.ignorerevsfile" => {
                if let Some(path) = entry.path(environment)? {
                    settings.ignore_files.push(IgnoreFile {
                        path: path.as_os_str().as_bytes().to_vec(),
                        default_marked: false,
                    });
                }
            }
            b"blame.markunblamablelines" => settings.mark_unblamable_lines = entry.flag()?,
            b"blame.markignoredlines" => settings.mark_ignored_lines = entry.flag()?,
            b"color.blame.repeatedlines" => {
                let Some(value) = entry.value.as_deref() else {
                    warnings.push(b"missing value for 'color.blame.repeatedLines'".to_vec());
                    continue;
                };
                match color::parse(value) {
                    Some(parsed) => settings.repeated_meta_color = parsed,
                    None => warnings.push(xgit_core::error::message([
                        &"invalid value for 'color.blame.repeatedLines': '" as _,
                        &value as _,
                        &"'" as _,
                    ])),
                }
            }
            b"color.blame.highlightrecent" => {
                let value = entry.string()?;
                settings.colorfields = parse_color_fields(value, now)?;
            }
            b"blame.coloring" => {
                let value = entry.string()?;
                if value == b"repeatedLines" {
                    settings.coloring_mode |= OUTPUT_COLOR_LINE;
                } else if value == b"highlightRecent" {
                    settings.coloring_mode |= OUTPUT_SHOW_AGE_WITH_COLOR;
                } else if value == b"none" {
                    settings.coloring_mode &= !(OUTPUT_COLOR_LINE | OUTPUT_SHOW_AGE_WITH_COLOR);
                } else {
                    warnings.push(xgit_core::error::message([
                        &"invalid value for 'blame.coloring': '" as _,
                        &value as _,
                        &"'" as _,
                    ]));
                }
            }
            b"diff.algorithm" => {
                let value = entry.string()?;
                let Some(algorithm) = parse_algorithm_value(value) else {
                    return Err(Error::failed(xgit_core::error::message([
                        &"unknown value for config 'diff.algorithm': " as _,
                        &value as _,
                    ])));
                };
                settings.xdl_opts &= !xdiff::XDF_DIFF_ALGORITHM_MASK;
                settings.xdl_opts |= algorithm;
            }
            b"diff.indentheuristic" => {
                if entry.flag()? {
                    settings.xdl_opts |= xdiff::XDF_INDENT_HEURISTIC;
                } else {
                    settings.xdl_opts &= !xdiff::XDF_INDENT_HEURISTIC;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

use xgit_core::path;

fn parse_score(value: &[u8]) -> u32 {
    let (number, rest) = number::strtoul(value, number::Radix::Decimal);
    if !rest.is_empty() {
        0
    } else {
        number as u32
    }
}

fn apply_events(
    events: &[Event<Id>],
    settings: &mut Settings,
    syntax: &Syntax<Id>,
) -> Result<()> {
    let bit = |bits: &mut u32, mask: u32, negated: bool| {
        if negated {
            *bits &= !mask;
        } else {
            *bits |= mask;
        }
    };
    for event in events {
        match event.id {
            Id::Incremental => settings.incremental = !event.negated,
            Id::BlankBoundary => settings.blank_boundary = !event.negated,
            Id::ShowRoot => settings.show_root = !event.negated,
            Id::ShowStats => settings.show_stats = !event.negated,
            Id::Progress => settings.show_progress = if event.negated { 0 } else { 1 },
            Id::ScoreDebug => bit(&mut settings.output_option, OUTPUT_SHOW_SCORE, event.negated),
            Id::ShowName => bit(&mut settings.output_option, OUTPUT_SHOW_NAME, event.negated),
            Id::ShowNumber => bit(&mut settings.output_option, OUTPUT_SHOW_NUMBER, event.negated),
            Id::Porcelain => bit(&mut settings.output_option, OUTPUT_PORCELAIN, event.negated),
            Id::LinePorcelain => bit(
                &mut settings.output_option,
                OUTPUT_PORCELAIN | OUTPUT_LINE_PORCELAIN,
                event.negated,
            ),
            Id::AnnotateCompat => bit(&mut settings.output_option, OUTPUT_ANNOTATE_COMPAT, event.negated),
            Id::RawTimestamp => bit(&mut settings.output_option, OUTPUT_RAW_TIMESTAMP, event.negated),
            Id::LongObjectName => bit(&mut settings.output_option, OUTPUT_LONG_OBJECT_NAME, event.negated),
            Id::NoAuthor => bit(&mut settings.output_option, OUTPUT_NO_AUTHOR, event.negated),
            Id::ShowEmail => bit(&mut settings.output_option, OUTPUT_SHOW_EMAIL, event.negated),
            Id::IgnoreWhitespace => bit(&mut settings.xdl_opts, xdiff::XDF_IGNORE_WHITESPACE, event.negated),
            Id::DiffAlgorithm => {
                let Some(value) = event.value.as_deref().map(OsStr::as_bytes) else {
                    return Err(syntax.misuse(Some(b"option `diff-algorithm' requires a value")));
                };
                let Some(algorithm) = parse_algorithm_value(value) else {
                    return Err(Error::Failed {
                        message: b"error: option diff-algorithm accepts \"myers\", \"minimal\", \"patience\" and \"histogram\"".to_vec(),
                        status: 129,
                    });
                };
                settings.xdl_opts &= !xdiff::XDF_DIFF_ALGORITHM_MASK;
                settings.xdl_opts |= algorithm;
            }
            Id::IgnoreRev => {
                if event.negated {
                    settings.ignore_revs.clear();
                } else if let Some(value) = &event.value {
                    settings.ignore_revs.push(value.as_bytes().to_vec());
                }
            }
            Id::IgnoreRevsFile => {
                if event.negated {
                    settings.ignore_files.clear();
                } else if let Some(value) = &event.value {
                    settings.ignore_files.push(IgnoreFile {
                        path: value.as_bytes().to_vec(),
                        default_marked: false,
                    });
                }
            }
            Id::ColorLines => bit(&mut settings.output_option, OUTPUT_COLOR_LINE, event.negated),
            Id::ColorByAge => bit(&mut settings.output_option, OUTPUT_SHOW_AGE_WITH_COLOR, event.negated),
            Id::Minimal => {
                settings.xdl_opts &= !xdiff::XDF_DIFF_ALGORITHM_MASK;
                if !event.negated {
                    settings.xdl_opts |= xdiff::XDF_NEED_MINIMAL;
                }
            }
            Id::RevisionsFile => {
                return Err(Error::unsupported("-S"));
            }
            Id::Contents => {
                if event.negated {
                    settings.contents_from = None;
                } else if let Some(value) = &event.value {
                    settings.contents_from = Some(value.as_bytes().to_vec());
                }
            }
            Id::Copy => {
                if settings.opt & PICKAXE_BLAME_COPY_HARDER != 0 {
                    settings.opt |= PICKAXE_BLAME_COPY_HARDEST;
                }
                if settings.opt & PICKAXE_BLAME_COPY != 0 {
                    settings.opt |= PICKAXE_BLAME_COPY_HARDER;
                }
                settings.opt |= PICKAXE_BLAME_COPY | PICKAXE_BLAME_MOVE;
                if let Some(value) = event.value.as_deref().map(OsStr::as_bytes) {
                    settings.copy_score = parse_score(value);
                }
            }
            Id::Move => {
                settings.opt |= PICKAXE_BLAME_MOVE;
                if let Some(value) = event.value.as_deref().map(OsStr::as_bytes) {
                    settings.move_score = parse_score(value);
                }
            }
            Id::Range => {
                if event.negated {
                    settings.ranges.clear();
                } else if let Some(value) = &event.value {
                    settings.ranges.push(value.as_bytes().to_vec());
                }
            }
            Id::Abbrev => {
                if event.negated {
                    settings.abbrev = 0;
                } else if let Some(value) = event.value.as_deref().map(OsStr::as_bytes) {
                    if value.is_empty() {
                        return Err(Error::Failed {
                            message: b"error: option `abbrev' expects a numerical value".to_vec(),
                            status: 129,
                        });
                    }
                    let (number, rest) = number::leading_decimal(value).unwrap_or((0, 0));
                    if rest != value.len() {
                        return Err(Error::Failed {
                            message: b"error: option `abbrev' expects a numerical value".to_vec(),
                            status: 129,
                        });
                    }
                    let mut value = number;
                    if value != 0 && value < MINIMUM_ABBREV {
                        value = MINIMUM_ABBREV;
                    }
                    settings.abbrev = value;
                } else {
                    settings.abbrev = settings.default_abbrev;
                }
            }
        }
    }
    Ok(())
}

struct PendingRev {
    name: Vec<u8>,
    oid: Oid,
    uninteresting: bool,
}

fn resolve_commit(names: &ObjectNames<'_>, name: &[u8]) -> Result<Oid> {
    let options = NameOptions { hint: Hint::Committish, ..NameOptions::default() };
    match names.resolve(name, &options)? {
        Answer::Found(named) => match names.peel_to_commit(&named.oid)? {
            Some(commit) => Ok(commit),
            None => Err(Error::fatal(xgit_core::error::message([
                &"Non commit " as _,
                &name as _,
                &"?" as _,
            ]))),
        },
        _ => Err(Error::fatal(xgit_core::error::message([
            &"bad revision '" as _,
            &name as _,
            &"'" as _,
        ]))),
    }
}

fn resolve_optional_commit(names: &ObjectNames<'_>, name: &[u8]) -> Result<Option<Oid>> {
    let options = NameOptions { hint: Hint::Committish, ..NameOptions::default() };
    match names.resolve(name, &options)? {
        Answer::Found(named) => names.peel_to_commit(&named.oid),
        _ => Ok(None),
    }
}

/// Splits the words that were not blame options into revision options, revision arguments
/// and the path.
fn split_revision_tokens(
    tokens: &[OsString],
    settings: &mut Settings,
    syntax: &Syntax<Id>,
    names: &ObjectNames<'_>,
    odb: &Odb,
    bare: bool,
) -> Result<(Vec<u8>, Vec<Vec<u8>>)> {
    let dashdash = tokens.iter().position(|word| word.as_bytes() == b"--");
    let (pre, post): (&[OsString], &[OsString]) = match dashdash {
        Some(at) => (&tokens[..at], &tokens[at + 1..]),
        None => (tokens, &[]),
    };
    let mut nonopt: Vec<Vec<u8>> = Vec::new();
    let mut i = 0usize;
    while i < pre.len() {
        let word = pre[i].as_bytes();
        i += 1;
        if word.starts_with(b"--") {
            if word == b"--reverse" {
                settings.reverse = true;
            } else if word == b"--children" {
            } else if word == b"--first-parent" {
                settings.first_parent = true;
            } else if word == b"--indent-heuristic" {
                settings.xdl_opts |= xdiff::XDF_INDENT_HEURISTIC;
            } else if word == b"--no-indent-heuristic" {
                settings.xdl_opts &= !xdiff::XDF_INDENT_HEURISTIC;
            } else if word == b"--textconv" {
                settings.allow_textconv = true;
            } else if word == b"--no-textconv" {
                settings.allow_textconv = false;
            } else if word == b"--no-follow" {
                settings.no_whole_file_rename = true;
            } else if word == b"--follow" || word.starts_with(b"--follow=") {
                settings.no_whole_file_rename = false;
            } else if let Some(value) = word.strip_prefix(b"--encoding=") {
                settings.output_encoding =
                    Some(if value == b"none" { Vec::new() } else { value.to_vec() });
            } else if word == b"--encoding" {
                let Some(next) = pre.get(i) else {
                    return Err(syntax.misuse(Some(b"option `encoding' requires a value")));
                };
                let value = next.as_bytes();
                settings.output_encoding =
                    Some(if value == b"none" { Vec::new() } else { value.to_vec() });
                i += 1;
            } else if let Some(value) = word.strip_prefix(b"--date=") {
                settings.date_mode = date::parse_date_format(value, false)?;
            } else if word == b"--relative-date" {
                settings.date_mode = DateMode::from_type(DateModeType::Relative);
            } else if word == b"--no-relative-date" {
                settings.date_mode = DateMode::from_type(DateModeType::Normal);
            } else {
                let text = xgit_core::error::message([
                    &"unknown option `" as _,
                    &word as _,
                    &"'" as _,
                ]);
                return Err(syntax.misuse(Some(&text)));
            }
        } else if word.starts_with(b"-") && word != b"-" {
            let letter = if word.len() > 1 { word[1] } else { 0 };
            let text = if letter != 0 {
                format!("unknown switch `{}'", letter as char).into_bytes()
            } else {
                b"unknown option `-'".to_vec()
            };
            return Err(syntax.misuse(Some(&text)));
        } else {
            nonopt.push(word.to_vec());
        }
    }
    let is_rev = |name: &[u8]| -> Result<bool> {
        let options = NameOptions { hint: Hint::Any, quiet: true, ..NameOptions::default() };
        match names.resolve(name, &options)? {
            Answer::Found(named) => Ok(matches!(odb.info(&named.oid), Ok(Some(_)))),
            _ => Ok(false),
        }
    };
    if dashdash.is_some() {
        match post.len() {
            2 => {
                if !nonopt.is_empty() {
                    return Err(syntax.misuse(None));
                }
                Ok((post[0].as_bytes().to_vec(), vec![post[1].as_bytes().to_vec()]))
            }
            1 => Ok((post[0].as_bytes().to_vec(), nonopt)),
            _ => Err(syntax.misuse(None)),
        }
    } else {
        if nonopt.is_empty() {
            return Err(syntax.misuse(None));
        }
        if nonopt.len() == 2 && is_rev(&nonopt[1])? {
            let rev = nonopt.pop().expect("one revision");
            let path = nonopt.pop().expect("one path");
            Ok((path, vec![rev]))
        } else {
            if nonopt.len() == 1 && is_rev(&nonopt[0])? && bare {
                return Err(Error::fatal("missing <path> to blame"));
            }
            let path = nonopt.pop().expect("nonempty arguments");
            Ok((path, nonopt))
        }
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    run_impl(context, arguments, false)
}

pub fn annotate(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    run_impl(context, arguments, true)
}

fn parse_rev_word(word: &[u8], names: &ObjectNames<'_>, pending: &mut Vec<PendingRev>) -> Result<()> {
    if word.windows(3).any(|window| window == b"...") {
        return Err(Error::unsupported("symmetric revision ranges in blame"));
    }
    if let Some(at) = word.windows(2).position(|window| window == b"..") {
        let left = &word[..at];
        let right = &word[at + 2..];
        let left = if left.is_empty() { &b"HEAD"[..] } else { left };
        let right = if right.is_empty() { &b"HEAD"[..] } else { right };
        let loid = resolve_commit(names, left)?;
        let roid = resolve_commit(names, right)?;
        pending.push(PendingRev { name: left.to_vec(), oid: loid, uninteresting: true });
        pending.push(PendingRev { name: right.to_vec(), oid: roid, uninteresting: false });
        return Ok(());
    }
    if let Some(rest) = word.strip_prefix(b"^") {
        if rest.is_empty() {
            return Err(Error::Fatal(b"bad revision '^'".to_vec()));
        }
        let oid = resolve_commit(names, rest)?;
        pending.push(PendingRev { name: rest.to_vec(), oid, uninteresting: true });
    } else {
        let oid = resolve_commit(names, word)?;
        pending.push(PendingRev { name: word.to_vec(), oid, uninteresting: false });
    }
    Ok(())
}

fn date_width(mode: &DateMode, environment: &Environment) -> Result<usize> {
    Ok(match mode.kind {
        DateModeType::Rfc2822 => "Thu, 19 Oct 2006 16:00:04 -0700".len(),
        DateModeType::Iso8601Strict => "2006-10-19T16:00:04-07:00".len(),
        DateModeType::Iso8601 => "2006-10-19 16:00:04 -0700".len(),
        DateModeType::Raw => "1161298804 -0700".len(),
        DateModeType::Unix => "1161298804".len(),
        DateModeType::Short => "2006-10-19".len(),
        DateModeType::Relative => strwidth(b"4 years, 11 months ago"),
        DateModeType::Human => "Thu Oct 19 16:00".len(),
        DateModeType::Normal => "Thu Oct 19 16:00:04 2006 -0700".len(),
        DateModeType::Strftime => {
            let now = date::now(environment);
            date::show_date(0, 0, mode, now)?.len()
        }
    })
}

fn strwidth(text: &[u8]) -> usize {
    let mut width = 0usize;
    let mut at = 0usize;
    while at < text.len() {
        let Some(&first) = text.get(at) else { break };
        if first < 0x80 {
            width += 1;
            at += 1;
            continue;
        }
        let (len, cp) = if first & 0xE0 == 0xC0 {
            (2, u32::from(first & 0x1F))
        } else if first & 0xF0 == 0xE0 {
            (3, u32::from(first & 0x0F))
        } else if first & 0xF8 == 0xF0 {
            (4, u32::from(first & 0x07))
        } else {
            return text.len();
        };
        let Some(bytes) = text.get(at + 1..at + len) else { return text.len() };
        let mut cp = cp;
        for &byte in bytes {
            if byte & 0xC0 != 0x80 {
                return text.len();
            }
            cp = (cp << 6) | u32::from(byte & 0x3F);
        }
        at += len;
        let zero = matches!(cp, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F | 0x200B..=0x200F | 0xFEFF);
        let wide = matches!(cp, 0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE10..=0xFE19 | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F300..=0x1FAFF | 0x20000..=0x3FFFD);
        if !zero {
            width += if wide { 2 } else { 1 };
        }
    }
    width
}

fn run_impl(context: &mut Context<'_>, arguments: &[OsString], annotate: bool) -> Result<u8> {
    if arguments.len() == 1 {
        let word = arguments[0].as_bytes();
        if word == b"--git-completion-helper" || word == b"--git-completion-helper-all" {
            let text = completion(word == b"--git-completion-helper-all");
            context.write(&text)?;
            return Ok(0);
        }
    }
    let syntax = if annotate { &ANNOTATE_SYNTAX } else { &SYNTAX };
    let parsed = syntax.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let original_directory = context.directory()?.to_owned();
    let prefix = context.follow_setup(&repository)?;
    let working_directory = context.directory()?.to_owned();
    let Context { environment, out, .. } = context;
    let environment: &Environment = environment;
    let out: &mut dyn Write = &mut **out;

    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, &working_directory, &refs)?;
    let names = ObjectNames::new(&repository, environment, &working_directory, &refs, &odb);

    let mut settings = Settings::new();
    settings.colorfields =
        parse_color_fields(b"blue,12 month ago,white,1 month ago,red", date::now(environment))?;
    settings.default_abbrev = configured_default_abbrev(&repository.config)?;
    settings.ignore_files.push(IgnoreFile {
        path: b".git-blame-ignore-revs".to_vec(),
        default_marked: true,
    });
    let mut config_warnings: Vec<Vec<u8>> = Vec::new();
    apply_config(&repository.config, environment, &mut settings, &mut config_warnings)?;
    for warning in config_warnings {
        let mut line = b"warning: ".to_vec();
        line.extend_from_slice(&warning);
        line.push(b'\n');
        let _ = std::io::stderr().lock().write_all(&line);
    }
    apply_events(&parsed.events, &mut settings, syntax)?;
    let bare = repository.work_tree.is_none();
    let (path_word, rev_words) = split_revision_tokens(
        &parsed.arguments,
        &mut settings,
        syntax,
        &names,
        &odb,
        bare,
    )?;
    let prefix_bytes = prefix.as_bytes();
    let path = path::prefix_path(&repository, prefix_bytes, &path_word)?;

    let mut pending: Vec<PendingRev> = Vec::new();
    for word in &rev_words {
        parse_rev_word(word, &names, &mut pending)?;
    }
    if pending.is_empty() && bare {
        let oid = resolve_optional_commit(&names, b"HEAD")?
            .ok_or_else(|| Error::fatal("no such ref: HEAD"))?;
        pending.push(PendingRev { name: b"HEAD".to_vec(), oid, uninteresting: false });
    }

    let output_encoding: Vec<u8> = match &settings.output_encoding {
        Some(encoding) => encoding.clone(),
        None => {
            if let Some(entry) = repository.config.get("i18n.logoutputencoding") {
                entry.string()?.to_vec()
            } else if let Some(entry) = repository.config.get("i18n.commitencoding") {
                entry.string()?.to_vec()
            } else {
                b"UTF-8".to_vec()
            }
        }
    };

    if settings.incremental || settings.output_option & OUTPUT_PORCELAIN != 0 {
        if settings.show_progress > 0 {
            return Err(Error::fatal(
                "--progress can't be used with --incremental or porcelain formats",
            ));
        }
        settings.show_progress = 0;
    } else if settings.show_progress < 0 {
        use std::io::IsTerminal as _;
        settings.show_progress = i64::from(std::io::stderr().is_terminal());
    }

    let hash = odb.hash();
    if settings.abbrev == 0 {
        settings.abbrev = hash.hex_len() as i64;
    }
    if annotate {
        settings.output_option |= OUTPUT_ANNOTATE_COMPAT;
        settings.date_mode = DateMode::from_type(DateModeType::Iso8601);
    }
    let blame_date_width = date_width(&settings.date_mode, environment)?;

    let mut positives: Vec<(Oid, Vec<u8>)> = Vec::new();
    let mut negatives: Vec<(Oid, Vec<u8>)> = Vec::new();
    for rev in &pending {
        if rev.uninteresting {
            negatives.push((rev.oid, rev.name.clone()));
        } else {
            positives.push((rev.oid, rev.name.clone()));
        }
    }
    let final_commit: Option<(Oid, Vec<u8>)>;
    let mut initial: Option<(Oid, Vec<u8>)> = None;
    let mut chain_latest: Option<Oid> = None;
    let mut extra_positive: Option<Oid> = None;
    let mut uninteresting_starts: Vec<Oid> = negatives.iter().map(|(oid, _)| *oid).collect();
    if settings.reverse {
        if settings.contents_from.is_some() {
            return Err(Error::fatal("--contents and --reverse do not blend well."));
        }
        if negatives.len() > 1 {
            return Err(Error::fatal(xgit_core::error::message([
                &"More than one commit to dig up from, " as _,
                &negative_name(&negatives, 0) as _,
                &" and " as _,
                &negative_name(&negatives, 1) as _,
                &"?" as _,
            ])));
        }
        if negatives.is_empty() {
            if positives.len() == 1 {
                let (oid, name) = positives[0].clone();
                negatives.push((oid, name));
                uninteresting_starts.push(oid);
                let Some(head) = resolve_optional_commit(&names, b"HEAD")? else {
                    return Err(Error::fatal("No commit to dig up from?"));
                };
                extra_positive = Some(head);
                positives.push((head, b"HEAD".to_vec()));
            } else {
                return Err(Error::fatal("No commit to dig up from?"));
            }
        }
        initial = negatives.first().cloned();
        final_commit = initial.clone();
        if settings.first_parent {
            if positives.len() > 1 {
                return Err(Error::fatal(xgit_core::error::message([
                    &"More than one commit to dig from " as _,
                    &positive_name(&positives, 0) as _,
                    &" and " as _,
                    &positive_name(&positives, 1) as _,
                    &"?" as _,
                ])));
            }
            if positives.is_empty() {
                return Err(Error::fatal(
                    "--reverse and --first-parent together require specified latest commit",
                ));
            }
            chain_latest = Some(positives[0].0);
            let _ = extra_positive;
        }
    } else {
        if positives.len() > 1 {
            return Err(Error::fatal(xgit_core::error::message([
                &"More than one commit to dig from " as _,
                &positive_name(&positives, 0) as _,
                &" and " as _,
                &positive_name(&positives, 1) as _,
                &"?" as _,
            ])));
        }
        final_commit = positives.first().cloned();
    }

    let mut stdin_contents = None;
    if settings.contents_from.as_deref() == Some(b"-") {
        use std::io::Read as _;
        let mut data = Vec::new();
        std::io::stdin()
            .read_to_end(&mut data)
            .map_err(|error| Error::io("failed to read from stdin", Path::new("<stdin>"), &error))?;
        stdin_contents = Some(data);
    }

    let index_path = Index::path(&repository, environment, &working_directory);
    let index = Index::read_with_sparsity(
        &repository,
        environment,
        &odb,
        &index_path,
        FullIndex::NotRequired,
    )?;
    let mut attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(&repository.common_dir),
    )?;
    if repository.work_tree.is_none() && !repository.config.flag("core.bare")?.unwrap_or(false) {
        attributes.set_direction(xgit_core::attributes::Direction::Index);
    }
    let userdiff = UserDiff::load(&repository.config)?;
    let mailmap = Mailmap::load(&repository, environment, &working_directory, &odb, &names)?;

    let world = World {
        repository: &repository,
        environment,
        directory: &working_directory,
        odb: &odb,
        refs: &refs,
        attributes: &attributes,
        userdiff: &userdiff,
        index: &index,
        names: &names,
    };
    let mut sb = Scoreboard::new(world);
    sb.final_path = path.clone();
    sb.reverse = settings.reverse;
    sb.show_root = settings.show_root;
    sb.first_parent_only = settings.first_parent;
    sb.xdl_opts = settings.xdl_opts;
    sb.allow_textconv = settings.allow_textconv;
    sb.no_whole_file_rename = settings.no_whole_file_rename;
    if settings.move_score != 0 {
        sb.move_score = settings.move_score;
    }
    if settings.copy_score != 0 {
        sb.copy_score = settings.copy_score;
    }
    sb.build_ignore_list(&settings.ignore_files, &settings.ignore_revs)?;
    for warning in std::mem::take(&mut sb.warnings) {
        let mut line = b"warning: ".to_vec();
        line.extend_from_slice(&warning);
        line.push(b'\n');
        let _ = std::io::stderr().lock().write_all(&line);
    }

    if settings.contents_from.is_none()
        && let Some((oid, name)) = &final_commit
    {
        sb.setup_final_origin(*oid, name)?;
    } else {
        let parent_oid = match &final_commit {
            Some((oid, _)) => *oid,
            None => resolve_optional_commit(&names, b"HEAD")?
                .ok_or_else(|| Error::fatal("no such ref: HEAD"))?,
        };
        sb.setup_worktree_commit(
            parent_oid,
            settings.contents_from.as_deref(),
            stdin_contents,
            &original_directory,
        )?;
    }

    for oid in uninteresting_starts {
        let mut stack = vec![oid];
        while let Some(commit) = stack.pop() {
            if !sb.uninteresting.insert(commit) {
                continue;
            }
            sb.set_commit_flags(commit, revwalk::UNINTERESTING);
            stack.extend(sb.parents_of(commit)?);
        }
    }

    if settings.reverse {
        if settings.first_parent {
            let latest = chain_latest.expect("latest commit");
            let initial_oid = initial.as_ref().expect("initial commit").0;
            let mut current = latest;
            let mut guard = 0usize;
            while current != initial_oid {
                let parents = sb.parents_of(current)?;
                let Some(&first) = parents.first() else {
                    return Err(Error::fatal(
                        "--reverse --first-parent together require range along first-parent chain",
                    ));
                };
                sb.children.entry(first).or_default().push(current);
                current = first;
                guard += 1;
                if guard > 1_000_000 {
                    break;
                }
            }
            if current != initial_oid {
                return Err(Error::fatal(
                    "--reverse --first-parent together require range along first-parent chain",
                ));
            }
        } else {
            let mut stack: Vec<Oid> = positives.iter().map(|(oid, _)| *oid).collect();
            if let Some(head) = extra_positive {
                if !stack.contains(&head) {
                    stack.push(head);
                }
            }
            let mut seen = std::collections::HashSet::new();
            while let Some(commit) = stack.pop() {
                if !seen.insert(commit) {
                    continue;
                }
                for parent in sb.parents_of(commit)? {
                    sb.children.entry(parent).or_default().insert(0, commit);
                    stack.push(parent);
                }
            }
        }
    }

    let line_count = sb.line_count();
    let mut range_list: Vec<Vec<u8>> = settings.ranges.clone();
    if line_count > 0 && range_list.is_empty() {
        range_list.push(b"1".to_vec());
    }
    let funcname = if range_list.iter().any(|range| {
        range.first() == Some(&b':') || range.starts_with(b"^:")
    }) {
        let sources = xgit_core::attributes::Sources {
            repository: Some(&repository),
            odb: Some(&odb),
            index: Some(&index),
        };
        match userdiff.find_by_path(&attributes, sources, &path)? {
            Some(driver) => match driver.funcname {
                Some(spec) => Some(Funcname::compile(&spec)?),
                None => None,
            },
            None => None,
        }
    } else {
        None
    };
    let utf8_locale = xgit_core::regex::uses_utf8(environment);
    let mut ranges: Vec<(i64, i64)> = Vec::new();
    let mut anchor = 1i64;
    {
        let lookup = LineLookup { data: &sb.final_buf, starts: &sb.lineno };
        for range in &range_list {
            let Some((bottom, top)) = blame::parse_range_arg(
                range,
                &lookup,
                anchor,
                funcname.as_ref(),
                utf8_locale,
            )? else {
                return Err(syntax.misuse(None));
            };
            if (line_count == 0 && (top != 0 || bottom != 0)) || line_count < bottom {
                let noun: &[u8] = if line_count == 1 { b" line" } else { b" lines" };
                return Err(Error::fatal(xgit_core::error::message([
                    &"file " as _,
                    &path as _,
                    &" has only " as _,
                    &line_count.to_string() as _,
                    &noun as _,
                ])));
            }
            let mut bottom = bottom;
            let mut top = top;
            if bottom < 1 {
                bottom = 1;
            }
            if top < 1 || line_count < top {
                top = line_count;
            }
            bottom -= 1;
            ranges.push((bottom, top));
            anchor = top + 1;
        }
    }
    let ranges = blame::merge_ranges(ranges);
    let mut num_lines = 0i64;
    let origin_index = sb.get_origin(sb.final_commit, &sb.final_path.clone());
    let mut entry_list: Vec<Entry> = Vec::new();
    for &(start, end) in &ranges {
        entry_list.push(Entry {
            lno: start,
            num_lines: end - start,
            suspect: origin_index,
            s_lno: start,
            score: 0,
            ignored: false,
            unblamable: false,
        });
        num_lines += end - start;
    }
    if num_lines == 0 {
        num_lines = line_count;
    }
    sb.origins[origin_index].suspects = entry_list;
    sb.queue_origin(origin_index);

    let mut progress = if settings.show_progress != 0 && num_lines > 0 {
        Some(xgit_core::progress::Progress::start_delayed(
            environment,
            b"Blaming lines".to_vec(),
            Some(num_lines as u64),
        )?)
    } else {
        None
    };
    sb.assign_blame_with_progress(settings.opt, &mut |done| {
        if let Some(progress) = progress.as_mut() {
            progress.update(&mut std::io::stderr().lock(), done as u64);
        }
    })?;
    if let Some(progress) = progress {
        progress.stop(&mut std::io::stderr().lock());
    }

    let printer = Printer {
        sb: &mut sb,
        settings: &mut settings,
        environment,
        odb: &odb,
        names: &names,
        mailmap: &mailmap,
        output_encoding: &output_encoding,
        date_width: blame_date_width,
        layout: Layout::default(),
    };
    render(printer, out, line_count)?;

    if settings.show_stats {
        let text = format!(
            "num read blob: {}\nnum get patch: {}\nnum commits: {}\n",
            sb.num_read_blob, sb.num_get_patch, sb.num_commits
        );
        let _ = out.write_all(text.as_bytes());
    }
    let _ = odb.notices().write_to(&mut std::io::stderr().lock());
    Ok(0)
}

fn negative_name(list: &[(Oid, Vec<u8>)], index: usize) -> Vec<u8> {
    list.get(index).map(|(_, name)| name.clone()).unwrap_or_default()
}

fn positive_name(list: &[(Oid, Vec<u8>)], index: usize) -> Vec<u8> {
    list.get(index).map(|(_, name)| name.clone()).unwrap_or_default()
}

struct CommitInfo {
    author: Vec<u8>,
    author_mail: Vec<u8>,
    author_time: i64,
    author_tz: Vec<u8>,
    committer: Vec<u8>,
    committer_mail: Vec<u8>,
    committer_time: i64,
    committer_tz: Vec<u8>,
    summary: Vec<u8>,
}

struct Printer<'p, 'w, 'n> {
    sb: &'p mut Scoreboard<'w>,
    settings: &'p mut Settings,
    environment: &'p Environment,
    odb: &'p Odb,
    names: &'p ObjectNames<'n>,
    mailmap: &'p Mailmap,
    output_encoding: &'p [u8],
    date_width: usize,
    layout: Layout,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn strip_utf(name: &[u8]) -> Option<&[u8]> {
    let (prefix, mut rest) = name.split_at_checked(3)?;
    if !prefix.eq_ignore_ascii_case(b"utf") {
        return None;
    }
    if let Some(after) = rest.strip_prefix(b"-") {
        rest = after;
    }
    Some(rest)
}

fn same_utf_encoding(a: &[u8], b: &[u8]) -> bool {
    match (strip_utf(a), strip_utf(b)) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

fn same_encoding(a: &[u8], b: &[u8]) -> bool {
    same_utf_encoding(a, b) || a.eq_ignore_ascii_case(b)
}

fn encoding_header(raw: &[u8]) -> Option<Vec<u8>> {
    let header_end = find_subslice(raw, b"\n\n").map_or(raw.len(), |at| at + 1);
    let mut at = 0usize;
    while at < header_end {
        let end = raw[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(raw.len(), |offset| at + offset);
        let line = &raw[at..end];
        if let Some(value) = line.strip_prefix(b"encoding ") {
            return Some(value.to_vec());
        }
        if end >= header_end {
            break;
        }
        at = end + 1;
    }
    None
}

fn reencode_message(raw: &[u8], output_encoding: &[u8]) -> Vec<u8> {
    if output_encoding.is_empty() {
        return raw.to_vec();
    }
    let header = encoding_header(raw);
    let use_encoding = header.as_deref().unwrap_or(b"UTF-8");
    if same_encoding(use_encoding, output_encoding) {
        return raw.to_vec();
    }
    match Iconv::open(use_encoding, output_encoding) {
        Some(mut converter) => converter.convert(raw).unwrap_or_else(|| raw.to_vec()),
        None => raw.to_vec(),
    }
}

fn get_ac_line(
    message: &[u8],
    what: &[u8],
    mailmap: &Mailmap,
) -> (Vec<u8>, Vec<u8>, i64, Vec<u8>) {
    let unknown = || {
        (
            b"(unknown)".to_vec(),
            b"(unknown)".to_vec(),
            0i64,
            b"(unknown)".to_vec(),
        )
    };
    let Some(at) = find_subslice(message, what) else { return unknown() };
    let rest = &message[at + what.len()..];
    let end = rest.iter().position(|&byte| byte == b'\n').unwrap_or(rest.len());
    let line = &rest[..end];
    let Some(ident) = xgit_core::ident::split_ident_line(line) else {
        return unknown();
    };
    let mut name = ident.name.to_vec();
    let mut mail = ident.mail.to_vec();
    if let Some((mapped_name, mapped_mail)) = mailmap.map(ident.name, ident.mail) {
        name = mapped_name.to_vec();
        mail = mapped_mail.to_vec();
    }
    let time = ident
        .date
        .and_then(|date| number::leading_decimal(date).map(|(value, _)| value))
        .unwrap_or(0);
    let tz = ident.tz.map(<[u8]>::to_vec).unwrap_or_else(|| b"(unknown)".to_vec());
    let mut mail_out = Vec::with_capacity(mail.len() + 2);
    mail_out.push(b'<');
    mail_out.extend_from_slice(&mail);
    mail_out.push(b'>');
    (name, mail_out, time, tz)
}

fn commit_subject(message: &[u8], oid: &Oid) -> Vec<u8> {
    let body = match find_subslice(message, b"\n\n") {
        Some(at) => &message[at + 2..],
        None => return format!("({oid})").into_bytes(),
    };
    let mut at = 0usize;
    while at < body.len() {
        let end = body[at..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(body.len(), |offset| at + offset);
        let line = &body[at..end];
        let blank = line
            .iter()
            .rev()
            .take_while(|&&byte| number::is_blank(byte))
            .count()
            == line.len();
        if !blank {
            break;
        }
        at = (end + 1).min(body.len());
    }
    if at >= body.len() {
        return format!("({oid})").into_bytes();
    }
    let end = body[at..]
        .iter()
        .position(|&byte| byte == b'\n')
        .map_or(body.len(), |offset| at + offset);
    body[at..end].to_vec()
}

fn write_right(out: &mut Vec<u8>, bytes: &[u8], width: usize) {
    if bytes.len() < width {
        out.extend(std::iter::repeat_n(b' ', width - bytes.len()));
    }
    out.extend_from_slice(bytes);
}

fn write_left(out: &mut Vec<u8>, bytes: &[u8], width: usize) {
    let shown = bytes.len().min(width);
    out.extend_from_slice(&bytes[..shown]);
    if shown < width {
        out.extend(std::iter::repeat_n(b' ', width - shown));
    }
}

fn decimal_width(mut number: u64) -> usize {
    let mut width = 1usize;
    while number >= 10 {
        number /= 10;
        width += 1;
    }
    width
}

impl<'p, 'w, 'n> Printer<'p, 'w, 'n> {
    fn get_commit_info(&self, commit: Oid) -> Result<CommitInfo> {
        let raw = match self.sb.synthetic_buffer(&commit) {
            Some(buffer) => buffer.to_vec(),
            None => match self.odb.read(&commit) {
                Ok(Some(object)) => object.data,
                Ok(None) => {
                    return Err(Error::fatal(format!("unable to read commit {commit}").into_bytes()));
                }
                Err(error) => return Err(error.into()),
            },
        };
        let message = reencode_message(&raw, self.output_encoding);
        let (author, author_mail, author_time, author_tz) =
            get_ac_line(&message, b"\nauthor ", self.mailmap);
        let (committer, committer_mail, committer_time, committer_tz) =
            get_ac_line(&message, b"\ncommitter ", self.mailmap);
        let summary = commit_subject(&message, &commit);
        Ok(CommitInfo {
            author,
            author_mail,
            author_time,
            author_tz,
            committer,
            committer_mail,
            committer_time,
            committer_tz,
            summary,
        })
    }

    fn format_time(&self, time: i64, tz_str: &[u8], raw: bool) -> Result<Vec<u8>> {
        if raw {
            let mut out = time.to_string().into_bytes();
            out.push(b' ');
            out.extend_from_slice(tz_str);
            return Ok(out);
        }
        let tz = number::leading_decimal(tz_str)
            .map(|(value, _)| value as i32)
            .unwrap_or(0);
        let now = date::now(self.environment);
        let mut out = date::show_date(time, tz, &self.settings.date_mode, now)?;
        let width = strwidth(&out);
        if width < self.date_width {
            out.extend(std::iter::repeat_n(b' ', self.date_width - width));
        }
        Ok(out)
    }

    fn determine_line_heat(&self, author_time: i64) -> Vec<u8> {
        let fields = &self.settings.colorfields;
        if fields.is_empty() {
            return Vec::new();
        }
        let mut index = 0usize;
        while index < fields.len() && author_time > fields[index].hop {
            index += 1;
        }
        let index = index.min(fields.len() - 1);
        fields[index].color.clone()
    }

    fn count_marks(&self, entry: &Entry, opt: u32) -> usize {
        let commit = self.sb.origins[entry.suspect].commit;
        let mut count = 0usize;
        if self.sb.commit_flags(&commit) & revwalk::UNINTERESTING != 0
            && !self.settings.blank_boundary
            && opt & OUTPUT_ANNOTATE_COMPAT == 0
        {
            count += 1;
        }
        if self.settings.mark_unblamable_lines && entry.unblamable {
            count += 1;
        }
        if self.settings.mark_ignored_lines && entry.ignored {
            count += 1;
        }
        count
    }

    fn print_marks(&self, entry: &Entry, opt: u32, out: &mut Vec<u8>) -> usize {
        let commit = self.sb.origins[entry.suspect].commit;
        let mut count = 0usize;
        if self.sb.commit_flags(&commit) & revwalk::UNINTERESTING != 0
            && !self.settings.blank_boundary
            && opt & OUTPUT_ANNOTATE_COMPAT == 0
        {
            out.push(b'^');
            count += 1;
        }
        if self.settings.mark_unblamable_lines && entry.unblamable {
            out.push(b'*');
            count += 1;
        }
        if self.settings.mark_ignored_lines && entry.ignored {
            out.push(b'?');
            count += 1;
        }
        count
    }

    fn find_alignment(&mut self) -> Result<()> {
        let mut opt = self.settings.output_option;
        let mut longest_file = 0usize;
        let mut longest_author = 0usize;
        let mut longest_src_lines = 0i64;
        let mut longest_dst_lines = 0i64;
        let mut largest_score = 0u32;
        let mut max_marks_count = 0usize;
        let compute_auto = self.settings.abbrev < 0;
        let mut auto_abbrev = self.settings.default_abbrev;
        let hexlen = self.sb.hash().hex_len() as i64;
        for index in 0..self.sb.ent.len() {
            let entry = self.sb.ent[index].clone();
            let suspect = entry.suspect;
            let commit = self.sb.origins[suspect].commit;
            let path = self.sb.origins[suspect].path.clone();
            let marks = self.count_marks(&entry, opt);
            if max_marks_count < marks {
                max_marks_count = marks;
            }
            if compute_auto {
                let unique = if auto_abbrev < 0 {
                    self.names.abbreviate(&commit, None)?
                } else {
                    self.names
                        .abbreviate(&commit, Some(auto_abbrev.max(MINIMUM_ABBREV) as usize))?
                };
                let len = unique.len() as i64;
                if auto_abbrev < len {
                    auto_abbrev = len;
                }
            }
            if path != self.sb.final_path {
                opt |= OUTPUT_SHOW_NAME;
            }
            if longest_file < path.len() {
                longest_file = path.len();
            }
            if self.sb.commit_flags(&commit) & METAINFO_SHOWN == 0 {
                self.sb.set_commit_flags(commit, METAINFO_SHOWN);
                let ci = self.get_commit_info(commit)?;
                let name = if opt & OUTPUT_SHOW_EMAIL != 0 { &ci.author_mail } else { &ci.author };
                let width = strwidth(name);
                if longest_author < width {
                    longest_author = width;
                }
            }
            let src_end = entry.s_lno + entry.num_lines;
            if longest_src_lines < src_end {
                longest_src_lines = src_end;
            }
            let dst_end = entry.lno + entry.num_lines;
            if longest_dst_lines < dst_end {
                longest_dst_lines = dst_end;
            }
            let mut scored = entry;
            let score = self.sb.score_entry(&mut scored);
            self.sb.ent[index].score = scored.score;
            if largest_score < score {
                largest_score = score;
            }
        }
        if compute_auto {
            self.settings.abbrev = auto_abbrev;
        }
        if self.settings.abbrev < hexlen {
            self.settings.abbrev += max_marks_count as i64;
            if self.settings.abbrev > hexlen {
                self.settings.abbrev = hexlen;
            }
        }
        let _ = hexlen;
        self.settings.output_option = opt;
        let max_orig_digits = decimal_width(longest_src_lines.max(0) as u64);
        let max_digits = decimal_width(longest_dst_lines.max(0) as u64);
        let max_score_digits = decimal_width(u64::from(largest_score));
        self.layout = Layout {
            longest_file,
            longest_author,
            max_orig_digits,
            max_digits,
            max_score_digits,
        };
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct Layout {
    longest_file: usize,
    longest_author: usize,
    max_orig_digits: usize,
    max_digits: usize,
    max_score_digits: usize,
}

impl<'p, 'w, 'n> Printer<'p, 'w, 'n> {
    fn emit_one_suspect_detail(
        &mut self,
        suspect: usize,
        repeat: bool,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let commit = self.sb.origins[suspect].commit;
        if !repeat && self.sb.commit_flags(&commit) & METAINFO_SHOWN != 0 {
            return Ok(false);
        }
        self.sb.set_commit_flags(commit, METAINFO_SHOWN);
        let ci = self.get_commit_info(commit)?;
        out.extend_from_slice(b"author ");
        out.extend_from_slice(&ci.author);
        out.push(b'\n');
        out.extend_from_slice(b"author-mail ");
        out.extend_from_slice(&ci.author_mail);
        out.push(b'\n');
        out.extend_from_slice(format!("author-time {}\n", ci.author_time).as_bytes());
        out.extend_from_slice(b"author-tz ");
        out.extend_from_slice(&ci.author_tz);
        out.push(b'\n');
        out.extend_from_slice(b"committer ");
        out.extend_from_slice(&ci.committer);
        out.push(b'\n');
        out.extend_from_slice(b"committer-mail ");
        out.extend_from_slice(&ci.committer_mail);
        out.push(b'\n');
        out.extend_from_slice(format!("committer-time {}\n", ci.committer_time).as_bytes());
        out.extend_from_slice(b"committer-tz ");
        out.extend_from_slice(&ci.committer_tz);
        out.push(b'\n');
        out.extend_from_slice(b"summary ");
        out.extend_from_slice(&ci.summary);
        out.push(b'\n');
        if self.sb.commit_flags(&commit) & revwalk::UNINTERESTING != 0 {
            out.extend_from_slice(b"boundary\n");
        }
        Ok(true)
    }

    fn write_filename_info(&self, suspect: usize, out: &mut Vec<u8>) {
        if let Some(previous) = self.sb.origins[suspect].previous {
            let prev_commit = self.sb.origins[previous].commit;
            let prev_path = self.sb.origins[previous].path.clone();
            out.extend_from_slice(b"previous ");
            out.extend_from_slice(prev_commit.to_string().as_bytes());
            out.push(b' ');
            quote::quote_c_style(&prev_path, false, out);
            out.push(b'\n');
        }
        let path = self.sb.origins[suspect].path.clone();
        out.extend_from_slice(b"filename ");
        quote::quote_c_style(&path, false, out);
        out.push(b'\n');
    }

    fn emit_porcelain_details(
        &mut self,
        suspect: usize,
        repeat: bool,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let commit = self.sb.origins[suspect].commit;
        if self.emit_one_suspect_detail(suspect, repeat, out)?
            || self.sb.commit_flags(&commit) & MORE_THAN_ONE_PATH != 0
        {
            self.write_filename_info(suspect, out);
        }
        Ok(())
    }

    fn emit_porcelain_per_line_details(&self, entry: &Entry, out: &mut Vec<u8>) {
        if self.settings.mark_unblamable_lines && entry.unblamable {
            out.extend_from_slice(b"unblamable\n");
        }
        if self.settings.mark_ignored_lines && entry.ignored {
            out.extend_from_slice(b"ignored\n");
        }
    }

    fn emit_porcelain(&mut self, entry: &Entry, opt: u32, out: &mut Vec<u8>) -> Result<()> {
        let repeat = opt & OUTPUT_LINE_PORCELAIN != 0;
        let suspect = entry.suspect;
        let commit = self.sb.origins[suspect].commit;
        let hex = commit.to_string().into_bytes();
        out.extend_from_slice(&hex);
        out.extend_from_slice(
            format!(" {} {} {}\n", entry.s_lno + 1, entry.lno + 1, entry.num_lines).as_bytes(),
        );
        self.emit_porcelain_details(suspect, repeat, out)?;
        self.emit_porcelain_per_line_details(entry, out);
        for cnt in 0..entry.num_lines {
            if cnt > 0 {
                out.extend_from_slice(&hex);
                out.extend_from_slice(
                    format!(" {} {}\n", entry.s_lno + 1 + cnt, entry.lno + 1 + cnt).as_bytes(),
                );
                if repeat {
                    self.emit_porcelain_details(suspect, true, out)?;
                }
                self.emit_porcelain_per_line_details(entry, out);
            }
            out.push(b'\t');
            let line = self.sb.nth_line(entry.lno + cnt).to_vec();
            out.extend_from_slice(&line);
        }
        let last = self.sb.nth_line(entry.lno + entry.num_lines - 1).to_vec();
        if !last.is_empty() && last.last() != Some(&b'\n') {
            out.push(b'\n');
        }
        Ok(())
    }

    fn emit_other(
        &mut self,
        entry: &Entry,
        opt: u32,
        prev_commit: Option<Oid>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let suspect = entry.suspect;
        let commit = self.sb.origins[suspect].commit;
        let path = self.sb.origins[suspect].path.clone();
        let ci = self.get_commit_info(commit)?;
        let hex = commit.to_string().into_bytes();
        let show_raw = opt & OUTPUT_RAW_TIMESTAMP != 0;
        let mut default_color: Option<Vec<u8>> = None;
        if opt & OUTPUT_SHOW_AGE_WITH_COLOR != 0 {
            default_color = Some(self.determine_line_heat(ci.author_time));
        }
        for cnt in 0..entry.num_lines {
            let mut length = if opt & OUTPUT_LONG_OBJECT_NAME != 0 {
                hex.len()
            } else {
                self.settings.abbrev.max(0) as usize
            };
            let mut color: Option<Vec<u8>> = None;
            let mut reset: Option<&[u8]> = None;
            if opt & OUTPUT_SHOW_AGE_WITH_COLOR != 0 {
                color = default_color.clone();
                reset = Some(xgit_core::diff::GIT_COLOR_RESET);
            }
            if opt & OUTPUT_COLOR_LINE != 0 {
                if cnt > 0 || prev_commit == Some(commit) {
                    color = Some(self.settings.repeated_meta_color.clone());
                    reset = Some(xgit_core::diff::GIT_COLOR_RESET);
                } else if let Some(default) = &default_color {
                    color = Some(default.clone());
                    reset = Some(xgit_core::diff::GIT_COLOR_RESET);
                } else {
                    color = None;
                    reset = None;
                }
            }
            if let Some(color) = &color {
                out.extend_from_slice(color);
            }
            let flags = self.sb.commit_flags(&commit);
            let hex_buffer: Vec<u8> =
                if flags & revwalk::UNINTERESTING != 0 && self.settings.blank_boundary {
                    vec![b' '; hex.len()]
                } else {
                    hex.clone()
                };
            let marks = self.print_marks(entry, opt, out);
            length = length.saturating_sub(marks);
            let shown = length.min(hex_buffer.len());
            out.extend_from_slice(&hex_buffer[..shown]);
            if opt & OUTPUT_ANNOTATE_COMPAT != 0 {
                let name = if opt & OUTPUT_SHOW_EMAIL != 0 { &ci.author_mail } else { &ci.author };
                out.extend_from_slice(b"\t(");
                write_right(out, name, 10);
                out.push(b'\t');
                let time = self.format_time(ci.author_time, &ci.author_tz, show_raw)?;
                write_right(out, &time, 10);
                out.push(b'\t');
                out.extend_from_slice((entry.lno + 1 + cnt).to_string().as_bytes());
                out.push(b')');
            } else {
                if opt & OUTPUT_SHOW_SCORE != 0 {
                    out.push(b' ');
                    write_right(
                        out,
                        entry.score.to_string().as_bytes(),
                        self.layout.max_score_digits,
                    );
                    out.push(b' ');
                    out.extend_from_slice(b"01");
                }
                if opt & OUTPUT_SHOW_NAME != 0 {
                    out.push(b' ');
                    write_left(out, &path, self.layout.longest_file);
                }
                if opt & OUTPUT_SHOW_NUMBER != 0 {
                    out.push(b' ');
                    write_right(
                        out,
                        (entry.s_lno + 1 + cnt).to_string().as_bytes(),
                        self.layout.max_orig_digits,
                    );
                }
                if opt & OUTPUT_NO_AUTHOR == 0 {
                    let name = if opt & OUTPUT_SHOW_EMAIL != 0 {
                        &ci.author_mail
                    } else {
                        &ci.author
                    };
                    out.extend_from_slice(b" (");
                    out.extend_from_slice(name);
                    let pad = self.layout.longest_author.saturating_sub(strwidth(name));
                    out.extend(std::iter::repeat_n(b' ', pad));
                    out.push(b' ');
                    let time = self.format_time(ci.author_time, &ci.author_tz, show_raw)?;
                    write_right(out, &time, 10);
                }
                out.push(b' ');
                write_right(
                    out,
                    (entry.lno + 1 + cnt).to_string().as_bytes(),
                    self.layout.max_digits,
                );
                out.extend_from_slice(b") ");
            }
            if let Some(reset) = reset {
                out.extend_from_slice(reset);
            }
            let line = self.sb.nth_line(entry.lno + cnt).to_vec();
            out.extend_from_slice(&line);
        }
        let last = self.sb.nth_line(entry.lno + entry.num_lines - 1).to_vec();
        if !last.is_empty() && last.last() != Some(&b'\n') {
            out.push(b'\n');
        }
        Ok(())
    }

    fn output(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let opt = self.settings.output_option;
        let entries = self.sb.ent.clone();
        if opt & OUTPUT_PORCELAIN != 0 {
            let mut seen: std::collections::HashSet<Oid> = std::collections::HashSet::new();
            for entry in &entries {
                let commit = self.sb.origins[entry.suspect].commit;
                if !seen.insert(commit) {
                    continue;
                }
                if self.sb.commit_flags(&commit) & MORE_THAN_ONE_PATH != 0 {
                    continue;
                }
                let mut count = 0usize;
                let mut more = false;
                for &origin in self.sb.origins_of_commit(&commit) {
                    if self.sb.origins[origin].guilty {
                        if count > 0 {
                            more = true;
                            break;
                        }
                        count += 1;
                    }
                }
                if more {
                    self.sb.set_commit_flags(commit, MORE_THAN_ONE_PATH);
                }
            }
        }
        let mut prev_commit: Option<Oid> = None;
        for entry in &entries {
            if opt & OUTPUT_PORCELAIN != 0 {
                self.emit_porcelain(entry, opt, out)?;
            } else {
                self.emit_other(entry, opt, prev_commit, out)?;
                prev_commit = Some(self.sb.origins[entry.suspect].commit);
            }
        }
        Ok(())
    }
}

fn render(mut printer: Printer<'_, '_, '_>, out: &mut dyn Write, _line_count: i64) -> Result<()> {
    let mut buffer = Vec::new();
    if printer.settings.incremental {
        let log = std::mem::take(&mut printer.sb.guilty_log);
        for entry in &log {
            let commit = printer.sb.origins[entry.suspect].commit;
            buffer.extend_from_slice(
                format!(
                    "{} {} {} {}\n",
                    commit,
                    entry.s_lno + 1,
                    entry.lno + 1,
                    entry.num_lines
                )
                .as_bytes(),
            );
            printer.emit_one_suspect_detail(entry.suspect, false, &mut buffer)?;
            printer.write_filename_info(entry.suspect, &mut buffer);
        }
        out.write_all(&buffer).map_err(|error| crate::context::write_error(&error))?;
        return Ok(());
    }
    printer.sb.sort_final();
    printer.sb.coalesce();
    let colors = OUTPUT_COLOR_LINE | OUTPUT_SHOW_AGE_WITH_COLOR;
    if printer.settings.output_option & colors == 0 {
        printer.settings.output_option |= printer.settings.coloring_mode;
    }
    if printer.settings.output_option & OUTPUT_PORCELAIN == 0 {
        printer.find_alignment()?;
        if printer.settings.repeated_meta_color.is_empty()
            && printer.settings.output_option & OUTPUT_COLOR_LINE != 0
        {
            printer.settings.repeated_meta_color =
                color::parse(b"cyan").unwrap_or_else(|| b"\x1b[36m".to_vec());
        }
    }
    if printer.settings.output_option & OUTPUT_ANNOTATE_COMPAT != 0 {
        printer.settings.output_option &= !colors;
    }
    printer.output(&mut buffer)?;
    out.write_all(&buffer).map_err(|error| crate::context::write_error(&error))?;
    Ok(())
}

// MORE
