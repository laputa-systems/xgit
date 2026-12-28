//! `git grep`: search tracked files, the index, trees or a directory for patterns.
//! Ported from upstream Git `builtin/grep.c`, with the engine in `xgit_core::grep`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead as _, IsTerminal as _, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use xgit_core::attributes::{Attributes, Sources};
use xgit_core::color::ColorBool;
use xgit_core::config::{self, Config};
use xgit_core::convert::Converter;
use xgit_core::dir::{Dir, Flags as DirFlags};
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::grep::{
    self, BinaryMode, GrepOptions, PatternToken, PatternType, SearchEnvironment, SearchSource,
    SourceKind,
};
use xgit_core::index::{Index, Stage};
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, ObjectNames, Options as NameOptions};
use xgit_core::odb::{Notices, Odb};
use xgit_core::oid::{HashKind, Oid};
use xgit_core::pager;
use xgit_core::pathspec::{AttrLookup, Global, Magic, Match, ParseFlags, ParseOptions, Pathspec};
use xgit_core::refs::{Refs, Resolution};
use xgit_core::repository::{Discovery, Format, RefFormat, Repository, SetupPaths};
use xgit_core::run_command::ChildProcess;
use xgit_core::tree::{self, Mode};
use xgit_core::userdiff::UserDiff;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Step, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Group,
    Cached,
    NoIndex,
    Untracked,
    ExcludeStandard,
    RecurseSubmodules,
    Invert,
    IgnoreCase,
    WordRegexp,
    Text,
    BinaryNoMatch,
    Textconv,
    Recursive,
    MaxDepth,
    ExtendedRegexp,
    BasicRegexp,
    FixedStrings,
    PerlRegexp,
    LineNumber,
    Column,
    NoFilename,
    WithFilename,
    FullName,
    FilesWithMatches,
    NameOnly,
    FilesWithoutMatch,
    Null,
    OnlyMatching,
    Count,
    Color,
    Break,
    Heading,
    Context,
    BeforeContext,
    AfterContext,
    Threads,
    ShowFunction,
    FunctionContext,
    File,
    Pattern,
    And,
    Or,
    Not,
    OpenParen,
    CloseParen,
    Quiet,
    AllMatch,
    OpenFilesInPager,
    ExtGrep,
    MaxCount,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git grep [<options>] [-e] <pattern> [<rev>...] [[--] <path>...]"],
    options: &[
        Opt::new(Id::Cached, "", "cached", "search in index instead of in the work tree"),
        Opt::new(Id::NoIndex, "", "no-index", "find in contents not managed by git"),
        Opt::new(Id::Untracked, "", "untracked", "search in both tracked and untracked files"),
        Opt::new(Id::ExcludeStandard, "", "exclude-standard", "ignore files specified via '.gitignore'"),
        Opt::new(Id::RecurseSubmodules, "", "recurse-submodules", "recursively search in each submodule"),
        Opt::group(Id::Group, ""),
        Opt::new(Id::Invert, "v", "invert-match", "show non-matching lines"),
        Opt::new(Id::IgnoreCase, "i", "ignore-case", "case insensitive matching"),
        Opt::new(Id::WordRegexp, "w", "word-regexp", "match patterns only at word boundaries"),
        Opt::new(Id::Text, "a", "text", "process binary files as text"),
        Opt::new(Id::BinaryNoMatch, "I", "", "don't match patterns in binary files"),
        Opt::new(Id::Textconv, "", "textconv", "process binary files with textconv filters"),
        Opt::new(Id::Recursive, "r", "recursive", "search in subdirectories (default)"),
        Opt::new(Id::MaxDepth, "", "max-depth", "descend at most <n> levels").takes("n").no_negation(),
        Opt::group(Id::Group, ""),
        Opt::new(Id::ExtendedRegexp, "E", "extended-regexp", "use extended POSIX regular expressions"),
        Opt::new(Id::BasicRegexp, "G", "basic-regexp", "use basic POSIX regular expressions (default)"),
        Opt::new(Id::FixedStrings, "F", "fixed-strings", "interpret patterns as fixed strings"),
        Opt::new(Id::PerlRegexp, "P", "perl-regexp", "use Perl-compatible regular expressions"),
        Opt::group(Id::Group, ""),
        Opt::new(Id::LineNumber, "n", "line-number", "show line numbers"),
        Opt::new(Id::Column, "", "column", "show column number of first match"),
        Opt::new(Id::NoFilename, "h", "", "don't show filenames"),
        Opt::new(Id::WithFilename, "H", "", "show filenames"),
        Opt::new(Id::FullName, "", "full-name", "show filenames relative to top directory"),
        Opt::new(Id::FilesWithMatches, "l", "files-with-matches", "show only filenames instead of matching lines"),
        Opt::new(Id::NameOnly, "", "name-only", "synonym for --files-with-matches"),
        Opt::new(Id::FilesWithoutMatch, "L", "files-without-match", "show only the names of files without match"),
        Opt::new(Id::Null, "z", "null", "print NUL after filenames"),
        Opt::new(Id::OnlyMatching, "o", "only-matching", "show only matching parts of a line"),
        Opt::new(Id::Count, "c", "count", "show the number of matches instead of matching lines"),
        Opt::new(Id::Color, "", "color", "highlight matches").may_take("when"),
        Opt::new(Id::Break, "", "break", "print empty line between matches from different files"),
        Opt::new(Id::Heading, "", "heading", "show filename only once above matches from same file"),
        Opt::group(Id::Group, ""),
        Opt::new(Id::Context, "C", "context", "show <n> context lines before and after matches").takes("n"),
        Opt::new(Id::BeforeContext, "B", "before-context", "show <n> context lines before matches").takes("n"),
        Opt::new(Id::AfterContext, "A", "after-context", "show <n> context lines after matches").takes("n"),
        Opt::new(Id::Threads, "", "threads", "use <n> worker threads").takes("n"),
        Opt::new(Id::ShowFunction, "p", "show-function", "show a line with the function name before matches"),
        Opt::new(Id::FunctionContext, "W", "function-context", "show the surrounding function"),
        Opt::group(Id::Group, ""),
        Opt::new(Id::File, "f", "", "read patterns from file").takes("file").no_negation(),
        Opt::new(Id::Pattern, "e", "", "match <pattern>").takes("pattern").no_negation(),
        Opt::new(Id::And, "", "and", "combine patterns specified with -e").no_negation(),
        Opt::new(Id::Or, "", "or", "combine patterns specified with -e").no_negation().hidden(),
        Opt::new(Id::Not, "", "not", "combine patterns specified with -e").no_negation(),
        Opt::new(Id::OpenParen, "(", "", "combine patterns").shows("(").no_negation(),
        Opt::new(Id::CloseParen, ")", "", "combine patterns").shows(")").no_negation(),
        Opt::new(Id::Quiet, "q", "quiet", "indicate hit with exit status without output"),
        Opt::new(Id::AllMatch, "", "all-match", "show only matches from files that match all patterns"),
        Opt::group(Id::Group, ""),
        Opt::new(Id::OpenFilesInPager, "O", "open-files-in-pager", "show matching files in the pager").may_take("pager"),
        Opt::new(Id::ExtGrep, "", "ext-grep", "allow calling of grep(1) (ignored by this build)").hidden(),
        Opt::new(Id::MaxCount, "m", "max-count", "maximum number of results per file").takes("num"),
    ],
    rules: Rules { keep_dashdash: true, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum PagerChoice {
    None,
    Default,
    Named(Vec<u8>),
}

struct Cli {
    cached: bool,
    untracked: bool,
    use_index: bool,
    opt_exclude: Option<bool>,
    recurse_submodules: bool,
    max_depth: i64,
    num_threads: i64,
    open_pager: PagerChoice,
    fallback_to_no_index: bool,
}

impl Cli {
    fn from_config(config: &Config) -> Result<Self> {
        let mut num_threads = 0i64;
        for entry in config.entries() {
            if entry.key == b"grep.threads" {
                let value = entry.integer()?;
                if value < 0 {
                    return Err(Error::fatal(format!(
                        "invalid number of threads specified ({value}) for grep.threads"
                    )));
                }
                num_threads = value;
            }
        }
        Ok(Self {
            cached: false,
            untracked: false,
            use_index: true,
            opt_exclude: None,
            recurse_submodules: config.flag("submodule.recurse")?.unwrap_or(false),
            max_depth: -1,
            num_threads,
            open_pager: PagerChoice::None,
            fallback_to_no_index: config.flag("grep.fallbacktonoindex")?.unwrap_or(false),
        })
    }
}

fn parse_signed(name: &str, value: &OsStr) -> Result<i64> {
    crate::options::integer(name, value)
}

fn color_event(options: &mut GrepOptions, negated: bool, value: Option<&OsStr>) -> Result<()> {
    if negated {
        options.color = Some(ColorBool::Never);
        return Ok(());
    }
    let Some(value) = value else {
        options.color = Some(ColorBool::Always);
        return Ok(());
    };
    let parsed = ColorBool::from_name(value.as_bytes()).ok_or_else(|| Error::Usage {
        text: b"error: option `color' expects \"always\", \"never\", or \"auto\"\n".to_vec(),
        requested: false,
    })?;
    options.color = Some(parsed);
    Ok(())
}

/// Rewrites `-<num>` into `-C <num>` at option positions, leaving values alone.
fn expand_numeric_options(arguments: &[OsString]) -> Vec<OsString> {
    let mut out = Vec::with_capacity(arguments.len());
    let mut index = 0usize;
    while index < arguments.len() {
        let word = &arguments[index];
        let bytes = word.as_bytes();
        let option_position = !bytes.is_empty() && bytes != b"--";
        if !option_position {
            out.extend_from_slice(&arguments[index..]);
            break;
        }
        if bytes.len() > 1 && bytes[0] == b'-' && bytes[1..].iter().all(|byte| byte.is_ascii_digit()) {
            out.push(OsString::from("-C"));
            out.push(OsString::from_vec(bytes[1..].to_vec()));
            index += 1;
            continue;
        }
        if bytes.len() > 1 && bytes[0] == b'-' {
            out.push(word.clone());
            index += 1;
            if short_option_consumes_next(bytes) && index < arguments.len() {
                out.push(arguments[index].clone());
                index += 1;
            }
            continue;
        }
        if bytes == b"(" || bytes == b")" {
            out.push(word.clone());
            index += 1;
            continue;
        }
        out.extend_from_slice(&arguments[index..]);
        break;
    }
    out
}

fn short_option_consumes_next(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"--") {
        let name = bytes[2..].split(|&byte| byte == b'=').next().unwrap_or_default();
        if bytes.contains(&b'=') {
            return false;
        }
        for option in SYNTAX.options {
            let Some(long) = option.long else { continue };
            if long.as_bytes() == name || format!("no-{long}").as_bytes() == name {
                return matches!(option.argument, crate::options::Argument::Required(_));
            }
        }
        return false;
    }
    let bundle = &bytes[1..];
    let mut at = 0usize;
    while at < bundle.len() {
        let letter = bundle[at] as char;
        let Some(option) = SYNTAX.options.iter().find(|option| option.short == Some(letter))
        else {
            return false;
        };
        match option.argument {
            crate::options::Argument::None => at += 1,
            crate::options::Argument::Required(_) => return at + 1 == bundle.len(),
            crate::options::Argument::Optional(_) => at += 1,
        }
    }
    false
}

