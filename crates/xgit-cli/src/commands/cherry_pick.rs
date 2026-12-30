//! `git cherry-pick`: apply the changes of commits.
//!
//! Ported from upstream `builtin/revert.c` and `sequencer.c`.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::environment::Environment;
use xgit_core::error::errno_text;
use xgit_core::merge_ort::Options as MergeOptions;
use xgit_core::merge_strategies::{self, Shell};
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, Hint, ObjectNames, Options as NameOptions};
use xgit_core::odb::{Notices, Odb};
use xgit_core::oid::Oid;
use xgit_core::refs::Refs;
use xgit_core::regex::{Flags, Regex, Syntax as RegexSyntax, uses_utf8};
use xgit_core::repository::Repository;
use xgit_core::revwalk::Revision;
use xgit_core::sequencer::{self, Action, Invocation, Outcome, ReplayOptions};
use xgit_core::{Error, Result};

use super::{diff_index, merge_index, read_tree, update_index, write_tree};
use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Quit,
    Continue,
    Abort,
    Skip,
    Cleanup,
    NoCommit,
    Edit,
    NoopR,
    Signoff,
    Mainline,
    RerereAutoupdate,
    Strategy,
    StrategyOption,
    GpgSign,
    RecordOrigin,
    AllowFf,
    AllowEmpty,
    AllowEmptyMessage,
    KeepRedundantCommits,
    Empty,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git cherry-pick [--edit] [-n] [-m <parent-number>] [-s] [-x] [--ff]\n\
         \x20               [-S[<keyid>]] <commit>...",
        "git cherry-pick (--continue | --skip | --abort | --quit)",
    ],
    options: &[
        Opt::new(Id::Quit, "", "quit", "end revert or cherry-pick sequence").mode(),
        Opt::new(Id::Continue, "", "continue", "resume revert or cherry-pick sequence").mode(),
        Opt::new(Id::Abort, "", "abort", "cancel revert or cherry-pick sequence").mode(),
        Opt::new(Id::Skip, "", "skip", "skip current commit and continue").mode(),
        Opt::new(Id::Cleanup, "", "cleanup", "how to strip spaces and #comments from message").takes("mode"),
        Opt::new(Id::NoCommit, "n", "no-commit", "don't automatically commit"),
        Opt::new(Id::Edit, "e", "edit", "edit the commit message"),
        Opt::new(Id::NoopR, "r", "", "").hidden().no_negation(),
        Opt::new(Id::Signoff, "s", "signoff", "add a Signed-off-by trailer"),
        Opt::new(Id::Mainline, "m", "mainline", "select mainline parent").takes("parent-number"),
        Opt::new(
            Id::RerereAutoupdate,
            "",
            "rerere-autoupdate",
            "update the index with reused conflict resolution if possible",
        ),
        Opt::new(Id::Strategy, "", "strategy", "merge strategy").takes("strategy"),
        Opt::new(Id::StrategyOption, "X", "strategy-option", "option for merge strategy").takes("option"),
        Opt::new(Id::GpgSign, "S", "gpg-sign", "GPG sign commit").may_take("key-id"),
        Opt::new(Id::RecordOrigin, "x", "", "append commit name"),
        Opt::new(Id::AllowFf, "", "ff", "allow fast-forward"),
        Opt::new(Id::AllowEmpty, "", "allow-empty", "preserve initially empty commits"),
        Opt::new(Id::AllowEmptyMessage, "", "allow-empty-message", "allow commits with empty messages"),
        Opt::new(
            Id::KeepRedundantCommits,
            "",
            "keep-redundant-commits",
            "deprecated: use --empty=keep instead",
        ),
        Opt::new(Id::Empty, "", "empty", "how to handle commits that become empty")
            .takes("(stop|drop|keep)")
            .no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: true },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EmptyChoice {
    Unspecified,
    Stop,
    Drop,
    Keep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Quit,
    Continue,
    Abort,
    Skip,
}

