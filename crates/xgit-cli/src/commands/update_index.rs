//! `git update-index`: update the index from the worktree or explicit entries.

use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use xgit_core::config::{Config, Entry as ConfigEntry};use xgit_core::convert::Converter;
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::index::{
    Index, Mark, PathOptions, RefreshOptions, Settings, Stage, UpdateOutcome, WorkContext, verify_path,
};
use xgit_core::lockfile::{Lock, LockOptions};
use xgit_core::odb::{Notices, Odb};
use xgit_core::oid::{HashKind, Oid};
use xgit_core::permissions::Sharing;
use xgit_core::quote;
use xgit_core::refs::{Refs, Resolution};
use xgit_core::repository::Repository;
use xgit_core::tree;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Opt, Parsed, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Quiet,
    IgnoreSubmodules,
    Add,
    Replace,
    Remove,
    Unmerged,
    Refresh,
    ReallyRefresh,
    Cacheinfo,
    Chmod,
    AssumeUnchanged,
    NoAssumeUnchanged,
    SkipWorktree,
    NoSkipWorktree,
    IgnoreSkipWorktreeEntries,
    InfoOnly,
    ForceRemove,
    NullTerminated,
    Stdin,
    IndexInfo,
    Unresolve,
    Again,
    IgnoreMissing,
    Verbose,
    ClearResolveUndo,
    IndexVersion,
    ShowIndexVersion,
    SplitIndex,
    UntrackedCache,
    TestUntrackedCache,
    ForceUntrackedCache,
    ForceWriteIndex,
    Fsmonitor,
    FsmonitorValid,
    NoFsmonitorValid,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git update-index [<options>] [--] [<file>...]"],
    options: &[
        Opt::new(Id::Quiet, "q", "", "continue refresh even when index needs update"),
        Opt::new(Id::IgnoreSubmodules, "", "ignore-submodules", "refresh: ignore submodules"),
        Opt::new(Id::Add, "", "add", "do not ignore new files"),
        Opt::new(Id::Replace, "", "replace", "let files replace directories and vice-versa"),
        Opt::new(Id::Remove, "", "remove", "notice files missing from worktree"),
        Opt::new(Id::Unmerged, "", "unmerged", "refresh even if index contains unmerged entries"),
        Opt::new(Id::Refresh, "", "refresh", "refresh stat information").no_negation(),
        Opt::new(Id::ReallyRefresh, "", "really-refresh", "like --refresh, but ignore assume-unchanged setting")
            .no_negation(),
        Opt::new(Id::Cacheinfo, "", "cacheinfo", "add the specified entry to the index").no_negation(),
        Opt::new(Id::Chmod, "", "chmod", "override the executable bit of the listed files")
            .takes("(+|-)x")
            .no_negation(),
        Opt::new(Id::AssumeUnchanged, "", "assume-unchanged", "mark files as \"not changing\"")
            .no_negation(),
        Opt::new(Id::NoAssumeUnchanged, "", "no-assume-unchanged", "clear assumed-unchanged bit")
            .no_negation(),
        Opt::new(Id::SkipWorktree, "", "skip-worktree", "mark files as \"index-only\"").no_negation(),
        Opt::new(Id::NoSkipWorktree, "", "no-skip-worktree", "clear skip-worktree bit").no_negation(),
        Opt::new(
            Id::IgnoreSkipWorktreeEntries,
            "",
            "ignore-skip-worktree-entries",
            "do not touch index-only entries",
        ),
        Opt::new(Id::InfoOnly, "", "info-only", "add to index only; do not add content to object database"),
        Opt::new(Id::ForceRemove, "", "force-remove", "remove named paths even if present in worktree"),
        Opt::new(Id::NullTerminated, "z", "", "with --stdin: input lines are terminated by null bytes"),
        Opt::new(Id::Stdin, "", "stdin", "read list of paths to be updated from standard input")
            .no_negation(),
        Opt::new(Id::IndexInfo, "", "index-info", "add entries from standard input to the index")
            .no_negation(),
        Opt::new(Id::Unresolve, "", "unresolve", "repopulate stages #2 and #3 for the listed paths")
            .no_negation(),
        Opt::new(Id::Again, "g", "again", "only update entries that differ from HEAD").no_negation(),
        Opt::new(Id::IgnoreMissing, "", "ignore-missing", "ignore files missing from worktree"),
        Opt::new(Id::Verbose, "", "verbose", "report actions to standard output"),
        Opt::new(Id::ClearResolveUndo, "", "clear-resolve-undo", "(for porcelains) forget saved unresolved conflicts")
            .no_negation(),
        Opt::new(Id::IndexVersion, "", "index-version", "write index in this format").takes("n"),
        Opt::new(Id::ShowIndexVersion, "", "show-index-version", "report on-disk index format version"),
        Opt::new(Id::SplitIndex, "", "split-index", "enable or disable split index"),
        Opt::new(Id::UntrackedCache, "", "untracked-cache", "enable/disable untracked cache"),
        Opt::new(Id::TestUntrackedCache, "", "test-untracked-cache", "test if the filesystem supports untracked cache"),
        Opt::new(
            Id::ForceUntrackedCache,
            "",
            "force-untracked-cache",
            "enable untracked cache without testing the filesystem",
        ),
        Opt::new(Id::ForceWriteIndex, "", "force-write-index", "write out the index even if is not flagged as changed"),
        Opt::new(Id::Fsmonitor, "", "fsmonitor", "enable or disable file system monitor"),
        Opt::new(Id::FsmonitorValid, "", "fsmonitor-valid", "mark files as fsmonitor valid").no_negation(),
        Opt::new(Id::NoFsmonitorValid, "", "no-fsmonitor-valid", "clear fsmonitor valid bit").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1 && (arguments[0] == "-h" || arguments[0] == "--help-all") {
        let _ = SYNTAX.parse(&context.environment, arguments)?;
    }
    let repository = context.repository()?;
    let config = repository.config.clone();
    let settings = Settings::from_config(&config)?;
    let original = context.directory()?.to_path_buf();
    let index_path = Index::path(&repository, &context.environment, &original);
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &original, &refs)?;
    let prefix = match &repository.work_tree {
        Some(_) => context.enter_work_tree(&repository)?,
        None => OsString::new(),
    };
    let prefix = prefix.as_bytes().to_vec();
    let objects_dir = objects_directory(&repository, &context.environment, &original);
    let sharing = Sharing::from_config(&config)?;
    let compression = compression_level(&config)?;
    let converter = Converter::load(
        &context.environment,
        &config,
        repository.work_tree.as_deref(),
        Some(&repository.git_dir),
    )?;
    let work = WorkContext::new(
        repository.format.hash,
        settings,
        &converter,
        &odb,
        &objects_dir,
        sharing,
        compression,
    )?;
    let lock_options = LockOptions { sharing, ..LockOptions::default() };
    let mut held_lock = Lock::try_acquire(&index_path, lock_options).ok();
    let notices = Notices::default();
    let mut index = Index::read(&index_path, repository.format.hash, &notices)?;
    let _ = notices.write_to(&mut io::stderr());
    if index.is_sparse() {
        return Err(Error::unsupported("update-index on a sparse index"));
    }

    let hash = repository.format.hash;
    let mut allow_add = false;
    let mut allow_replace = false;
    let mut allow_remove = false;
    let mut info_only = false;
    let mut force_remove = false;
    let mut verbose = false;
    let mut nul_terminated = false;
    let mut ignore_skip_worktree = false;
    let mut mark_valid = 0_i32;
    let mut mark_skip_worktree = 0_i32;
    let mut refresh = RefreshOptions::default();
    let mut preferred_index_format = 0_i32;
    let mut force_write = false;
    let mut read_from_stdin = false;
    let mut executable_bit: Option<char> = None;
    let mut has_errors = false;

    let mut at = 0;
    'args: while at < arguments.len() {
        let word = &arguments[at];
        let bytes = word.as_bytes();
        if word == "--" || word == "--end-of-options" {
            at += 1;
            while at < arguments.len() {
                let path = join_and_normalize(&prefix, arguments[at].as_bytes());
                let options = path_options(
                    allow_add,
                    allow_replace,
                    allow_remove,
                    info_only,
                    force_remove,
                    ignore_skip_worktree,
                    mark_valid,
                    mark_skip_worktree,
                );
                handle_path(context, &mut index, &work, &path, &options, verbose, executable_bit)?;
                at += 1;
            }
            break 'args;
        }
        if bytes == b"-" || !bytes.starts_with(b"-") {
            let path = join_and_normalize(&prefix, bytes);
            let options = path_options(
                allow_add,
                allow_replace,
                allow_remove,
                info_only,
                force_remove,
                ignore_skip_worktree,
                mark_valid,
                mark_skip_worktree,
            );
            handle_path(context, &mut index, &work, &path, &options, verbose, executable_bit)?;
            at += 1;
            continue;
        }
        let (parsed, consumed) = parse_option_at(&context.environment, arguments, at)?;
        let mut cursor = at + consumed;
        for event in parsed.events {
            match event.id {
                Id::Quiet => refresh.quiet = !event.negated,
                Id::IgnoreSubmodules => refresh.ignore_submodules = !event.negated,
                Id::Add => allow_add = !event.negated,
                Id::Replace => allow_replace = !event.negated,
                Id::Remove => allow_remove = !event.negated,
                Id::Unmerged => refresh.unmerged = !event.negated,
                Id::IgnoreMissing => refresh.ignore_missing = !event.negated,
                Id::Refresh => {
                    let errors = do_refresh(
                        context,
                        &mut index,
                        &work,
                        RefreshOptions { really: false, ..refresh },
                    )?;
                    has_errors |= errors;
                }
                Id::ReallyRefresh => {
                    let errors = do_refresh(
                        context,
                        &mut index,
                        &work,
                        RefreshOptions { really: true, ..refresh },
                    )?;
                    has_errors |= errors;
                }
                Id::Cacheinfo => {
                    let extra = do_cacheinfo(
                        context,
                        &mut index,
                        &work,
                        hash,
                        arguments,
                        cursor,
                        allow_add,
                        allow_replace,
                        verbose,
                    )?;
                    cursor += extra;
                }
                Id::Chmod => {
                    let value = event.value.as_deref().map(OsStr::as_bytes).unwrap_or_default();
                    if !(value == b"+x" || value == b"-x") {
                        return Err(Error::Usage {
                            text: b"error: option 'chmod' expects \"+x\" or \"-x\"\n".to_vec(),
                            requested: false,
                        });
                    }
                    executable_bit = Some(value[0] as char);
                }
                Id::AssumeUnchanged => mark_valid = 1,
                Id::NoAssumeUnchanged => mark_valid = 2,
                Id::SkipWorktree => mark_skip_worktree = 1,
                Id::NoSkipWorktree => mark_skip_worktree = 2,
                Id::IgnoreSkipWorktreeEntries => ignore_skip_worktree = !event.negated,
                Id::InfoOnly => info_only = !event.negated,
                Id::ForceRemove => force_remove = !event.negated,
                Id::NullTerminated => nul_terminated = !event.negated,
                Id::Stdin => {
                    if cursor != arguments.len() {
                        return Err(Error::Usage {
                            text: b"error: option 'stdin' must be the last argument\n".to_vec(),
                            requested: false,
                        });
                    }
                    read_from_stdin = true;
                }
                Id::IndexInfo => {
                    if cursor != arguments.len() {
                        return Err(Error::Usage {
                            text: b"error: option 'index-info' must be the last argument\n".to_vec(),
                            requested: false,
                        });
                    }
                    allow_add = true;
                    allow_replace = true;
                    allow_remove = true;
                    read_index_info(
                        context,
                        &mut index,
                        &work,
                        hash,
                        nul_terminated,
                        allow_add,
                        allow_replace,
                        verbose,
                    )?;
                }
                Id::Unresolve => {
                    let paths = &arguments[cursor..];
                    let errors = do_unresolve(&mut index, &work, &prefix, paths)?;
                    has_errors = errors;
                    if errors {
                        index.clear_changed();
                    }
                    break 'args;
                }
                Id::Again => {
                    let patterns = build_patterns(&prefix, &arguments[cursor..])?;
                    if repository.work_tree.is_none() {
                        return Err(Error::fatal("this operation must be run in a work tree"));
                    }
                    let errors = do_reupdate(
                        context,
                        &mut index,
                        &work,
                        &refs,
                        &odb,
                        &patterns,
                        &path_options(
                            allow_add,
                            allow_replace,
                            allow_remove,
                            info_only,
                            force_remove,
                            ignore_skip_worktree,
                            mark_valid,
                            mark_skip_worktree,
                        ),
                        verbose,
                    )?;
                    has_errors = errors;
                    if errors {
                        index.clear_changed();
                    }
                    break 'args;
                }
                Id::Verbose => verbose = !event.negated,
                Id::ClearResolveUndo => index.clear_resolve_undo(),
                Id::IndexVersion => {
                    if let Some(value) = event.value.as_deref().filter(|_| !event.negated) {
                        let version = options::integer("option `index-version'", value)?;
                        preferred_index_format = i32::try_from(version).unwrap_or(if version < 0 {
                            i32::MIN
                        } else {
                            i32::MAX
                        });
                    }
                }
                Id::ShowIndexVersion => preferred_index_format = -1,
                Id::ForceWriteIndex => force_write = !event.negated,
                Id::SplitIndex => return Err(Error::unsupported("update-index --split-index")),
                Id::UntrackedCache
                | Id::TestUntrackedCache
                | Id::ForceUntrackedCache => {
                    return Err(Error::unsupported("update-index --untracked-cache"));
                }
                Id::Fsmonitor | Id::FsmonitorValid | Id::NoFsmonitorValid => {
                    return Err(Error::unsupported("update-index --fsmonitor"));
                }
            }
        }
        at = cursor;
    }

    if preferred_index_format < 0 {
        context.write(format!("{}\n", index.version()).as_bytes())?;
    } else if preferred_index_format != 0 {
        let version = preferred_index_format;
        if !(2..=4).contains(&version) {
            return Err(Error::fatal(format!("index-version {} not in range: 2..4", version)));
        }
        let old = index.version();
        if verbose {
            context.write(format!("index-version: was {old}, set to {version}\n").as_bytes())?;
        }
        if old != version as u32 {
            index.set_version(version as u32);
        }
    }

    if read_from_stdin {
        if repository.work_tree.is_none() {
            return Err(Error::fatal("this operation must be run in a work tree"));
        }
        let options = path_options(
            allow_add,
            allow_replace,
            allow_remove,
            info_only,
            force_remove,
            ignore_skip_worktree,
            mark_valid,
            mark_skip_worktree,
        );
        let mut input = Vec::new();
        io::stdin()
            .read_to_end(&mut input)
            .map_err(|error| Error::fatal(format!("read error from stdin: {}", errno_text(&error))))?;
        let delimiter = if nul_terminated { 0 } else { b'\n' };
        for line in split_lines(&input, delimiter) {
            let mut path = line.to_vec();
            if !nul_terminated && path.first() == Some(&b'"') {
                let Some((unquoted, _)) = quote::unquote_c_style(&path) else {
                    return Err(Error::fatal("line is badly quoted"));
                };
                path = unquoted;
            }
            let path = join_and_normalize(&prefix, &path);
            handle_path(context, &mut index, &work, &path, &options, verbose, executable_bit)?;
        }
    }

    if index.changed() || force_write {
        let mut lock = match held_lock.take() {
            Some(lock) => lock,
            None => Lock::acquire(&index_path, lock_options)?,
        };
        if let Some(path) = index.entries().iter().find(|entry| entry.oid.is_null()).map(|entry| entry.path.clone()) {
            let allow = context.environment.flag("GIT_ALLOW_NULL_SHA1", false)?;
            if allow {
                write_stderr_parts(&[b"warning: cache entry has null sha1: ", &path]);
            } else {
                write_stderr_parts(&[b"error: cache entry has null sha1: ", &path]);
                return Err(Error::fatal("Unable to write new index file"));
            }
        }
        let bytes = index.encode(&work, &context.environment, &config)?;
        lock.write_all(&bytes)
            .map_err(|_| Error::fatal("Unable to write new index file"))?;
        lock.commit().map_err(|_| Error::fatal("Unable to write new index file"))?;
    }
    Ok(if has_errors { 1 } else { 0 })
}