fn read_pattern_file(
    path: Option<&[u8]>,
    options: &mut GrepOptions,
    origin: &[u8],
) -> Result<()> {
    let mut lno = 0i32;
    let mut handle = |line: &[u8]| {
        if !line.is_empty() {
            lno += 1;
            grep::append_pattern(options, line, Some(origin), lno, PatternToken::Pattern);
        }
    };
    match path {
        None => {
            let mut input = io::stdin().lock();
            let mut buffer = Vec::new();
            loop {
                buffer.clear();
                let read = input.read_until(b'\n', &mut buffer).map_err(|error| {
                    Error::fatal(format!("read error: {}", errno_text(&error)))
                })?;
                if read == 0 {
                    break;
                }
                if buffer.last() == Some(&b'\n') {
                    buffer.pop();
                    if buffer.last() == Some(&b'\r') {
                        buffer.pop();
                    }
                }
                handle(&buffer);
            }
        }
        Some(filename) => {
            let path = Path::new(OsStr::from_bytes(filename));
            let file = fs::File::open(path).map_err(|error| {
                Error::Fatal(message([
                    &"cannot open '" as _,
                    &filename as _,
                    &"': " as _,
                    &errno_text(&error) as _,
                ]))
            })?;
            let mut reader = io::BufReader::new(file);
            let mut buffer = Vec::new();
            loop {
                buffer.clear();
                let read = reader.read_until(b'\n', &mut buffer).map_err(|error| {
                    Error::fatal(format!("read error: {}", errno_text(&error)))
                })?;
                if read == 0 {
                    break;
                }
                if buffer.last() == Some(&b'\n') {
                    buffer.pop();
                    if buffer.last() == Some(&b'\r') {
                        buffer.pop();
                    }
                }
                handle(&buffer);
            }
        }
    }
    Ok(())
}

