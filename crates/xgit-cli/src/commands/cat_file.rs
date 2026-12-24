//! `git cat-file`: inspect objects, resolve names and paths, and batch queries.
//!
//! Adapted from upstream Git `builtin/cat-file.c`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, BufReader, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use xgit_core::config::{Config, RepositoryFiles};
use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::mailmap::Mailmap;
use xgit_core::object::ObjectKind;
use xgit_core::oid::{HashKind, Oid};
use xgit_core::pack::revision::{LoadedObject, RepoInfo, ResolveOutcome, Resolved, Resolver};
use xgit_core::pack::store::{FailureKind, ReadFailure};
use xgit_core::pack::tree;
use xgit_core::repository::{Format, RefFormat, Repository};
use xgit_core::{Error, Result};

use crate::context::{Context, write_error};
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Exists,
    Pretty,
    Type,
    Size,
    AllowUnknownType,
    UseMailmap,
    Batch,
    BatchCheck,
    InputNul,
    BothNul,
    BatchCommand,
    BatchAllObjects,
    Buffer,
    FollowSymlinks,
    Unordered,
    Textconv,
    Filters,
    Path,
    Filter,
}

const USAGE: &str = "\
usage: git cat-file <type> <object>
   or: git cat-file (-e | -p | -t | -s) <object>
   or: git cat-file (--textconv | --filters)
                  [<rev>:<path|tree-ish> | --path=<path|tree-ish> <rev>]
   or: git cat-file (--batch | --batch-check | --batch-command) [--batch-all-objects]
                  [--buffer] [--follow-symlinks] [--unordered]
                  [--textconv | --filters] [-Z]
