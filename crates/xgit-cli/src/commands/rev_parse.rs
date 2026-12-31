//! `git rev-parse`: pick out and massage parameters.
//!
//! Behavior follows upstream `builtin/rev-parse.c`, with path formatting from `path.c` and
//! setup queries from `setup.c`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use xgit_core::commit_graph;
use xgit_core::date;
use xgit_core::environment::Environment;
use xgit_core::error::{errno_text, message};
use xgit_core::index::Index;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, Hint, Named, ObjectNames, Options as NameOptions};
use xgit_core::odb::{Odb, ReadError};
use xgit_core::oid::{HashKind, Oid};
use xgit_core::path::relative_path;
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::tree::Mode;
use xgit_core::{Error, Result, parseopts_cmd, wildmatch};

use crate::context::Context;

const USAGE: &str = "\
git rev-parse --parseopt [<options>] -- [<args>...]
   or: git rev-parse --sq-quote [<arg>...]
   or: git rev-parse [<options>] [<arg>...]

Run \"git rev-parse --parseopt -h\" for more information on the first usage.";

const DO_REVS: u8 = 1;
const DO_NOREV: u8 = 2;
const DO_FLAGS: u8 = 4;
const DO_NONFLAGS: u8 = 8;

const NORMAL: u8 = 0;
const REVERSED: u8 = 1;
const SYMBOLIC_ASIS: u8 = 1;
const SYMBOLIC_FULL: u8 = 2;

const MINIMUM_ABBREV: i32 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathFormat {
    Default,
    Relative,
    Canonical,
}

#[derive(Clone, Copy)]
enum DefaultPath {
    Relative,
    RelativeIfShared,
    Canonical,
    Unmodified,
}

#[derive(Clone, Debug, Default)]
struct Exclusions {
    patterns: Vec<Vec<u8>>,
    hidden: Vec<Vec<u8>>,
    hidden_configured: bool,
}

struct State {
    filter: u8,
    default: Option<Vec<u8>>,
    show_type: u8,
    symbolic: u8,
    abbrev: Option<i32>,
    abbrev_ref: bool,
    abbrev_ref_strict: bool,
    output_sq: bool,
    format: PathFormat,
    verify: bool,
    quiet: bool,
    revs_count: usize,
    last_oid: Option<Oid>,
    last_type: u8,
    last_name: Option<Vec<u8>>,
    as_is: u8,
    output_prefix: bool,
    prefix: Option<Vec<u8>>,
    names_prefix: Option<Vec<u8>>,
    output_algo: Option<HashKind>,
    has_dashdash: bool,
    seen_end_of_options: bool,
    exclusions: Exclusions,
}

impl State {
    fn new() -> Self {
        Self {
            filter: DO_REVS | DO_NOREV | DO_FLAGS | DO_NONFLAGS,
            default: None,
            show_type: NORMAL,
            symbolic: 0,
            abbrev: None,
            abbrev_ref: false,
            abbrev_ref_strict: false,
            output_sq: false,
            format: PathFormat::Default,
            verify: false,
            quiet: false,
            revs_count: 0,
            last_oid: None,
            last_type: NORMAL,
            last_name: None,
            as_is: 0,
            output_prefix: false,
            prefix: None,
            names_prefix: None,
            output_algo: None,
            has_dashdash: false,
            seen_end_of_options: false,
            exclusions: Exclusions::default(),
        }
    }
}

#[derive(Clone, Copy)]
struct World<'a> {
    repository: &'a Repository,
    refs: &'a Refs,
    odb: &'a Odb,
    environment: &'a Environment,
    directory: &'a Path,
    original_directory: &'a Path,
}