#[allow(clippy::too_many_arguments, reason = "the option state that selects the path operation")]
fn path_options(
    add: bool,
    replace: bool,
    remove: bool,
    info_only: bool,
    force_remove: bool,
    ignore_skip_worktree: bool,
    mark_valid: i32,
    mark_skip_worktree: i32,
) -> PathOptions {
    let mark = if mark_valid == 1 {
        Mark::Valid(true)
    } else if mark_valid == 2 {
        Mark::Valid(false)
    } else if mark_skip_worktree == 1 {
        Mark::SkipWorktree(true)
    } else if mark_skip_worktree == 2 {
        Mark::SkipWorktree(false)
    } else {
        Mark::None
    };
    PathOptions {
        add,
        replace,
        remove,
        info_only,
        force_remove,
        ignore_skip_worktree,
        mark,
    }
}

fn handle_path(
    context: &mut Context<'_>,
    index: &mut Index,
    work: &WorkContext,
    path: &[u8],
    options: &PathOptions,
    verbose: bool,
    executable_bit: Option<char>,
) -> Result<()> {
    let outcome = index.update_worktree_path(work, path, options)?;
    report_outcome(context, path, outcome, verbose)?;
    if let Some(flip) = executable_bit {
        let line = index.chmod_path(flip, path)?;
        if verbose {
            context.write(&line)?;
            context.write(b"\n")?;
        }
    }
    Ok(())
}