impl Command {
    fn name(self) -> &'static str {
        match self {
            Self::Quit => "--quit",
            Self::Continue => "--continue",
            Self::Abort => "--abort",
            Self::Skip => "--skip",
        }
    }
}

fn only_error(text: String) -> Error {
    Error::Usage { text: format!("error: {text}\n").into_bytes(), requested: false }
}

fn parse_mainline(event: &Event<Id>) -> Result<i32> {
    if event.negated {
        return Ok(0);
    }
    let Some(value) = &event.value else {
        return Ok(0);
    };
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return Err(only_error("option `mainline' expects a number greater than zero".to_owned()));
    }
    match std::str::from_utf8(bytes).ok().and_then(|text| text.parse::<i64>().ok()) {
        Some(number) if number > 0 && number <= i64::from(i32::MAX) => Ok(number as i32),
        _ => Err(only_error("option `mainline' expects a number greater than zero".to_owned())),
    }
}

fn apply_event(
    event: &Event<Id>,
    options: &mut ReplayOptions,
    command: &mut Option<Command>,
    empty: &mut EmptyChoice,
    cleanup: &mut Option<Vec<u8>>,
    strategy_given: &mut bool,
) -> Result<()> {
    match event.id {
        Id::Quit => *command = Some(Command::Quit),
        Id::Continue => *command = Some(Command::Continue),
        Id::Abort => *command = Some(Command::Abort),
        Id::Skip => *command = Some(Command::Skip),
        Id::Cleanup => {
            if event.negated {
                *cleanup = None;
            } else {
                *cleanup = event.value.as_ref().map(|value| value.as_bytes().to_vec());
            }
        }
        Id::NoCommit => options.no_commit = !event.negated,
        Id::Edit => options.edit = if event.negated { 0 } else { 1 },
        Id::NoopR => {}
        Id::Signoff => options.signoff = !event.negated,
        Id::Mainline => options.mainline = parse_mainline(event)?,
        Id::RerereAutoupdate => options.allow_rerere_auto = Some(!event.negated),
        Id::Strategy => {
            if event.negated {
                options.strategy = None;
                *strategy_given = false;
            } else {
                options.strategy = event.value.as_ref().map(|value| value.as_bytes().to_vec());
                *strategy_given = true;
            }
        }
        Id::StrategyOption => {
            if event.negated {
                options.xopts.clear();
            } else if let Some(value) = &event.value {
                options.xopts.push(value.as_bytes().to_vec());
            }
        }
        Id::GpgSign => {
            options.gpg_sign = if event.negated {
                None
            } else {
                Some(event.value.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default())
            };
        }
        Id::RecordOrigin => options.record_origin = !event.negated,
        Id::AllowFf => options.allow_ff = !event.negated,
        Id::AllowEmpty => options.allow_empty = !event.negated,
        Id::AllowEmptyMessage => options.allow_empty_message = !event.negated,
        Id::KeepRedundantCommits => options.keep_redundant_commits = !event.negated,
        Id::Empty => {
            if event.negated {
                return Ok(());
            }
            let Some(value) = &event.value else {
                return Err(only_error("invalid value for '--empty': ''".to_owned()));
            };
            match value.as_bytes() {
                b"stop" => *empty = EmptyChoice::Stop,
                b"drop" => *empty = EmptyChoice::Drop,
                b"keep" => *empty = EmptyChoice::Keep,
                other => {
                    let mut text = b"error: invalid value for '--empty': '".to_vec();
                    text.extend_from_slice(other);
                    text.extend_from_slice(b"'\n");
                    return Err(Error::Usage { text, requested: false });
                }
            }
        }
    }
    Ok(())
}

fn incompatible(action: &[u8], this_opt: &str, operation: &str) -> Error {
    let mut text = action.to_vec();
    text.extend_from_slice(b": ");
    text.extend_from_slice(this_opt.as_bytes());
    text.extend_from_slice(b" cannot be used with ");
    text.extend_from_slice(operation.as_bytes());
    Error::Fatal(text)
}

struct RevisionSelection {
    single: bool,
    commits: Vec<Oid>,
}