fn names_for<'a>(world: World<'a>, state: &State) -> ObjectNames<'a> {
    let names = ObjectNames::new(
        world.repository,
        world.environment,
        world.directory,
        world.refs,
        world.odb,
    );
    match &state.names_prefix {
        Some(prefix) => names.with_prefix(prefix.clone()),
        None => names,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AncestryStep {
    Parent(u32),
    FirstParent(u32),
}

fn split_ancestry(name: &[u8]) -> Option<(&[u8], Vec<AncestryStep>)> {
    let mut end = name.len();
    let mut ops = Vec::new();
    loop {
        let mut digits_at = end;
        while digits_at > 0 && name[digits_at - 1].is_ascii_digit() {
            digits_at -= 1;
        }
        if digits_at == 0 {
            break;
        }
        let mark = name[digits_at - 1];
        if mark != b'^' && mark != b'~' {
            break;
        }
        let digits = &name[digits_at..end];
        let count = if digits.is_empty() {
            1
        } else {
            let Ok(text) = std::str::from_utf8(digits) else { return None };
            let Ok(count) = text.parse::<u32>() else { return None };
            count
        };
        ops.push(if mark == b'^' { AncestryStep::Parent(count) } else { AncestryStep::FirstParent(count) });
        end = digits_at - 1;
        if end == 0 {
            break;
        }
    }
    if ops.is_empty() {
        return None;
    }
    ops.reverse();
    Some((&name[..end], ops))
}

fn commit_parents(
    world: World<'_>,
    graph: Option<&commit_graph::CommitGraph>,
    oid: &Oid,
) -> Result<Option<Vec<Oid>>> {
    let present = match world.odb.exists(oid) {
        Ok(present) => present,
        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => return Err(error),
    };
    if present {
        return Ok(world.odb.commit(oid)?.map(|commit| commit.parents));
    }
    let Some(graph) = graph else { return Ok(None) };
    if graph.find_position(oid).is_none() {
        return Ok(None);
    }
    let commit = commit_graph::parse_commit_in_graph(
        graph,
        world.odb,
        oid,
        world.environment,
        world.odb.notices(),
    )?;
    Ok(commit.map(|commit| commit.parents))
}

fn resolve_base_commit(
    world: World<'_>,
    graph: Option<&commit_graph::CommitGraph>,
    oid: Oid,
) -> Result<Option<Oid>> {
    let kind = match world.odb.info(&oid) {
        Ok(info) => info.map(|info| info.kind),
        Err(ReadError::Corrupt(text)) => return Err(Error::Fatal(text)),
        Err(ReadError::Failed(error)) => return Err(error),
    };
    match kind {
        Some(ObjectKind::Commit) => Ok(Some(oid)),
        Some(ObjectKind::Tag) => match world.odb.peel_tags(&oid) {
            Ok(Some((target, object))) if object.kind == ObjectKind::Commit => Ok(Some(target)),
            Ok(_) => Ok(None),
            Err(ReadError::Corrupt(text)) => Err(Error::Fatal(text)),
            Err(ReadError::Failed(error)) => Err(error),
        },
        Some(_) => Ok(None),
        None if graph.is_some_and(|graph| graph.find_position(&oid).is_some()) => Ok(Some(oid)),
        None => Ok(None),
    }
}

fn resolve_through_commit_graph(
    world: World<'_>,
    state: &State,
    name: &[u8],
    options: &NameOptions,
) -> Result<Option<Answer>> {
    let Some((base, ops)) = split_ancestry(name) else { return Ok(None) };
    if base.is_empty() {
        return Ok(None);
    }
    let names = names_for(world, state);
    let base_options = NameOptions { hint: Hint::Any, ..*options };
    let Answer::Found(named) = names.resolve(base, &base_options)? else {
        return Ok(None);
    };
    let (primary, _) = world.odb.directory();
    let mut object_dirs = vec![primary.to_owned()];
    object_dirs.extend(world.odb.alternates());
    let graph = commit_graph::prepare_commit_graph(
        world.repository,
        world.environment,
        world.refs,
        world.odb.notices(),
        &object_dirs,
    )?;
    let Some(mut oid) = resolve_base_commit(world, graph.as_ref(), named.oid)? else {
        return Ok(None);
    };
    for step in ops {
        match step {
            AncestryStep::Parent(0) => {}
            AncestryStep::Parent(count) => {
                let Some(parents) = commit_parents(world, graph.as_ref(), &oid)? else { return Ok(None) };
                let Some(&parent) = parents.get(count as usize - 1) else { return Ok(None) };
                oid = parent;
            }
            AncestryStep::FirstParent(count) => {
                for _ in 0..count {
                    let Some(parents) = commit_parents(world, graph.as_ref(), &oid)? else { return Ok(None) };
                    let Some(&parent) = parents.first() else { return Ok(None) };
                    oid = parent;
                }
            }
        }
    }
    Ok(Some(Answer::Found(Named { oid, mode: None, path: None })))
}

fn resolve_any(
    world: World<'_>,
    state: &State,
    name: &[u8],
    options: &NameOptions,
) -> Result<Answer> {
    let names = names_for(world, state);
    let answer = names.resolve(name, options)?;
    if matches!(answer, Answer::Found(_)) {
        return Ok(answer);
    }
    Ok(resolve_through_commit_graph(world, state, name, options)?.unwrap_or(answer))
}

fn usage(text: &str, requested: bool) -> Error {
    Error::Usage { text: [b"usage: ".as_slice(), text.as_bytes(), b"\n"].concat(), requested }
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if arguments.len() == 1 && matches!(arguments[0].as_bytes(), b"-h" | b"--help-all") {
        return Err(Error::Usage {
            text: [b"usage: ".as_slice(), USAGE.as_bytes(), b"\n"].concat(),
            requested: true,
        });
    }
    if arguments.first().is_some_and(|arg| arg == "--parseopt") {
        let mut input = Vec::new();
        std::io::stdin()
            .read_to_end(&mut input)
            .map_err(|e| Error::fatal(format!("could not read the input: {}", errno_text(&e))))?;
        let output = parseopts_cmd::run(&context.environment, &arguments[1..], &input)?;
        context.write(&output)?;
        return Ok(0);
    }
    if arguments.first().is_some_and(|arg| arg == "--sq-quote") {
        let mut out = Vec::new();
        for word in &arguments[1..] {
            out.push(b' ');
            quote::shell(word.as_bytes(), &mut out);
        }
        out.push(b'\n');
        context.write(&out)?;
        return Ok(0);
    }
    if arguments.first().is_some_and(|arg| arg == "-h") {
        return Err(usage(USAGE, false));
    }
    if arguments.is_empty() {
        let _ = setup_repository(context)?;
        return Ok(0);
    }
    run_command(context, arguments)
}

/// Upstream `git rev-parse` reads the default configuration once the repository is set up.
/// `core.bare` is read as a boolean there, so an invalid value is fatal even when the command
/// never asks whether the repository is bare.
fn setup_repository(context: &mut Context<'_>) -> Result<Repository> {
    let repository = context.repository()?;
    repository.config.flag("core.bare")?;
    Ok(repository)
}

fn run_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let argv: Vec<Vec<u8>> = arguments.iter().map(|arg| arg.as_bytes().to_vec()).collect();
    let mut early_output = Vec::new();
    let mut start = 0;
    while start < argv.len() {
        match argv[start].as_slice() {
            b"--local-env-vars" => {
                emit_local_env_vars(&mut early_output);
                start += 1;
            }
            b"--resolve-git-dir" => {
                let Some(path) = argv.get(start + 1) else {
                    return Err(Error::fatal("--resolve-git-dir requires an argument"));
                };
                let resolved = resolve_git_dir(&context.environment, path)?;
                early_output.extend_from_slice(&resolved);
                early_output.push(b'\n');
                start += 2;
            }
            _ => break,
        }
    }
    if start == argv.len() {
        context.write(&early_output)?;
        return Ok(0);
    }
    let original_directory = context.directory()?.to_owned();
    let repository = setup_repository(context)?;
    let setup_prefix = repository.prefix(&original_directory);
    context.follow_setup(&repository)?;
    let directory = context.directory()?.to_owned();
    let environment = context.environment.clone();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &environment, &directory, &refs)?;
    let world = World {
        repository: &repository,
        refs: &refs,
        odb: &odb,
        environment: &environment,
        directory: &directory,
        original_directory: &original_directory,
    };
    let mut state = State::new();
    state.prefix = match &setup_prefix {
        Some(prefix) if !prefix.is_empty() => Some(prefix.as_bytes().to_vec()),
        _ => None,
    };
    let inside_work_tree = repository
        .work_tree
        .as_ref()
        .is_some_and(|work_tree| directory.starts_with(work_tree));
    state.names_prefix = if inside_work_tree { state.prefix.clone() } else { None };
    state.has_dashdash = argv.iter().any(|arg| arg == b"--");
    let mut output = early_output;

    let mut at = start;
    let result = (|| -> Result<u8> {
        while at < argv.len() {
            let arg = argv[at].clone();
            if state.as_is != 0 {
                let output_prefix = state.output_prefix;
                if show_file(world, &mut state, &mut output, &arg, output_prefix)? && state.as_is < 2 {
                    verify_filename(world, &mut state, &arg, false)?;
                }
                at += 1;
                continue;
            }
            if !state.seen_end_of_options {
                if arg == b"--local-env-vars" {
                    emit_local_env_vars(&mut output);
                    at += 1;
                    continue;
                }
                if arg == b"--resolve-git-dir" {
                    let Some(path) = argv.get(at + 1) else {
                        return Err(Error::fatal("--resolve-git-dir requires an argument"));
                    };
                    let resolved = resolve_git_dir(world.environment, path)?;
                    output.extend_from_slice(&resolved);
                    output.push(b'\n');
                    at += 2;
                    continue;
                }
            }
            let arg = arg.as_slice();
            if arg == b"--" {
                state.as_is = 2;
                if state.filter & (DO_FLAGS | DO_REVS) != 0 {
                    show_file(world, &mut state, &mut output, b"--", false)?;
                }
                at += 1;
                continue;
            }
            if !state.seen_end_of_options && arg.first() == Some(&b'-') {
                if arg == b"--git-path" {
                    let Some(value) = argv.get(at + 1) else {
                        return Err(Error::fatal("--git-path requires an argument"));
                    };
                    let path = git_path_string(world, &state, value)?;
                    let printed = print_path(world, &state, &path, DefaultPath::RelativeIfShared)?;
                    emit(&mut output, &printed);
                    at += 2;
                    continue;
                }
                if arg == b"-n" {
                    let Some(value) = argv.get(at + 1) else {
                        return Err(Error::fatal("-n requires an argument"));
                    };
                    if state.filter & DO_FLAGS != 0 && state.filter & DO_REVS != 0 {
                        show(&mut output, state.output_sq, arg);
                        show(&mut output, state.output_sq, value);
                    }
                    at += 2;
                    continue;
                }
                if arg.starts_with(b"-n") {
                    if state.filter & DO_FLAGS != 0 && state.filter & DO_REVS != 0 {
                        show(&mut output, state.output_sq, arg);
                    }
                    at += 1;
                    continue;
                }
                if let Some(value) = opt_with_value(arg, b"--path-format") {
                    let Some(value) = value else {
                        return Err(Error::fatal("--path-format requires an argument"));
                    };
                    state.format = match value {
                        b"absolute" => PathFormat::Canonical,
                        b"relative" => PathFormat::Relative,
                        _ => {
                            return Err(Error::Fatal(message([
                                &"unknown argument to --path-format: " as _,
                                &value as _,
                            ])));
                        }
                    };
                    at += 1;
                    continue;
                }
                if arg == b"--default" {
                    let Some(value) = argv.get(at + 1) else {
                        return Err(Error::fatal("--default requires an argument"));
                    };
                    state.default = Some(value.clone());
                    at += 2;
                    continue;
                }
                if arg == b"--prefix" {
                    let Some(value) = argv.get(at + 1) else {
                        return Err(Error::fatal("--prefix requires an argument"));
                    };
                    state.prefix = Some(value.clone());
                    if inside_work_tree {
                        state.names_prefix = Some(value.clone());
                    }
                    state.output_prefix = true;
                    at += 2;
                    continue;
                }
                if arg == b"--revs-only" {
                    state.filter &= !DO_NOREV;
                    at += 1;
                    continue;
                }
                if arg == b"--no-revs" {
                    state.filter &= !DO_REVS;
                    at += 1;
                    continue;
                }
                if arg == b"--flags" {
                    state.filter &= !DO_NONFLAGS;
                    at += 1;
                    continue;
                }
                if arg == b"--no-flags" {
                    state.filter &= !DO_FLAGS;
                    at += 1;
                    continue;
                }
                if arg == b"--verify" {
                    state.filter &= !(DO_FLAGS | DO_NOREV);
                    state.verify = true;
                    at += 1;
                    continue;
                }
                if arg == b"--quiet" || arg == b"-q" {
                    state.quiet = true;
                    at += 1;
                    continue;
                }
                if let Some(value) = opt_with_value(arg, b"--output-object-format") {
                    let Some(value) = value else {
                        return Err(Error::fatal("no object format specified"));
                    };
                    let storage = repository.format.hash;
                    if value == storage.name().as_bytes() || value == b"storage" {
                        state.output_algo = Some(storage);
                    } else if let Some(compat) = repository.format.compat
                        && value == compat.name().as_bytes()
                    {
                        state.output_algo = Some(compat);
                    } else {
                        return Err(Error::Fatal(message([
                            &"unsupported object format: " as _,
                            &value as _,
                        ])));
                    }
                    at += 1;
                    continue;
                }
                if let Some(value) = opt_with_value(arg, b"--short") {
                    state.filter &= !(DO_FLAGS | DO_NOREV);
                    state.verify = true;
                    let abbrev = match value {
                        None => -1,
                        Some(value) => {
                            let number = std::str::from_utf8(value)
                                .ok()
                                .and_then(|text| text.trim_start().parse::<u64>().ok())
                                .unwrap_or(0);
                            let number = i32::try_from(number).unwrap_or(i32::MAX);
                            if number < MINIMUM_ABBREV {
                                MINIMUM_ABBREV
                            } else if number >= storage_hex_len(world.repository) as i32 {
                                storage_hex_len(world.repository) as i32
                            } else {
                                number
                            }
                        }
                    };
                    state.abbrev = Some(abbrev);
                    at += 1;
                    continue;
                }
                if arg == b"--sq" {
                    state.output_sq = true;
                    at += 1;
                    continue;
                }
                if arg == b"--not" {
                    state.show_type ^= REVERSED;
                    at += 1;
                    continue;
                }
                if arg == b"--symbolic" {
                    state.symbolic = SYMBOLIC_ASIS;
                    at += 1;
                    continue;
                }
                if arg == b"--symbolic-full-name" {
                    state.symbolic = SYMBOLIC_FULL;
                    at += 1;
                    continue;
                }
                if let Some(value) = opt_with_value(arg, b"--abbrev-ref") {
                    state.abbrev_ref = true;
                    state.abbrev_ref_strict = world
                        .repository
                        .config
                        .flag("core.warnambiguousrefs")?
                        .unwrap_or(true);
                    if let Some(value) = value {
                        match value {
                            b"strict" => state.abbrev_ref_strict = true,
                            b"loose" => state.abbrev_ref_strict = false,
                            _ => {
                                return Err(Error::Fatal(message([
                                    &"unknown mode for --abbrev-ref: " as _,
                                    &value as _,
                                ])));
                            }
                        }
                    }
                    at += 1;
                    continue;
                }
                if arg == b"--all" {
                    show_refs(world, &mut state, &mut output, b"refs/", None, 0)?;
                    state.exclusions = Exclusions::default();
                    at += 1;
                    continue;
                }
                if let Some(prefix) = arg.strip_prefix(b"--disambiguate=") {
                    let names = names_for(world, &state);
                    let found = names.objects_with_prefix(prefix)?;
                    for oid in found {
                        show_rev(world, &mut state, &mut output, NORMAL, &oid, None)?;
                    }
                    at += 1;
                    continue;
                }
                if arg == b"--bisect" {
                    show_bisect(world, &mut state, &mut output)?;
                    at += 1;
                    continue;
                }
                if let Some(value) = opt_with_value(arg, b"--branches") {
                    if state.exclusions.hidden_configured {
                        return Err(Error::failed(
                            "options '--exclude-hidden' and '--branches' cannot be used together",
                        ));
                    }
                    show_ref_pattern(world, &mut state, &mut output, value, Some(b"refs/heads/"))?;
                    state.exclusions = Exclusions::default();
                    at += 1;
                    continue;
                }
                if let Some(value) = opt_with_value(arg, b"--tags") {
                    if state.exclusions.hidden_configured {
                        return Err(Error::failed(
                            "options '--exclude-hidden' and '--tags' cannot be used together",
                        ));
                    }
                    show_ref_pattern(world, &mut state, &mut output, value, Some(b"refs/tags/"))?;
                    state.exclusions = Exclusions::default();
                    at += 1;
                    continue;
                }
                if let Some(value) = arg.strip_prefix(b"--glob=") {
                    show_ref_pattern(world, &mut state, &mut output, Some(value), None)?;
                    state.exclusions = Exclusions::default();
                    at += 1;
                    continue;
                }
                if let Some(value) = opt_with_value(arg, b"--remotes") {
                    if state.exclusions.hidden_configured {
                        return Err(Error::failed(
                            "options '--exclude-hidden' and '--remotes' cannot be used together",
                        ));
                    }
                    show_ref_pattern(world, &mut state, &mut output, value, Some(b"refs/remotes/"))?;
                    state.exclusions = Exclusions::default();
                    at += 1;
                    continue;
                }
                if let Some(value) = arg.strip_prefix(b"--exclude=") {
                    state.exclusions.patterns.push(value.to_vec());
                    at += 1;
                    continue;
                }
                if let Some(value) = arg.strip_prefix(b"--exclude-hidden=") {
                    apply_exclude_hidden(world, &mut state, value)?;
                    at += 1;
                    continue;
                }
                at += 1;
                handle_repository_option(world, &mut state, &mut output, arg)?;
                continue;
            }
            if try_difference(world, &mut state, &mut output, arg)? {
                at += 1;
                continue;
            }
            if try_parent_shorthands(world, &mut state, &mut output, arg)? {
                at += 1;
                continue;
            }
            let mut name: &[u8] = arg;
            let mut kind = NORMAL;
            if let Some(rest) = name.strip_prefix(b"^") {
                name = rest;
                kind = REVERSED;
            }
            let options = NameOptions {
                hint: Hint::Any,
                quiet: state.quiet,
                any_hash: state.output_algo.is_some(),
                ..NameOptions::default()
            };
            let resolved = match resolve_sparse_index_spec(world, &state, name, &options)? {
                Some(answer) => answer,
                None => resolve_any(world, &state, name, &options)?,
            };
            match resolved {
                Answer::Found(named) => {
                    let oid = translate_output(world, state.output_algo, named.oid);
                    if state.verify {
                        state.revs_count += 1;
                        state.last_oid = Some(oid);
                        state.last_type = kind;
                        state.last_name = Some(name.to_vec());
                    } else {
                        show_rev(world, &mut state, &mut output, kind, &oid, Some(name))?;
                    }
                }
                _ => {
                    if state.verify {
                        return die_no_single_rev(state.quiet);
                    }
                    if state.has_dashdash {
                        return Err(Error::Fatal(message([&"bad revision '" as _, &arg as _, &"'" as _])));
                    }
                    state.as_is = 1;
                    let output_prefix = state.output_prefix;
                    if !show_file(world, &mut state, &mut output, arg, output_prefix)? {
                        at += 1;
                        continue;
                    }
                    verify_filename(world, &mut state, arg, true)?;
                }
            }
            at += 1;
        }
        if state.verify {
            if state.revs_count == 1 {
                if let Some(oid) = state.last_oid {
                    let name = state.last_name.clone();
                    let kind = state.last_type;
                    show_rev(world, &mut state, &mut output, kind, &oid, name.as_deref())?;
                }
                return Ok(0);
            }
            if state.revs_count == 0 && show_default(world, &mut state, &mut output)? {
                return Ok(0);
            }
            die_no_single_rev(state.quiet)
        } else {
            show_default(world, &mut state, &mut output)?;
            Ok(0)
        }
    })();
    let notices = refs.notices().clone();
    let _ = notices.write_to(&mut std::io::stderr().lock());
    match (result, context.write(&output)) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(status), Ok(())) => Ok(status),
    }
}

