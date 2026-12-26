//! `git merge-file`: three-way file merge, ported from upstream `builtin/merge-file.c`.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read as _, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::config::{Config, Entry};
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::lockfile::{Lock, LockOptions};
use xgit_core::object::{self, ObjectKind};
use xgit_core::object_name::{Answer, ObjectNames, Options as NameOptions};
use xgit_core::odb::Odb;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::xdiff;
use xgit_core::xmerge::{self, ConflictStyle, Favor, Level, MergeParams};
use xgit_core::{Error, Result, loose};

use crate::context::{Context, write_error};
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Stdout,
    ObjectIds,
    Diff3,
    Zdiff3,
    Ours,
    Theirs,
    Union,
    DiffAlgorithm,
    MarkerSize,
    Quiet,
    Label,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git merge-file [<options>] [-L <name1> [-L <orig> [-L <name2>]]] <file1> <orig-file> <file2>"],
    options: &[
        Opt::new(Id::Stdout, "p", "stdout", "send results to standard output"),
        Opt::new(Id::ObjectIds, "", "object-id", "use object IDs instead of filenames"),
        Opt::new(Id::Diff3, "", "diff3", "use a diff3 based merge"),
        Opt::new(Id::Zdiff3, "", "zdiff3", "use a zealous diff3 based merge"),
        Opt::new(Id::Ours, "", "ours", "for conflicts, use our version"),
        Opt::new(Id::Theirs, "", "theirs", "for conflicts, use their version"),
        Opt::new(Id::Union, "", "union", "for conflicts, use a union version"),
        Opt::new(Id::DiffAlgorithm, "", "diff-algorithm", "choose a diff algorithm")
            .takes("algorithm")
            .no_negation(),
        Opt::new(Id::MarkerSize, "", "marker-size", "for conflicts, use this marker size").takes("n"),
        Opt::new(Id::Quiet, "q", "quiet", "do not warn about conflicts"),
        Opt::new(Id::Label, "L", "", "set labels for file1/orig-file/file2").takes("name"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

struct Options {
    stdout: bool,
    object_id: bool,
    style: ConflictStyle,
    favor: Favor,
    marker_size: usize,
    quiet: bool,
    labels: Vec<Vec<u8>>,
    flags: u32,
}

fn config_failure(entry: &Entry, problem: Vec<u8>) -> Error {
    let mut text = problem;
    text.extend_from_slice(b"\nfatal: ");
    text.extend_from_slice(&entry.refusal());
    Error::Failed { message: text, status: 128 }
}

fn configured_style(config: &Config) -> Result<ConflictStyle> {
    let Some(entry) = config.get("merge.conflictstyle") else {
        return Ok(ConflictStyle::Merge);
    };
    let Some(value) = entry.value.as_deref() else {
        return Err(config_failure(entry, b"missing value for 'merge.conflictstyle'".to_vec()));
    };
    match ConflictStyle::parse(value) {
        Some(style) => Ok(style),
        None => {
            let mut problem = b"unknown style '".to_vec();
            problem.extend_from_slice(value);
            problem.extend_from_slice(b"' given for 'merge.conflictstyle'");
            Err(config_failure(entry, problem))
        }
    }
}

fn set_algorithm(flags: &mut u32, value: &[u8]) -> Result<()> {
    let algorithm = match value.to_ascii_lowercase().as_slice() {
        b"myers" | b"default" => 0,
        b"minimal" => xdiff::XDF_NEED_MINIMAL,
        b"patience" => return Err(Error::unsupported("--diff-algorithm=patience")),
        b"histogram" => xdiff::XDF_HISTOGRAM_DIFF,
        _ => {
            return Err(Error::Usage {
                text: b"error: option diff-algorithm accepts \"myers\", \"minimal\", \"patience\" and \"histogram\"\n"
                    .to_vec(),
                requested: false,
            });
        }
    };
    *flags = (*flags & !xdiff::XDF_DIFF_ALGORITHM_MASK) | algorithm;
    Ok(())
}

impl Options {
    fn fold(configured: ConflictStyle, parsed: &crate::options::Parsed<Id>) -> Result<Self> {
        let mut options = Self {
            stdout: false,
            object_id: false,
            style: configured,
            favor: Favor::None,
            marker_size: 0,
            quiet: false,
            labels: Vec::new(),
            flags: 0,
        };
        for event in &parsed.events {
            match event.id {
                Id::Stdout => options.stdout = !event.negated,
                Id::ObjectIds => options.object_id = !event.negated,
                Id::Diff3 => options.style = if event.negated { ConflictStyle::Merge } else { ConflictStyle::Diff3 },
                Id::Zdiff3 => {
                    options.style = if event.negated {
                        ConflictStyle::Merge
                    } else {
                        ConflictStyle::ZealousDiff3
                    }
                }
                Id::Ours => options.favor = if event.negated { Favor::None } else { Favor::Ours },
                Id::Theirs => options.favor = if event.negated { Favor::None } else { Favor::Theirs },
                Id::Union => options.favor = if event.negated { Favor::None } else { Favor::Union },
                Id::DiffAlgorithm => {
                    let value = event.value.as_ref().ok_or_else(|| SYNTAX.misuse(None))?;
                    set_algorithm(&mut options.flags, value.as_bytes())?;
                }
                Id::MarkerSize => {
                    if event.negated {
                        options.marker_size = 0;
                    } else {
                        let value = crate::options::small_integer("option `marker-size'", event.value.as_deref())?;
                        options.marker_size = if value > 0 { value as usize } else { 0 };
                    }
                }
                Id::Quiet => options.quiet = !event.negated,
                Id::Label => {
                    if options.labels.len() >= 3 {
                        return Err(Error::Usage {
                            text: b"error: too many labels on the command line\n".to_vec(),
                            requested: false,
                        });
                    }
                    let value = event.value.as_ref().ok_or_else(|| SYNTAX.misuse(None))?;
                    options.labels.push(value.as_bytes().to_vec());
                }
            }
        }
        Ok(options)
    }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let config = context.config()?;
    let style = configured_style(&config)?;
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let options = Options::fold(style, &parsed)?;
    if parsed.arguments.len() != 3 {
        return Err(SYNTAX.misuse(None));
    }
    let result = execute(context, &config, &options, &parsed.arguments);
    if !options.quiet {
        return result;
    }
    result.map_err(|error| match error {
        Error::ClosedOutput => Error::ClosedOutput,
        other => Error::Status(other.status()),
    })
}

fn prefix_filename(prefix: &[u8], argument: &[u8]) -> Vec<u8> {
    if prefix.is_empty() || argument.first() == Some(&b'/') {
        argument.to_vec()
    } else {
        let mut out = Vec::with_capacity(prefix.len() + argument.len());
        out.extend_from_slice(prefix);
        out.extend_from_slice(argument);
        out
    }
}

fn failure(quiet: bool, text: Vec<u8>, status: u8) -> Error {
    if quiet { Error::Status(status) } else { Error::Failed { message: text, status } }
}

fn path_error(quiet: bool, before: &str, path: &[u8], after: &str, error: &std::io::Error) -> Error {
    let text = message([&before as _, &path as _, &after as _, &errno_text(error) as _]);
    failure(quiet, text, 255)
}

fn read_regular(path: &[u8], quiet: bool) -> Result<Vec<u8>> {
    let file_path = Path::new(OsStr::from_bytes(path));
    std::fs::metadata(file_path)
        .map_err(|error| path_error(quiet, "Could not stat ", path, ": ", &error))?;
    let mut file = File::open(file_path)
        .map_err(|error| path_error(quiet, "Could not open ", path, ": ", &error))?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .map_err(|error| path_error(quiet, "Could not read ", path, ": ", &error))?;
    Ok(data)
}

fn check_mergeable(data: &[u8], argument: &[u8], quiet: bool) -> Result<()> {
    if data.len() > xmerge::MAX_XDIFF_SIZE || xdiff::is_binary(data) {
        let text = message([&"Cannot merge binary files: " as _, &argument as _]);
        return Err(failure(quiet, text, 255));
    }
    Ok(())
}

fn merge_bytes(
    options: &Options,
    ours: &[u8],
    orig: &[u8],
    theirs: &[u8],
    names: &[Vec<u8>; 3],
) -> xmerge::MergeResult {
    let params = MergeParams {
        flags: options.flags,
        level: Level::ZealousAlnum,
        style: options.style,
        favor: options.favor,
        marker_size: options.marker_size,
        ancestor: &names[1],
        file1: &names[0],
        file2: &names[2],
    };
    xmerge::merge(orig, ours, theirs, &params)
}

fn exit_status(conflicts: usize) -> u8 {
    if conflicts > 127 { 127 } else { conflicts as u8 }
}

fn execute(
    context: &mut Context<'_>,
    config: &Config,
    options: &Options,
    arguments: &[OsString],
) -> Result<u8> {
    let raw: [Vec<u8>; 3] = [
        arguments[0].as_bytes().to_vec(),
        arguments[1].as_bytes().to_vec(),
        arguments[2].as_bytes().to_vec(),
    ];
    let names: [Vec<u8>; 3] = [
        options.labels.first().cloned().unwrap_or_else(|| raw[0].clone()),
        options.labels.get(1).cloned().unwrap_or_else(|| raw[1].clone()),
        options.labels.get(2).cloned().unwrap_or_else(|| raw[2].clone()),
    ];
    let repository = match context.repository_if_any()? {
        Some(repository) => Some(repository),
        None if options.object_id => Some(context.repository()?),
        None => None,
    };
    let prefix = match &repository {
        Some(repository) => context.follow_setup(repository)?.as_bytes().to_vec(),
        None => Vec::new(),
    };
    if options.object_id {
        let Some(repository) = repository else {
            return Err(Error::fatal("not a git repository"));
        };
        execute_objects(context, config, options, &repository, &raw, &names)
    } else {
        execute_files(context, options, &prefix, &raw, &names)
    }
}

fn execute_files(
    context: &mut Context<'_>,
    options: &Options,
    prefix: &[u8],
    raw: &[Vec<u8>; 3],
    names: &[Vec<u8>; 3],
) -> Result<u8> {
    let paths: [Vec<u8>; 3] = [
        prefix_filename(prefix, &raw[0]),
        prefix_filename(prefix, &raw[1]),
        prefix_filename(prefix, &raw[2]),
    ];
    let mut contents: [Vec<u8>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for index in 0..3 {
        contents[index] = read_regular(&paths[index], options.quiet)?;
        check_mergeable(&contents[index], &raw[index], options.quiet)?;
    }
    let merged = merge_bytes(options, &contents[0], &contents[1], &contents[2], names);
    if options.stdout {
        context.write(&merged.data)?;
    } else {
        let target = Path::new(OsStr::from_bytes(&paths[0]));
        let mut lock = Lock::try_acquire(target, LockOptions::default())
            .map_err(|error| path_error(options.quiet, "Could not open ", &raw[0], " for writing: ", &error))?;
        lock.write_all(&merged.data)
            .map_err(|error| path_error(options.quiet, "Could not write to ", &raw[0], ": ", &error))?;
        lock.commit()
            .map_err(|error| path_error(options.quiet, "Could not close ", &raw[0], ": ", &error))?;
    }
    Ok(exit_status(merged.conflicts))
}

fn execute_objects(
    context: &mut Context<'_>,
    config: &Config,
    options: &Options,
    repository: &Repository,
    raw: &[Vec<u8>; 3],
    names: &[Vec<u8>; 3],
) -> Result<u8> {
    let directory = context.directory()?.to_owned();
    let empty_blob = object::hash_object(repository.format.hash, ObjectKind::Blob, b"")?;
    let Context { environment, out, .. } = context;
    let environment: &Environment = environment;
    let sink: &mut dyn Write = &mut **out;
    let refs = Refs::open(repository)?;
    let odb = Odb::open(repository, environment, &directory, &refs)?;
    let resolver = ObjectNames::new(repository, environment, &directory, &refs, &odb);
    let mut contents: [Vec<u8>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for index in 0..3 {
        let oid = match resolver.resolve(&raw[index], &NameOptions { any_hash: true, ..Default::default() })? {
            Answer::Found(named) => named.oid,
            _ => {
                let text = message([&"object '" as _, &raw[index] as _, &"' does not exist" as _]);
                return Err(failure(options.quiet, text, 255));
            }
        };
        if oid != empty_blob {
            let object = match odb.read(&oid) {
                Ok(Some(object)) if object.kind == ObjectKind::Blob => object,
                _ => {
                    let text = message([&"unable to read blob object " as _, &oid.to_string() as _]);
                    return if options.quiet { Err(Error::Status(128)) } else { Err(Error::Fatal(text)) };
                }
            };
            contents[index] = object.data;
        }
        check_mergeable(&contents[index], &raw[index], options.quiet)?;
    }
    let merged = merge_bytes(options, &contents[0], &contents[1], &contents[2], names);
    if options.stdout {
        sink.write_all(&merged.data).map_err(|error| write_error(&error))?;
    } else {
        let oid = if merged.data.is_empty() {
            empty_blob
        } else {
            let writer = loose::Writer::open(&odb, config, environment)?;
            writer.write(ObjectKind::Blob, &merged.data, || {
                failure(options.quiet, b"Could not write object file".to_vec(), 255)
            })?
        };
        sink.write_all(format!("{oid}\n").as_bytes()).map_err(|error| write_error(&error))?;
    }
    Ok(exit_status(merged.conflicts))
}