fn apply_event(
    options: &mut GrepOptions,
    cli: &mut Cli,
    event: crate::options::Event<Id>,
) -> Result<()> {
    use Id::*;
    let on = !event.negated;
    match event.id {
        Group => {}
        Cached => cli.cached = on,
        NoIndex => cli.use_index = event.negated,
        Untracked => cli.untracked = on,
        ExcludeStandard => cli.opt_exclude = Some(on),
        RecurseSubmodules => cli.recurse_submodules = on,
        Invert => options.invert = on,
        IgnoreCase => options.ignore_case = on,
        WordRegexp => options.word_regexp = on,
        Text => options.binary = if on { BinaryMode::Text } else { BinaryMode::Default },
        BinaryNoMatch => options.binary = if on { BinaryMode::Nomatch } else { BinaryMode::Default },
        Textconv => options.allow_textconv = on,
        Recursive => cli.max_depth = if on { -1 } else { 0 },
        MaxDepth => {
            let value = event.value.as_deref().unwrap_or(OsStr::new(""));
            cli.max_depth = parse_signed("option `max-depth'", value)?;
        }
        ExtendedRegexp => {
            options.pattern_type = if event.negated { PatternType::Unspecified } else { PatternType::Ere };
        }
        BasicRegexp => {
            options.pattern_type = if event.negated { PatternType::Unspecified } else { PatternType::Bre };
        }
        FixedStrings => {
            options.pattern_type = if event.negated { PatternType::Unspecified } else { PatternType::Fixed };
        }
        PerlRegexp => {
            options.pattern_type = if event.negated { PatternType::Unspecified } else { PatternType::Pcre };
        }
        LineNumber => options.linenum = on,
        Column => options.columnnum = on,
        NoFilename => options.pathname = event.negated,
        WithFilename => options.pathname = on,
        FullName => options.relative = event.negated,
        FilesWithMatches | NameOnly => options.name_only = on,
        FilesWithoutMatch => options.unmatch_name_only = on,
        Null => options.null_following_name = on,
        OnlyMatching => options.only_matching = on,
        Count => options.count = on,
        Color => color_event(options, event.negated, event.value.as_deref())?,
        Break => options.file_break = on,
        Heading => options.heading = on,
        Context => {
            if event.negated {
                options.pre_context = 0;
                options.post_context = 0;
            } else {
                let value = event.value.as_deref().unwrap_or(OsStr::new(""));
                let bytes = value.as_bytes();
                let text = std::str::from_utf8(bytes).ok().and_then(|text| text.parse::<i64>().ok());
                let Some(parsed) = text.filter(|_| bytes.iter().all(|b| b.is_ascii_digit() || *b == b'-' || *b == b'+' || *b == b' ')) else {
                    return Err(Error::Usage {
                        text: b"error: switch `C' expects a numerical value\n".to_vec(),
                        requested: false,
                    });
                };
                let parsed = parsed.clamp(0, i64::from(u32::MAX)) as u32;
                options.pre_context = parsed;
                options.post_context = parsed;
            }
        }
        BeforeContext => {
            if event.negated {
                options.pre_context = 0;
            } else {
                let value = event.value.as_deref().unwrap_or(OsStr::new(""));
                let parsed = crate::options::small_integer("option `before-context'", Some(value))?;
                options.pre_context = parsed.max(0) as u32;
            }
        }
        AfterContext => {
            if event.negated {
                options.post_context = 0;
            } else {
                let value = event.value.as_deref().unwrap_or(OsStr::new(""));
                let parsed = crate::options::small_integer("option `after-context'", Some(value))?;
                options.post_context = parsed.max(0) as u32;
            }
        }
        Threads => {
            if event.negated {
                cli.num_threads = 0;
            } else {
                let value = event.value.as_deref().unwrap_or(OsStr::new(""));
                cli.num_threads = parse_signed("option `threads'", value)?;
            }
        }
        ShowFunction => options.funcname = on,
        FunctionContext => options.funcbody = on,
        File => {
            let value = event.value.as_deref().unwrap_or(OsStr::new("")).as_bytes().to_vec();
            if value == b"-" {
                read_pattern_file(None, options, &value)?;
            } else {
                read_pattern_file(Some(&value), options, &value)?;
            }
        }
        Pattern => {
            let value = event.value.as_deref().unwrap_or(OsStr::new(""));
            grep::append_pattern(options, value.as_bytes(), Some(b"-e option"), 0, PatternToken::Pattern);
        }
        And => grep::append_pattern(options, b"--and", Some(b"command line"), 0, PatternToken::And),
        Or => {}
        Not => grep::append_pattern(options, b"--not", Some(b"command line"), 0, PatternToken::Not),
        OpenParen => grep::append_pattern(options, b"(", Some(b"command line"), 0, PatternToken::OpenParen),
        CloseParen => grep::append_pattern(options, b")", Some(b"command line"), 0, PatternToken::CloseParen),
        Quiet => options.status_only = on,
        AllMatch => options.all_match = on,
        OpenFilesInPager => {
            if event.negated {
                cli.open_pager = PagerChoice::None;
            } else if let Some(value) = event.value.as_deref() {
                cli.open_pager = PagerChoice::Named(value.as_bytes().to_vec());
            } else {
                cli.open_pager = PagerChoice::Default;
            }
        }
        ExtGrep => {}
        MaxCount => {
            if event.negated {
                options.max_count = 0;
            } else {
                let value = event.value.as_deref().unwrap_or(OsStr::new(""));
                options.max_count = parse_signed("option `max-count'", value)?;
            }
        }
    }
    Ok(())
}

struct Parsed {
    options: GrepOptions,
    cli: Cli,
    arguments: Vec<OsString>,
}

fn parse(arguments: &[OsString], environment: &Environment, config: &Config) -> Result<Parsed> {
    let mut options = GrepOptions::new(environment)?;
    options.apply_config(config)?;
    options.quote_path = config.flag("core.quotepath")?.unwrap_or(true);
    let mut cli = Cli::from_config(config)?;
    let expanded = expand_numeric_options(arguments);
    let mut steps = SYNTAX.steps(environment, &expanded)?;
    let mut rest: Vec<OsString> = Vec::new();
    loop {
        match steps.step()? {
            None => break,
            Some(Step::Option(event)) => apply_event(&mut options, &mut cli, event)?,
            Some(Step::Argument(word)) => {
                if word == "(" {
                    grep::append_pattern(&mut options, b"(", Some(b"command line"), 0, PatternToken::OpenParen);
                    continue;
                }
                if word == ")" {
                    grep::append_pattern(&mut options, b")", Some(b"command line"), 0, PatternToken::CloseParen);
                    continue;
                }
                rest.push(word);
                rest.extend_from_slice(steps.rest());
                break;
            }
        }
    }
    Ok(Parsed { options, cli, arguments: rest })
}

type GitmodulesEntry = (Vec<u8>, Option<Vec<u8>>);
type Gitmodules = Vec<GitmodulesEntry>;

struct Session {
    repository: Repository,
    odb: Option<Odb>,
    index: Index,
    attributes: Attributes,
    converter: Converter,
    userdiff: UserDiff,
    drivers: grep::Drivers,
    notices: Notices,
    work_tree: Option<PathBuf>,
    submodule_prefix: Vec<u8>,
    gitmodules: Gitmodules,
}

fn parse_gitmodules(data: &[u8]) -> Gitmodules {
    let (entries, _) = config::parse_text(data);
    entries.into_iter().map(|entry| (entry.key, entry.value)).collect()
}

fn load_gitmodules_default(
    repository: &Repository,
    odb: &Odb,
    index: &Index,
) -> Result<Gitmodules> {
    if let Some(work_tree) = &repository.work_tree {
        let path = work_tree.join(".gitmodules");
        if let Ok(data) = fs::read(&path) {
            return Ok(parse_gitmodules(&data));
        }
    }
    for entry in index.entries() {
        if entry.path == b".gitmodules"
            && entry.stage == Stage::Merged
            && let Some(object) = odb.read(&entry.oid)?
        {
            return Ok(parse_gitmodules(&object.data));
        }
    }
    let refs = Refs::open(repository)?;
    if let Ok(Resolution::Found { oid, .. }) = refs.resolve(b"HEAD")
        && let Some(located) = tree::find(odb, &oid, b".gitmodules")?
        && let Some(object) = odb.read(&located.oid)?
    {
        return Ok(parse_gitmodules(&object.data));
    }
    Ok(Vec::new())
}

fn load_gitmodules_treeish(odb: &Odb, treeish: &Oid) -> Result<Gitmodules> {
    let Some(located) = tree::find(odb, treeish, b".gitmodules")? else { return Ok(Vec::new()) };
    let Some(object) = odb.read(&located.oid)? else { return Ok(Vec::new()) };
    Ok(parse_gitmodules(&object.data))
}

