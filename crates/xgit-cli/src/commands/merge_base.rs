//! `git merge-base`: find best common ancestors for merges.
//!
//! Behavior follows upstream `builtin/merge-base.c`.

use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::object::ObjectKind;
use xgit_core::object_name::{Answer, Hint, ObjectNames, Options};
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::refs::Refs;
use xgit_core::repository::Repository;
use xgit_core::revwalk::Walk;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Parsed, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    All,
    Octopus,
    Independent,
    IsAncestor,
    ForkPoint,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git merge-base [-a | --all] <commit> <commit>...",
        "git merge-base [-a | --all] --octopus <commit>...",
        "git merge-base --is-ancestor <commit> <commit>",
        "git merge-base --independent <commit>...",
        "git merge-base --fork-point <ref> [<commit>]",
    ],
    options: &[
        Opt::new(Id::All, "a", "all", "output all common ancestors"),
        Opt::new(Id::Octopus, "", "octopus", "find ancestors for a single n-way merge").mode(),
        Opt::new(Id::Independent, "", "independent", "list revs not reachable from others").mode(),
        Opt::new(Id::IsAncestor, "", "is-ancestor", "is the first one ancestor of the other?").mode(),
        Opt::new(Id::ForkPoint, "", "fork-point", "find where <commit> forked from reflog of <ref>").mode(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Default,
    Octopus,
    Independent,
    IsAncestor,
    ForkPoint,
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let directory = directory.as_path();
    let Context { environment, out, .. } = context;
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, environment, directory, &refs)?;
    let names = ObjectNames::new(&repository, environment, directory, &refs, &odb);
    let result = execute(&parsed, &repository, environment, directory, &refs, &odb, &names, &mut **out);
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    result
}

fn execute(
    parsed: &Parsed<Id>,
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    names: &ObjectNames<'_>,
    out: &mut dyn Write,
) -> Result<u8> {
    let mut show_all = false;
    let mut mode = Mode::Default;
    for event in &parsed.events {
        match event.id {
            Id::All => show_all = !event.negated,
            Id::Octopus => mode = Mode::Octopus,
            Id::Independent => mode = Mode::Independent,
            Id::IsAncestor => mode = Mode::IsAncestor,
            Id::ForkPoint => mode = Mode::ForkPoint,
        }
    }
    let arguments = &parsed.arguments;
    let mut walk = Walk::new(odb, repository, environment, directory);
    if mode == Mode::IsAncestor {
        if arguments.len() < 2 {
            return Err(SYNTAX.misuse(None));
        }
        if show_all {
            return Err(Error::fatal("options '--is-ancestor' and '--all' cannot be used together"));
        }
        return handle_is_ancestor(arguments, names, odb, refs, &mut walk);
    }
    if mode == Mode::Independent {
        if show_all {
            return Err(Error::fatal("options '--independent' and '--all' cannot be used together"));
        }
        return handle_independent(arguments, names, odb, refs, &mut walk, out);
    }
    if mode == Mode::Octopus {
        return handle_octopus(arguments, show_all, names, odb, refs, &mut walk, out);
    }
    if mode == Mode::ForkPoint {
        if arguments.is_empty() || arguments.len() > 2 {
            return Err(SYNTAX.misuse(None));
        }
        return handle_fork_point(arguments, names, odb, refs, &mut walk, out);
    }
    if arguments.len() < 2 {
        return Err(SYNTAX.misuse(None));
    }
    handle_show_merge_base(arguments, show_all, names, odb, refs, &mut walk, out)
}

fn resolve_arguments(
    arguments: &[OsString],
    names: &ObjectNames<'_>,
    odb: &Odb,
    refs: &Refs,
) -> Result<Vec<Oid>> {
    let mut commits = Vec::with_capacity(arguments.len());
    for argument in arguments {
        commits.push(commit_reference(argument.as_bytes(), names, odb, refs)?);
    }
    Ok(commits)
}

/// Upstream `get_commit_reference`: any object name for an id, then a commit through tags.
fn commit_reference(name: &[u8], names: &ObjectNames<'_>, odb: &Odb, refs: &Refs) -> Result<Oid> {
    let oid = match names.resolve(name, &Options { hint: Hint::Any, ..Options::default() })? {
        Answer::Found(named) => named.oid,
        _ => return Err(Error::Fatal(message([&"Not a valid object name " as _, &name as _]))),
    };
    match peel_commit(&oid, names, odb, refs)? {
        Some(commit) => Ok(commit),
        None => Err(Error::Fatal(message([&"Not a valid commit name " as _, &name as _]))),
    }
}