fn revision_type(session_odb: &Odb, oid: &Oid) -> &'static str {
    match session_odb.info(oid) {
        Ok(Some(info)) => info.kind.name(),
        _ => "bad",
    }
}

fn validate_name(
    repository: &Repository,
    odb: &Odb,
    names: &ObjectNames<'_>,
    rc: &mut dyn Write,
    word: &[u8],
    original: &[u8],
) -> Result<()> {
    let cleaned = word.strip_prefix(b"^").unwrap_or(word);
    let answer = if cleaned == word || !word.starts_with(b"^") {
        names.resolve(cleaned, &NameOptions { hint: Hint::Any, ..NameOptions::default() })?
    } else {
        names.resolve(cleaned, &NameOptions { hint: Hint::Any, ..NameOptions::default() })?
    };
    let oid = match answer {
        Answer::Found(named) => named.oid,
        _ => {
            let mut text = b"bad revision '".to_vec();
            text.extend_from_slice(original);
            text.push(b'\'');
            return Err(Error::Fatal(text));
        }
    };
    if odb.read_peeled(&oid, ObjectKind::Commit)?.is_some() {
        return Ok(());
    }
    let kind = revision_type(odb, &oid);
    let mut text = b"error: ".to_vec();
    text.extend_from_slice(original);
    text.extend_from_slice(b": can't cherry-pick a ");
    text.extend_from_slice(kind.as_bytes());
    text.push(b'\n');
    let _ = rc.write_all(&text);
    let _ = repository;
    Err(Error::Fatal(b"cherry-pick failed".to_vec()))
}

fn validate_revision_word(
    repository: &Repository,
    odb: &Odb,
    names: &ObjectNames<'_>,
    rc: &mut dyn Write,
    word: &[u8],
) -> Result<()> {
    if word.windows(2).any(|pair| pair == b"..") && !word.windows(3).any(|triple| triple == b"://") {
        let dotdot = word.windows(2).position(|pair| pair == b"..").unwrap();
        let mut right_start = dotdot + 2;
        if word.get(right_start) == Some(&b'.') {
            right_start += 1;
        }
        let left = if dotdot == 0 { b"HEAD".as_slice() } else { &word[..dotdot] };
        let right = if right_start >= word.len() { b"HEAD".as_slice() } else { &word[right_start..] };
        validate_name(repository, odb, names, rc, left, word)?;
        validate_name(repository, odb, names, rc, right, word)?;
        return Ok(());
    }
    if word.ends_with(b"^@") || word.ends_with(b"^!") || word.contains(&b'~') || word.ends_with(b"^-") {
        // Let the revision parser resolve compound expressions; bad ones are reported by it.
        return Ok(());
    }
    if word == b"-" {
        return Ok(());
    }
    validate_name(repository, odb, names, rc, word, word)
}

fn author_header(odb: &Odb, oid: &Oid) -> Result<Vec<u8>> {
    let Some(object) = odb.read(oid)? else { return Ok(Vec::new()) };
    let commit = xgit_core::commit_object::Commit::parse(&object.data, oid.kind())?;
    Ok(commit.author)
}

struct AuthorFilter {
    patterns: Vec<(Regex, Vec<u8>)>,
}

impl AuthorFilter {
    fn compile(patterns: &[Vec<u8>], environment: &Environment) -> Result<Self> {
        let flags = Flags { utf8: uses_utf8(environment), ..Flags::default() };
        let mut compiled = Vec::new();
        for pattern in patterns {
            let regex = Regex::compile(pattern, RegexSyntax::Basic, flags).map_err(|error| {
                error.into_failure("invalid regex: ", pattern, 128)
            })?;
            compiled.push((regex, pattern.clone()));
        }
        Ok(Self { patterns: compiled })
    }