fn report_outcome(
    context: &mut Context<'_>,
    path: &[u8],
    outcome: UpdateOutcome,
    verbose: bool,
) -> Result<()> {
    if outcome.ignored {
        write_stderr_parts(&[b"Ignoring path ", path]);
    }
    for warning in outcome.warnings {
        write_stderr_parts(&[b"warning: ", &warning]);
    }
    if verbose && let Some(action) = outcome.action {
        context.write(&action)?;
        context.write(b"\n")?;
    }
    Ok(())
}

fn do_refresh(
    context: &mut Context<'_>,
    index: &mut Index,
    work: &WorkContext,
    options: RefreshOptions,
) -> Result<bool> {
    let outcome = index.refresh(work, options)?;
    for line in outcome.lines {
        context.write(&line)?;
    }
    Ok(outcome.has_errors)
}

fn parse_option_at(
    environment: &Environment,
    arguments: &[OsString],
    at: usize,
) -> Result<(Parsed<Id>, usize)> {
    match SYNTAX.parse(environment, &arguments[at..at + 1]) {
        Ok(parsed) => Ok((parsed, 1)),
        Err(Error::Usage { text, requested: false })
            if text.ends_with(b"requires a value\n") && at + 1 < arguments.len() =>
        {
            Ok((SYNTAX.parse(environment, &arguments[at..at + 2])?, 2))
        }
        Err(error) => Err(error),
    }
}