/// Upstream `lookup_commit_reference`: the commit a tag chain leads to, reporting another
/// kind of object as upstream does.
fn peel_commit(oid: &Oid, names: &ObjectNames<'_>, odb: &Odb, refs: &Refs) -> Result<Option<Oid>> {
    if let Some(commit) = names.peel_to_commit(oid)? {
        return Ok(Some(commit));
    }
    let Some(info) = odb.info(oid)? else { return Ok(None) };
    let kind = if info.kind == ObjectKind::Tag {
        odb.peel_tags(oid)?.map_or(ObjectKind::Tag, |(_, object)| object.kind)
    } else {
        info.kind
    };
    let text = message([
        &"object " as _,
        &oid.to_string() as _,
        &" is a " as _,
        &kind.name() as _,
        &", not a commit" as _,
    ]);
    refs.notices().error(text);
    Ok(None)
}

fn handle_show_merge_base(
    arguments: &[OsString],
    show_all: bool,
    names: &ObjectNames<'_>,
    odb: &Odb,
    refs: &Refs,
    walk: &mut Walk<'_>,
    out: &mut dyn Write,
) -> Result<u8> {
    let commits = resolve_arguments(arguments, names, odb, refs)?;
    let bases = if show_all {
        walk.merge_bases_many(commits[0], &commits[1..])?
    } else {
        walk.merge_bases_many_first(commits[0], &commits[1..])?
    };
    print_bases(&bases, show_all, out)
}

fn handle_octopus(
    arguments: &[OsString],
    show_all: bool,
    names: &ObjectNames<'_>,
    odb: &Odb,
    refs: &Refs,
    walk: &mut Walk<'_>,
    out: &mut dyn Write,
) -> Result<u8> {
    let commits = resolve_arguments(arguments, names, odb, refs)?;
    let bases = walk.octopus_merge_bases(&commits).map_err(|error| with_status(error, 128))?;
    let bases = walk.reduce_heads(&bases).map_err(|error| with_status(error, 1))?;
    print_bases(&bases, show_all, out)
}

fn handle_independent(
    arguments: &[OsString],
    names: &ObjectNames<'_>,
    odb: &Odb,
    refs: &Refs,
    walk: &mut Walk<'_>,
    out: &mut dyn Write,
) -> Result<u8> {
    let commits = resolve_arguments(arguments, names, odb, refs)?;
    let independent = walk.reduce_heads(&commits).map_err(|error| with_status(error, 1))?;
    if independent.is_empty() {
        return Ok(1);
    }
    for oid in &independent {
        write_oid(oid, out)?;
    }
    Ok(0)
}

fn handle_is_ancestor(
    arguments: &[OsString],
    names: &ObjectNames<'_>,
    odb: &Odb,
    refs: &Refs,
    walk: &mut Walk<'_>,
) -> Result<u8> {
    if arguments.len() != 2 {
        return Err(Error::fatal("--is-ancestor takes exactly two commits"));
    }
    let one = commit_reference(arguments[0].as_bytes(), names, odb, refs)?;
    let two = commit_reference(arguments[1].as_bytes(), names, odb, refs)?;
    let ancestor = walk.is_ancestor(one, two).map_err(|error| with_status(error, 128))?;
    Ok(if ancestor { 0 } else { 1 })
}

fn handle_fork_point(
    arguments: &[OsString],
    names: &ObjectNames<'_>,
    odb: &Odb,
    refs: &Refs,
    walk: &mut Walk<'_>,
    out: &mut dyn Write,
) -> Result<u8> {
    let commit_name = arguments.get(1).map_or(b"HEAD".as_slice(), |value| value.as_bytes());
    let oid = match names.resolve(commit_name, &Options { hint: Hint::Any, ..Options::default() })? {
        Answer::Found(named) => named.oid,
        _ => {
            return Err(Error::Fatal(message([
                &"Not a valid object name: '" as _,
                &commit_name as _,
                &"'" as _,
            ])))
        }
    };
    let derived = peel_commit(&oid, names, odb, refs)?;
    let fork = walk.fork_point(names, refs, arguments[0].as_bytes(), derived)?;
    match fork {
        Some(oid) => {
            write_oid(&oid, out)?;
            Ok(0)
        }
        None => Ok(1),
    }
}

fn print_bases(bases: &[Oid], show_all: bool, out: &mut dyn Write) -> Result<u8> {
    if bases.is_empty() {
        return Ok(1);
    }
    for oid in bases {
        write_oid(oid, out)?;
        if !show_all {
            break;
        }
    }
    Ok(0)
}

fn write_oid(oid: &Oid, out: &mut dyn Write) -> Result<()> {
    let mut line = oid.to_string().into_bytes();
    line.push(b'\n');
    out.write_all(&line).map_err(|error| crate::context::write_error(&error))
}

fn with_status(error: Error, status: u8) -> Error {
    match error {
        Error::Failed { message, .. } => Error::Failed { message, status },
        other => other,
    }
}