fn opt_with_value<'a>(arg: &'a [u8], option: &[u8]) -> Option<Option<&'a [u8]>> {
    let rest = arg.strip_prefix(option)?;
    if rest.is_empty() {
        Some(None)
    } else {
        rest.strip_prefix(b"=").map(Some)
    }
}

fn storage_hex_len(repository: &Repository) -> usize {
    repository.format.hash.hex_len()
}

fn emit(output: &mut Vec<u8>, text: &[u8]) {
    output.extend_from_slice(text);
    output.push(b'\n');
}

fn show(output: &mut Vec<u8>, output_sq: bool, arg: &[u8]) {
    if output_sq {
        output.push(b'\'');
        for &byte in arg {
            if byte == b'\'' {
                output.extend_from_slice(b"'\\''");
            } else {
                output.push(byte);
            }
        }
        output.push(b'\'');
        output.push(b' ');
    } else {
        emit(output, arg);
    }
}

fn show_with_type(output: &mut Vec<u8>, output_sq: bool, show_type: u8, kind: u8, arg: &[u8]) {
    if kind != show_type {
        output.push(b'^');
    }
    show(output, output_sq, arg);
}

fn translate_output(world: World<'_>, target: Option<HashKind>, oid: Oid) -> Oid {
    match target {
        Some(target) if target != oid.kind() => world.odb.translate(&oid, target).unwrap_or(oid),
        _ => oid,
    }
}

fn show_rev(
    world: World<'_>,
    state: &mut State,
    output: &mut Vec<u8>,
    kind: u8,
    oid: &Oid,
    name: Option<&[u8]>,
) -> Result<()> {
    if state.filter & DO_REVS == 0 {
        return Ok(());
    }
    state.default = None;
    if (state.symbolic != 0 || state.abbrev_ref) && let Some(name) = name {
        if state.symbolic == SYMBOLIC_FULL || state.abbrev_ref {
            let names = names_for(world, state);
            let found = names.dwim_ref(name)?;
            match found.len() {
                0 => {}
                1 => {
                    let mut full = found[0].0.clone();
                    if state.abbrev_ref {
                        full = world.refs.shorten(&full, state.abbrev_ref_strict)?;
                    }
                    show_with_type(output, state.output_sq, state.show_type, kind, &full);
                }
                _ => {
                    world
                        .refs
                        .notices()
                        .error(message([&"refname '" as _, &name as _, &"' is ambiguous" as _]));
                }
            }
        } else {
            show_with_type(output, state.output_sq, state.show_type, kind, name);
        }
    } else if let Some(abbrev) = state.abbrev {
        let names = names_for(world, state);
        let min = if abbrev < 0 { None } else { Some(abbrev as usize) };
        let short = names.abbreviate(oid, min)?;
        show_with_type(output, state.output_sq, state.show_type, kind, &short);
    } else {
        let hex = oid.to_string();
        show_with_type(output, state.output_sq, state.show_type, kind, hex.as_bytes());
    }
    Ok(())
}

fn is_rev_argument(arg: &[u8]) -> bool {
    if arg.first() == Some(&b'-') && arg.get(1).is_some_and(u8::is_ascii_digit) {
        return true;
    }
    const REV_ARGS: [&[u8]; 28] = [
        b"--all",
        b"--bisect",
        b"--dense",
        b"--branches=",
        b"--branches",
        b"--header",
        b"--ignore-missing",
        b"--max-age=",
        b"--max-count=",
        b"--min-age=",
        b"--no-merges",
        b"--min-parents=",
        b"--no-min-parents",
        b"--max-parents=",
        b"--no-max-parents",
        b"--objects",
        b"--objects-edge",
        b"--parents",
        b"--pretty",
        b"--remotes=",
        b"--remotes",
        b"--glob=",
        b"--sparse",
        b"--tags=",
        b"--tags",
        b"--topo-order",
        b"--date-order",
        b"--unpacked",
    ];
    REV_ARGS.iter().any(|entry| {
        if entry.ends_with(b"=") {
            arg.starts_with(entry)
        } else {
            arg == *entry
        }
    })
}