fn objects_directory(repository: &Repository, environment: &Environment, original: &Path) -> PathBuf {
    match environment.get("GIT_OBJECT_DIRECTORY").filter(|path| !path.is_empty()) {
        Some(path) => {
            let path = PathBuf::from(path);
            if path.is_absolute() { path } else { original.join(path) }
        }
        None => repository.common_dir.join("objects"),
    }
}

fn compression_level(config: &Config) -> Result<i32> {
    let mut level = -1;
    let mut loose_seen = false;
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"core.loosecompression" => {
                level = parse_compression_level(entry)?;
                loose_seen = true;
            }
            b"core.compression" if !loose_seen => {
                level = parse_compression_level(entry)?;
            }
            _ => {}
        }
    }
    Ok(level)
}

fn parse_compression_level(entry: &ConfigEntry) -> Result<i32> {
    let level = entry.integer()?;
    if level == -1 || (0..=9).contains(&level) {
        Ok(level as i32)
    } else {
        Err(Error::fatal(format!("bad zlib compression level {level}")))
    }
}

fn parse_octal_u32(text: &[u8]) -> Option<u32> {
    parse_octal_prefix(text).and_then(|(value, end)| (end == text.len()).then_some(value))
}

fn parse_octal_prefix(text: &[u8]) -> Option<(u32, usize)> {
    let mut value = 0_u32;
    let mut end = 0;
    for &byte in text {
        if !(b'0'..=b'7').contains(&byte) {
            break;
        }
        value = value.checked_mul(8)?.checked_add(u32::from(byte - b'0'))?;
        end += 1;
    }
    (end > 0).then_some((value, end))
}

