//! `git describe`: give an object a human readable name based on an available ref.
//!
//! Behavior follows upstream `builtin/describe.c`.

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::describe::{self, Describe, Options, WorktreeState, DEFAULT_CANDIDATES, MAX_TAGS};
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::number;
use xgit_core::object_name::ObjectNames;
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Event, Opt, Parsed, Rules, Syntax};

const MINIMUM_ABBREV: i64 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Contains,
    Debug,
    All,
    Tags,
    Long,
    FirstParent,
    Abbrev,
    ExactMatch,
    Candidates,
    Match,
    Exclude,
    Always,
    Dirty,
    Broken,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git describe [--all] [--tags] [--contains] [--abbrev=<n>] [<commit-ish>...]",
        "git describe [--all] [--tags] [--contains] [--abbrev=<n>] --dirty[=<mark>]",
        "git describe <blob>",
    ],
    options: &[
        Opt::new(Id::Contains, "", "contains", "find the tag that comes after the commit"),
        Opt::new(Id::Debug, "", "debug", "debug search strategy on stderr"),
        Opt::new(Id::All, "", "all", "use any ref"),
        Opt::new(Id::Tags, "", "tags", "use any tag, even unannotated"),
        Opt::new(Id::Long, "", "long", "always use long format"),
        Opt::new(Id::FirstParent, "", "first-parent", "only follow first parent"),
        Opt::new(Id::Abbrev, "", "abbrev", "use <n> digits to display object names").may_take("n"),
        Opt::new(Id::ExactMatch, "", "exact-match", "only output exact matches"),
        Opt::new(Id::Candidates, "", "candidates", "consider <n> most recent tags (default: 10)").takes("n"),
        Opt::new(Id::Match, "", "match", "only consider tags matching <pattern>").takes("pattern"),
        Opt::new(Id::Exclude, "", "exclude", "do not consider tags matching <pattern>").takes("pattern"),
        Opt::new(Id::Always, "", "always", "show abbreviated commit object as fallback"),
        Opt::new(
            Id::Dirty,
            "",
            "dirty",
            "append <mark> on dirty working tree (default: \"-dirty\")",
        )
        .may_take("mark"),
        Opt::new(
            Id::Broken,
            "",
            "broken",
            "append <mark> on broken working tree (default: \"-broken\")",
        )
        .may_take("mark"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn abbrev_error() -> Error {
    Error::Usage {
        text: b"error: option `abbrev' expects a numerical value\n".to_vec(),
        requested: false,
    }
}

struct Flags {
    contains: bool,
    dirty: Option<Vec<u8>>,
    broken: Option<Vec<u8>>,
    options: Options,
}

impl Flags {
    fn read(parsed: &Parsed<Id>) -> Result<Self> {
        let mut flags = Self {
            contains: false,
            dirty: None,
            broken: None,
            options: Options {
                debug: false,
                all: false,
                tags: false,
                long_format: false,
                first_parent: false,
                abbrev: -1,
                max_candidates: DEFAULT_CANDIDATES,
                patterns: Vec::new(),
                exclude_patterns: Vec::new(),
                always: false,
            },
        };
        let mut max_candidates: i64 = DEFAULT_CANDIDATES as i64;
        for event in &parsed.events {
            let on = !event.negated;
            match event.id {
                Id::Contains => flags.contains = on,
                Id::Debug => flags.options.debug = on,
                Id::All => flags.options.all = on,
                Id::Tags => flags.options.tags = on,
                Id::Long => flags.options.long_format = on,
                Id::FirstParent => flags.options.first_parent = on,
                Id::Always => flags.options.always = on,
                Id::Abbrev => {
                    flags.options.abbrev = abbrev_value(event)?;
                }
                Id::ExactMatch => {
                    max_candidates = if event.negated { DEFAULT_CANDIDATES as i64 } else { 0 };
                }
                Id::Candidates => {
                    let value = options::small_integer("candidates", event.value.as_deref())?;
                    max_candidates = i64::from(value);
                }
                Id::Match => {
                    if event.negated {
                        flags.options.patterns.clear();
                    } else if let Some(value) = &event.value {
                        flags.options.patterns.push(value.as_bytes().to_vec());
                    }
                }
                Id::Exclude => {
                    if event.negated {
                        flags.options.exclude_patterns.clear();
                    } else if let Some(value) = &event.value {
                        flags.options.exclude_patterns.push(value.as_bytes().to_vec());
                    }
                }
                Id::Dirty => {
                    flags.dirty = optional_mark(event, b"-dirty");
                }
                Id::Broken => {
                    flags.broken = optional_mark(event, b"-broken");
                }
            }
        }
        flags.options.max_candidates = if max_candidates < 0 {
            0
        } else if max_candidates > MAX_TAGS as i64 {
            MAX_TAGS
        } else {
            usize::try_from(max_candidates).unwrap_or(MAX_TAGS)
        };
        if flags.options.long_format && flags.options.abbrev == 0 {
            return Err(Error::fatal("options '--long' and '--abbrev=0' cannot be used together"));
        }
        Ok(flags)
    }
}

fn optional_mark(event: &Event<Id>, default: &[u8]) -> Option<Vec<u8>> {
    if event.negated {
        return None;
    }
    Some(match &event.value {
        Some(value) => value.as_bytes().to_vec(),
        None => default.to_vec(),
    })
}

fn abbrev_value(event: &Event<Id>) -> Result<i64> {
    if event.negated {
        return Ok(0);
    }
    let Some(value) = &event.value else {
        return Ok(-1);
    };
    let bytes = value.as_bytes();
    let Some((raw, consumed)) = number::leading_decimal(bytes) else {
        return Err(abbrev_error());
    };
    if bytes.is_empty() || consumed != bytes.len() {
        return Err(abbrev_error());
    }
    Ok(if raw != 0 && raw < MINIMUM_ABBREV { MINIMUM_ABBREV } else { raw })
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let flags = Flags::read(&parsed)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let directory = directory.as_path();
    let Context { environment, out, .. } = context;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, directory, &refs)?;
    let names = ObjectNames::new(&repository, environment, directory, &refs, &odb);
    let result = execute(
        &parsed,
        &flags,
        &repository,
        environment,
        directory,
        &refs,
        &odb,
        &names,
        &mut **out,
    );
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    result
}

#[allow(clippy::too_many_arguments)]
fn execute(
    parsed: &Parsed<Id>,
    flags: &Flags,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    names: &ObjectNames<'_>,
    out: &mut dyn Write,
) -> Result<u8> {
    let options = &flags.options;
    if flags.contains {
        return describe::describe_contains(
            repository,
            environment,
            directory,
            refs,
            odb,
            names,
            options,
            &parsed.arguments,
            out,
        );
    }
    let mut describe = Describe::new(repository, environment, directory, refs, odb, names, options)?;
    if !describe.names_found() && !options.always {
        return Err(Error::fatal("No names found, cannot describe anything."));
    }
    if parsed.arguments.is_empty() {
        let mut suffix: Option<Vec<u8>> = None;
        if flags.broken.is_some() || flags.dirty.is_some() {
            let dirty_mark = flags.dirty.clone().unwrap_or_else(|| b"-dirty".to_vec());
            let broken_mark = flags.broken.clone().unwrap_or_else(|| b"-broken".to_vec());
            if flags.broken.is_some() {
                match describe::check_worktree(repository, environment, directory, odb, names) {
                    Ok(WorktreeState::Clean) => {}
                    Ok(WorktreeState::Dirty) => suffix = Some(dirty_mark),
                    Err(error) => {
                        record_broken_error(refs, error);
                        suffix = Some(broken_mark);
                    }
                }
            } else {
                match describe::check_worktree(repository, environment, directory, odb, names)? {
                    WorktreeState::Clean => {}
                    WorktreeState::Dirty => suffix = Some(dirty_mark),
                }
            }
        }
        let text = describe.describe_one(b"HEAD", suffix.as_deref())?;
        write_line(out, &text)?;
        return Ok(0);
    }
    if flags.dirty.is_some() {
        return Err(Error::Fatal(message([
            &"option '--dirty' and commit-ishes cannot be used together" as _,
        ])));
    }
    if flags.broken.is_some() {
        return Err(Error::Fatal(message([
            &"option '--broken' and commit-ishes cannot be used together" as _,
        ])));
    }
    for argument in &parsed.arguments {
        let text = describe.describe_one(argument.as_bytes(), None)?;
        write_line(out, &text)?;
    }
    Ok(0)
}

fn record_broken_error(refs: &Refs, error: Error) {
    let text = match error {
        Error::Fatal(text) => [b"fatal: ".as_slice(), &text].concat(),
        Error::Failed { message, .. } => [b"error: ".as_slice(), &message].concat(),
        Error::Unsupported(what) => [b"xgit: unsupported: ".as_slice(), &what].concat(),
        Error::Usage { text, .. } => text,
        Error::Status(_) | Error::ClosedOutput => return,
    };
    refs.notices().push(xgit_core::odb::Notice::Plain(text));
}

fn write_line(out: &mut dyn Write, text: &[u8]) -> Result<()> {
    out.write_all(text).and_then(|()| out.write_all(b"\n")).map_err(|error| {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            return Error::ClosedOutput;
        }
        Error::fatal(format!("write failure on standard output: {}", xgit_core::error::errno_text(&error)))
    })
}
