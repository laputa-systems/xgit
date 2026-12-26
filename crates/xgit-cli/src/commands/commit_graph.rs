//! `git commit-graph`: write and verify commit-graph files.
//!
//! Ported from upstream Git `builtin/commit-graph.c`.

use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal as _, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use xgit_core::commit_graph::{self, ReaderSettings, SplitFlags, VerifyFlags, WriteOptions};
use xgit_core::date;
use xgit_core::error::{errno_text, message};
use xgit_core::number::leading_decimal;
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Opt, Rules, Syntax};

const VERIFY_USAGE: &str =
    "git commit-graph verify [--object-dir <dir>] [--shallow] [--[no-]progress]";
const WRITE_USAGE: &str = "\
git commit-graph write [--object-dir <dir>] [--append]
                       [--split[=<strategy>]] [--reachable | --stdin-packs | --stdin-commits]
                       [--changed-paths] [--[no-]max-new-filters <n>] [--[no-]progress]
                       <split-options>";

static TOP_SYNTAX: Syntax<()> = Syntax {
    usage: &[VERIFY_USAGE, WRITE_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifyId {
    ObjectDir,
    Shallow,
    Progress,
}

static VERIFY_SYNTAX: Syntax<VerifyId> = Syntax {
    usage: &[VERIFY_USAGE],
    options: &[
        Opt::new(VerifyId::ObjectDir, "", "object-dir", "the object directory to store the graph").takes("dir"),
        Opt::new(VerifyId::Shallow, "", "shallow", "if the commit-graph is split, only verify the tip file"),
        Opt::new(VerifyId::Progress, "", "progress", "force progress reporting"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteId {
    ObjectDir,
    Reachable,
    StdinPacks,
    StdinCommits,
    Append,
    ChangedPaths,
    Split,
    MaxCommits,
    SizeMultiple,
    ExpireTime,
    MaxNewFilters,
    Progress,
}

static WRITE_SYNTAX: Syntax<WriteId> = Syntax {
    usage: &[WRITE_USAGE],
    options: &[
        Opt::new(WriteId::Reachable, "", "reachable", "start walk at all refs"),
        Opt::new(WriteId::StdinPacks, "", "stdin-packs", "scan pack-indexes listed by stdin for commits"),
        Opt::new(WriteId::StdinCommits, "", "stdin-commits", "start walk at commits listed by stdin"),
        Opt::new(WriteId::Append, "", "append", "include all commits already in the commit-graph file"),
        Opt::new(WriteId::ChangedPaths, "", "changed-paths", "enable computation for changed paths"),
        Opt::new(WriteId::Split, "", "split", "allow writing an incremental commit-graph file")
            .may_take("strategy")
            .no_negation(),
        Opt::new(
            WriteId::MaxCommits,
            "",
            "max-commits",
            "maximum number of commits in a non-base split commit-graph",
        )
        .takes("n"),
        Opt::new(
            WriteId::SizeMultiple,
            "",
            "size-multiple",
            "maximum ratio between two levels of a split commit-graph",
        )
        .takes("n"),
        Opt::new(WriteId::ExpireTime, "", "expire-time", "only expire files older than a given date-time")
            .takes("expiry-date"),
        Opt::new(
            WriteId::MaxNewFilters,
            "",
            "max-new-filters",
            "maximum number of changed-path Bloom filters to compute",
        )
        .takes("n"),
        Opt::new(WriteId::Progress, "", "progress", "force progress reporting"),
        Opt::new(WriteId::ObjectDir, "", "object-dir", "the object directory to store the graph").takes("dir"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let Some((first, rest)) = arguments.split_first() else {
        return Err(TOP_SYNTAX.misuse(None));
    };
    match first.as_bytes() {
        b"-h" | b"--help" | b"--help-all" if arguments.len() == 1 => {
            TOP_SYNTAX.parse(&context.environment, arguments)?;
            Ok(0)
        }
        b"verify" => verify_command(context, rest),
        b"write" => write_command(context, rest),
        bytes if bytes.starts_with(b"-") => {
            TOP_SYNTAX.parse(&context.environment, std::slice::from_ref(first))?;
            Err(TOP_SYNTAX.misuse(None))
        }
        bytes => Err(TOP_SYNTAX.misuse(Some(&message([
            &"unknown subcommand: `" as _,
            &bytes as _,
            &"'" as _,
        ])))),
    }
}

struct EnvironmentObjects {
    repository: xgit_core::repository::Repository,
    refs: Refs,
    odb: Odb,
    notices: xgit_core::odb::Notices,
    object_dirs: Vec<PathBuf>,
    directory: PathBuf,
}

fn open_objects(context: &mut Context<'_>) -> Result<EnvironmentObjects> {
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let notices = refs.notices().clone();
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?.without_replacements();
    let mut object_dirs = vec![odb.directory().0.to_owned()];
    object_dirs.extend(odb.alternates());
    Ok(EnvironmentObjects { repository, refs, odb, notices, object_dirs, directory })
}

fn resolve_object_dir(
    objects: &EnvironmentObjects,
    given: Option<&OsStr>,
) -> Result<PathBuf> {
    let given_path = given.map(PathBuf::from);
    match commit_graph::find_object_dir(&objects.object_dirs, given_path.as_deref(), &objects.directory) {
        Some(dir) => Ok(dir),
        None => {
            let mut text = b"could not find object directory matching ".to_vec();
            if let Some(given) = given {
                text.extend_from_slice(given.as_bytes());
            }
            Err(Error::Fatal(text))
        }
    }
}

fn verify_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = VERIFY_SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(VERIFY_SYNTAX.misuse(None));
    }
    let mut object_dir: Option<OsString> = None;
    let mut shallow = false;
    let mut progress = io::stderr().is_terminal();
    for event in parsed.events {
        match event.id {
            VerifyId::ObjectDir => object_dir = event.value,
            VerifyId::Shallow => shallow = !event.negated,
            VerifyId::Progress => progress = !event.negated,
        }
    }
    let objects = open_objects(context)?;
    let dir = resolve_object_dir(&objects, object_dir.as_deref())?;
    let settings = ReaderSettings::from_config(&objects.repository.config)?;
    let mut stderr = io::stderr().lock();
    let opened = match commit_graph::open_for_verify(
        &dir,
        &objects.object_dirs,
        objects.repository.format.hash,
        &settings,
        &objects.notices,
    ) {
        Ok(opened) => opened,
        Err(error) => {
            let _ = objects.notices.write_to(&mut stderr);
            return Err(error);
        }
    };
    let Some(graph) = opened.graph else {
        let _ = objects.notices.write_to(&mut stderr);
        return Ok(if opened.opened { 1 } else { 0 });
    };
    let result = commit_graph::verify(
        &graph,
        VerifyFlags { shallow, progress },
        &objects.odb,
        &context.environment,
        &objects.notices,
        &mut stderr,
    );
    let mut status = match result {
        Ok(status) => status,
        Err(error) => {
            let _ = objects.notices.write_to(&mut stderr);
            return Err(error);
        }
    };
    if opened.incomplete {
        objects.notices.error("one or more commit-graph chain files could not be loaded");
        status |= 1;
    }
    let _ = objects.notices.write_to(&mut stderr);
    Ok(status)
}

fn parse_max_new_filters(value: &[u8]) -> Result<i32> {
    let invalid = || Error::Usage {
        text: b"error: option `max-new-filters' expects a numerical value\n".to_vec(),
        requested: false,
    };
    let Some((number, end)) = leading_decimal(value) else { return Err(invalid()) };
    if end != value.len() {
        return Err(invalid());
    }
    Ok(number as i32)
}

fn write_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = WRITE_SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(WRITE_SYNTAX.misuse(None));
    }
    let repository = context.repository()?;
    let mut options = WriteOptions {
        enable_changed_paths: match repository.config.flag("commitgraph.changedpaths")? {
            Some(true) => 1,
            _ => -1,
        },
        max_new_filters: match repository.config.integer("commitgraph.maxnewfilters")? {
            Some(value) => i32::try_from(value).map_err(|_| {
                Error::fatal("commitGraph.maxNewFilters is outside the supported range")
            })?,
            None => -1,
        },
        ..WriteOptions::default()
    };
    let mut progress = io::stderr().is_terminal();
    let mut object_dir: Option<OsString> = None;
    for event in parsed.events {
        match event.id {
            WriteId::ObjectDir => object_dir = event.value,
            WriteId::Reachable => options.reachable = !event.negated,
            WriteId::StdinPacks => options.stdin_packs = !event.negated,
            WriteId::StdinCommits => options.stdin_commits = !event.negated,
            WriteId::Append => options.append = !event.negated,
            WriteId::ChangedPaths => options.enable_changed_paths = if event.negated { 0 } else { 1 },
            WriteId::Split => {
                options.split = true;
                if let Some(value) = &event.value {
                    match value.as_bytes() {
                        b"no-merge" => options.split_flags = SplitFlags::MergeProhibited,
                        b"replace" => options.split_flags = SplitFlags::Replace,
                        other => {
                            let mut text = b"unrecognized --split argument, ".to_vec();
                            text.extend_from_slice(other);
                            return Err(Error::Fatal(text));
                        }
                    }
                }
            }
            WriteId::MaxCommits => {
                options.max_commits = options::small_integer("option `max-commits'", event.value.as_deref())?;
            }
            WriteId::SizeMultiple => {
                options.size_multiple =
                    options::small_integer("option `size-multiple'", event.value.as_deref())?;
            }
            WriteId::ExpireTime => {
                let text = if event.negated {
                    b"never".to_vec()
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec()).unwrap_or_default()
                };
                let now = date::now(&context.environment);
                let Some(expire) = date::parse_expiry_date(&text, now) else {
                    let mut message = b"malformed expiration date '".to_vec();
                    message.extend_from_slice(&text);
                    message.push(b'\'');
                    return Err(Error::Fatal(message));
                };
                options.expire_time = expire;
            }
            WriteId::MaxNewFilters => {
                options.max_new_filters = if event.negated {
                    -1
                } else {
                    parse_max_new_filters(event.value.as_deref().map_or(&[][..], |v| v.as_bytes()))?
                };
            }
            WriteId::Progress => progress = !event.negated,
        }
    }
    let exclusive = usize::from(options.reachable) + usize::from(options.stdin_packs) + usize::from(options.stdin_commits);
    if exclusive > 1 {
        return Err(Error::fatal("use at most one of --reachable, --stdin-commits, or --stdin-packs"));
    }
    options.progress = progress;
    let objects = open_objects(context)?;
    let dir = resolve_object_dir(&objects, object_dir.as_deref())?;
    let mut input = Vec::new();
    if options.stdin_packs || options.stdin_commits {
        std::io::stdin()
            .read_to_end(&mut input)
            .map_err(|error| Error::fatal(format!("could not read the input: {}", errno_text(&error))))?;
    }
    let mut stderr = io::stderr().lock();
    let result = commit_graph::write(
        &objects.repository,
        &context.environment,
        &objects.refs,
        &objects.odb,
        &objects.notices,
        &objects.object_dirs,
        &dir,
        &options,
        &input,
        &mut stderr,
    );
    let _ = objects.notices.write_to(&mut stderr);
    match result {
        Ok(true) => Ok(0),
        Ok(false) => Ok(1),
        Err(error) => Err(error),
    }
}