fn parse_new_style_cacheinfo(arg: &[u8], hash: HashKind) -> Option<(u32, Oid, Vec<u8>)> {
    let comma = arg.iter().position(|&byte| byte == b',')?;
    let mode = parse_octal_u32(&arg[..comma])?;
    let rest = &arg[comma + 1..];
    let comma = rest.iter().position(|&byte| byte == b',')?;
    let oid = Oid::from_hex(hash, &rest[..comma])?;
    Some((mode, oid, rest[comma + 1..].to_vec()))
}

#[allow(clippy::too_many_arguments, reason = "the option state the cacheinfo callback uses")]
fn do_cacheinfo(
    context: &mut Context<'_>,
    index: &mut Index,
    work: &WorkContext,
    hash: HashKind,
    arguments: &[OsString],
    at: usize,
    allow_add: bool,
    allow_replace: bool,
    verbose: bool,
) -> Result<usize> {
    let remaining = &arguments[at..];
    if let Some(first) = remaining.first()
        && let Some((mode, oid, path)) = parse_new_style_cacheinfo(first.as_bytes(), hash)
    {
        if index
            .add_cacheinfo(work, mode, oid, &path, 0, allow_add, allow_replace)
            .is_err()
        {
            return Err(Error::Fatal(message([
                &"git update-index: --cacheinfo cannot add " as _,
                &path as _,
            ])));
        }
        if verbose {
            write_action(context, b"add", &path)?;
        }
        return Ok(1);
    }
    if remaining.len() < 3 {
        return Err(Error::Usage {
            text: b"error: option 'cacheinfo' expects <mode>,<sha1>,<path>\n".to_vec(),
            requested: false,
        });
    }
    let bad = |arg: &OsStr| {
        Error::Fatal(message([
            &"git update-index: --cacheinfo cannot add " as _,
            &arg.as_bytes() as _,
        ]))
    };
    let mode = parse_octal_u32(remaining[0].as_bytes()).ok_or_else(|| bad(&remaining[0]))?;
    let oid = Oid::from_hex(hash, remaining[1].as_bytes()).ok_or_else(|| bad(&remaining[1]))?;
    let path = remaining[2].as_bytes().to_vec();
    if index
        .add_cacheinfo(work, mode, oid, &path, 0, allow_add, allow_replace)
        .is_err()
    {
        return Err(bad(&remaining[2]));
    }
    if verbose {
        write_action(context, b"add", &path)?;
    }
    Ok(3)
}

