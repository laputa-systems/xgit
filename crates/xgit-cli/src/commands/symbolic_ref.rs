//! `git symbolic-ref`: read, change and delete symbolic refs.
//!
//! Behavior follows upstream `builtin/symbolic-ref.c`.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::error::message;
use xgit_core::odb::Odb;
use xgit_core::refname::{self, RefNameOptions};
use xgit_core::refs::{LogPolicy, NewValue, RefUpdate, Refs, SymbolicPolicy, Target, UpdateContext};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Quiet,
    Delete,
    Short,
    Recurse,
    Message,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git symbolic-ref [-m <reason>] <name> <ref>",
        "git symbolic-ref [-q] [--short] [--no-recurse] <name>",
        "git symbolic-ref --delete [-q] <name>",
    ],
    options: &[
        Opt::new(Id::Quiet, "q", "quiet", "suppress error message for non-symbolic (detached) refs"),
        Opt::new(Id::Delete, "d", "delete", "delete symbolic ref"),
        Opt::new(Id::Short, "", "short", "shorten ref output"),
        Opt::new(Id::Recurse, "", "recurse", "recursively dereference (default)"),
        Opt::new(Id::Message, "m", "", "reason of the update").takes("reason").no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

const ALLOW_ONELEVEL: RefNameOptions = RefNameOptions { allow_onelevel: true, refspec_pattern: false };

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut quiet = false;
    let mut delete = false;
    let mut shorten = false;
    let mut recurse = true;
    let mut reason: Option<OsString> = None;
    for event in &parsed.events {
        match event.id {
            Id::Quiet => quiet = !event.negated,
            Id::Delete => delete = !event.negated,
            Id::Short => shorten = !event.negated,
            Id::Recurse => recurse = !event.negated,
            Id::Message => reason = event.value.clone(),
        }
    }
    if reason.as_ref().is_some_and(|reason| reason.is_empty()) {
        return Err(Error::fatal("Refusing to perform update with empty message"));
    }

    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    if delete {
        if parsed.arguments.len() != 1 {
            return Err(SYNTAX.misuse(None));
        }
        return delete_symbolic(context, &repository, &refs, parsed.arguments[0].as_bytes());
    }
    match parsed.arguments.as_slice() {
        [name] => read_symbolic(context, &refs, name.as_bytes(), quiet, shorten, recurse),
        [name, target] => update_symbolic(
            context,
            &repository,
            &refs,
            name.as_bytes(),
            target.as_bytes(),
            reason.as_deref(),
        ),
        _ => Err(SYNTAX.misuse(None)),
    }
}

/// Upstream `refs.h`: how many symbolic refs `refs_resolve_ref_unsafe` follows.
const SYMREF_MAXDEPTH: usize = 5;

fn no_such(name: &[u8]) -> Error {
    Error::Fatal(message([&"No such ref: " as _, &name as _]))
}

fn read_symbolic(
    context: &mut Context<'_>,
    refs: &Refs,
    name: &[u8],
    quiet: bool,
    shorten: bool,
    recurse: bool,
) -> Result<u8> {
    if !refname::check_refname_format(name, ALLOW_ONELEVEL) {
        return Err(no_such(name));
    }
    let not_symbolic = || {
        if quiet {
            Error::Status(1)
        } else {
            Error::Fatal(message([&"ref " as _, &name as _, &" is not a symbolic ref" as _]))
        }
    };
    let mut current = name.to_vec();
    let mut is_symbolic = false;
    for step in 0..SYMREF_MAXDEPTH {
        let target = match refs.read(&current) {
            Ok(target) => target,
            Err(_) => return Err(no_such(name)),
        };
        match target {
            Some(Target::Symbolic(next)) => {
                if step == 0 {
                    if !recurse {
                        return print_target(context, refs, &next, shorten);
                    }
                    is_symbolic = true;
                }
                if !refname::check_refname_format(&next, ALLOW_ONELEVEL) {
                    return Err(no_such(name));
                }
                current = next;
            }
            Some(Target::Oid(_)) | None => {
                if !is_symbolic {
                    return Err(not_symbolic());
                }
                return print_target(context, refs, &current, shorten);
            }
            Some(Target::Broken) => return Err(no_such(name)),
        }
    }
    Err(no_such(name))
}

fn print_target(context: &mut Context<'_>, refs: &Refs, target: &[u8], shorten: bool) -> Result<u8> {
    let printed = if shorten { refs.shorten(target, false)? } else { target.to_vec() };
    context.write(&[&printed[..], b"\n"].concat())?;
    Ok(0)
}

fn delete_symbolic(
    context: &mut Context<'_>,
    repository: &xgit_core::repository::Repository,
    refs: &Refs,
    name: &[u8],
) -> Result<u8> {
    if !refname::check_refname_format(name, ALLOW_ONELEVEL) {
        return Err(no_such(name));
    }
    match refs.read(name) {
        Ok(Some(Target::Symbolic(_))) => {}
        Ok(Some(Target::Broken)) | Err(_) => return Err(no_such(name)),
        Ok(Some(Target::Oid(_)) | None) => {
            return Err(Error::Fatal(message([
                &"Cannot delete " as _,
                &name as _,
                &", not a symbolic ref" as _,
            ])));
        }
    }
    if name == b"HEAD" {
        return Err(Error::fatal("deleting 'HEAD' is not allowed"));
    }
    let change = RefUpdate {
        name: name.to_vec(),
        new: Some(NewValue::Deleted),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Configured,
        message: Vec::new(),
    };
    update(context, repository, refs, change)
}

fn update_symbolic(
    context: &mut Context<'_>,
    repository: &xgit_core::repository::Repository,
    refs: &Refs,
    name: &[u8],
    target: &[u8],
    reason: Option<&std::ffi::OsStr>,
) -> Result<u8> {
    if name == b"HEAD" && !target.starts_with(b"refs/") {
        return Err(Error::fatal("Refusing to point HEAD outside of refs/"));
    }
    if !refname::check_refname_format(target, ALLOW_ONELEVEL) {
        return Err(Error::Fatal(message([
            &"Refusing to set '" as _,
            &name as _,
            &"' to invalid ref '" as _,
            &target as _,
            &"'" as _,
        ])));
    }
    let change = RefUpdate {
        name: name.to_vec(),
        new: Some(NewValue::Symbolic(target.to_vec())),
        old: None,
        symbolic: SymbolicPolicy::Replace,
        log: LogPolicy::Configured,
        message: reason.map(|reason| reason.as_bytes()).unwrap_or_default().to_vec(),
    };
    update(context, repository, refs, change)
}

fn update(
    context: &Context<'_>,
    repository: &xgit_core::repository::Repository,
    refs: &Refs,
    change: RefUpdate,
) -> Result<u8> {
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(repository, &context.environment, &directory, refs)?;
    let update_context = UpdateContext { repository, environment: &context.environment, odb: &odb };
    match refs.update(vec![change], &update_context) {
        Ok(()) => Ok(0),
        Err(Error::Fatal(message)) => Err(Error::Failed { message, status: 1 }),
        Err(error) => Err(error),
    }
}