fn show_flag(state: &State, output: &mut Vec<u8>, arg: &[u8]) -> bool {
    if state.filter & DO_FLAGS == 0 {
        return false;
    }
    let wanted = if is_rev_argument(arg) { DO_REVS } else { DO_NOREV };
    if state.filter & wanted != 0 {
        show(output, state.output_sq, arg);
        return true;
    }
    false
}

fn show_default(world: World<'_>, state: &mut State, output: &mut Vec<u8>) -> Result<bool> {
    let Some(text) = state.default.take() else { return Ok(false) };
    match resolve_any(world, state, &text, &NameOptions::default())? {
        Answer::Found(named) => {
            show_rev(world, state, output, NORMAL, &named.oid, Some(&text))?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn prefix_filename(prefix: Option<&[u8]>, arg: &[u8]) -> Vec<u8> {
    let Some(prefix) = prefix.filter(|prefix| !prefix.is_empty()) else { return arg.to_vec() };
    if arg.first() == Some(&b'/') {
        return arg.to_vec();
    }
    [prefix, arg].concat()
}

fn show_file(
    world: World<'_>,
    state: &mut State,
    output: &mut Vec<u8>,
    arg: &[u8],
    output_prefix: bool,
) -> Result<bool> {
    show_default(world, state, output)?;
    if state.filter & (DO_NONFLAGS | DO_NOREV) == (DO_NONFLAGS | DO_NOREV) {
        if output_prefix {
            let full = prefix_filename(state.prefix.as_deref(), arg);
            show(output, state.output_sq, &full);
        } else {
            show(output, state.output_sq, arg);
        }
        return Ok(true);
    }
    Ok(false)
}

fn die_no_single_rev(quiet: bool) -> Result<u8> {
    if quiet { Err(Error::Status(1)) } else { Err(Error::fatal("Needed a single revision")) }
}

fn die_no_single_rev_error(quiet: bool) -> Error {
    if quiet { Error::Status(1) } else { Error::fatal("Needed a single revision") }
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

fn check_filename(_world: World<'_>, prefix: Option<&[u8]>, mut arg: &[u8]) -> Result<bool> {
    let mut ignore_prefix = false;
    if let Some(rest) = arg.strip_prefix(b":/") {
        if rest.is_empty() {
            return Ok(true);
        }
        arg = rest;
        ignore_prefix = true;
    } else if let Some(rest) = arg.strip_prefix(b":!").or_else(|| arg.strip_prefix(b":^"))
        && rest.is_empty()
    {
        return Ok(true);
    }
    let full = if ignore_prefix { arg.to_vec() } else { prefix_filename(prefix, arg) };
    match fs::symlink_metadata(OsStr::from_bytes(&full)) {
        Ok(_) => Ok(true),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            Ok(false)
        }
        Err(error) => Err(Error::Fatal(message([
            &"failed to stat '" as _,
            &full as _,
            &format!("': {}", errno_text(&error)) as _,
        ]))),
    }
}

fn verify_filename(world: World<'_>, state: &mut State, arg: &[u8], diagnose: bool) -> Result<()> {
    if arg.first() == Some(&b'-') {
        return Err(Error::Fatal(message([
            &"option '" as _,
            &arg as _,
            &"' must come before non-option arguments" as _,
        ])));
    }
    if looks_like_pathspec(arg) || check_filename(world, state.prefix.as_deref(), arg)? {
        return Ok(());
    }
    if !diagnose {
        return Err(Error::Fatal(message([
            &arg as _,
            &": no such path in the working tree.\nUse 'git <command> -- <path>...' to specify paths that do not exist locally." as _,
        ])));
    }
    let magic = arg.first() == Some(&b':') && !arg.get(1).is_some_and(u8::is_ascii_alphanumeric);
    if !magic {
        let options = NameOptions { explain: true, ..NameOptions::default() };
        if resolve_sparse_index_spec(world, state, arg, &options)?.is_none() {
            let names = names_for(world, state);
            names.explain_failure(arg)?;
        }
    }
    Err(Error::Fatal(message([
        &"ambiguous argument '" as _,
        &arg as _,
        &"': unknown revision or path not in the working tree.\nUse '--' to separate paths from revisions, like this:\n'git <command> [<revision>...] -- [<file>...]'" as _,
    ])))
}

fn resolve_sparse_index_spec(
    world: World<'_>,
    state: &State,
    name: &[u8],
    options: &NameOptions,
) -> Result<Option<Answer>> {
    let prefix = state.names_prefix.as_deref();
    match xgit_core::index::resolve_sparse_index_path(
        world.repository,
        world.environment,
        world.odb,
        world.directory,
        prefix,
        name,
    )? {
        xgit_core::index::SparseIndexPath::NotApplicable => Ok(None),
        xgit_core::index::SparseIndexPath::Found { oid, mode, path } => {
            Ok(Some(Answer::Found(Named { oid, mode: Some(mode), path: Some(path) })))
        }
        xgit_core::index::SparseIndexPath::Missing(missing) => {
            if options.explain
                && let Some(error) = missing.error()
            {
                return Err(error);
            }
            Ok(Some(Answer::Missing))
        }
    }
}

fn emit_local_env_vars(output: &mut Vec<u8>) {
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        emit(output, name.as_bytes());
    }
}

fn looks_like_git_dir(path: &Path, environment: &Environment) -> bool {
    if !path.is_dir() || !valid_head(&path.join("HEAD")) {
        return false;
    }
    let common = common_dir(path);
    let objects = match environment.get("GIT_OBJECT_DIRECTORY") {
        Some(dir) => Path::new(dir).is_dir(),
        None => common.join("objects").is_dir(),
    };
    let reftable = common.join("reftable").is_dir();
    (objects || reftable) && (common.join("refs").is_dir() || reftable)
}

/// Upstream `validate_headref`: a `refs/` symlink, a `ref: refs/...` or a detached id.
fn valid_head(path: &Path) -> bool {
    if let Ok(target) = fs::read_link(path) {
        return target.as_os_str().as_bytes().starts_with(b"refs/");
    }
    let mut text = Vec::new();
    let read = fs::File::open(path).and_then(|file| file.take(255).read_to_end(&mut text));
    if read.is_err() {
        return false;
    }
    if let Some(rest) = text.strip_prefix(b"ref:") {
        let rest = rest.iter().position(|byte| !byte.is_ascii_whitespace()).map_or(&[][..], |at| &rest[at..]);
        if rest.starts_with(b"refs/") {
            return true;
        }
    }
    [HashKind::Sha256, HashKind::Sha1]
        .into_iter()
        .any(|kind| text.get(..kind.hex_len()).is_some_and(|hex| Oid::from_hex(kind, hex).is_some()))
}

/// Upstream `get_common_dir_noenv`: the shared directory that `commondir` names.
fn common_dir(git_dir: &Path) -> PathBuf {
    let Ok(text) = fs::read(git_dir.join("commondir")) else {
        return git_dir.to_owned();
    };
    let mut end = text.len();
    while end > 0 && matches!(text[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    if end == 0 {
        return git_dir.to_owned();
    }
    let named = Path::new(OsStr::from_bytes(&text[..end]));
    if named.is_absolute() {
        named.to_owned()
    } else {
        git_dir.join(named)
    }
}

fn resolve_git_dir(environment: &Environment, suspect: &[u8]) -> Result<Vec<u8>> {
    let path = Path::new(OsStr::from_bytes(suspect));
    if looks_like_git_dir(path, environment) {
        return Ok(suspect.to_vec());
    }
    let fail = || Error::Fatal(message([&"not a gitdir '" as _, &suspect as _, &"'" as _]));
    let metadata = fs::metadata(path).map_err(|_| fail())?;
    if !metadata.is_file() {
        return Err(fail());
    }
    if metadata.len() > (1 << 20) {
        return Err(Error::Fatal(message([
            &"too large to be a .git file: '" as _,
            &suspect as _,
            &"'" as _,
        ])));
    }
    let text = fs::read(path).map_err(|_| fail())?;
    let Some(target) = text.strip_prefix(b"gitdir: ") else { return Err(fail()) };
    let mut target = target.to_vec();
    while target.last().is_some_and(|byte| matches!(byte, b'\n' | b'\r')) {
        target.pop();
    }
    if target.is_empty() {
        return Err(fail());
    }
    let target_path = Path::new(OsStr::from_bytes(&target));
    let resolved = if target_path.is_absolute() {
        target_path.to_owned()
    } else {
        path.parent().unwrap_or_else(|| Path::new("")).join(target_path)
    };
    if !looks_like_git_dir(&resolved, environment) {
        return Err(fail());
    }
    let real = fs::canonicalize(&resolved).map_err(|_| fail())?;
    Ok(real.as_os_str().as_bytes().to_vec())
}

fn show_datestring(world: World<'_>, state: &State, output: &mut Vec<u8>, flag: &[u8], text: &[u8]) {
    if state.filter & (DO_FLAGS | DO_REVS) != (DO_FLAGS | DO_REVS) {
        return;
    }
    let stamp = date::approxidate(text, date::now(world.environment));
    let line = [flag, stamp.to_string().as_bytes()].concat();
    show(output, state.output_sq, &line);
}

fn handle_repository_option(
    world: World<'_>,
    state: &mut State,
    output: &mut Vec<u8>,
    arg: &[u8],
) -> Result<()> {
    if arg == b"--show-toplevel" {
        let Some(work_tree) = &world.repository.work_tree else {
            return Err(Error::fatal("this operation must be run in a work tree"));
        };
        let path = work_tree.as_os_str().as_bytes().to_vec();
        let printed = print_path(world, state, &path, DefaultPath::Unmodified)?;
        emit(output, &printed);
        return Ok(());
    }
    if arg == b"--show-superproject-working-tree" {
        if let Some(tree) = superproject_working_tree(world)? {
            let printed = print_path(world, state, &tree, DefaultPath::Unmodified)?;
            emit(output, &printed);
        }
        return Ok(());
    }
    if arg == b"--show-prefix" {
        let prefix = state.prefix.as_deref().unwrap_or(b"");
        emit(output, prefix);
        return Ok(());
    }
    if arg == b"--show-cdup" {
        if !is_inside_work_tree(world) {
            if let Some(work_tree) = &world.repository.work_tree {
                emit(output, work_tree.as_os_str().as_bytes());
            }
            return Ok(());
        }
        if let Some(prefix) = &state.prefix {
            for &byte in prefix {
                if byte == b'/' {
                    output.extend_from_slice(b"../");
                }
            }
        }
        output.push(b'\n');
        return Ok(());
    }
    if arg == b"--git-dir" || arg == b"--absolute-git-dir" {
        let absolute = arg == b"--absolute-git-dir";
        if absolute {
            if let Some(env) = effective_git_dir_env(world) {
                let real = realpath_die(world, &env)?;
                emit(output, &real);
                return Ok(());
            }
            let fallback = if state.prefix.is_none() { Some(b".git".to_vec()) } else { None };
            if let Some(gitdir) = fallback {
                let real = realpath_die(world, &gitdir)?;
                emit(output, &real);
                return Ok(());
            }
            let mut buf = world.directory.as_os_str().as_bytes().to_vec();
            if buf.last() != Some(&b'/') {
                buf.push(b'/');
            }
            buf.extend_from_slice(b".git");
            let real = realpath_die(world, &buf)?;
            emit(output, &real);
            return Ok(());
        }
        if let Some(gitdir) = effective_git_dir_env(world) {
            let printed = print_path(world, state, &gitdir, DefaultPath::Unmodified)?;
            emit(output, &printed);
            return Ok(());
        }
        if state.prefix.is_none() {
            let printed = print_path(world, state, b".git", DefaultPath::Unmodified)?;
            emit(output, &printed);
            return Ok(());
        }
        let mut buf = world.directory.as_os_str().as_bytes().to_vec();
        if buf.last() != Some(&b'/') {
            buf.push(b'/');
        }
        buf.extend_from_slice(b".git");
        let printed = print_path(world, state, &buf, DefaultPath::Canonical)?;
        emit(output, &printed);
        return Ok(());
    }
    if arg == b"--git-common-dir" {
        let path = common_dir_string(world);
        let printed = print_path(world, state, &path, DefaultPath::RelativeIfShared)?;
        emit(output, &printed);
        return Ok(());
    }
    if arg == b"--is-inside-git-dir" {
        let inside = world.directory.starts_with(&world.repository.git_dir);
        emit(output, if inside { b"true" } else { b"false" });
        return Ok(());
    }
    if arg == b"--is-inside-work-tree" {
        emit(output, if is_inside_work_tree(world) { b"true" } else { b"false" });
        return Ok(());
    }
    if arg == b"--is-bare-repository" {
        let bare = is_bare_repository(world)?;
        emit(output, if bare { b"true" } else { b"false" });
        return Ok(());
    }
    if arg == b"--is-shallow-repository" {
        emit(output, if is_shallow_repository(world) { b"true" } else { b"false" });
        return Ok(());
    }
    if arg == b"--shared-index-path" {
        if let Some(path) = shared_index_path(world)? {
            let printed = print_path(world, state, &path, DefaultPath::Relative)?;
            emit(output, &printed);
        }
        return Ok(());
    }
    if let Some(text) = arg.strip_prefix(b"--since=") {
        show_datestring(world, state, output, b"--max-age=", text);
        return Ok(());
    }
    if let Some(text) = arg.strip_prefix(b"--after=") {
        show_datestring(world, state, output, b"--max-age=", text);
        return Ok(());
    }
    if let Some(text) = arg.strip_prefix(b"--before=") {
        show_datestring(world, state, output, b"--min-age=", text);
        return Ok(());
    }
    if let Some(text) = arg.strip_prefix(b"--until=") {
        show_datestring(world, state, output, b"--min-age=", text);
        return Ok(());
    }
    if let Some(value) = opt_with_value(arg, b"--show-object-format") {
        let value = value.unwrap_or(b"storage");
        match value {
            b"storage" | b"input" | b"output" => {
                emit(output, world.repository.format.hash.name().as_bytes());
            }
            b"compat" => {
                if let Some(compat) = world.repository.format.compat {
                    emit(output, compat.name().as_bytes());
                } else {
                    output.push(b'\n');
                }
            }
            _ => {
                return Err(Error::Fatal(message([
                    &"unknown mode for --show-object-format: " as _,
                    &value as _,
                ])));
            }
        }
        return Ok(());
    }
    if arg == b"--show-ref-format" || arg == b"--show-ref-storage-format" {
        let format = world.repository.format.refs.name().as_bytes();
        match &world.repository.format.ref_location {
            Some(location) if !location.as_os_str().is_empty() => {
                output.extend_from_slice(format);
                output.extend_from_slice(b"://");
                output.extend_from_slice(location.as_os_str().as_bytes());
                output.push(b'\n');
            }
            _ => emit(output, format),
        }
        return Ok(());
    }
    if arg == b"--show-object-storage-format" {
        match &world.repository.format.object_location {
            Some(location) if !location.as_os_str().is_empty() => {
                output.extend_from_slice(b"files://");
                output.extend_from_slice(location.as_os_str().as_bytes());
                output.push(b'\n');
            }
            _ => emit(output, b"files"),
        }
        return Ok(());
    }
    if arg == b"--end-of-options" {
        state.seen_end_of_options = true;
        if state.filter & (DO_FLAGS | DO_REVS) != 0 {
            show_file(world, state, output, arg, false)?;
        }
        return Ok(());
    }
    if show_flag(state, output, arg) && state.verify {
        return Err(die_no_single_rev_error(state.quiet));
    }
    Ok(())
}

fn is_absolute_path(path: &[u8]) -> bool {
    path.first() == Some(&b'/')
}

fn realpath_forgiving(cwd: &[u8], input: &[u8]) -> Result<Vec<u8>> {
    if input.is_empty() {
        return Err(Error::fatal("The empty string is not a valid path"));
    }
    let mut remaining: Vec<u8> = input.to_vec();
    let mut resolved: Vec<u8> = Vec::new();
    if is_absolute_path(input) {
        resolved.push(b'/');
        remaining = input[1..].to_vec();
    } else {
        resolved.extend_from_slice(cwd);
    }
    let mut symlinks = 0usize;
    while !remaining.is_empty() {
        let end = remaining.iter().position(|&byte| byte == b'/').unwrap_or(remaining.len());
        let component = remaining[..end].to_vec();
        remaining = if end < remaining.len() { remaining[end + 1..].to_vec() } else { Vec::new() };
        if component.is_empty() || component == b"." {
            continue;
        }
        if component == b".." {
            if resolved.len() > 1 {
                if let Some(at) = resolved.iter().rposition(|&byte| byte == b'/') {
                    if at == 0 {
                        resolved.truncate(1);
                    } else {
                        resolved.truncate(at);
                    }
                } else {
                    resolved.clear();
                }
            }
            continue;
        }
        if resolved.last() != Some(&b'/') {
            resolved.push(b'/');
        }
        resolved.extend_from_slice(&component);
        match fs::symlink_metadata(Path::new(OsStr::from_bytes(&resolved))) {
            Ok(meta) if meta.file_type().is_symlink() => {
                symlinks += 1;
                if symlinks > 40 {
                    return Err(Error::Fatal(message([
                        &"More than 40 nested symlinks on path '" as _,
                        &input as _,
                        &"'" as _,
                    ])));
                }
                let target = fs::read_link(Path::new(OsStr::from_bytes(&resolved)))
                    .map_err(|error| Error::io("Invalid path", Path::new(OsStr::from_bytes(&resolved)), &error))?;
                let cut = resolved.iter().rposition(|&byte| byte == b'/').unwrap_or(0);
                resolved.truncate(cut.max(1));
                let target = target.as_os_str().as_bytes().to_vec();
                if is_absolute_path(&target) {
                    resolved = vec![b'/'];
                    let mut next = target[1..].to_vec();
                    if !remaining.is_empty() {
                        next.push(b'/');
                        next.extend_from_slice(&remaining);
                    }
                    remaining = next;
                } else {
                    if !remaining.is_empty() {
                        let mut next = target;
                        next.push(b'/');
                        next.extend_from_slice(&remaining);
                        remaining = next;
                    } else {
                        remaining = target;
                    }
                }
            }
            Ok(_) => {}
            Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
            Err(error) => {
                return Err(Error::io("Invalid path", Path::new(OsStr::from_bytes(&resolved)), &error));
            }
        }
    }
    if resolved.is_empty() {
        resolved.push(b'/');
    }
    Ok(resolved)
}

fn realpath_die(world: World<'_>, path: &[u8]) -> Result<Vec<u8>> {
    realpath_forgiving(world.directory.as_os_str().as_bytes(), path)
}

fn print_path(
    world: World<'_>,
    state: &State,
    path: &[u8],
    default: DefaultPath,
) -> Result<Vec<u8>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Wanted {
        Unmodified,
        Canonical,
        Relative,
        RelativeIfShared,
    }
    let wanted = match state.format {
        PathFormat::Default => match default {
            DefaultPath::Relative => Wanted::Relative,
            DefaultPath::RelativeIfShared => Wanted::RelativeIfShared,
            DefaultPath::Canonical => Wanted::Canonical,
            DefaultPath::Unmodified => Wanted::Unmodified,
        },
        PathFormat::Canonical => Wanted::Canonical,
        PathFormat::Relative => Wanted::Relative,
    };
    match wanted {
        Wanted::Unmodified => Ok(path.to_vec()),
        Wanted::Canonical => realpath_die(world, path),
        Wanted::RelativeIfShared => {
            Ok(relative_path(path, state.prefix.as_deref().unwrap_or(b"")))
        }
        Wanted::Relative => {
            let cwd = world.directory.as_os_str().as_bytes();
            let prefix = match state.prefix.as_deref() {
                Some(prefix) => {
                    if is_absolute_path(prefix) {
                        prefix.to_vec()
                    } else {
                        realpath_die(world, prefix)?
                    }
                }
                None => cwd.to_vec(),
            };
            let absolute = if is_absolute_path(path) {
                path.to_vec()
            } else {
                realpath_die(world, path)?
            };
            Ok(relative_path(&absolute, &prefix))
        }
    }
}

fn is_inside_work_tree(world: World<'_>) -> bool {
    world
        .repository
        .work_tree
        .as_ref()
        .is_some_and(|work_tree| world.directory.starts_with(work_tree))
}

fn is_bare_repository(world: World<'_>) -> Result<bool> {
    if world.repository.work_tree.is_some() {
        return Ok(false);
    }
    Ok(world.repository.config.flag("core.bare")?.unwrap_or(false))
}

fn is_shallow_repository(world: World<'_>) -> bool {
    match world.environment.get("GIT_SHALLOW_FILE") {
        Some(path) if path.is_empty() => false,
        Some(path) => {
            let path = Path::new(path);
            let full = if path.is_absolute() { path.to_path_buf() } else { world.directory.join(path) };
            fs::metadata(full).is_ok()
        }
        None => fs::metadata(world.repository.common_dir.join("shallow")).is_ok(),
    }
}

fn effective_git_dir_env(world: World<'_>) -> Option<Vec<u8>> {
    if let Some(env) = world.environment.get("GIT_DIR") {
        let bytes = env.as_bytes().to_vec();
        if !is_absolute_path(&bytes) && world.original_directory != world.directory {
            return Some(world.repository.git_dir.as_os_str().as_bytes().to_vec());
        }
        return Some(bytes);
    }
    if world.original_directory == world.repository.git_dir {
        return Some(b".".to_vec());
    }
    if world.original_directory.starts_with(&world.repository.git_dir) {
        return Some(world.repository.git_dir.as_os_str().as_bytes().to_vec());
    }
    let setup = world.repository.setup.git_dir.as_os_str().as_bytes();
    if is_absolute_path(setup) {
        return Some(setup.to_vec());
    }
    None
}

fn repo_git_dir_string(world: World<'_>) -> Vec<u8> {
    if let Some(env) = world.environment.get("GIT_DIR") {
        let bytes = env.as_bytes().to_vec();
        if !is_absolute_path(&bytes) && world.original_directory != world.directory {
            return world.repository.git_dir.as_os_str().as_bytes().to_vec();
        }
        return bytes;
    }
    if world.original_directory == world.repository.git_dir {
        return b".".to_vec();
    }
    if world.original_directory.starts_with(&world.repository.git_dir) {
        return world.repository.git_dir.as_os_str().as_bytes().to_vec();
    }
    world.repository.setup.git_dir.as_os_str().as_bytes().to_vec()
}

fn common_dir_string(world: World<'_>) -> Vec<u8> {
    if let Some(common) = world.environment.get("GIT_COMMON_DIR") {
        return common.as_bytes().to_vec();
    }
    if world.repository.common_dir == world.repository.git_dir {
        return repo_git_dir_string(world);
    }
    world.repository.common_dir.as_os_str().as_bytes().to_vec()
}

fn dir_prefix(base: &[u8], dir: &[u8]) -> bool {
    base.starts_with(dir) && (base.len() == dir.len() || base[dir.len()] == b'/')
}

fn is_dir_file(base: &[u8], dir: &[u8], file: &[u8]) -> bool {
    let Some(rest) = base.strip_prefix(dir) else { return false };
    let Some(mut rest) = rest.strip_prefix(b"/") else { return false };
    while let Some(tail) = rest.strip_prefix(b"/") {
        rest = tail;
    }
    rest == file
}

fn replace_dir(buf: &[u8], len: usize, newdir: &[u8]) -> Vec<u8> {
    let need_sep = buf.len() > len && buf[len] != b'/' && newdir.last().is_some_and(|&byte| byte != b'/');
    let mut out = newdir.to_vec();
    if need_sep {
        out.push(b'/');
    }
    out.extend_from_slice(buf.get(len..).unwrap_or_default());
    out
}

fn object_path_string(world: World<'_>) -> Vec<u8> {
    if let Some(objects) = world.environment.get("GIT_OBJECT_DIRECTORY") {
        return objects.as_bytes().to_vec();
    }
    let common = common_dir_string(world);
    if let Some(location) = &world.repository.format.object_location {
        let bytes = location.as_os_str().as_bytes();
        if is_absolute_path(bytes) {
            return bytes.to_vec();
        }
        return [&common[..], b"/", bytes].concat();
    }
    [&common[..], b"/objects"].concat()
}

fn graft_file_string(world: World<'_>) -> Vec<u8> {
    if let Some(graft) = world.environment.get("GIT_GRAFT_FILE") {
        return graft.as_bytes().to_vec();
    }
    [&common_dir_string(world)[..], b"/info/grafts"].concat()
}

fn index_file_string(world: World<'_>) -> Vec<u8> {
    if let Some(index) = world.environment.get("GIT_INDEX_FILE") {
        return index.as_bytes().to_vec();
    }
    [&repo_git_dir_string(world)[..], b"/index"].concat()
}

fn hooks_path(world: World<'_>) -> Result<Option<Vec<u8>>> {
    let Some(entry) = world.repository.config.get("core.hookspath") else { return Ok(None) };
    let path = entry.path(world.environment)?;
    Ok(path.map(|path| path.as_os_str().as_bytes().to_vec()))
}

fn different_commondir(world: World<'_>) -> bool {
    world.environment.get("GIT_COMMON_DIR").is_some() || world.repository.common_dir != world.repository.git_dir
}

const COMMON_PATHS: [(&[u8], bool, bool); 24] = [
    (b"branches", true, true),
    (b"common", true, true),
    (b"hooks", true, true),
    (b"info", true, true),
    (b"info/sparse-checkout", false, false),
    (b"logs", true, true),
    (b"logs/HEAD", false, false),
    (b"logs/refs/bisect", true, false),
    (b"logs/refs/rewritten", true, false),
    (b"logs/refs/worktree", true, false),
    (b"lost-found", true, true),
    (b"objects", true, true),
    (b"refs", true, true),
    (b"refs/bisect", true, false),
    (b"refs/rewritten", true, false),
    (b"refs/worktree", true, false),
    (b"remotes", true, true),
    (b"worktrees", true, true),
    (b"rr-cache", true, true),
    (b"svn", true, true),
    (b"config", false, true),
    (b"gc.pid", false, true),
    (b"packed-refs", false, true),
    (b"shallow", false, true),
];

fn normalize_slashes(base: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(base.len());
    for &byte in base {
        if byte == b'/' && out.last() == Some(&b'/') {
            continue;
        }
        out.push(byte);
    }
    out
}

fn base_is_common(base: &[u8]) -> bool {
    let normalized = normalize_slashes(base);
    let mut best: Option<(&[u8], bool, bool)> = None;
    for &(path, is_dir, is_common) in COMMON_PATHS.iter() {
        let matches = normalized == path
            || (normalized.starts_with(path) && normalized.get(path.len()) == Some(&b'/'));
        if !matches {
            continue;
        }
        let better = best.is_none_or(|(best_path, _, _)| path.len() > best_path.len());
        if better {
            best = Some((path, is_dir, is_common));
        }
    }
    match best {
        Some((path, is_dir, is_common)) => {
            let rest = &normalized[path.len()..];
            if rest.is_empty() || is_dir { is_common } else { false }
        }
        None => false,
    }
}

fn git_path_string(world: World<'_>, _state: &State, arg: &[u8]) -> Result<Vec<u8>> {
    let mut buf = repo_git_dir_string(world);
    if !buf.is_empty() && buf.last() != Some(&b'/') {
        buf.push(b'/');
    }
    let gitdir_len = buf.len();
    buf.extend_from_slice(arg);
    let base = buf[gitdir_len..].to_vec();
    if is_dir_file(&base, b"info", b"grafts") {
        buf = graft_file_string(world);
    } else if base == b"index" {
        buf = index_file_string(world);
    } else if dir_prefix(&base, b"objects") {
        let objects = object_path_string(world);
        buf = replace_dir(&buf, gitdir_len + 7, &objects);
    } else if let Some(hooks) = hooks_path(world)?
        && dir_prefix(&base, b"hooks")
    {
        buf = replace_dir(&buf, gitdir_len + 5, &hooks);
    } else if different_commondir(world) {
        let mut work = base.clone();
        let has_lock = work.ends_with(b".lock");
        if has_lock {
            work.truncate(work.len() - b".lock".len());
        }
        if base_is_common(&work) {
            buf = replace_dir(&buf, gitdir_len, &common_dir_string(world));
        }
    }
    if let Some(rest) = buf.strip_prefix(b"./") {
        let mut start = 0;
        while rest.get(start) == Some(&b'/') {
            start += 1;
        }
        buf = rest[start..].to_vec();
    }
    Ok(buf)
}

fn ref_is_hidden(hidden: &[Vec<u8>], refname: &[u8], refname_full: &[u8]) -> bool {
    for match_pattern in hidden.iter().rev() {
        let mut pattern: &[u8] = match_pattern;
        let mut negated = false;
        if let Some(rest) = pattern.strip_prefix(b"!") {
            negated = true;
            pattern = rest;
        }
        let subject = if let Some(rest) = pattern.strip_prefix(b"^") {
            pattern = rest;
            refname_full
        } else {
            refname
        };
        if let Some(rest) = subject.strip_prefix(pattern)
            && (rest.is_empty() || rest[0] == b'/')
        {
            return !negated;
        }
    }
    false
}

fn ref_excluded(exclusions: &Exclusions, name: &[u8]) -> bool {
    let flags = wildmatch::Flags { ignore_case: false, pathname: false };
    if exclusions.patterns.iter().any(|pattern| wildmatch::matches(pattern, name, flags)) {
        return true;
    }
    ref_is_hidden(&exclusions.hidden, name, name)
}

fn show_refs_filtered(
    world: World<'_>,
    state: &mut State,
    output: &mut Vec<u8>,
    list_prefix: &[u8],
    pattern: Option<&[u8]>,
    trim: usize,
) -> Result<()> {
    let references = world.refs.list(list_prefix)?;
    let flags = wildmatch::Flags { ignore_case: false, pathname: false };
    for reference in references {
        if let Some(pattern) = pattern
            && !wildmatch::matches(pattern, &reference.name, flags)
        {
            continue;
        }
        let name = reference.name.get(trim..).unwrap_or(&reference.name).to_vec();
        if ref_excluded(&state.exclusions, &name) {
            continue;
        }
        show_rev(world, state, output, NORMAL, &reference.oid, Some(&name))?;
    }
    Ok(())
}

fn show_refs(
    world: World<'_>,
    state: &mut State,
    output: &mut Vec<u8>,
    prefix: &[u8],
    pattern: Option<Option<&[u8]>>,
    trim: usize,
) -> Result<()> {
    let pattern = pattern.flatten();
    show_refs_filtered(world, state, output, prefix, pattern, trim)
}

fn show_ref_pattern(
    world: World<'_>,
    state: &mut State,
    output: &mut Vec<u8>,
    pattern: Option<&[u8]>,
    prefix: Option<&[u8]>,
) -> Result<()> {
    let trim = prefix.map_or(0, <[u8]>::len);
    let list_prefix = prefix.unwrap_or(b"refs/");
    let real = pattern.map(|pattern| {
        let mut real = Vec::new();
        if prefix.is_none() && !pattern.starts_with(b"refs/") {
            real.extend_from_slice(b"refs/");
        } else if let Some(prefix) = prefix {
            real.extend_from_slice(prefix);
        }
        real.extend_from_slice(pattern);
        if !pattern.iter().any(|&byte| matches!(byte, b'?' | b'*' | b'[')) {
            if real.last() != Some(&b'/') {
                real.push(b'/');
            }
            real.push(b'*');
        }
        real
    });
    show_refs_filtered(world, state, output, list_prefix, real.as_deref(), trim)
}

fn read_bisect_terms(world: World<'_>) -> Result<(Vec<u8>, Vec<u8>)> {
    let path = world.repository.git_dir.join("BISECT_TERMS");
    let display = path.as_os_str().as_bytes();
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((b"bad".to_vec(), b"good".to_vec()));
        }
        Err(error) => {
            return Err(Error::Fatal(message([
                &"could not read file '" as _,
                &display as _,
                &format!("': {}", errno_text(&error)) as _,
            ])));
        }
    };
    let mut lines = data.split(|&byte| byte == b'\n');
    let bad = lines.next().unwrap_or_default().to_vec();
    if bad.is_empty() && data.is_empty() {
        return Err(Error::Fatal(message([
            &"could not read bad term from file '" as _,
            &display as _,
            &"'" as _,
        ])));
    }
    let good = match lines.next() {
        Some(good) => good.to_vec(),
        None => {
            return Err(Error::Fatal(message([
                &"could not read good term from file '" as _,
                &display as _,
                &"'" as _,
            ])));
        }
    };
    if good.is_empty() && !data.ends_with(b"\n\n") {
        return Err(Error::Fatal(message([
            &"could not read good term from file '" as _,
            &display as _,
            &"'" as _,
        ])));
    }
    Ok((bad, good))
}

fn show_bisect(world: World<'_>, state: &mut State, output: &mut Vec<u8>) -> Result<()> {
    let (bad, good) = read_bisect_terms(world)?;
    let bad_prefix = [b"refs/bisect/".as_slice(), &bad].concat();
    show_refs_filtered(world, state, output, &bad_prefix, None, 0)?;
    let good_prefix = [b"refs/bisect/".as_slice(), &good].concat();
    for reference in world.refs.list(&good_prefix)? {
        show_rev(world, state, output, REVERSED, &reference.oid, Some(&reference.name))?;
    }
    Ok(())
}

fn apply_exclude_hidden(world: World<'_>, state: &mut State, section: &[u8]) -> Result<()> {
    if !matches!(section, b"fetch" | b"receive" | b"uploadpack") {
        return Err(Error::Fatal(message([
            &"unsupported section for hidden refs: " as _,
            &section as _,
        ])));
    }
    if state.exclusions.hidden_configured {
        return Err(Error::fatal("--exclude-hidden= passed more than once"));
    }
    state.exclusions.hidden_configured = true;
    let specific = [section, b".hiderefs"].concat();
    for entry in world.repository.config.entries() {
        if entry.key.eq_ignore_ascii_case(b"transfer.hiderefs")
            || entry.key.eq_ignore_ascii_case(&specific)
        {
            let value = entry.string()?.to_vec();
            let mut value = value;
            while value.last() == Some(&b'/') {
                value.pop();
            }
            state.exclusions.hidden.push(value);
        }
    }
    Ok(())
}

fn resolve_with_hint(
    world: World<'_>,
    state: &State,
    name: &[u8],
    hint: Hint,
) -> Result<Option<Oid>> {
    let options = NameOptions { hint, ..NameOptions::default() };
    Ok(match resolve_any(world, state, name, &options)? {
        Answer::Found(named) => Some(named.oid),
        _ => None,
    })
}

fn try_difference(
    world: World<'_>,
    state: &mut State,
    output: &mut Vec<u8>,
    arg: &[u8],
) -> Result<bool> {
    let Some(dotdot) = arg.windows(2).position(|pair| pair == b"..") else { return Ok(false) };
    let mut start = arg[..dotdot].to_vec();
    let start_is_default = start.is_empty();
    if start_is_default {
        start = b"HEAD".to_vec();
    }
    let mut rest = &arg[dotdot + 2..];
    let symmetric = rest.first() == Some(&b'.');
    if symmetric {
        rest = &rest[1..];
    }
    let end_is_default = rest.is_empty();
    let end = if end_is_default { b"HEAD".to_vec() } else { rest.to_vec() };
    if start_is_default && end_is_default && !symmetric {
        return Ok(false);
    }
    let Some(start_oid) = resolve_with_hint(world, state, &start, Hint::Committish)? else {
        return Ok(false);
    };
    let Some(end_oid) = resolve_with_hint(world, state, &end, Hint::Committish)? else {
        return Ok(false);
    };
    let mut merge_bases = Vec::new();
    if symmetric {
        let names = names_for(world, state);
        let Some(start_commit) = names.peel_to_commit(&start_oid)? else { return Ok(false) };
        let Some(end_commit) = names.peel_to_commit(&end_oid)? else { return Ok(false) };
        merge_bases = names.merge_bases(&start_commit, &end_commit)?;
    }
    show_rev(world, state, output, NORMAL, &end_oid, Some(&end))?;
    show_rev(world, state, output, if symmetric { NORMAL } else { REVERSED }, &start_oid, Some(&start))?;
    for base in merge_bases {
        show_rev(world, state, output, REVERSED, &base, None)?;
    }
    Ok(true)
}

fn try_parent_shorthands(
    world: World<'_>,
    state: &mut State,
    output: &mut Vec<u8>,
    arg: &[u8],
) -> Result<bool> {
    let (mark_at, mark_kind) = if let Some(at) = arg.windows(2).position(|pair| pair == b"^!") {
        (at, 0u8)
    } else if let Some(at) = arg.windows(2).position(|pair| pair == b"^@") {
        (at, 1u8)
    } else if let Some(at) = arg.windows(2).position(|pair| pair == b"^-") {
        (at, 2u8)
    } else {
        return Ok(false);
    };
    let tail = &arg[mark_at + 2..];
    let mut include_rev = false;
    let mut include_parents = false;
    let mut exclude_parent = 0usize;
    match mark_kind {
        0 => {
            if !tail.is_empty() {
                return Ok(false);
            }
            include_rev = true;
        }
        1 => {
            if !tail.is_empty() {
                return Ok(false);
            }
            include_parents = true;
        }
        _ => {
            include_rev = true;
            exclude_parent = 1;
            if !tail.is_empty() {
                if !tail.iter().all(u8::is_ascii_digit) {
                    return Ok(false);
                }
                let text = std::str::from_utf8(tail).unwrap_or_default();
                let Ok(number) = text.parse::<usize>() else { return Ok(false) };
                if number == 0 {
                    return Ok(false);
                }
                exclude_parent = number;
            }
        }
    }
    let base = &arg[..mark_at];
    let Some(oid) = resolve_with_hint(world, state, base, Hint::Committish)? else {
        return Ok(false);
    };
    let names = names_for(world, state);
    let Some(commit_oid) = names.peel_to_commit(&oid)? else { return Ok(false) };
    let Some(parents) = names.commit_parents(&commit_oid)? else { return Ok(false) };
    if exclude_parent != 0 && exclude_parent > parents.len() {
        return Ok(false);
    }
    if include_rev {
        show_rev(world, state, output, NORMAL, &oid, Some(base))?;
    }
    for (index, parent) in parents.iter().enumerate() {
        let parent_number = index + 1;
        if exclude_parent != 0 && parent_number != exclude_parent {
            continue;
        }
        let name = if state.symbolic != 0 {
            Some([base, b"^", parent_number.to_string().as_bytes()].concat())
        } else {
            None
        };
        let kind = if include_parents { NORMAL } else { REVERSED };
        show_rev(world, state, output, kind, parent, name.as_deref())?;
    }
    Ok(true)
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..)?.first_chunk::<4>().map(|bytes| u32::from_be_bytes(*bytes))
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    data.get(at..)?.first_chunk::<2>().map(|bytes| u16::from_be_bytes(*bytes))
}