#[allow(clippy::too_many_arguments, reason = "the stdin index-info format and its policy")]
fn read_index_info(
    context: &mut Context<'_>,
    index: &mut Index,
    work: &WorkContext,
    hash: HashKind,
    nul_terminated: bool,
    allow_add: bool,
    allow_replace: bool,
    verbose: bool,
) -> Result<()> {
    let mut input = Vec::new();
    io::stdin()
        .read_to_end(&mut input)
        .map_err(|error| Error::fatal(format!("read error from stdin: {}", errno_text(&error))))?;
    let delimiter = if nul_terminated { 0 } else { b'\n' };
    let hex_len = hash.hex_len();
    for line in split_lines(&input, delimiter) {
        let malformed = || {
            let mut text = b"malformed index info ".to_vec();
            text.extend_from_slice(line);
            Error::Fatal(text)
        };
        let (mode, ptr) = parse_octal_prefix(line).ok_or_else(malformed)?;
        if line.get(ptr) != Some(&b' ') {
            return Err(malformed());
        }
        let tab = line[ptr + 1..]
            .iter()
            .position(|&byte| byte == b'\t')
            .map(|offset| ptr + 1 + offset)
            .ok_or_else(malformed)?;
        if tab < ptr + hex_len + 1 {
            return Err(malformed());
        }
        let (oid_end, stage, path_start) = if tab >= 2
            && line[tab - 2] == b' '
            && matches!(line[tab - 1], b'0'..=b'3')
        {
            (tab - 2, line[tab - 1] - b'0', tab + 1)
        } else {
            (tab, 0, tab + 1)
        };
        let Some(oid_start) = oid_end.checked_sub(hex_len) else {
            return Err(malformed());
        };
        if oid_start == 0 || line[oid_start - 1] != b' ' {
            return Err(malformed());
        }
        let oid = Oid::from_hex(hash, &line[oid_start..oid_end]).ok_or_else(malformed)?;
        let mut path = line[path_start..].to_vec();
        if !nul_terminated && path.first() == Some(&b'"') {
            let Some((unquoted, _)) = quote::unquote_c_style(&path) else {
                return Err(Error::fatal("git update-index: bad quoting of path name"));
            };
            path = unquoted;
        }
        if !verify_path(&path, mode, &work.settings) {
            write_stderr_parts(&[b"Ignoring path ", &path]);
            continue;
        }
        if mode == 0 {
            index.remove_file(&path);
        } else {
            if index
                .add_cacheinfo(work, mode, oid, &path, stage, allow_add, allow_replace)
                .is_err()
            {
                return Err(Error::Fatal(message([
                    &"git update-index: unable to update " as _,
                    &path as _,
                ])));
            }
            if verbose {
                write_action(context, b"add", &path)?;
            }
        }
    }
    Ok(())
}

