//! `git multi-pack-index`: write, verify, expire, repack and compact multi-pack-indexes.
//!
//! Ported from upstream Git `builtin/multi-pack-index.c`.

use std::ffi::OsString;
use std::io::{self, IsTerminal as _, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use xgit_core::commit_graph::find_object_dir;
use xgit_core::config;
use xgit_core::error::message;
use xgit_core::midx::{self, CompactOptions, Context as MidxContext, ExpireOptions, RepackOptions, WriteOptions};
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

const WRITE_USAGE: &str = "git multi-pack-index [<options>] write [--preferred-pack=<pack>]\n  [--[no-]bitmap] [--[no-]incremental] [--[no-]stdin-packs]\n  [--refs-snapshot=<path>] [--[no-]write-chain-file]\n  [--base=<checksum>]";
const COMPACT_USAGE: &str = "git multi-pack-index [<options>] compact [--[no-]incremental]\n  [--[no-]bitmap] [--base=<checksum>] [--[no-]write-chain-file]\n  <from> <to>";
const VERIFY_USAGE: &str = "git multi-pack-index [<options>] verify";
const EXPIRE_USAGE: &str = "git multi-pack-index [<options>] expire";
const REPACK_USAGE: &str = "git multi-pack-index [<options>] repack [--batch-size=<size>]";

static TOP_SYNTAX: Syntax<CommonId> = Syntax {
    usage: &[WRITE_USAGE, COMPACT_USAGE, VERIFY_USAGE, EXPIRE_USAGE, REPACK_USAGE],
    options: &[
        Opt::new(CommonId::ObjectDir, "", "object-dir", "object directory containing set of packfile and pack-index pairs").takes("directory"),
        Opt::new(CommonId::Progress, "", "progress", "force progress reporting"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommonId {
    ObjectDir,
    Progress,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteId {
    ObjectDir,
    Progress,
    PreferredPack,
    Bitmap,
    Base,
    Incremental,
    WriteChainFile,
    StdinPacks,
    RefsSnapshot,
}

static WRITE_SYNTAX: Syntax<WriteId> = Syntax {
    usage: &[WRITE_USAGE],
    options: &[
        Opt::new(WriteId::PreferredPack, "", "preferred-pack", "pack for reuse when computing a multi-pack bitmap").takes("preferred-pack"),
        Opt::new(WriteId::Bitmap, "", "bitmap", "write multi-pack bitmap"),
        Opt::new(WriteId::Base, "", "base", "base MIDX for incremental writes").takes("checksum"),
        Opt::new(WriteId::Incremental, "", "incremental", "write a new incremental MIDX"),
        Opt::new(WriteId::WriteChainFile, "", "write-chain-file", "write the multi-pack-index chain file"),
        Opt::new(WriteId::StdinPacks, "", "stdin-packs", "write multi-pack index containing only given indexes"),
        Opt::new(WriteId::RefsSnapshot, "", "refs-snapshot", "refs snapshot for selecting bitmap commits").takes("refs-snapshot"),
        Opt::new(WriteId::Progress, "", "progress", "force progress reporting"),
        Opt::new(WriteId::ObjectDir, "", "object-dir", "object directory containing set of packfile and pack-index pairs").takes("directory"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CompactId {
    ObjectDir,
    Progress,
    Base,
    Bitmap,
    Incremental,
    WriteChainFile,
}

static COMPACT_SYNTAX: Syntax<CompactId> = Syntax {
    usage: &[COMPACT_USAGE],
    options: &[
        Opt::new(CompactId::Base, "", "base", "base MIDX for incremental writes").takes("checksum"),
        Opt::new(CompactId::Bitmap, "", "bitmap", "write multi-pack bitmap"),
        Opt::new(CompactId::Incremental, "", "incremental", "write a new incremental MIDX"),
        Opt::new(CompactId::WriteChainFile, "", "write-chain-file", "write the multi-pack-index chain file"),
        Opt::new(CompactId::Progress, "", "progress", "force progress reporting"),
        Opt::new(CompactId::ObjectDir, "", "object-dir", "object directory containing set of packfile and pack-index pairs").takes("directory"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static VERIFY_SYNTAX: Syntax<CommonId> = Syntax {
    usage: &[VERIFY_USAGE],
    options: &[
        Opt::new(CommonId::ObjectDir, "", "object-dir", "object directory containing set of packfile and pack-index pairs").takes("directory"),
        Opt::new(CommonId::Progress, "", "progress", "force progress reporting"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static EXPIRE_SYNTAX: Syntax<CommonId> = Syntax {
    usage: &[EXPIRE_USAGE],
    options: &[
        Opt::new(CommonId::ObjectDir, "", "object-dir", "object directory containing set of packfile and pack-index pairs").takes("directory"),
        Opt::new(CommonId::Progress, "", "progress", "force progress reporting"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RepackId {
    ObjectDir,
    Progress,
    BatchSize,
}

static REPACK_SYNTAX: Syntax<RepackId> = Syntax {
    usage: &[REPACK_USAGE],
    options: &[
        Opt::new(RepackId::BatchSize, "", "batch-size", "during repack, collect pack-files of smaller size into a batch that is larger than this size").takes("size"),
        Opt::new(RepackId::ObjectDir, "", "object-dir", "object directory containing set of packfile and pack-index pairs").takes("directory"),
        Opt::new(RepackId::Progress, "", "progress", "force progress reporting"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    context.trace_command(b"multi-pack-index");
    let Some((subcommand, rest)) = split_subcommand(context, arguments)? else {
        return Err(TOP_SYNTAX.misuse(None));
    };
    match subcommand.as_bytes() {
        b"write" => write_command(context, &rest),
        b"verify" => verify_command(context, &rest),
        b"expire" => expire_command(context, &rest),
        b"repack" => repack_command(context, &rest),
        b"compact" => compact_command(context, &rest),
        other => Err(TOP_SYNTAX.misuse(Some(&message([
            &"unknown subcommand: " as _,
            &other as _,
        ])))),
    }
}

fn common_phrase(event: &crate::options::Event<CommonId>, object_dir: &mut Option<OsString>, progress: &mut bool) {
    match event.id {
        CommonId::ObjectDir => {
            *object_dir = if event.negated { None } else { event.value.clone() };
        }
        CommonId::Progress => *progress = !event.negated,
    }
}

fn split_subcommand(
    context: &mut Context<'_>,
    arguments: &[OsString],
) -> Result<Option<(OsString, Vec<OsString>)>> {
    if arguments.is_empty() {
        return Ok(None);
    }
    let mut index = 0usize;
    while index < arguments.len() {
        let word = arguments[index].as_bytes();
        if word == b"--object-dir" {
            index += 2;
            continue;
        }
        if word.starts_with(b"--object-dir=")
            || word == b"--progress"
            || word == b"--no-progress"
        {
            index += 1;
            continue;
        }
        if word == b"-h" || word == b"--help" || word == b"--help-all" {
            TOP_SYNTAX.parse(&context.environment, arguments)?;
            return Ok(None);
        }
        if word.starts_with(b"-") {
            let _ = TOP_SYNTAX.parse(&context.environment, arguments)?;
            return Ok(None);
        }
        break;
    }
    if index >= arguments.len() {
        return Ok(None);
    }
    let subcommand = arguments[index].clone();
    let mut rest: Vec<OsString> = arguments[..index].to_vec();
    rest.extend_from_slice(&arguments[index + 1..]);
    let parsed = TOP_SYNTAX.parse(&context.environment, &arguments[..index])?;
    if !parsed.arguments.is_empty() {
        return Err(TOP_SYNTAX.misuse(None));
    }
    Ok(Some((subcommand, rest)))
}

fn resolve_objects_dir(
    context: &Context<'_>,
    repository: &xgit_core::repository::Repository,
    directory: &Path,
    refs: &Refs,
    object_dir: Option<&std::ffi::OsStr>,
) -> Result<PathBuf> {
    let odb = Odb::open(repository, &context.environment, directory, refs)?;
    let mut object_dirs = vec![odb.directory().0.to_path_buf()];
    object_dirs.extend(odb.alternates());
    let resolved = find_object_dir(&object_dirs, object_dir.map(Path::new), directory);
    let Some(objects_dir) = resolved else {
        let given = object_dir.map(Path::new).unwrap_or_else(|| Path::new(""));
        let joined = if given.is_absolute() { given.to_path_buf() } else { directory.join(given) };
        let shown = std::fs::canonicalize(&joined).unwrap_or(joined);
        let mut text = b"object directory is not an alternate of the current repository: '".to_vec();
        text.extend_from_slice(shown.as_os_str().as_bytes());
        text.push(b'\'');
        return Err(Error::Fatal(text));
    };
    Ok(objects_dir)
}

fn read_stdin_packs() -> Result<Vec<Vec<u8>>> {
    let mut bytes = Vec::new();
    io::stdin()
        .read_to_end(&mut bytes)
        .map_err(|error| Error::fatal(format!("could not read the input: {error}")))?;
    let mut lines: Vec<Vec<u8>> = if bytes.is_empty() {
        Vec::new()
    } else {
        bytes
            .split(|&byte| byte == b'\n')
            .map(|line| line.strip_suffix(b"\r").unwrap_or(line).to_vec())
            .collect()
    };
    if bytes.ends_with(b"\n") {
        lines.pop();
    }
    Ok(lines)
}

fn write_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = WRITE_SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(WRITE_SYNTAX.misuse(None));
    }
    let mut options = WriteOptions::default();
    let mut object_dir: Option<OsString> = None;
    let mut progress = io::stderr().is_terminal();
    for event in parsed.events {
        match event.id {
            WriteId::ObjectDir => object_dir = event.value,
            WriteId::Progress => progress = !event.negated,
            WriteId::PreferredPack => {
                if event.negated {
                    options.preferred_pack = None;
                } else {
                    options.preferred_pack = event.value.map(|value| value.as_bytes().to_vec());
                }
            }
            WriteId::Bitmap => options.bitmap = !event.negated,
            WriteId::Base => {
                options.base = if event.negated { None } else { event.value.map(|value| value.as_bytes().to_vec()) };
            }
            WriteId::Incremental => options.incremental = !event.negated,
            WriteId::WriteChainFile => options.no_chain = event.negated,
            WriteId::StdinPacks => {
                options.stdin_packs = (!event.negated).then(read_stdin_packs).transpose()?;
            }
            WriteId::RefsSnapshot => {
                options.refs_snapshot = if event.negated { None } else { event.value.map(|value| value.as_bytes().to_vec()) };
            }
        }
    }
    if options.no_chain && !options.incremental {
        return Err(WRITE_SYNTAX.misuse(Some(b"cannot use --no-write-chain-file without --incremental")));
    }
    if options.base.is_some() && !options.no_chain {
        return Err(WRITE_SYNTAX.misuse(Some(b"cannot use --base without --no-write-chain-file")));
    }
    options.progress = progress;
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let refs = Refs::open(&repository)?;
    let notices = refs.notices().clone();
    let objects_dir = resolve_objects_dir(context, &repository, &directory, &refs, object_dir.as_deref())?;
    let mut stderr = io::stderr().lock();
    let mut stdout = Vec::new();
    let result = {
        let midx_context = MidxContext {
            repository: &repository,
            environment: &context.environment,
            directory: &directory,
            hash: repository.format.hash,
            objects_dir,
            notices: &notices,
        };
        midx::write(&midx_context, &options, &mut stderr, &mut stdout)
    };
    let _ = notices.write_to(&mut stderr);
    let status = result?;
    if !stdout.is_empty() {
        context.write(&stdout)?;
    }
    Ok(status)
}

fn verify_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = VERIFY_SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(VERIFY_SYNTAX.misuse(None));
    }
    let mut object_dir: Option<OsString> = None;
    let mut progress = io::stderr().is_terminal();
    for event in parsed.events {
        common_phrase(&event, &mut object_dir, &mut progress);
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let refs = Refs::open(&repository)?;
    let notices = refs.notices().clone();
    let objects_dir = resolve_objects_dir(context, &repository, &directory, &refs, object_dir.as_deref())?;
    let mut stderr = io::stderr().lock();
    let result = {
        let midx_context = MidxContext {
            repository: &repository,
            environment: &context.environment,
            directory: &directory,
            hash: repository.format.hash,
            objects_dir,
            notices: &notices,
        };
        midx::verify(&midx_context, progress, &mut stderr)
    };
    let _ = notices.write_to(&mut stderr);
    result
}

fn expire_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = EXPIRE_SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(EXPIRE_SYNTAX.misuse(None));
    }
    let mut object_dir: Option<OsString> = None;
    let mut progress = io::stderr().is_terminal();
    for event in parsed.events {
        common_phrase(&event, &mut object_dir, &mut progress);
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let refs = Refs::open(&repository)?;
    let notices = refs.notices().clone();
    let objects_dir = resolve_objects_dir(context, &repository, &directory, &refs, object_dir.as_deref())?;
    let mut stderr = io::stderr().lock();
    let result = {
        let midx_context = MidxContext {
            repository: &repository,
            environment: &context.environment,
            directory: &directory,
            hash: repository.format.hash,
            objects_dir,
            notices: &notices,
        };
        midx::expire(&midx_context, &ExpireOptions { progress }, &mut stderr)
    };
    let _ = notices.write_to(&mut stderr);
    result
}

fn repack_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = REPACK_SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(REPACK_SYNTAX.misuse(None));
    }
    let mut object_dir: Option<OsString> = None;
    let mut progress = io::stderr().is_terminal();
    let mut batch_size = 0u64;
    for event in parsed.events {
        match event.id {
            RepackId::ObjectDir => {
                object_dir = if event.negated { None } else { event.value.clone() };
            }
            RepackId::Progress => progress = !event.negated,
            RepackId::BatchSize => {
                let value = event.value.as_ref().map(|value| value.as_bytes()).unwrap_or_default();
                let parsed = config::parse_integer(value)
                    .filter(|value| *value >= 0)
                    .ok_or_else(|| {
                        Error::fatal(format!(
                            "invalid value for '--batch-size': '{}'",
                            String::from_utf8_lossy(value)
                        ))
                    })?;
                batch_size = parsed as u64;
            }
        }
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let refs = Refs::open(&repository)?;
    let notices = refs.notices().clone();
    let objects_dir = resolve_objects_dir(context, &repository, &directory, &refs, object_dir.as_deref())?;
    let mut stderr = io::stderr().lock();
    let result = {
        let midx_context = MidxContext {
            repository: &repository,
            environment: &context.environment,
            directory: &directory,
            hash: repository.format.hash,
            objects_dir,
            notices: &notices,
        };
        midx::repack(&midx_context, &RepackOptions { batch_size, progress }, &mut stderr)
    };
    let _ = notices.write_to(&mut stderr);
    result
}

fn compact_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = COMPACT_SYNTAX.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 2 {
        return Err(COMPACT_SYNTAX.misuse(None));
    }
    let endpoints: Vec<Vec<u8>> = parsed.arguments.iter().map(|arg| arg.as_bytes().to_vec()).collect();
    let mut options = CompactOptions::default();
    let mut object_dir: Option<OsString> = None;
    let mut progress = io::stderr().is_terminal();
    for event in parsed.events {
        match event.id {
            CompactId::ObjectDir => object_dir = if event.negated { None } else { event.value.clone() },
            CompactId::Progress => progress = !event.negated,
            CompactId::Base => {
                options.base = if event.negated { None } else { event.value.map(|value| value.as_bytes().to_vec()) };
            }
            CompactId::Bitmap => options.bitmap = !event.negated,
            CompactId::Incremental => options.incremental = !event.negated,
            CompactId::WriteChainFile => options.no_chain = event.negated,
        }
    }
    if options.no_chain && !options.incremental {
        return Err(COMPACT_SYNTAX.misuse(Some(b"cannot use --no-write-chain-file without --incremental")));
    }
    options.progress = progress;
    let repository = context.repository()?;
    let directory = context.directory()?.to_path_buf();
    let refs = Refs::open(&repository)?;
    let notices = refs.notices().clone();
    let objects_dir = resolve_objects_dir(context, &repository, &directory, &refs, object_dir.as_deref())?;
    let mut stderr = io::stderr().lock();
    let mut stdout = Vec::new();
    let result = {
        let midx_context = MidxContext {
            repository: &repository,
            environment: &context.environment,
            directory: &directory,
            hash: repository.format.hash,
            objects_dir,
            notices: &notices,
        };
        midx::compact(&midx_context, &options, &endpoints[0], &endpoints[1], &mut stderr, &mut stdout)
    };
    let _ = notices.write_to(&mut stderr);
    let status = result?;
    if !stdout.is_empty() {
        context.write(&stdout)?;
    }
    Ok(status)
}