    fn matches(&self, odb: &Odb, oid: &Oid) -> Result<bool> {
        if self.patterns.is_empty() {
            return Ok(true);
        }
        let author = author_header(odb, oid)?;
        for (regex, _) in &self.patterns {
            if regex.is_match(&author)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[allow(clippy::too_many_arguments)]
fn select_revisions(
    repository: &Repository,
    environment: &Environment,
    odb: &Odb,
    refs: &Refs,
    directory: &Path,
    words: &[OsString],
    syntax: &Syntax<Id>,
) -> Result<RevisionSelection> {
    let names = ObjectNames::new(repository, environment, directory, refs, odb);
    let mut revision = Revision::new(odb, repository, environment, directory, refs, &repository.config);
    revision.options_mut().no_walk = true;
    revision.options_mut().unsorted_input = true;
    let mut author_patterns: Vec<Vec<u8>> = Vec::new();
    let mut revision_words: Vec<Vec<u8>> = Vec::new();
    let mut stdin_words: Vec<Vec<u8>> = Vec::new();
    let mut used_stdin = false;
    let mut at = 0usize;
    let mut first_word = true;
    let mut rc = io::stderr().lock();
    while at < words.len() {
        let bytes = words[at].as_bytes();
        at += 1;
        if bytes.starts_with(b"--") {
            if bytes == b"--stdin" {
                used_stdin = true;
                let stdin = io::stdin();
                let mut data = Vec::new();
                stdin.lock().read_to_end(&mut data).map_err(|error| {
                    Error::fatal(format!("could not read from stdin: {}", errno_text(&error)))
                })?;
                for line in data.split(|&byte| byte == b'\n') {
                    let line = line.strip_suffix(b"\r").unwrap_or(line);
                    if !line.is_empty() {
                        stdin_words.push(line.to_vec());
                    }
                }
                continue;
            }
            if bytes == b"--no-walk" {
                revision.options_mut().no_walk = true;
                continue;
            }
            if bytes == b"--do-walk" {
                revision.options_mut().no_walk = false;
                continue;
            }
            if bytes == b"--reverse" {
                let current = revision.options().reverse;
                revision.options_mut().reverse = !current;
                continue;
            }
            if bytes == b"--first-parent" {
                revision.options_mut().first_parent_only = true;
                continue;
            }
            if bytes == b"--no-merges" {
                revision.options_mut().max_parents = 1;
                continue;
            }
            if bytes == b"--merges" {
                revision.options_mut().min_parents = 2;
                continue;
            }
            if let Some(value) = bytes.strip_prefix(b"--max-count=") {
                let number = parse_count(value)?;
                revision.options_mut().max_count = number;
                revision.options_mut().no_walk = false;
                continue;
            }
            if bytes == b"--max-count" {
                let Some(word) = words.get(at) else {
                    return Err(Error::fatal("option `max-count' requires a value"));
                };
                at += 1;
                let number = parse_count(word.as_bytes())?;
                revision.options_mut().max_count = number;
                revision.options_mut().no_walk = false;
                continue;
            }
            if let Some(value) = bytes.strip_prefix(b"--author=") {
                author_patterns.push(value.to_vec());
                continue;
            }
            if bytes == b"--author" {
                let Some(word) = words.get(at) else {
                    return Err(Error::fatal("option `author' requires a value"));
                };
                at += 1;
                author_patterns.push(word.as_bytes().to_vec());
                continue;
            }
            return Err(syntax.misuse(None));
        }
        if bytes.len() > 1 && bytes[0] == b'-' && bytes[1..].iter().all(u8::is_ascii_digit) {
            let number = parse_count(&bytes[1..])?;
            revision.options_mut().max_count = number;
            revision.options_mut().no_walk = false;
            continue;
        }
        if bytes.starts_with(b"-") && bytes != b"-" {
            return Err(syntax.misuse(None));
        }
        let mut word = bytes.to_vec();
        if first_word && word == b"-" {
            word = b"@{-1}".to_vec();
        }
        first_word = false;
        validate_revision_word(repository, odb, &names, &mut rc, &word)?;
        revision.add_revision_arg(&word, 0)?;
        revision_words.push(word);
    }
    for word in &stdin_words {
        validate_revision_word(repository, odb, &names, &mut rc, word)?;
        revision.add_revision_arg(word, 0)?;
        revision_words.push(word.clone());
    }
    let single_candidate = revision_words.len() == 1
        && !used_stdin
        && revision.options().no_walk
        && !revision.options().first_parent_only;
    if !revision.options().no_walk {
        let reverse = revision.options().reverse;
        revision.options_mut().reverse = !reverse;
    }
    revision.prepare()?;
    let filter = AuthorFilter::compile(&author_patterns, environment)?;
    let mut commits = Vec::new();
    while let Some(commit) = revision.next_commit()? {
        if filter.matches(odb, &commit.oid)? {
            commits.push(commit.oid);
        }
    }
    let single = single_candidate && commits.len() == 1;
    Ok(RevisionSelection { single, commits })
}

fn parse_count(bytes: &[u8]) -> Result<i64> {
    match std::str::from_utf8(bytes).ok().and_then(|text| text.parse::<i64>().ok()) {
        Some(number) if number >= 0 => Ok(number),
        _ => Err(Error::fatal(format!("invalid count: {}", String::from_utf8_lossy(bytes)))),
    }
}

struct CliStrategies {
    environment: Environment,
    is_forced_bare: bool,
}

struct StrategyShell<'a, 'w> {
    environment: &'a Environment,
    is_forced_bare: bool,
    out: &'w mut dyn Write,
    err: &'w mut dyn Write,
}

fn report_to(err: &mut dyn Write, error: &Error) {
    let (prefix, text): (&[u8], &[u8]) = match error {
        Error::Usage { text, requested: true } => {
            let _ = err.write_all(text);
            return;
        }
        Error::Usage { text, requested: false } => {
            let _ = err.write_all(text);
            return;
        }
        Error::Status(_) | Error::ClosedOutput => return,
        Error::Fatal(text) => (b"fatal: ", text),
        Error::Failed { message, .. } => (b"error: ", message),
        Error::Unsupported(what) => (b"xgit: unsupported: ", what),
    };
    let line = [prefix, &xgit_core::ctype::without_controls(text), b"\n"].concat();
    let _ = err.write_all(&line);
}

impl StrategyShell<'_, '_> {
    fn words(arguments: &[&[u8]]) -> Vec<OsString> {
        arguments.iter().map(|argument| OsString::from(OsStr::from_bytes(argument))).collect()
    }

    fn execute(&mut self, command: &str, arguments: &[&[u8]], capture: bool) -> Result<Vec<u8>> {
        let words = Self::words(arguments);
        let mut output = Vec::new();
        let result = if capture {
            let mut inner = Context::new(self.environment.clone(), &mut output);
            inner.is_forced_bare = self.is_forced_bare;
            let result = match command {
                "diff-index" => diff_index::run(&mut inner, &words),
                "write-tree" => write_tree::run(&mut inner, &words),
                other => return Err(Error::unsupported(format!("strategy command {other}"))),
            };
            let _ = inner.out.flush();
            result
        } else {
            let mut inner = Context::new(self.environment.clone(), &mut *self.out);
            inner.is_forced_bare = self.is_forced_bare;
            let result = match command {
                "diff-index" => diff_index::run(&mut inner, &words),
                "update-index" => update_index::run(&mut inner, &words),
                "read-tree" => read_tree::run(&mut inner, &words),
                "merge-index" => merge_index::run(&mut inner, &words),
                other => return Err(Error::unsupported(format!("strategy command {other}"))),
            };
            let _ = inner.out.flush();
            result
        };
        match result {
            Ok(_) => Ok(output),
            Err(error @ Error::ClosedOutput) => Err(error),
            Err(error) => {
                if command == "write-tree" || capture {
                    if let Error::Status(_) = error {
                        // write-tree uses status 1 for a tree that could not be written.
                        return Ok(output);
                    }
                    report_to(self.err, &error);
                    Ok(output)
                } else {
                    report_to(self.err, &error);
                    Ok(output)
                }
            }
        }
    }

    fn run_status(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8> {
        let words = Self::words(arguments);
        let mut inner = Context::new(self.environment.clone(), &mut *self.out);
        inner.is_forced_bare = self.is_forced_bare;
        let result = match command {
            "diff-index" => diff_index::run(&mut inner, &words),
            "update-index" => update_index::run(&mut inner, &words),
            "read-tree" => read_tree::run(&mut inner, &words),
            "merge-index" => merge_index::run(&mut inner, &words),
            other => return Err(Error::unsupported(format!("strategy command {other}"))),
        };
        let _ = inner.out.flush();
        match result {
            Ok(status) => Ok(status),
            Err(error @ Error::ClosedOutput) => Err(error),
            Err(error) => {
                report_to(self.err, &error);
                Ok(error.status())
            }
        }
    }
}

impl Shell for StrategyShell<'_, '_> {
    fn git(&mut self, command: &str, arguments: &[&[u8]]) -> Result<u8> {
        self.run_status(command, arguments)
    }

    fn capture(&mut self, command: &str, arguments: &[&[u8]]) -> Result<Vec<u8>> {
        if command == "write-tree" {
            let output = self.execute(command, arguments, true)?;
            if output.is_empty() {
                return Err(Error::Status(1));
            }
            return Ok(output);
        }
        self.execute(command, arguments, true)
    }

    fn echo(&mut self, line: &[u8]) -> Result<()> {
        self.out.write_all(line).map_err(|error| crate::context::write_error(&error))?;
        self.out.write_all(b"\n").map_err(|error| crate::context::write_error(&error))?;
        self.out.flush().map_err(|error| crate::context::write_error(&error))
    }

    fn error(&mut self, line: &[u8]) -> Result<()> {
        self.err.write_all(line).map_err(|error| crate::context::write_error(&error))?;
        self.err.write_all(b"\n").map_err(|error| crate::context::write_error(&error))
    }
}

impl sequencer::Strategies for CliStrategies {
    fn run(
        &mut self,
        strategy: &[u8],
        arguments: &[Vec<u8>],
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> Result<u8> {
        if strategy == b"resolve" {
            let words: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
            let mut shell = StrategyShell {
                environment: &self.environment,
                is_forced_bare: self.is_forced_bare,
                out,
                err,
            };
            return merge_strategies::resolve(&words, &mut shell);
        }
        Err(Error::unsupported(format!(
            "merge strategy '{}'",
            String::from_utf8_lossy(strategy)
        )))
    }
}

fn validate_strategy_and_options(options: &ReplayOptions) -> Result<()> {
    if let Some(strategy) = options.effective_strategy() {
        match strategy {
            b"recursive" | b"ort" => {}
            b"resolve" => {
                if !options.xopts.is_empty() {
                    return Err(Error::unsupported("strategy options with merge strategy resolve"));
                }
            }
            other => {
                return Err(Error::unsupported(format!(
                    "merge strategy '{}'",
                    String::from_utf8_lossy(other)
                )));
            }
        }
    }
    let Some(strategy) = options.effective_strategy() else {
        return Ok(());
    };
    if matches!(strategy, b"recursive" | b"ort") || strategy == b"resolve" && options.xopts.is_empty() {
        for xopt in &options.xopts {
            let mut merge = MergeOptions::default();
            if !merge.parse_strategy_option(xopt)? {
                return Err(Error::unsupported(format!(
                    "merge strategy option '-X{}'",
                    String::from_utf8_lossy(xopt)
                )));
            }
        }
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let notices = Notices::default();
    let mut options = ReplayOptions::new(Action::Pick);
    options.init_config(&context.environment, &repository, &notices)?;
    let mut command = None;
    let mut empty = EmptyChoice::Unspecified;
    let mut cleanup = None;
    let mut strategy_given = false;
    for event in &parsed.events {
        apply_event(event, &mut options, &mut command, &mut empty, &mut cleanup, &mut strategy_given)?;
    }
    options.drop_redundant_commits = empty == EmptyChoice::Drop;
    if empty == EmptyChoice::Keep {
        options.keep_redundant_commits = true;
    }
    if options.keep_redundant_commits {
        options.allow_empty = true;
    }
    if let Some(argument) = &cleanup {
        options.set_cleanup_arg(argument)?;
    }
    if let Some(command) = command {
        let operation = command.name();
        let checks: [(&str, bool); 11] = [
            ("--no-commit", options.no_commit),
            ("--signoff", options.signoff),
            ("--mainline", options.mainline != 0),
            ("--strategy", options.strategy.is_some() || strategy_given && options.strategy.is_some()),
            ("--strategy-option", !options.xopts.is_empty()),
            ("-x", options.record_origin),
            ("--ff", options.allow_ff),
            ("--rerere-autoupdate", options.allow_rerere_auto == Some(true)),
            ("--no-rerere-autoupdate", options.allow_rerere_auto == Some(false)),
            ("--keep-redundant-commits", options.keep_redundant_commits),
            ("--empty", empty != EmptyChoice::Unspecified),
        ];
        for (name, set) in checks {
            if set {
                return Err(incompatible(Action::Pick.name(), name, operation));
            }
        }
    }
    if options.strategy.is_none() {
        options.strategy = options.default_strategy.take();
    }
    if options.allow_ff {
        let checks: [(&str, bool); 4] = [
            ("--signoff", options.signoff),
            ("--no-commit", options.no_commit),
            ("-x", options.record_origin),
            ("--edit", options.edit > 0),
        ];
        for (name, set) in checks {
            if set {
                return Err(incompatible(Action::Pick.name(), name, "--ff"));
            }
        }
    }
    validate_strategy_and_options(&options)?;
    let _ = notices.write_to(&mut io::stderr().lock());

    if let Some(command) = command {
        if !parsed.arguments.is_empty() {
            return Err(SYNTAX.misuse(None));
        }
        context.enter_work_tree(&repository)?;
        let directory = context.directory()?.to_owned();
        let refs = Refs::open(&repository)?;
        let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
        let invocation = match command {
            Command::Quit => Invocation::Quit,
            Command::Continue => Invocation::Continue,
            Command::Abort => Invocation::Abort,
            Command::Skip => Invocation::Skip,
        };
        return finish(context, &repository, &refs, &odb, &directory, &options, invocation);
    }

    if parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    context.enter_work_tree(&repository)?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let selection = select_revisions(
        &repository,
        &context.environment,
        &odb,
        &refs,
        &directory,
        &parsed.arguments,
        &SYNTAX,
    )?;
    let invocation = Invocation::Revisions { single: selection.single, commits: selection.commits };
    finish(context, &repository, &refs, &odb, &directory, &options, invocation)
}

#[allow(clippy::too_many_arguments)]
fn finish(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    directory: &Path,
    options: &ReplayOptions,
    invocation: Invocation,
) -> Result<u8> {
    let mut strategies = CliStrategies {
        environment: context.environment.clone(),
        is_forced_bare: context.is_forced_bare,
    };
    let runs_maintenance = !matches!(invocation, Invocation::Abort | Invocation::Quit);
    let mut err = io::stderr().lock();
    let outcome = {
        let out = &mut *context.out;
        let result = sequencer::run(
            repository,
            &context.environment,
            odb,
            refs,
            directory,
            options,
            invocation,
            &mut strategies,
            out,
            &mut err,
        );
        result
    };
    drop(err);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    match outcome {
        Ok(Outcome::Status(status)) => {
            if status == 0 && runs_maintenance {
                // Upstream ignores auto maintenance failures; the child's diagnostics reach the user.
                let _ = xgit_core::maintenance::run_auto_maintenance(
                    repository,
                    &context.environment,
                    directory,
                    options.quiet,
                    false,
                );
            }
            Ok(status)
        }
        Ok(Outcome::Failed) => {
            let mut text = Action::Pick.name().to_vec();
            text.extend_from_slice(b" failed");
            Err(Error::Fatal(text))
        }
        Err(error) => Err(error),
    }
}