fn do_unresolve(
    index: &mut Index,
    work: &WorkContext,
    prefix: &[u8],
    arguments: &[OsString],
) -> Result<bool> {
    let mut has_errors = false;
    for argument in arguments {
        let path = join_and_normalize(prefix, argument.as_bytes());
        if !index.unresolve_path(&path, &work.settings)? {
            has_errors = true;
            write_stderr_parts(&[b"error: cannot unmerge '", &path, b"'"]);
        }
    }
    Ok(has_errors)
}

#[allow(clippy::too_many_arguments, reason = "the state the --again callback operates on")]
fn do_reupdate(
    context: &mut Context<'_>,
    index: &mut Index,
    work: &WorkContext,
    refs: &Refs,
    odb: &Odb,
    patterns: &[Vec<u8>],
    options: &PathOptions,
    verbose: bool,
) -> Result<bool> {
    let head = match refs.resolve(b"HEAD")? {
        Resolution::Found { oid, .. } if !oid.is_null() => Some(oid),
        _ => None,
    };
    let mut redo = true;
    while redo {
        redo = false;
        let count = index.entries().len();
        let candidates: Vec<Vec<u8>> = index
            .entries()
            .iter()
            .filter(|entry| {
                entry.stage == Stage::Merged
                    && patterns.iter().any(|pattern| matches_pathspec(pattern, &entry.path))
            })
            .map(|entry| entry.path.clone())
            .collect();
        for path in candidates {
            let Some(entry) = index.find(&path, Stage::Merged)?.cloned() else { continue };
            if let Some(head) = head
                && let Some(located) = tree::find(odb, &head, &path)?
                && let Some(mode) = located.mode
                && entry.mode == mode
                && entry.oid == located.oid
            {
                continue;
            }
            let outcome = index.update_worktree_path(work, &path, options)?;
            report_outcome(context, &path, outcome, verbose)?;
            if index.entries().len() != count {
                redo = true;
                break;
            }
        }
    }
    Ok(false)
}