";

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git cat-file <type> <object>",
        "git cat-file (-e | -p | -t | -s) <object>",
        "git cat-file (--textconv | --filters)\n\
         \x20            [<rev>:<path|tree-ish> | --path=<path|tree-ish> <rev>]",
        "git cat-file (--batch | --batch-check | --batch-command) [--batch-all-objects]\n\
         \x20            [--buffer] [--follow-symlinks] [--unordered]\n\
         \x20            [--textconv | --filters] [-Z]",
    ],
    options: &[
        Opt::new(Id::Exists, "e", "", "check if <object> exists").mode(),
        Opt::new(Id::Pretty, "p", "", "pretty-print <object> content").mode(),
        Opt::new(Id::Type, "t", "", "show object type (one of 'blob', 'tree', 'commit', 'tag', ...)").mode(),
        Opt::new(Id::Size, "s", "", "show object size").mode(),
        Opt::new(Id::AllowUnknownType, "", "allow-unknown-type", "historical option -- no-op").hidden(),
        Opt::new(Id::UseMailmap, "", "use-mailmap", "use mail map file"),
        Opt::new(Id::UseMailmap, "", "mailmap", "use mail map file"),
        Opt::new(Id::Batch, "", "batch", "show full <object> or <rev> contents").may_take("format").no_negation(),
        Opt::new(Id::BatchCheck, "", "batch-check", "like --batch, but don't emit <contents>")
            .may_take("format")
            .no_negation(),
        Opt::new(Id::InputNul, "z", "", "stdin is NUL-terminated").hidden(),
        Opt::new(Id::BothNul, "Z", "", "stdin and stdout is NUL-terminated"),
        Opt::new(Id::BatchCommand, "", "batch-command", "read commands from stdin")
            .may_take("format")
            .no_negation(),
        Opt::new(Id::BatchAllObjects, "", "batch-all-objects", "with --batch[-check]: ignores stdin, batches all known objects")
            .mode(),
        Opt::new(Id::Buffer, "", "buffer", "buffer --batch output"),
        Opt::new(Id::FollowSymlinks, "", "follow-symlinks", "follow in-tree symlinks"),
        Opt::new(Id::Unordered, "", "unordered", "do not order objects before emitting them"),
        Opt::new(Id::Textconv, "", "textconv", "run textconv on object's content").mode(),
        Opt::new(Id::Filters, "", "filters", "run filters on object's content").mode(),
        Opt::new(Id::Path, "", "path", "use a <path> for (--textconv | --filters); Not with 'batch'").takes("blob|tree"),
        Opt::new(Id::Filter, "", "filter", "object filtering").takes("args"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObjectFilter {
    Disabled,
    BlobNone,
    BlobLimit(u64),
    ObjectType(ObjectKind),
}

impl ObjectFilter {
    fn excluded(self, kind: ObjectKind, size: u64) -> bool {
        match self {
            Self::Disabled => false,
            Self::BlobNone => kind == ObjectKind::Blob,
            Self::BlobLimit(limit) => kind == ObjectKind::Blob && size >= limit,
            Self::ObjectType(expected) => kind != expected,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BatchKind {
    Contents,
    Info,
    Command,
}

#[derive(Clone)]
struct BatchOptions {
    kind: BatchKind,
    format: Option<Vec<u8>>,
    all_objects: bool,
    buffer_output: bool,
    follow_symlinks: bool,
    unordered: bool,
    input_delim: u8,
    output_delim: u8,
    filter: ObjectFilter,
    split_whitespace: bool,
}

struct MailState {
    enabled: bool,
    map: Mailmap,
    path: Option<PathBuf>,
}

fn usage_error(text: impl Into<Vec<u8>>) -> Error {
    let mut out = b"fatal: ".to_vec();
    out.extend(text.into());
    out.push(b'\n');
    out.extend_from_slice(USAGE.as_bytes());
    Error::Usage { text: out, requested: false }
}

fn usage_line(text: impl Into<Vec<u8>>) -> Error {
    let mut out = b"usage: ".to_vec();
    out.extend(text.into());
    out.push(b'\n');
    Error::Usage { text: out, requested: false }
}

fn fatal_bytes(parts: &[&[u8]]) -> Error {
    let mut out = Vec::new();
    for part in parts {
        out.extend_from_slice(part);
    }
    Error::Fatal(out)
}

fn print_diagnostics(failure: &ReadFailure) {
    let mut stderr = io::stderr().lock();
    for line in &failure.messages {
        let _ = stderr.write_all(b"error: ");
        let _ = stderr.write_all(line);
        let _ = stderr.write_all(b"\n");
    }
}

fn failure_error(failure: ReadFailure, missing_message: Vec<u8>) -> Error {
    if failure.kind == FailureKind::InvalidType {
        return Error::fatal("invalid object type");
    }
    print_diagnostics(&failure);
    Error::Fatal(missing_message)
}

fn load_failure_message(obj_name: &OsStr) -> Vec<u8> {
    message([&"Not a valid object name " as _, &obj_name as _])
}

fn open_repository_with_compat(context: &Context<'_>) -> Result<(Repository, Option<HashKind>)> {
    match context.repository() {
        Ok(repository) => {
            let compat = compat_from_config(&repository.config)?;
            Ok((repository, compat))
        }
        Err(Error::Unsupported(what)) if what == b"repository extension compatobjectformat" => {
            let (git_dir, common_dir, work_tree) = discover_compat_repository(context)?;
            let files = RepositoryFiles { git_dir: &git_dir, common_dir: &common_dir, worktree_config: false };
            let config = Config::load(&context.environment, Some(files))?;
            let hash = match config.get("extensions.objectformat") {
                Some(entry) => {
                    let value = entry.string()?;
                    HashKind::from_name(value).ok_or_else(|| {
                        Error::fatal(message([&"invalid value for 'extensions.objectformat': '" as _, &value as _, &"'" as _]))
                    })?
                }
                None => HashKind::Sha1,
            };
            let compat = compat_from_config(&config)?;
            let format = Format {
                version: 1,
                hash,
                refs: RefFormat::Files,
                worktree_config: false,
                precious_objects: false,
                partial_clone: None,
                relative_worktrees: false,
            };
            Ok((Repository { git_dir, common_dir, work_tree, format, config }, compat))
        }
        Err(error) => Err(error),
    }
}

fn compat_from_config(config: &Config) -> Result<Option<HashKind>> {
    let Some(entry) = config.get("extensions.compatobjectformat") else { return Ok(None) };
    let value = entry.string()?;
    let kind = HashKind::from_name(value).ok_or_else(|| {
        Error::fatal(message([
            &"invalid value for 'extensions.compatobjectformat': '" as _,
            &value as _,
            &"'" as _,
        ]))
    })?;
    Ok(Some(kind))
}

fn discover_compat_repository(context: &Context<'_>) -> Result<(PathBuf, PathBuf, Option<PathBuf>)> {
    let cwd = context.directory.clone();
    let mut work_tree = None;
    let git_dir = if let Some(named) = context.environment.get("GIT_DIR") {
        let path = PathBuf::from(named);
        let path = if path.is_absolute() { path } else { cwd.join(path) };
        let dir = resolve_gitfile(&path).unwrap_or(path);
        if let Some(tree) = context.environment.get("GIT_WORK_TREE") {
            let tree = PathBuf::from(tree);
            work_tree = Some(if tree.is_absolute() { tree } else { cwd.join(tree) });
        } else {
            work_tree = Some(cwd.clone());
        }
        dir
    } else {
        let mut found = None;
        for candidate in cwd.ancestors() {
            let dot = candidate.join(".git");
            if dot.is_dir() {
                found = Some(dot);
                work_tree = Some(candidate.to_owned());
                break;
            }
            if dot.is_file()
                && let Some(target) = resolve_gitfile(&dot)
            {
                found = Some(target);
                work_tree = Some(candidate.to_owned());
                break;
            }
            if candidate.join("HEAD").is_file() && candidate.join("objects").is_dir() {
                found = Some(candidate.to_owned());
                work_tree = None;
                break;
            }
        }
        let Some(dir) = found else {
            return Err(Error::fatal("not a git repository (or any of the parent directories): .git"));
        };
        dir
    };
    let git_dir = fs::canonicalize(&git_dir).unwrap_or(git_dir);
    let common_dir = if let Some(common) = context.environment.get("GIT_COMMON_DIR") {
        let path = PathBuf::from(common);
        let path = if path.is_absolute() { path } else { cwd.join(path) };
        fs::canonicalize(&path).unwrap_or(path)
    } else if let Ok(text) = fs::read(git_dir.join("commondir")) {
        let relative = OsStr::from_bytes(trim_newlines(&text));
        let path = git_dir.join(relative);
        fs::canonicalize(&path).unwrap_or(path)
    } else {
        git_dir.clone()
    };
    let work_tree = work_tree.map(|tree| fs::canonicalize(&tree).unwrap_or(tree));
    Ok((git_dir, common_dir, work_tree))
}

fn resolve_gitfile(path: &Path) -> Option<PathBuf> {
    let metadata = fs::metadata(path).ok()?;
    if metadata.is_dir() {
        return Some(path.to_owned());
    }
    let data = fs::read(path).ok()?;
    let target = data.strip_prefix(b"gitdir: ")?;
    let target = OsStr::from_bytes(trim_newlines(target));
    let target_path = PathBuf::from(target);
    let joined = path.with_file_name("").join(target_path);
    Some(fs::canonicalize(&joined).unwrap_or(joined))
}

fn trim_newlines(text: &[u8]) -> &[u8] {
    let end = text.iter().rposition(|byte| !matches!(byte, b'\n' | b'\r')).map_or(0, |last| last + 1);
    &text[..end]
}

fn build_env_alternates(environment: &Environment, cwd: &Path) -> Vec<PathBuf> {
    let Some(list) = environment.get("GIT_ALTERNATE_OBJECT_DIRECTORIES") else { return Vec::new() };
    let mut out = Vec::new();
    for part in list.as_bytes().split(|&byte| byte == b':') {
        if part.is_empty() {
            continue;
        }
        let path = PathBuf::from(OsStr::from_bytes(part));
        out.push(if path.is_absolute() { path } else { cwd.join(path) });
    }
    out
}

fn make_resolver(context: &Context<'_>, repository: &Repository, compat: Option<HashKind>) -> Result<Resolver> {
    let cwd = context.directory.clone();
    let primary_objects = match context.environment.get("GIT_OBJECT_DIRECTORY") {
        Some(path) => {
            let path = PathBuf::from(path);
            if path.is_absolute() { path } else { cwd.join(path) }
        }
        None => repository.common_dir.join("objects"),
    };
    let env_alternates = build_env_alternates(&context.environment, &cwd);
    let index_file = match context.environment.get("GIT_INDEX_FILE") {
        Some(path) => {
            let path = PathBuf::from(path);
            if path.is_absolute() { path } else { cwd.join(path) }
        }
        None => repository.git_dir.join("index"),
    };
    let replace_enabled = !context.environment.flag("GIT_NO_REPLACE_OBJECTS", false)?;
    let info = RepoInfo {
        git_dir: repository.git_dir.clone(),
        common_dir: repository.common_dir.clone(),
        work_tree: repository.work_tree.clone(),
        hash: repository.format.hash,
        compat,
        primary_objects,
        env_alternates,
        index_file,
        replace_enabled,
        cwd,
    };
    Ok(Resolver::new(info))
}

fn mailmap_path(context: &Context<'_>, repository: &Repository) -> Option<PathBuf> {
    if let Some(entry) = repository.config.get("mailmap.file")
        && let Ok(path) = entry.path(&context.environment)
    {
        return Some(path);
    }
    repository.work_tree.as_ref().map(|root| root.join(".mailmap"))
}

fn load_mail_state(context: &Context<'_>, repository: &Repository, enabled: bool) -> Result<MailState> {
    let path = mailmap_path(context, repository);
    let map = match (&path, enabled) {
        (Some(path), true) => Mailmap::load(path)?,
        _ => Mailmap::default(),
    };
    Ok(MailState { enabled, map, path })
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut opt: Option<char> = None;
    let mut batch_kind: Option<BatchKind> = None;
    let mut batch_format: Option<Vec<u8>> = None;
    let mut all_objects = false;
    let mut buffer_opt: Option<bool> = None;
    let mut follow_symlinks = false;
    let mut unordered = false;
    let mut input_nul = false;
    let mut nul_both = false;
    let mut force_path: Option<Vec<u8>> = None;
    let mut use_mailmap = false;
    let mut filter = ObjectFilter::Disabled;
    let mut unsupported_filter: Option<&'static str> = None;

    for event in &parsed.events {
        match event.id {
            Id::Exists => opt = Some('e'),
            Id::Pretty => opt = Some('p'),
            Id::Type => opt = Some('t'),
            Id::Size => opt = Some('s'),
            Id::AllowUnknownType => {}
            Id::UseMailmap => use_mailmap = !event.negated,
            Id::Batch | Id::BatchCheck | Id::BatchCommand => {
                if batch_kind.is_some() {
                    return Err(Error::Usage {
                        text: b"error: only one batch option may be specified\n".to_vec(),
                        requested: false,
                    });
                }
                let kind = match event.id {
                    Id::Batch => BatchKind::Contents,
                    Id::BatchCheck => BatchKind::Info,
                    Id::BatchCommand => BatchKind::Command,
                    _ => BatchKind::Info,
                };
                batch_kind = Some(kind);
                batch_format = event.value.as_ref().map(|value| value.as_bytes().to_vec());
            }
            Id::InputNul => input_nul = !event.negated,
            Id::BothNul => nul_both = !event.negated,
            Id::BatchAllObjects => {
                all_objects = true;
                opt = Some('b');
            }
            Id::Buffer => buffer_opt = Some(!event.negated),
            Id::FollowSymlinks => follow_symlinks = !event.negated,
            Id::Unordered => unordered = !event.negated,
            Id::Textconv => opt = Some('c'),
            Id::Filters => opt = Some('w'),
            Id::Path => {
                force_path = if event.negated {
                    None
                } else {
                    Some(event.value.as_ref().map_or_else(Vec::new, |value| value.as_bytes().to_vec()))
                };
            }
            Id::Filter => {
                if event.negated {
                    filter = ObjectFilter::Disabled;
                    unsupported_filter = None;
                } else if let Some(value) = &event.value {
                    match parse_filter_spec(value.as_bytes())? {
                        FilterOutcome::Supported(choice) => filter = choice,
                        FilterOutcome::Unsupported(name) => unsupported_filter = Some(name),
                    }
                }
            }
        }
    }

    if let Some(name) = unsupported_filter {
        return Err(usage_line(format!("objects filter not supported: '{name}'")));
    }
    let batch_enabled = batch_kind.is_some();
    if filter != ObjectFilter::Disabled && !batch_enabled {
        return Err(usage_line("objects filter only supported in batch mode"));
    }
    let opt_cw = matches!(opt, Some('c' | 'w'));
    let opt_epts = matches!(opt, Some('e' | 'p' | 't' | 's'));
    if force_path.is_some() && !opt_cw {
        return Err(usage_error("'--path=<path|tree-ish>' needs '--filters' or '--textconv'"));
    }
    if !batch_enabled {
        if follow_symlinks {
            return Err(usage_error("'--follow-symlinks' requires a batch mode"));
        }
        if buffer_opt.is_some() {
            return Err(usage_error("'--buffer' requires a batch mode"));
        }
        if all_objects {
            return Err(usage_error("'--batch-all-objects' requires a batch mode"));
        }
        if input_nul {
            return Err(usage_error("'-z' requires a batch mode"));
        }
        if nul_both {
            return Err(usage_error("'-Z' requires a batch mode"));
        }
    }

    let mut input_delim = b'\n';
    let mut output_delim = b'\n';
    if input_nul {
        input_delim = b'\0';
    }
    if nul_both {
        input_delim = b'\0';
        output_delim = b'\0';
    }
    let buffer_output = buffer_opt.unwrap_or(all_objects);

    if batch_enabled {
        if !opt_cw
            && let Some(character) = opt
            && character != 'b'
        {
            return Err(usage_error(format!("'-{character}' is incompatible with batch mode")));
        }
        if !parsed.arguments.is_empty() {
            return Err(usage_error("batch modes take no arguments"));
        }
        let (repository, compat) = open_repository_with_compat(context)?;
        let resolver = make_resolver(context, &repository, compat)?;
        let mail = load_mail_state(context, &repository, use_mailmap)?;
        let kind = batch_kind.unwrap_or(BatchKind::Info);
        let format = batch_format.map(|format| {
            if format == b"%(objectname) %(objecttype) %(objectsize)" { None } else { Some(format) }
        });
        let format = match format {
            Some(Some(format)) => Some(format),
            _ => None,
        };
        let split_whitespace = format.as_ref().is_some_and(|format| contains_bytes(format, b"%(rest)"));
        let options = BatchOptions {
            kind,
            format,
            all_objects,
            buffer_output,
            follow_symlinks,
            unordered,
            input_delim,
            output_delim,
            filter,
            split_whitespace,
        };
        if opt_cw {
            return Err(Error::unsupported(if opt == Some('c') { "--textconv" } else { "--filters" }));
        }
        return run_batch(context, &resolver, &options, mail);
    }

    // Standalone validation happens before opening the repository, matching usage errors.
    let (mode, exp_type, obj_name): (Option<char>, Option<OsString>, OsString) = if let Some(character) = opt {
        if matches!(character, 'c' | 'w') {
            if parsed.arguments.is_empty() {
                return Err(usage_error(format!(
                    "<rev> required with '{}'",
                    if character == 'c' { "--textconv" } else { "--filters" }
                )));
            }
            if parsed.arguments.len() != 1 {
                return Err(usage_error("too many arguments"));
            }
            return Err(Error::unsupported(if character == 'c' { "--textconv" } else { "--filters" }));
        }
        if parsed.arguments.is_empty() {
            return Err(usage_error(format!("<object> required with '-{character}'")));
        }
        if parsed.arguments.len() != 1 {
            return Err(usage_error("too many arguments"));
        }
        (Some(character), None, parsed.arguments[0].clone())
    } else if parsed.arguments.is_empty() {
        return Err(Error::Usage { text: USAGE.as_bytes().to_vec(), requested: false });
    } else {
        if parsed.arguments.len() != 2 {
            return Err(usage_error(format!(
                "only two arguments allowed in <type> <object> mode, not {}",
                parsed.arguments.len()
            )));
        }
        (None, Some(parsed.arguments[0].clone()), parsed.arguments[1].clone())
    };
    let _ = opt_epts;

    let (repository, compat) = open_repository_with_compat(context)?;
    let resolver = make_resolver(context, &repository, compat)?;
    let mail = load_mail_state(context, &repository, use_mailmap)?;
    let resolved = match resolver.resolve(obj_name.as_bytes(), false) {
        ResolveOutcome::Found(resolved) => resolved,
        _ => return Err(Error::fatal(load_failure_message(&obj_name))),
    };
    match mode {
        Some('e') => {
            if resolver.exists(&resolved) {
                Ok(0)
            } else {
                Err(Error::Status(1))
            }
        }
        Some('t') => match resolver.load(&resolved, true) {
            Ok(loaded) => {
                let mut line = loaded.kind.name().as_bytes().to_vec();
                line.push(b'\n');
                context.write(&line)?;
                Ok(0)
            }
            Err(failure) => Err(failure_error(failure, b"git cat-file: could not get object info".to_vec())),
        },
        Some('s') => match resolver.load(&resolved, true) {
            Ok(mut loaded) => {
                if mail.enabled && matches!(loaded.kind, ObjectKind::Commit | ObjectKind::Tag) {
                    loaded.data = mail.map.apply(&loaded.data);
                }
                let mut line = loaded.data.len().to_string().into_bytes();
                line.push(b'\n');
                context.write(&line)?;
                Ok(0)
            }
            Err(failure) => Err(failure_error(failure, b"git cat-file: could not get object info".to_vec())),
        },
        Some('p') => {
            let loaded = match resolver.load(&resolved, true) {
                Ok(loaded) => loaded,
                Err(failure) => return Err(failure_error(failure, load_failure_message(&obj_name))),
            };
            if loaded.kind == ObjectKind::Tree {
                let entries = tree::parse_with(&loaded.data, resolved.display.kind())
                    .map_err(|detail| failure_error(ReadFailure::corrupt(vec![detail]), load_failure_message(&obj_name)))?;
                let mut out = Vec::new();
                for entry in &entries {
                    tree::append_pretty(&mut out, entry.mode, &entry.oid, &entry.name);
                }
                context.write(&out)?;
            } else if loaded.kind == ObjectKind::Blob {
                context.write(&loaded.data)?;
            } else {
                let data = if mail.enabled { mail.map.apply(&loaded.data) } else { loaded.data };
                context.write(&data)?;
            }
            Ok(0)
        }
        None => {
            let type_name = exp_type.unwrap_or_default();
            let bytes = type_name.as_bytes();
            let expected = ObjectKind::from_name(bytes).ok_or_else(|| {
                Error::Fatal(message([&"invalid object type \"" as _, &bytes as _, &"\"" as _]))
            })?;
            match resolver.peel_to_type(&resolved, expected) {
                Ok(loaded) => {
                    let data = if mail.enabled && matches!(loaded.kind, ObjectKind::Commit | ObjectKind::Tag) {
                        mail.map.apply(&loaded.data)
                    } else {
                        loaded.data
                    };
                    context.write(&data)?;
                    Ok(0)
                }
                Err(failure) => {
                    let fatal = message([&"git cat-file " as _, &obj_name.as_os_str() as _, &": bad file" as _]);
                    Err(failure_error(failure, fatal))
                }
            }
        }
        Some(_) => Ok(0),
    }
}

enum FilterOutcome {
    Supported(ObjectFilter),
    Unsupported(&'static str),
}

fn parse_filter_spec(arg: &[u8]) -> Result<FilterOutcome> {
    if arg == b"auto" {
        return Err(Error::fatal("'auto' filter not supported by this command"));
    }
    if arg == b"blob:none" {
        return Ok(FilterOutcome::Supported(ObjectFilter::BlobNone));
    }
    if let Some(rest) = arg.strip_prefix(b"blob:limit=") {
        if let Some(limit) = parse_unsigned(rest) {
            return Ok(FilterOutcome::Supported(ObjectFilter::BlobLimit(limit)));
        }
    } else if let Some(rest) = arg.strip_prefix(b"tree:") {
        if parse_unsigned(rest).is_none() {
            return Err(Error::fatal("expected 'tree:<depth>'"));
        }
        return Ok(FilterOutcome::Unsupported("tree"));
    } else if arg.starts_with(b"sparse:oid=") {
        return Ok(FilterOutcome::Unsupported("sparse:oid"));
    } else if arg.starts_with(b"sparse:path=") {
        return Err(Error::fatal("sparse:path filters support has been dropped"));
    } else if let Some(rest) = arg.strip_prefix(b"object:type=") {
        let Some(kind) = ObjectKind::from_name(rest) else {
            return Err(fatal_bytes(&[b"'", rest, b"' for 'object:type=<type>' is not a valid object type"]));
        };
        return Ok(FilterOutcome::Supported(ObjectFilter::ObjectType(kind)));
    } else if arg.starts_with(b"combine:") {
        return Ok(FilterOutcome::Unsupported("combine"));
    }
    Err(fatal_bytes(&[b"invalid filter-spec '", arg, b"'"]))
}

fn parse_unsigned(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let (digits, multiplier) = match bytes.last()? {
        b'k' | b'K' => (&bytes[..bytes.len() - 1], 1024u64),
        b'm' | b'M' => (&bytes[..bytes.len() - 1], 1024 * 1024),
        b'g' | b'G' => (&bytes[..bytes.len() - 1], 1024 * 1024 * 1024),
        _ => (bytes, 1),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut value = 0u64;
    for &digit in digits {
        value = value.checked_mul(10)?.checked_add(u64::from(digit - b'0'))?;
    }
    value.checked_mul(multiplier)
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|window| window == needle)
}

fn run_batch(
    context: &mut Context<'_>,
    resolver: &Resolver,
    options: &BatchOptions,
    mut mail: MailState,
) -> Result<u8> {
    let _ = options.unordered;
    if options.all_objects {
        let mut locations = resolver.store.enumerate();
        locations.sort_by(|a, b| a.oid.as_raw().cmp(b.oid.as_raw()));
        for location in &locations {
            let raw = match resolver.store.read_location(location) {
                Ok(raw) => raw,
                Err(failure) => {
                    if failure.kind == FailureKind::InvalidType {
                        return Err(Error::fatal("invalid object type"));
                    }
                    print_diagnostics(&failure);
                    continue;
                }
            };
            let resolved = Resolved { display: location.oid, storage: location.oid, compat: false, mode: None };
            let delta_base = if raw.delta_base.is_null() { Oid::null(resolver.info.hash) } else { raw.delta_base };
            let loaded = LoadedObject {
                resolved,
                kind: raw.kind,
                data: raw.data,
                disk_size: raw.disk_size,
                delta_base,
            };
            if options.filter.excluded(loaded.kind, loaded.data.len() as u64) {
                continue;
            }
            emit_loaded(context, options, &loaded, None, None, options.kind == BatchKind::Contents, &mut mail)?;
        }
        return Ok(0);
    }

    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    match options.kind {
        BatchKind::Command => {
            let mut queue: Vec<(BatchKind, Vec<u8>)> = Vec::new();
            let no_flush_on_exit =
                context.environment.flag("GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT", false)?;
            while let Some(record) = read_record(&mut reader, options.input_delim)? {
                let parsed = parse_batch_command(&record)?;
                match parsed {
                    BatchCommand::Flush => {
                        if !options.buffer_output {
                            return Err(Error::fatal("flush is only for --buffer mode"));
                        }
                        dispatch_queue(context, resolver, options, &mut mail, &mut queue)?;
                    }
                    BatchCommand::Contents(line) => {
                        if options.buffer_output {
                            queue.push((BatchKind::Contents, line));
                        } else {
                            batch_one_object(context, resolver, options, &mut mail, &line, None, BatchKind::Contents)?;
                            flush_unbuffered(context, options)?;
                        }
                    }
                    BatchCommand::Info(line) => {
                        if options.buffer_output {
                            queue.push((BatchKind::Info, line));
                        } else {
                            batch_one_object(context, resolver, options, &mut mail, &line, None, BatchKind::Info)?;
                            flush_unbuffered(context, options)?;
                        }
                    }
                    BatchCommand::Mailmap(value) => {
                        let map = match (value, &mail.path) {
                            (Some(true), Some(path)) => Mailmap::load(path)?,
                            _ => Mailmap::default(),
                        };
                        mail.enabled = value.unwrap_or(false);
                        mail.map = map;
                    }
                }
            }
            if options.buffer_output && !no_flush_on_exit {
                dispatch_queue(context, resolver, options, &mut mail, &mut queue)?;
            }
            Ok(0)
        }
        BatchKind::Contents | BatchKind::Info => {
            let contents = options.kind == BatchKind::Contents;
            while let Some(record) = read_record(&mut reader, options.input_delim)? {
                let (name, rest): (&[u8], Option<&[u8]>) = if options.split_whitespace {
                    match record.iter().position(|&byte| byte == b' ' || byte == b'\t') {
                        Some(at) => {
                            let mut rest_at = at;
                            while rest_at < record.len() && matches!(record[rest_at], b' ' | b'\t') {
                                rest_at += 1;
                            }
                            (&record[..at], Some(&record[rest_at..]))
                        }
                        None => (&record[..], None),
                    }
                } else {
                    (&record[..], None)
                };
                batch_one_object(context, resolver, options, &mut mail, name, rest, if contents {
                    BatchKind::Contents
                } else {
                    BatchKind::Info
                })?;
                flush_unbuffered(context, options)?;
            }
            Ok(0)
        }
    }
}

enum BatchCommand {
    Contents(Vec<u8>),
    Info(Vec<u8>),
    Flush,
    Mailmap(Option<bool>),
}

fn parse_batch_command(record: &[u8]) -> Result<BatchCommand> {
    if record.is_empty() {
        return Err(Error::fatal("empty command in input"));
    }
    if record[0].is_ascii_whitespace() {
        return Err(fatal_bytes(&[b"whitespace before command: '", record, b"'"]));
    }
    let names: [&str; 5] = ["contents", "flush", "info", "mailmap", "remote-object-info"];
    let mut found = None;
    for name in names {
        if let Some(tail) = record.strip_prefix(name.as_bytes()) {
            found = Some((name, tail));
            break;
        }
    }
    let Some((name, tail)) = found else {
        return Err(fatal_bytes(&[b"unknown command: '", record, b"'"]));
    };
    let takes_args = name != "flush";
    if takes_args {
        if tail.first() != Some(&b' ') {
            return Err(fatal_bytes(&[name.as_bytes(), b" requires arguments"]));
        }
        let argument = &tail[1..];
        match name {
            "contents" => return Ok(BatchCommand::Contents(argument.to_vec())),
            "info" => return Ok(BatchCommand::Info(argument.to_vec())),
            "mailmap" => {
                let Some(value) = xgit_core::config::parse_bool(argument) else {
                    return Err(fatal_bytes(&[b"mailmap: invalid boolean '", argument, b"'"]));
                };
                return Ok(BatchCommand::Mailmap(Some(value)));
            }
            "remote-object-info" => return Err(Error::unsupported("remote-object-info")),
            _ => {}
        }
    } else {
        if !tail.is_empty() {
            return Err(Error::fatal("flush takes no arguments"));
        }
        return Ok(BatchCommand::Flush);
    }
    Err(Error::fatal("unknown command"))
}

fn dispatch_queue(
    context: &mut Context<'_>,
    resolver: &Resolver,
    options: &BatchOptions,
    mail: &mut MailState,
    queue: &mut Vec<(BatchKind, Vec<u8>)>,
) -> Result<()> {
    for (kind, line) in queue.drain(..) {
        batch_one_object(context, resolver, options, mail, &line, None, kind)?;
    }
    context
        .out
        .flush()
        .map_err(|error| write_error(&error))
}

fn flush_unbuffered(context: &mut Context<'_>, options: &BatchOptions) -> Result<()> {
    if !options.buffer_output {
        context.out.flush().map_err(|error| write_error(&error))?;
    }
    Ok(())
}

fn read_record(reader: &mut impl BufRead, delimiter: u8) -> Result<Option<Vec<u8>>> {
    let mut record = Vec::new();
    let read = reader
        .read_until(delimiter, &mut record)
        .map_err(|error| Error::fatal(format!("read error from stdin: {error}")))?;
    if read == 0 {
        return Ok(None);
    }
    if record.last() == Some(&delimiter) {
        record.pop();
    }
    if delimiter == b'\n' && record.last() == Some(&b'\r') {
        record.pop();
    }
    Ok(Some(record))
}

fn batch_one_object(
    context: &mut Context<'_>,
    resolver: &Resolver,
    options: &BatchOptions,
    mail: &mut MailState,
    obj_name: &[u8],
    rest: Option<&[u8]>,
    contents: BatchKind,
) -> Result<()> {
    let outcome = resolver.resolve(obj_name, options.follow_symlinks);
    match outcome {
        ResolveOutcome::Found(resolved) => {
            let loaded = match resolver.load(&resolved, !options.all_objects) {
                Ok(loaded) => loaded,
                Err(failure) => {
                    if failure.kind == FailureKind::InvalidType {
                        return Err(Error::fatal("invalid object type"));
                    }
                    print_diagnostics(&failure);
                    if resolved.mode.is_some_and(tree::is_gitlink) {
                        return report_status(context, options, &resolved.display.to_string().into_bytes(), b"submodule");
                    }
                    return report_status(context, options, obj_name, b"missing");
                }
            };
            if options.filter.excluded(loaded.kind, loaded.data.len() as u64) {
                if !options.all_objects {
                    report_status(context, options, obj_name, b"excluded")?;
                }
                return Ok(());
            }
            emit_loaded(context, options, &loaded, Some(obj_name), rest, contents == BatchKind::Contents, mail)
        }
        ResolveOutcome::Missing => report_status(context, options, obj_name, b"missing"),
        ResolveOutcome::Ambiguous => report_status(context, options, obj_name, b"ambiguous"),
        ResolveOutcome::Dangling => report_length_status(context, options, b"dangling", obj_name, obj_name),
        ResolveOutcome::Loop => report_length_status(context, options, b"loop", obj_name, obj_name),
        ResolveOutcome::NotDir => report_length_status(context, options, b"notdir", obj_name, obj_name),
        ResolveOutcome::SymlinkPath(path) => {
            report_length_status(context, options, b"symlink", &path, &path)
        }
    }
}

fn report_status(context: &mut Context<'_>, options: &BatchOptions, name: &[u8], status: &[u8]) -> Result<()> {
    let mut out = Vec::new();
    out.extend_from_slice(name);
    out.push(b' ');
    out.extend_from_slice(status);
    out.push(options.output_delim);
    context.write(&out)
}

fn report_length_status(
    context: &mut Context<'_>,
    options: &BatchOptions,
    label: &[u8],
    counted: &[u8],
    shown: &[u8],
) -> Result<()> {
    let mut out = Vec::new();
    out.extend_from_slice(label);
    out.push(b' ');
    out.extend_from_slice(counted.len().to_string().as_bytes());
    out.push(options.output_delim);
    out.extend_from_slice(shown);
    out.push(options.output_delim);
    context.write(&out)
}

fn emit_loaded(
    context: &mut Context<'_>,
    options: &BatchOptions,
    loaded: &LoadedObject,
    _obj_name: Option<&[u8]>,
    rest: Option<&[u8]>,
    contents: bool,
    mail: &mut MailState,
) -> Result<()> {
    let mut decorated = loaded.clone();
    if mail.enabled && matches!(decorated.kind, ObjectKind::Commit | ObjectKind::Tag) {
        decorated.data = mail.map.apply(&decorated.data);
    }
    let mut header = Vec::new();
    if let Some(format) = &options.format {
        expand_format(format, &decorated, rest, &mut header)?;
    } else {
        header.extend_from_slice(decorated.resolved.display.to_string().as_bytes());
        header.push(b' ');
        header.extend_from_slice(decorated.kind.name().as_bytes());
        header.push(b' ');
        header.extend_from_slice(decorated.data.len().to_string().as_bytes());
    }
    header.push(options.output_delim);
    context.write(&header)?;
    if contents {
        context.write(&decorated.data)?;
        context.write(&[options.output_delim])?;
    }
    Ok(())
}

fn expand_format(format: &[u8], loaded: &LoadedObject, rest: Option<&[u8]>, out: &mut Vec<u8>) -> Result<()> {
    let mut at = 0usize;
    while at < format.len() {
        let byte = format[at];
        if byte != b'%' {
            out.push(byte);
            at += 1;
            continue;
        }
        at += 1;
        let Some(&next) = format.get(at) else {
            out.push(b'%');
            break;
        };
        if next == b'%' {
            out.push(b'%');
            at += 1;
            continue;
        }
        if next != b'(' {
            out.push(b'%');
            continue;
        }
        let Some(close) = format[at + 1..].iter().position(|&byte| byte == b')') else {
            return Err(Error::fatal("bad format"));
        };
        let atom = &format[at + 1..at + 1 + close];
        match atom {
            b"objectname" => out.extend_from_slice(loaded.resolved.display.to_string().as_bytes()),
            b"objecttype" => out.extend_from_slice(loaded.kind.name().as_bytes()),
            b"objectsize" => out.extend_from_slice(loaded.data.len().to_string().as_bytes()),
            b"objectsize:disk" => out.extend_from_slice(loaded.disk_size.to_string().as_bytes()),
            b"rest" => {
                if let Some(rest) = rest {
                    out.extend_from_slice(rest);
                }
            }
            b"deltabase" => out.extend_from_slice(loaded.delta_base.to_string().as_bytes()),
            b"objectmode" => {
                if let Some(mode) = loaded.resolved.mode {
                    out.extend_from_slice(format!("{mode:06o}").as_bytes());
                }
            }
            _ => return Err(Error::fatal("bad format")),
        }
        at = at + 1 + close + 1;
    }
    Ok(())
}