fn skip_varint(data: &[u8]) -> Option<usize> {
    for (at, byte) in data.iter().enumerate() {
        if byte & 0x80 == 0 {
            return Some(at + 1);
        }
    }
    None
}

fn split_index_base(data: &[u8], hash: HashKind) -> Result<Option<Oid>> {
    let failed = || Error::fatal("Could not read the index");
    if data.len() < 12 + hash.raw_len() || !data.starts_with(b"DIRC") {
        return Err(failed());
    }
    let version = read_u32(data, 4).ok_or_else(failed)?;
    if !(2..=4).contains(&version) {
        return Err(failed());
    }
    let count = read_u32(data, 8).ok_or_else(failed)?;
    let raw = hash.raw_len();
    let mut at = 12usize;
    let mut previous = Vec::new();
    for _ in 0..count {
        let start = at;
        let fixed = 40 + raw + 2;
        if data.len() < at + fixed {
            return Err(failed());
        }
        let flags = read_u16(data, at + 40 + raw).ok_or_else(failed)?;
        at += fixed;
        if flags & 0x4000 != 0 {
            if data.len() < at + 2 {
                return Err(failed());
            }
            at += 2;
        }
        let mut path = Vec::new();
        if version == 4 {
            let used = skip_varint(&data[at..]).ok_or_else(failed)?;
            at += used;
            let end = data[at..].iter().position(|&byte| byte == 0).ok_or_else(failed)?;
            path.extend_from_slice(&data[at..at + end]);
            at += end + 1;
            previous = path;
        } else {
            let end = data[at..].iter().position(|&byte| byte == 0).ok_or_else(failed)?;
            path.extend_from_slice(&data[at..at + end]);
            at += end + 1;
            let length = at - start;
            let padded = length.next_multiple_of(8);
            at = start + padded;
            if data.len() < at {
                return Err(failed());
            }
            previous = path;
        }
    }
    let _ = previous;
    while at + 8 <= data.len() {
        let signature = &data[at..at + 4];
        let size = read_u32(data, at + 4).ok_or_else(failed)? as usize;
        let content_start = at + 8;
        let content = data.get(content_start..content_start + size).ok_or_else(failed)?;
        if signature == b"link" {
            let base = content.get(..raw).and_then(|bytes| Oid::from_raw(hash, bytes)).ok_or_else(failed)?;
            return Ok((!base.is_null()).then_some(base));
        }
        at = content_start + size;
    }
    Ok(None)
}