fn open_session(
    repository: Repository,
    environment: &Environment,
    directory: &Path,
    submodule_prefix: Vec<u8>,
) -> Result<Session> {
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, directory, &refs)?;
    let notices = odb.notices().clone();
    let index_path = Index::path(&repository, environment, directory);
    let index = Index::read(&index_path, odb.hash(), odb.notices())
        .map_err(|_| Error::fatal("index file corrupt"))?;
    let attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        Some(repository.common_dir.as_path()),
    )?;
    let converter = Converter::load(environment, &repository.config, Some(&repository), &notices)?;
    let userdiff = UserDiff::load(&repository.config)?;
    let drivers = grep::Drivers::load(&repository.config)?;
    let gitmodules = load_gitmodules_default(&repository, &odb, &index)?;
    let work_tree = repository.work_tree.clone();
    Ok(Session {
        repository,
        odb: Some(odb),
        index,
        attributes,
        converter,
        userdiff,
        drivers,
        notices,
        work_tree,
        submodule_prefix,
        gitmodules,
    })
}

fn synthetic_repository(root: &Path, config: Config) -> Repository {
    let git_dir = root.to_path_buf();
    Repository {
        git_dir: git_dir.clone(),
        common_dir: git_dir,
        work_tree: Some(root.to_path_buf()),
        worktree_config_is_bogus: false,
        format: Format {
            version: 0,
            hash: HashKind::Sha1,
            compat: None,
            refs: RefFormat::Files,
            ref_location: None,
            object_location: None,
            worktree_config: false,
            precious_objects: false,
            partial_clone: None,
            relative_worktrees: false,
            submodule_path_config: false,
        },
        config,
        setup: SetupPaths {
            directory: root.to_path_buf(),
            git_dir: PathBuf::from(".git"),
            common_dir: PathBuf::from(".git"),
        },
    }
}

fn synthetic_session(
    environment: &Environment,
    config: Config,
    root: &Path,
) -> Result<Session> {
    let repository = synthetic_repository(root, config);
    let notices = Notices::default();
    let index = Index::empty(HashKind::Sha1);
    let attributes = Attributes::load(
        environment,
        &repository.config,
        repository.work_tree.as_deref(),
        None,
    )?;
    let converter = Converter::load(environment, &repository.config, None, &notices)?;
    let userdiff = UserDiff::load(&repository.config)?;
    let drivers = grep::Drivers::load(&repository.config)?;
    Ok(Session {
        repository,
        odb: None,
        index,
        attributes,
        converter,
        userdiff,
        drivers,
        notices,
        work_tree: Some(root.to_path_buf()),
        submodule_prefix: Vec::new(),
        gitmodules: Vec::new(),
    })
}

fn display_name(options: &GrepOptions, prefix: &[u8], filename: &[u8], tree_name_len: usize) -> Vec<u8> {
    grep::source_name(
        options.relative,
        options.null_following_name,
        options.quote_path,
        prefix,
        filename,
        tree_name_len,
    )
}

impl Session {
    fn hash(&self) -> HashKind {
        self.odb.as_ref().map_or(self.repository.format.hash, Odb::hash)
    }

    fn attr_lookup(&self) -> AttrLookup<'_> {
        AttrLookup {
            attributes: &self.attributes,
            sources: Sources {
                repository: Some(&self.repository),
                odb: self.odb.as_ref(),
                index: Some(&self.index),
            },
        }
    }

    fn search_environment<'a>(
        &'a self,
        environment: &'a Environment,
    ) -> SearchEnvironment<'a> {
        SearchEnvironment {
            attributes: Some(&self.attributes),
            sources: Sources {
                repository: Some(&self.repository),
                odb: self.odb.as_ref(),
                index: Some(&self.index),
            },
            converter: Some(&self.converter),
            userdiff: &self.userdiff,
            drivers: &self.drivers,
            environment,
            notices: &self.notices,
            hash: self.hash(),
        }
    }

    fn search_oid(
        &self,
        options: &mut GrepOptions,
        out: &mut dyn Write,
        oid: Oid,
        name: Vec<u8>,
        path: Option<&[u8]>,
        environment: &Environment,
    ) -> Result<bool> {
        let search = self.search_environment(environment);
        let source = SearchSource { name: &name, path, kind: SourceKind::Oid(oid) };
        grep::search_source(options, &search, &source, out)
    }

    fn search_file(
        &self,
        options: &mut GrepOptions,
        out: &mut dyn Write,
        relative_path: &[u8],
        name: Vec<u8>,
        attribute_path: &[u8],
        environment: &Environment,
    ) -> Result<bool> {
        let search = self.search_environment(environment);
        let source = SearchSource {
            name: &name,
            path: Some(attribute_path),
            kind: SourceKind::File { root: self.work_tree.as_deref(), path: relative_path },
        };
        grep::search_source(options, &search, &source, out)
    }

    fn submodule_name_for_path(&self, path: &[u8]) -> Option<Vec<u8>> {
        let mut found = None;
        for (key, value) in &self.gitmodules {
            let Some(rest) = key.strip_prefix(b"submodule.") else { continue };
            let Some(name) = rest.strip_suffix(b".path") else { continue };
            if value.as_deref() == Some(path) {
                found = Some(name.to_vec());
            }
        }
        found
    }

    fn config_bool_key(&self, key: &[u8]) -> Result<Option<bool>> {
        let Some(entry) = self.repository.config.entries().iter().rev().find(|entry| entry.key == key)
        else {
            return Ok(None);
        };
        Ok(Some(entry.flag()?))
    }

    fn config_string_values(&self, key: &[u8]) -> Vec<Vec<u8>> {
        self.repository
            .config
            .entries()
            .iter()
            .filter(|entry| entry.key == key)
            .filter_map(|entry| entry.value.clone())
            .collect()
    }

    fn is_submodule_active(&self, path: &[u8]) -> Result<bool> {
        let Some(name) = self.submodule_name_for_path(path) else { return Ok(false) };
        let active_key = [b"submodule." as &[u8], &name, b".active"].concat();
        if let Some(active) = self.config_bool_key(&active_key)? {
            return Ok(active);
        }
        let active_values = self.config_string_values(b"submodule.active");
        if !active_values.is_empty() {
            let args: Vec<&[u8]> = active_values.iter().map(Vec::as_slice).collect();
            let parse_options = ParseOptions::default();
            let pathspec = Pathspec::parse(&parse_options, Magic::NONE, &args)?;
            return Ok(pathspec.matches(path, true));
        }
        let url_key = [b"submodule." as &[u8], &name, b".url"].concat();
        Ok(self
            .repository
            .config
            .entries()
            .iter()
            .rev()
            .any(|entry| entry.key == url_key && entry.value.is_some()))
    }

    fn open_submodule(
        &self,
        environment: &Environment,
        path: &[u8],
        submodule_prefix: Vec<u8>,
    ) -> Result<Option<Session>> {
        let candidate = self.work_tree.as_ref().map(|root| root.join(OsStr::from_bytes(path)));
        let has_dot_git = candidate.as_ref().is_some_and(|path| path.join(".git").exists());
        let mut subenv = environment.clone();
        for variable in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_PREFIX",
            "GIT_IMPLICIT_WORK_TREE",
        ] {
            subenv.remove(variable);
        }
        let directory = if has_dot_git {
            let Some(candidate) = candidate.as_ref() else { return Ok(None) };
            subenv.set("GIT_DIR", candidate.join(".git"));
            subenv.set("GIT_WORK_TREE", candidate);
            candidate.clone()
        } else {
            let Some(name) = self.submodule_name_for_path(path) else { return Ok(None) };
            let gitdir = self.repository.git_dir.join("modules").join(OsStr::from_bytes(&name));
            if !gitdir.is_dir() {
                return Ok(None);
            }
            subenv.set("GIT_DIR", &gitdir);
            subenv.set("GIT_IMPLICIT_WORK_TREE", "0");
            if let Some(candidate) = candidate.as_ref().filter(|path| path.is_dir()) {
                subenv.set("GIT_WORK_TREE", candidate);
                candidate.clone()
            } else {
                gitdir
            }
        };
        let repository = match Repository::discover(&subenv, &directory) {
            Ok(Discovery::Found(repository)) => repository,
            _ => return Ok(None),
        };
        match open_session(repository, &subenv, &directory, submodule_prefix) {
            Ok(session) => Ok(Some(session)),
            Err(_) => Ok(None),
        }
    }
}