fn split_lines(data: &[u8], delimiter: u8) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (at, &byte) in data.iter().enumerate() {
        if byte == delimiter {
            lines.push(&data[start..at]);
            start = at + 1;
        }
    }
    if start < data.len() {
        lines.push(&data[start..]);
    }
    lines
}

fn join_and_normalize(prefix: &[u8], argument: &[u8]) -> Vec<u8> {
    if argument == b"." {
        return prefix.to_vec();
    }
    let mut joined = Vec::new();
    if !argument.starts_with(b"/") {
        joined.extend_from_slice(prefix);
    }
    joined.extend_from_slice(argument);
    let trailing = joined.ends_with(b"/");
    let mut parts: Vec<&[u8]> = Vec::new();
    for component in joined.split(|&byte| byte == b'/') {
        if component.is_empty() || component == b"." {
            continue;
        }
        if component == b".." {
            if parts.pop().is_none() {
                parts.push(component);
            }
            continue;
        }
        parts.push(component);
    }
    let mut out = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    if trailing && !out.is_empty() {
        out.push(b'/');
    }
    out
}

fn build_patterns(prefix: &[u8], arguments: &[OsString]) -> Result<Vec<Vec<u8>>> {
    if arguments.is_empty() {
        return Ok(vec![prefix.to_vec()]);
    }
    let mut patterns = Vec::new();
    for argument in arguments {
        let bytes = argument.as_bytes();
        if bytes.first() == Some(&b':')
            || bytes.iter().any(|&byte| matches!(byte, b'*' | b'?' | b'['))
        {
            return Err(Error::unsupported("pathspec magic or wildcards in update-index --again"));
        }
        patterns.push(join_and_normalize(prefix, bytes));
    }
    Ok(patterns)
}

fn matches_pathspec(pattern: &[u8], path: &[u8]) -> bool {
    if pattern.is_empty() {
        return true;
    }
    if pattern.ends_with(b"/") {
        return path.starts_with(pattern);
    }
    path == pattern
        || (path.starts_with(pattern) && path.get(pattern.len()) == Some(&b'/'))
}

fn write_action(context: &mut Context<'_>, verb: &[u8], path: &[u8]) -> Result<()> {
    let mut line = Vec::new();
    line.extend_from_slice(verb);
    line.extend_from_slice(b" '");
    line.extend_from_slice(path);
    line.push(b'\'');
    context.write(&line)?;
    context.write(b"\n")
}

fn write_stderr_parts(parts: &[&[u8]]) {
    let mut stderr = io::stderr().lock();
    for part in parts {
        let _ = stderr.write_all(part);
    }
    let _ = stderr.write_all(b"\n");
}