fn shared_index_path(world: World<'_>) -> Result<Option<Vec<u8>>> {
    let index_path = Index::path(world.repository, world.environment, world.directory);
    let data = match fs::read(&index_path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Error::fatal("Could not read the index")),
    };
    let Some(base) = split_index_base(&data, world.repository.format.hash)? else {
        return Ok(None);
    };
    let hex = base.to_string();
    Ok(Some(git_path_string(world, &State::new(), ["sharedindex.", &hex].concat().as_bytes())?))
}

fn sanitized_environment(world: World<'_>) -> Environment {
    let mut environment = world.environment.clone();
    for name in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        environment.remove(name);
    }
    environment
}

fn superproject_working_tree(world: World<'_>) -> Result<Option<Vec<u8>>> {
    let Some(work_tree) = &world.repository.work_tree else { return Ok(None) };
    let Ok(target) = fs::canonicalize(work_tree) else { return Ok(None) };
    let Some(one_up) = target.parent().map(Path::to_path_buf) else { return Ok(None) };
    let environment = sanitized_environment(world);
    let super_repository = match Repository::discover(&environment, &one_up)? {
        xgit_core::repository::Discovery::Found(repository) => repository,
        xgit_core::repository::Discovery::NotFound(_) => return Ok(None),
    };
    let Some(super_root) = super_repository.work_tree.as_deref() else { return Ok(None) };
    let target_bytes = target.as_os_str().as_bytes();
    let root_bytes = super_root.as_os_str().as_bytes();
    let prefix = if target_bytes.starts_with(root_bytes) && target_bytes.get(root_bytes.len()) == Some(&b'/') {
        &target_bytes[root_bytes.len() + 1..]
    } else {
        return Ok(None);
    };
    let index_path = Index::path(&super_repository, &environment, super_root);
    let notices = xgit_core::odb::Notices::default();
    let Ok(index) = Index::read(&index_path, super_repository.format.hash, &notices) else {
        return Ok(None);
    };
    let is_gitlink = index.entries().iter().any(|entry| entry.path == prefix && entry.mode == Mode::GITLINK);
    if !is_gitlink {
        return Ok(None);
    }
    Ok(Some(root_bytes.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("xgit-rev-parse-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::create_dir_all(root.join(".git/refs")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        root
    }

    fn git_path(root: &Path, setting: Option<&str>, path: &str) -> (Result<u8>, String) {
        let mut environment = Environment::default();
        environment.set("GIT_DIR", root.join(".git"));
        environment.set("GIT_WORK_TREE", root);
        environment.set("HOME", root.join("home"));
        environment.set("GIT_CONFIG_NOSYSTEM", "1");
        environment.set("GIT_CONFIG_GLOBAL", "/dev/null");
        if let Some(value) = setting {
            environment.push_config(b"core.hooksPath", Some(value.as_bytes()));
        }
        let words: Vec<OsString> = ["--git-path", path].iter().map(OsString::from).collect();
        let mut out = Vec::new();
        let result = run(&mut Context::new(environment, &mut out), &words);
        (result, String::from_utf8(out).unwrap())
    }

    #[test]
    fn hooks_path_expands_like_a_config_path() {
        let root = repository("hooks-path");
        let home = root.join("home");
        assert_eq!(
            git_path(&root, Some("~/here/.githooks"), "hooks"),
            (Ok(0), format!("{}\n", home.join("here/.githooks").display()))
        );
        assert_eq!(git_path(&root, Some("rel/hooks"), "hooks"), (Ok(0), "rel/hooks\n".to_owned()));
        assert_eq!(git_path(&root, Some(""), "hooks"), (Ok(0), "./\n".to_owned()));
        match git_path(&root, Some("~no-such-account-xgit/x"), "hooks").0 {
            Err(Error::Fatal(text)) => {
                assert_eq!(text.as_slice(), b"failed to expand user dir in: '~no-such-account-xgit/x'")
            }
            other => panic!("unexpected result: {other:?}"),
        }
        assert_eq!(
            git_path(&root, None, "hooks"),
            (Ok(0), format!("{}\n", root.join(".git/hooks").display()))
        );
        fs::remove_dir_all(root).unwrap();
    }
}