fn within_depth(path: &[u8], depth: i64, max: i64) -> bool {
    let mut depth = depth;
    for &byte in path {
        if byte == b'/' {
            depth += 1;
            if depth > max {
                return false;
            }
        }
    }
    depth <= max
}

fn max_depth_allows(
    pathspec: &Pathspec,
    path: &[u8],
    is_dir: bool,
    max_depth: i64,
    attrs: Option<AttrLookup<'_>>,
) -> Result<bool> {
    if max_depth < 0 {
        return Ok(true);
    }
    if pathspec.items.is_empty() {
        return Ok(within_depth(path, 0, max_depth));
    }
    if !pathspec.matches_with_attrs(path, is_dir, attrs)? {
        return Ok(false);
    }
    let mut positive = false;
    for item in &pathspec.items {
        if item.magic.contains(Magic::EXCLUDE) {
            continue;
        }
        positive = true;
        let single = Pathspec {
            items: vec![item.clone()],
            magic: item.magic,
            has_wildcard: item.nowildcard_len < item.pattern.len(),
            recursive: pathspec.recursive,
        };
        let how = single.match_pathspec_with_attrs(path, 0, None, is_dir, attrs)?;
        if !how.is_matched() {
            continue;
        }
        if how == Match::FNMATCH {
            return Ok(true);
        }
        let mut len = item.pattern.len();
        if path.get(len) == Some(&b'/') {
            len += 1;
        }
        let tail = if len <= path.len() { &path[len..] } else { b"" };
        if within_depth(tail, 0, max_depth) {
            return Ok(true);
        }
    }
    if !positive {
        return Ok(within_depth(path, 0, max_depth));
    }
    Ok(false)
}

fn verify_filename(prefix: &[u8], arg: &[u8]) -> Result<()> {
    if arg.first() == Some(&b'-') {
        return Err(Error::Fatal(message([
            &"option '" as _,
            &arg as _,
            &"' must come before non-option arguments" as _,
        ])));
    }
    if looks_like_pathspec(arg) || check_filename(prefix, arg) {
        return Ok(());
    }
    Err(Error::Fatal(message([
        &arg as _,
        &": no such path in the working tree.\nUse 'git <command> -- <path>...' to specify paths that do not exist locally." as _,
    ])))
}

fn looks_like_pathspec(arg: &[u8]) -> bool {
    let mut escaped = false;
    for &byte in arg {
        if escaped {
            escaped = false;
        } else if matches!(byte, b'*' | b'?' | b'[' | b'\\') {
            if byte == b'\\' {
                escaped = true;
            } else {
                return true;
            }
        }
    }
    arg.starts_with(b":(")
}

fn check_filename(prefix: &[u8], arg: &[u8]) -> bool {
    let mut path = arg.to_vec();
    let mut use_prefix = true;
    if let Some(rest) = path.strip_prefix(b":/") {
        if rest.is_empty() {
            return true;
        }
        path = rest.to_vec();
        use_prefix = false;
    } else if let Some(rest) = path.strip_prefix(b":!").or_else(|| path.strip_prefix(b":^")) {
        if rest.is_empty() {
            return true;
        }
        path = rest.to_vec();
    }
    let full = if use_prefix && !prefix.is_empty() && path.first() != Some(&b'/') {
        [prefix, &path].concat()
    } else {
        path
    };
    let path = Path::new(OsStr::from_bytes(&full));
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

fn verify_non_filename(prefix: &[u8], arg: &[u8]) -> Result<()> {
    if arg.first() == Some(&b'-') {
        return Ok(());
    }
    if !check_filename(prefix, arg) {
        return Ok(());
    }
    Err(Error::Fatal(message([
        &"ambiguous argument '" as _,
        &arg as _,
        &"': both revision and filename\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'" as _,
    ])))
}

struct RevArg {
    name: Vec<u8>,
    oid: Oid,
    path: Option<Vec<u8>>,
}

fn matches_regular(mode: Mode) -> bool {
    matches!(mode, Mode::FILE | Mode::EXECUTABLE)
}

fn gitlink_wildcard_interesting(pathspec: &Pathspec, full_path: &[u8]) -> bool {
    for item in &pathspec.items {
        if item.magic.contains(Magic::EXCLUDE) {
            continue;
        }
        if item.nowildcard_len >= item.pattern.len() || item.nowildcard_len > full_path.len() {
            continue;
        }
        let prefix = &item.pattern[..item.nowildcard_len];
        let head = &full_path[..item.nowildcard_len];
        if item.magic.contains(Magic::ICASE) {
            if head.eq_ignore_ascii_case(prefix) {
                return true;
            }
        } else if head == prefix {
            return true;
        }
    }
    false
}

fn effective_skip(entry: &xgit_core::index::Entry, session: &Session, apply_sparse: bool) -> bool {
    if !entry.skip_worktree {
        return false;
    }
    if !apply_sparse {
        return true;
    }
    let Some(root) = session.work_tree.as_ref() else { return true };
    let path = root.join(OsStr::from_bytes(&entry.path));
    fs::symlink_metadata(path).is_err()
}

fn grep_cache(
    session: &Session,
    options: &mut GrepOptions,
    pathspec: &Pathspec,
    max_depth: i64,
    prefix: &[u8],
    cached: bool,
    recurse_submodules: bool,
    environment: &Environment,
    out: &mut dyn Write,
) -> Result<bool> {
    let apply_sparse = session.repository.config.flag("core.sparsecheckout")?.unwrap_or(false)
        && !session
            .repository
            .config
            .flag("sparse.expectfilesoutsideofpatterns")?
            .unwrap_or(false);
    let entries = session.index.entries();
    let attrs = Some(session.attr_lookup());
    let mut hit = false;
    let mut nr = 0usize;
    while nr < entries.len() {
        let entry = &entries[nr];
        if entry.mode.is_directory() {
            let mut dir_rel = entry.path.clone();
            if !dir_rel.ends_with(b"/") {
                dir_rel.push(b'/');
            }
            let mut full = session.submodule_prefix.clone();
            full.extend_from_slice(&dir_rel);
            hit |= grep_tree(
                session,
                options,
                pathspec,
                entry.oid,
                &full,
                0,
                &full,
                &dir_rel,
                false,
                !cached,
                max_depth,
                recurse_submodules,
                prefix,
                environment,
                out,
            )?;
            nr += 1;
            if hit && options.status_only {
                break;
            }
            continue;
        }
        let skip = !cached && effective_skip(entry, session, apply_sparse);
        if skip {
            nr += 1;
            continue;
        }
        let mut full = session.submodule_prefix.clone();
        full.extend_from_slice(&entry.path);
        let regular = matches_regular(entry.mode);
        let gitlink = entry.mode == Mode::GITLINK;
        let matched = if regular {
            pathspec.matches_with_attrs(&full, false, attrs)?
                && max_depth_allows(pathspec, &full, false, max_depth, attrs)?
        } else if recurse_submodules && gitlink {
            let leading = pathspec
                .match_leading_pathspec_with_attrs(&full, 0, None, true, attrs)?
                .is_matched()
                || gitlink_wildcard_interesting(pathspec, &full);
            leading && max_depth_allows(pathspec, &full, true, max_depth, attrs)?
        } else {
            false
        };
        if !matched {
            nr += 1;
            continue;
        }
        if regular {
            if cached || entry.assume_valid {
                if entry.stage != Stage::Merged || entry.intent_to_add {
                    nr += 1;
                    continue;
                }
                let name = display_name(options, prefix, &full, 0);
                hit |= session.search_oid(
                    options,
                    out,
                    entry.oid,
                    name,
                    Some(&full),
                    environment,
                )?;
            } else {
                let name = display_name(options, prefix, &full, 0);
                hit |= session.search_file(
                    options,
                    out,
                    &entry.path,
                    name,
                    &full,
                    environment,
                )?;
            }
        } else if gitlink {
            hit |= grep_submodule_worktree(
                session,
                options,
                pathspec,
                max_depth,
                prefix,
                &entry.path,
                cached,
                recurse_submodules,
                environment,
                out,
            )?;
        }
        if entry.stage != Stage::Merged {
            nr += 1;
            while nr < entries.len() && entries[nr].path == entry.path {
                nr += 1;
            }
        } else {
            nr += 1;
        }
        if hit && options.status_only {
            break;
        }
    }
    Ok(hit)
}

fn grep_submodule_worktree(
    parent: &Session,
    options: &mut GrepOptions,
    pathspec: &Pathspec,
    max_depth: i64,
    prefix: &[u8],
    rel_path: &[u8],
    cached: bool,
    recurse_submodules: bool,
    environment: &Environment,
    out: &mut dyn Write,
) -> Result<bool> {
    if !parent.is_submodule_active(rel_path)? {
        return Ok(false);
    }
    let new_prefix = [parent.submodule_prefix.as_slice(), rel_path, b"/"].concat();
    let Some(sub) = parent.open_submodule(environment, rel_path, new_prefix)? else {
        return Ok(false);
    };
    grep_cache(&sub, options, pathspec, max_depth, prefix, cached, recurse_submodules, environment, out)
}

fn grep_submodule_tree(
    parent: &Session,
    options: &mut GrepOptions,
    pathspec: &Pathspec,
    max_depth: i64,
    prefix: &[u8],
    oid: Oid,
    display_filename: &[u8],
    rel_path: &[u8],
    recurse_submodules: bool,
    environment: &Environment,
    out: &mut dyn Write,
) -> Result<bool> {
    if !parent.is_submodule_active(rel_path)? {
        return Ok(false);
    }
    let new_prefix = [parent.submodule_prefix.as_slice(), rel_path, b"/"].concat();
    let Some(sub) = parent.open_submodule(environment, rel_path, new_prefix.clone())? else {
        return Ok(false);
    };
    let Some(sub_odb) = sub.odb.as_ref() else { return Ok(false) };
    let info = sub_odb.info(&oid)?;
    let object_type = info.map(|info| info.kind);
    let Some((tree_oid, _object)) = sub_odb.read_peeled(&oid, ObjectKind::Tree)? else {
        return Err(Error::fatal(format!("unable to read tree ({oid})")));
    };
    let mut display_base = display_filename.to_vec();
    display_base.push(b'/');
    let tn_len = display_base.len();
    grep_tree(
        &sub,
        options,
        pathspec,
        tree_oid,
        &display_base,
        tn_len,
        &new_prefix,
        b"",
        object_type == Some(ObjectKind::Commit),
        false,
        max_depth,
        recurse_submodules,
        prefix,
        environment,
        out,
    )
}

fn grep_tree(
    session: &Session,
    options: &mut GrepOptions,
    pathspec: &Pathspec,
    tree_oid: Oid,
    display_base: &[u8],
    tn_len: usize,
    path_base: &[u8],
    tree_rel_base: &[u8],
    check_attr: bool,
    only_existing: bool,
    max_depth: i64,
    recurse_submodules: bool,
    prefix: &[u8],
    environment: &Environment,
    out: &mut dyn Write,
) -> Result<bool> {
    let Some(odb) = session.odb.as_ref() else { return Ok(false) };
    let Some(object) = odb.read(&tree_oid)? else {
        return Err(Error::fatal(format!("unable to read tree ({tree_oid})")));
    };
    if object.kind != ObjectKind::Tree {
        return Err(Error::fatal(format!("unable to read tree ({tree_oid})")));
    }
    let attrs = Some(session.attr_lookup());
    let mut hit = false;
    let mut state = xgit_core::pathspec::Interesting::EntryNotInteresting;
    for entry in tree::entries(&object.data, session.hash()) {
        let entry = entry?;
        if state != xgit_core::pathspec::Interesting::AllEntriesInteresting {
            state = pathspec.tree_entry_interesting_with_attrs(
                entry.name,
                entry.mode,
                path_base,
                attrs,
            )?;
            if state == xgit_core::pathspec::Interesting::AllEntriesNotInteresting {
                break;
            }
            if state == xgit_core::pathspec::Interesting::EntryNotInteresting
                && !(recurse_submodules
                    && entry.mode == Mode::GITLINK
                    && gitlink_wildcard_interesting(pathspec, &[path_base, entry.name].concat()))
            {
                continue;
            }
        }
        let mut full_super = path_base.to_vec();
        full_super.extend_from_slice(entry.name);
        if !max_depth_allows(pathspec, &full_super, entry.mode.is_directory(), max_depth, attrs)? {
            continue;
        }
        let mut display = display_base.to_vec();
        display.extend_from_slice(entry.name);
        let mut rel = tree_rel_base.to_vec();
        rel.extend_from_slice(entry.name);
        if matches_regular(entry.mode) {
            if only_existing {
                let present = session
                    .work_tree
                    .as_ref()
                    .is_some_and(|root| fs::symlink_metadata(root.join(OsStr::from_bytes(&rel))).is_ok());
                if !present {
                    continue;
                }
            }
            let name = display_name(options, prefix, &display, tn_len);
            let attr_path = if check_attr { Some(rel.as_slice()) } else { None };
            hit |= session.search_oid(options, out, entry.oid, name, attr_path, environment)?;
        } else if entry.mode.is_directory() {
            let mut next_display = display.clone();
            next_display.push(b'/');
            let mut next_path = full_super.clone();
            next_path.push(b'/');
            let mut next_rel = rel.clone();
            next_rel.push(b'/');
            hit |= grep_tree(
                session,
                options,
                pathspec,
                entry.oid,
                &next_display,
                tn_len,
                &next_path,
                &next_rel,
                check_attr,
                only_existing,
                max_depth,
                recurse_submodules,
                prefix,
                environment,
                out,
            )?;
        } else if recurse_submodules && entry.mode == Mode::GITLINK {
            hit |= grep_submodule_tree(
                session,
                options,
                pathspec,
                max_depth,
                prefix,
                entry.oid,
                &display,
                &rel,
                recurse_submodules,
                environment,
                out,
            )?;
        }
        if hit && options.status_only {
            break;
        }
    }
    Ok(hit)
}

fn grep_objects(
    session: &mut Session,
    options: &mut GrepOptions,
    pathspec: &Pathspec,
    max_depth: i64,
    prefix: &[u8],
    list: &[RevArg],
    recurse_submodules: bool,
    environment: &Environment,
    out: &mut dyn Write,
) -> Result<bool> {
    let mut hit = false;
    for item in list {
        let (target_oid, object) = {
            let Some(odb) = session.odb.as_ref() else { continue };
            match odb.peel_tags(&item.oid)? {
                Some(found) => found,
                None => {
                    let mut message = b"invalid object '".to_vec();
                    message.extend_from_slice(&item.name);
                    message.extend_from_slice(b"' given.");
                    return Err(Error::Fatal(message));
                }
            }
        };
        if recurse_submodules {
            let gitmodules = match session.odb.as_ref() {
                Some(odb) => load_gitmodules_treeish(odb, &target_oid)?,
                None => Vec::new(),
            };
            session.gitmodules = gitmodules;
        }
        let one_hit = match object.kind {
            ObjectKind::Blob => {
                let name = display_name(options, prefix, &item.name, 0);
                session.search_oid(
                    options,
                    out,
                    target_oid,
                    name,
                    item.path.as_deref(),
                    environment,
                )?
            }
            ObjectKind::Commit | ObjectKind::Tree => {
                let tree_oid = {
                    let Some(odb) = session.odb.as_ref() else { continue };
                    let Some((tree_oid, _)) = odb.read_peeled(&target_oid, ObjectKind::Tree)? else {
                        return Err(Error::fatal(format!("unable to read tree ({})", item.oid)));
                    };
                    tree_oid
                };
                let mut display_base = item.name.clone();
                display_base.push(b':');
                let tn_len = display_base.len();
                let path_base = session.submodule_prefix.clone();
                grep_tree(
                    session,
                    options,
                    pathspec,
                    tree_oid,
                    &display_base,
                    tn_len,
                    &path_base,
                    b"",
                    object.kind == ObjectKind::Commit,
                    false,
                    max_depth,
                    recurse_submodules,
                    prefix,
                    environment,
                    out,
                )?
            }
            other => {
                return Err(Error::fatal(format!(
                    "unable to grep from object of type {}",
                    other.name()
                )));
            }
        };
        hit |= one_hit;
        if hit && options.status_only {
            break;
        }
    }
    Ok(hit)
}

fn repository_for_worktree(base: &Repository, work_tree: &Path, git_dir: PathBuf) -> Repository {
    Repository {
        git_dir: git_dir.clone(),
        common_dir: git_dir,
        work_tree: Some(work_tree.to_path_buf()),
        worktree_config_is_bogus: false,
        format: base.format.clone(),
        config: base.config.clone(),
        setup: SetupPaths {
            directory: work_tree.to_path_buf(),
            git_dir: PathBuf::from(".git"),
            common_dir: PathBuf::from(".git"),
        },
    }
}

fn grep_directory(
    session: &Session,
    options: &mut GrepOptions,
    pathspec: &Pathspec,
    max_depth: i64,
    prefix: &[u8],
    exc_std: bool,
    environment: &Environment,
    out: &mut dyn Write,
) -> Result<bool> {
    let index = Index::empty(session.hash());
    let notices = session.notices.clone();
    let mut names: Vec<Vec<u8>> = Vec::new();
    let mut nested: Vec<Vec<u8>> = Vec::new();
    {
        let mut dir = Dir::new(
            environment,
            &session.repository,
            &index,
            session.odb.as_ref(),
            &notices,
        )?;
        dir.flags = DirFlags::default();
        if exc_std {
            dir.setup_standard_excludes()?;
        }
        let attrs = Some(session.attr_lookup());
        dir.fill_directory_with_attrs(pathspec, attrs)?;
        for entry in dir.entries() {
            if entry.name.ends_with(b"/") {
                nested.push(entry.name.clone());
            } else {
                names.push(entry.name.clone());
            }
        }
    }
    while let Some(dirname) = nested.pop() {
        let Some(root) = session.work_tree.as_ref() else { continue };
        let trimmed = dirname.strip_suffix(b"/").unwrap_or(&dirname);
        let nested_root = root.join(OsStr::from_bytes(trimmed));
        let git_dir = nested_root.join(".git");
        let real_git_dir = fs::canonicalize(&git_dir).unwrap_or(git_dir);
        let repository = repository_for_worktree(&session.repository, &nested_root, real_git_dir);
        let mut dir = Dir::new(environment, &repository, &index, session.odb.as_ref(), &notices)?;
        dir.flags = DirFlags::default();
        if exc_std {
            dir.setup_standard_excludes()?;
        }
        let nested_pathspec = Pathspec { recursive: true, ..Pathspec::default() };
        dir.fill_directory(&nested_pathspec)?;
        for entry in dir.entries() {
            let mut full = dirname.clone();
            full.extend_from_slice(&entry.name);
            if full.ends_with(b"/") {
                nested.push(full);
            } else {
                names.push(full);
            }
        }
    }
    names.sort();
    names.dedup();
    let mut hit = false;
    for name in names {
        let attrs = Some(session.attr_lookup());
        if !pathspec.matches_with_attrs(&name, false, attrs)?
            || !max_depth_allows(pathspec, &name, false, max_depth, attrs)?
        {
            continue;
        }
        let display = display_name(options, prefix, &name, 0);
        hit |= session.search_file(options, out, &name, display, &name, environment)?;
        if hit && options.status_only {
            break;
        }
    }
    Ok(hit)
}

struct Collector(Vec<u8>);

impl Write for Collector {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn run_pager(
    pager: &[u8],
    options: &GrepOptions,
    prefix: &[u8],
    names: &[Vec<u8>],
    environment: &Environment,
    notices: &Notices,
) -> Result<i32> {
    let mut words: Vec<Vec<u8>> = vec![pager.to_vec()];
    if options.patterns.len() == 1 && options.patterns[0].token == PatternToken::Pattern {
        let tail = if pager.len() > 4 && pager[pager.len() - 5] == b'/' {
            &pager[pager.len() - 4..]
        } else {
            pager
        };
        if options.ignore_case && tail == b"less" {
            words.push(b"-I".to_vec());
        }
        if tail == b"less" || tail == b"vi" {
            let mut jump = b"+/".to_vec();
            if tail == b"less" {
                jump.push(b'*');
            }
            jump.extend_from_slice(&options.patterns[0].text);
            words.push(jump);
        }
    }
    words.extend(names.iter().cloned());
    let arguments: Vec<OsString> = words.into_iter().map(OsString::from_vec).collect();
    let mut child = ChildProcess::new(environment, arguments);
    child.shell = true;
    let directory = PathBuf::from(OsStr::from_bytes(prefix));
    if !prefix.is_empty() {
        child.directory = Some(directory.as_path());
    }
    Ok(child.run(notices))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let environment = context.environment.clone();
    let mut repository_opt = context.repository_if_any()?;
    let config = match &repository_opt {
        Some(repository) => repository.config.clone(),
        None => Config::load(&environment, None)?,
    };
    let Parsed { mut options, mut cli, mut arguments } = parse(arguments, &environment, &config)?;
    if cli.use_index && repository_opt.is_none() {
        if cli.fallback_to_no_index {
            cli.use_index = false;
        } else {
            repository_opt = Some(context.repository()?);
        }
    }
    if !cli.use_index {
        cli.recurse_submodules = false;
    }
    let has_repository = repository_opt.is_some();
    let original_directory = context.directory()?.to_owned();
    let mut prefix_bytes = Vec::new();
    if let Some(repository) = &repository_opt
        && repository.work_tree.is_some()
    {
        let prefix = context.enter_work_tree(repository)?;
        prefix_bytes = prefix.as_bytes().to_vec();
    }
    let directory = context.directory()?.to_owned();
    let mut session = match repository_opt.take() {
        Some(repository) => open_session(repository, &environment, &directory, Vec::new())?,
        None => synthetic_session(&environment, config, &original_directory)?,
    };

    if !arguments.is_empty()
        && options.patterns.is_empty()
        && arguments[0] == "--"
    {
        arguments.remove(0);
    }
    if !arguments.is_empty() && options.patterns.is_empty() {
        let first = arguments.remove(0);
        grep::append_pattern(
            &mut options,
            first.as_bytes(),
            Some(b"command line"),
            0,
            PatternToken::Pattern,
        );
    }
    let show_in_pager: Option<Vec<u8>> = match &cli.open_pager {
        PagerChoice::None => None,
        PagerChoice::Named(bytes) if bytes.is_empty() => None,
        PagerChoice::Named(bytes) => Some(bytes.clone()),
        PagerChoice::Default => pager::command(&environment, &session.repository.config)?,
    };
    if show_in_pager.is_some() {
        options.color = Some(ColorBool::Never);
        options.name_only = true;
        options.null_following_name = true;
    }
    if options.patterns.is_empty() {
        return Err(Error::fatal("no pattern given"));
    }
    if options.invert {
        options.only_matching = false;
    }
    let color = options.color.or(options.default_color).unwrap_or(ColorBool::Auto);
    options.want_color = if show_in_pager.is_some() {
        false
    } else {
        color.wants_color(&environment, io::stdout().is_terminal())?
    };

    let seen_dashdash = arguments.iter().any(|word| word == "--");
    let allow_revs = cli.use_index && !cli.untracked;
    let mut list: Vec<RevArg> = Vec::new();
    let mut index = 0usize;
    {
        if let Some(odb) = if allow_revs { session.odb.as_ref() } else { None } {
            let refs = Refs::open(&session.repository)?;
            let names = ObjectNames::new(
                &session.repository,
                &environment,
                &directory,
                &refs,
                odb,
            );
            while index < arguments.len() {
                let arg = arguments[index].as_bytes().to_vec();
                if arg == b"--" {
                    index += 1;
                    break;
                }
                let resolved = names.resolve(
                    &arg,
                    &NameOptions { any_hash: true, ..NameOptions::default() },
                );
                match resolved {
                    Ok(Answer::Found(named)) => {
                        if !seen_dashdash && session.repository.work_tree.is_some() {
                            verify_non_filename(&prefix_bytes, &arg)?;
                        }
                        list.push(RevArg { name: arg, oid: named.oid, path: named.path });
                        index += 1;
                    }
                    _ => {
                        if seen_dashdash {
                            return Err(Error::Fatal(message([
                                &"unable to resolve revision: " as _,
                                &arg as _,
                            ])));
                        }
                        break;
                    }
                }
            }
        } else if let Some(first) = arguments.get(index) {
            if first == "--" {
                index += 1;
            } else if !allow_revs && seen_dashdash {
                return Err(Error::fatal("--no-index or --untracked cannot be used with revs"));
            }
        }
    }
    if !seen_dashdash {
        for argument in &arguments[index..] {
            verify_filename(&prefix_bytes, argument.as_bytes())?;
        }
    }
    let path_arguments: Vec<Vec<u8>> =
        arguments[index..].iter().map(|word| word.as_bytes().to_vec()).collect();
    let path_refs: Vec<&[u8]> = path_arguments.iter().map(Vec::as_slice).collect();
    let parse_options = ParseOptions {
        flags: ParseFlags { prefer_cwd: true, ..ParseFlags::default() },
        globals: Global::from_environment(&environment)?,
        prefix: if prefix_bytes.is_empty() { None } else { Some(&prefix_bytes) },
        work_tree: if has_repository { session.repository.work_tree.as_deref() } else { None },
        git_dir: if has_repository { Some(session.repository.git_dir.as_path()) } else { None },
    };
    let mut pathspec = Pathspec::parse_with_attrs(&parse_options, Magic::NONE, &path_refs)?;
    pathspec.recursive = true;

    if cli.recurse_submodules && cli.untracked {
        return Err(Error::fatal("--untracked not supported with --recurse-submodules"));
    }
    if options.max_count == 0 {
        return Ok(1);
    }
    if show_in_pager.is_none() && cli.num_threads < 0 {
        return Err(Error::fatal(format!(
            "invalid number of threads specified ({})",
            cli.num_threads
        )));
    }
    grep::compile_patterns(&mut options)?;
    if show_in_pager.is_some() && (cli.cached || !list.is_empty()) {
        return Err(Error::fatal("--open-files-in-pager only works on the worktree"));
    }
    let mut incompatible: Vec<&str> = Vec::new();
    if !cli.use_index {
        incompatible.push("--no-index");
    }
    if cli.untracked {
        incompatible.push("--untracked");
    }
    if cli.cached {
        incompatible.push("--cached");
    }
    if incompatible.len() >= 2 {
        let text = match incompatible.as_slice() {
            [one, two] => format!("options '{one}' and '{two}' cannot be used together"),
            [one, two, three] => {
                format!("options '{one}', '{two}', and '{three}' cannot be used together")
            }
            _ => unreachable!(),
        };
        return Err(Error::fatal(text));
    }

    let mut collector = Collector(Vec::new());
    let result = (|| -> Result<u8> {
        let out: &mut dyn Write = if show_in_pager.is_some() {
            &mut collector
        } else {
            &mut *context.out
        };
        let hit = if !cli.use_index || cli.untracked {
            let use_exclude = cli.opt_exclude.unwrap_or(cli.use_index);
            grep_directory(
                &session,
                &mut options,
                &pathspec,
                cli.max_depth,
                &prefix_bytes,
                use_exclude,
                &environment,
                out,
            )?
        } else if cli.opt_exclude.is_some() {
            return Err(Error::fatal("--[no-]exclude-standard cannot be used for tracked contents"));
        } else if list.is_empty() {
            if !cli.cached && session.repository.work_tree.is_none() {
                return Err(Error::fatal("this operation must be run in a work tree"));
            }
            grep_cache(
                &session,
                &mut options,
                &pathspec,
                cli.max_depth,
                &prefix_bytes,
                cli.cached,
                cli.recurse_submodules,
                &environment,
                out,
            )?
        } else {
            if cli.cached {
                return Err(Error::fatal("both --cached and trees are given"));
            }
            grep_objects(
                &mut session,
                &mut options,
                &pathspec,
                cli.max_depth,
                &prefix_bytes,
                &list,
                cli.recurse_submodules,
                &environment,
                out,
            )?
        };
        if let Some(pager) = show_in_pager.as_ref() {
            if !hit {
                return Ok(1);
            }
            let names: Vec<Vec<u8>> = collector
                .0
                .split(|&byte| byte == 0)
                .filter(|name| !name.is_empty())
                .map(<[u8]>::to_vec)
                .collect();
            let status = run_pager(
                pager,
                &options,
                &prefix_bytes,
                &names,
                &environment,
                &session.notices,
            )?;
            if status != 0 {
                return Ok(if status < 0 { 255 } else { (status & 0xff) as u8 });
            }
            return Ok(0);
        }
        Ok(if hit { 0 } else { 1 })
    })();
    let _ = session.notices.write_to(&mut io::stderr().lock());
    result
}
