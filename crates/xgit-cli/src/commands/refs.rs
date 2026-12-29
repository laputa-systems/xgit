//! `git refs`: read, verify, optimize, migrate and write references.
//!
//! Behavior follows upstream `builtin/refs.c`.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use xgit_core::environment::Environment;
use xgit_core::error::message;
use xgit_core::object_name::{Answer, ObjectNames, Options as ResolveOptions};
use xgit_core::odb::Odb;
use xgit_core::oid::{HashKind, Oid};
use xgit_core::refname::{self, RefNameOptions};
use xgit_core::refs::{
    LogPolicy, NewValue, OldValue, RefUpdate, Refs, Resolution, SymbolicPolicy, UpdateContext,
};
use xgit_core::repository::{RefFormat, Repository};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Opt, Rules, Syntax};

const REFS_MIGRATE_USAGE: &str =
    "git refs migrate --ref-storage-format=<format> [--no-reflog] [--dry-run]";
const REFS_VERIFY_USAGE: &str = "git refs verify [--strict] [--verbose]";
const REFS_EXISTS_USAGE: &str = "git refs exists <ref>";
const REFS_OPTIMIZE_USAGE: &str =
    "git refs optimize [--all] [--no-prune] [--auto] [--include <pattern>] [--exclude <pattern>]";
const REFS_CREATE_USAGE: &str =
    "git refs create [--message=<reason>] [--no-deref] [--create-reflog] <ref> <new-value>";
const REFS_DELETE_USAGE: &str = "git refs delete [--message=<reason>] [--no-deref] <ref> [<old-value>]";
const REFS_UPDATE_USAGE: &str =
    "git refs update [--message=<reason>] [--no-deref] [--create-reflog] <ref> <new-value> [<old-value>]";
const REFS_RENAME_USAGE: &str = "git refs rename [--message=<reason>] <old-ref> <new-ref>";
const REFS_LIST_USAGE: &str = concat!(
    "git refs list [--count=<count>] [--shell|--perl|--python|--tcl]\n",
    "                         [(--sort=<key>)...] [--format=<format>]\n",
    "                         [--include-root-refs] [--points-at=<object>]\n",
    "                         [--merged[=<object>]] [--no-merged[=<object>]]\n",
    "                         [--contains[=<object>]] [--no-contains[=<object>]]\n",
    "                         [(--exclude=<pattern>)...] [--start-after=<marker>]\n",
    "                         [ --stdin | (<pattern>...)]"
);

static TOP_SYNTAX: Syntax<()> = Syntax {
    usage: &[
        REFS_MIGRATE_USAGE,
        REFS_VERIFY_USAGE,
        REFS_OPTIMIZE_USAGE,
        REFS_LIST_USAGE,
        REFS_EXISTS_USAGE,
        REFS_CREATE_USAGE,
        REFS_DELETE_USAGE,
        REFS_UPDATE_USAGE,
        REFS_RENAME_USAGE,
    ],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: true, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = TOP_SYNTAX.parse(&context.environment, arguments)?;
    let Some((word, rest)) = parsed.arguments.split_first() else {
        return Err(TOP_SYNTAX.misuse(None));
    };
    match word.as_bytes() {
        b"migrate" => migrate(context, rest),
        b"verify" => verify(context, rest),
        b"optimize" => optimize(context, rest),
        b"list" => list(context, rest),
        b"exists" => exists(context, rest),
        b"create" => create(context, rest),
        b"delete" => delete(context, rest),
        b"update" => update(context, rest),
        b"rename" => rename(context, rest),
        _ => Err(TOP_SYNTAX.misuse(Some(&message([
            &"unknown subcommand: `" as _,
            &word.as_os_str() as _,
            &"'" as _,
        ])))),
    }
}

fn reword_usage(error: Error, from: &[u8], to: &[u8]) -> Error {
    match error {
        Error::Usage { text, requested } => Error::Usage { text: replace_bytes(&text, from, to), requested },
        other => other,
    }
}

fn replace_bytes(text: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    if from.is_empty() {
        return text.to_vec();
    }
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.windows(from.len()).position(|window| window == from) {
        out.extend_from_slice(&rest[..at]);
        out.extend_from_slice(to);
        rest = &rest[at + from.len()..];
    }
    out.extend_from_slice(rest);
    out
}

fn list(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    super::for_each_ref::run(context, arguments)
        .map_err(|error| reword_usage(error, b"git for-each-ref", b"git refs list"))
}

fn optimize(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    super::pack_refs::run(context, arguments)
        .map_err(|error| reword_usage(error, b"git pack-refs", b"git refs optimize"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MigrateId {
    RefStorageFormat,
    RefFormat,
    DryRun,
    NoReflog,
}

static MIGRATE_SYNTAX: Syntax<MigrateId> = Syntax {
    usage: &[REFS_MIGRATE_USAGE],
    options: &[
        Opt::new(
            MigrateId::RefStorageFormat,
            "",
            "ref-storage-format",
            "specify the reference storage format to convert to",
        )
        .takes("format")
        .no_negation(),
        Opt::new(
            MigrateId::RefFormat,
            "",
            "ref-format",
            "specify the reference storage format to convert to",
        )
        .takes("format")
        .no_negation()
        .hidden(),
        Opt::new(MigrateId::DryRun, "", "dry-run", "perform a non-destructive dry-run"),
        Opt::new(MigrateId::NoReflog, "", "no-reflog", "drop reflogs entirely during the migration"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn migrate(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = MIGRATE_SYNTAX.parse(&context.environment, arguments)?;
    let mut format_text: Option<Vec<u8>> = None;
    let mut dry_run = false;
    let mut skip_reflog = false;
    for event in &parsed.events {
        match event.id {
            MigrateId::RefStorageFormat | MigrateId::RefFormat => {
                format_text = event.value.as_ref().map(|value| value.as_bytes().to_vec());
            }
            MigrateId::DryRun => dry_run = !event.negated,
            MigrateId::NoReflog => skip_reflog = !event.negated,
        }
    }
    if !parsed.arguments.is_empty() {
        return Err(options::usage("too many arguments"));
    }
    let Some(format_text) = format_text else {
        return Err(options::usage("missing --ref-storage-format=<format>"));
    };
    let Some(format) = RefFormat::from_name(&format_text) else {
        return Err(Error::Failed {
            message: message([&"unknown ref storage format '" as _, &format_text as _, &"'" as _]),
            status: 1,
        });
    };
    let repository = context.repository()?;
    if repository.format.refs == format {
        return Err(Error::Failed {
            message: message([&"repository already uses '" as _, &format.name().as_bytes() as _, &"' format" as _]),
            status: 1,
        });
    }
    let result = xgit_core::refs_migrate::migrate(
        &repository,
        &context.environment,
        xgit_core::refs_migrate::Options { format, dry_run, skip_reflog },
    );
    match result {
        Ok(Some(path)) => {
            let mut line = b"Finished dry-run migration of refs, the result can be found at '".to_vec();
            line.extend_from_slice(&shown_path(&repository, &path));
            line.extend_from_slice(b"'\n");
            context.write(&line)?;
            Ok(0)
        }
        Ok(None) => Ok(0),
        Err(Error::Unsupported(what)) => Err(Error::Unsupported(what)),
        Err(Error::Failed { message, status }) => Err(Error::Failed { message, status }),
        Err(Error::Fatal(message)) => Err(Error::Failed { message, status: 1 }),
        Err(other) => Err(other),
    }
}

fn shown_path(repository: &Repository, path: &std::path::Path) -> Vec<u8> {
    if let Some(root) = &repository.work_tree
        && let Ok(relative) = path.strip_prefix(root)
    {
        return relative.as_os_str().as_bytes().to_vec();
    }
    path.as_os_str().as_bytes().to_vec()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifyId {
    Verbose,
    Strict,
}

static VERIFY_SYNTAX: Syntax<VerifyId> = Syntax {
    usage: &[REFS_VERIFY_USAGE],
    options: &[
        Opt::new(VerifyId::Verbose, "", "verbose", "be verbose"),
        Opt::new(VerifyId::Strict, "", "strict", "enable strict checking"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn verify(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = VERIFY_SYNTAX.parse(&context.environment, arguments)?;
    if !parsed.arguments.is_empty() {
        return Err(options::usage("'git refs verify' takes no arguments"));
    }
    let mut verbose = false;
    let mut strict = false;
    for event in &parsed.events {
        let value = !event.negated;
        match event.id {
            VerifyId::Verbose => verbose = value,
            VerifyId::Strict => strict = value,
        }
    }
    let repository = context.repository()?;
    let flags = xgit_core::fsck::Flags { strict, verbose, ..xgit_core::fsck::Flags::default() };
    let outcome = xgit_core::fsck::verify_refs(&repository, &context.environment, &flags)?;
    let _ = io::stderr().lock().write_all(&outcome.stderr);
    Ok(outcome.status)
}

static EXISTS_SYNTAX: Syntax<()> = Syntax {
    usage: &[REFS_EXISTS_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn exists(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = EXISTS_SYNTAX.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 1 {
        return Err(Error::fatal("'git refs exists' requires a reference"));
    }
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let name = parsed.arguments[0].as_bytes();
    match raw_ref_exists(&refs, name) {
        Ok(true) => Ok(0),
        Ok(false) => Err(Error::Failed { message: b"reference does not exist".to_vec(), status: 2 }),
        Err(error @ Error::Unsupported(_)) => Err(error),
        Err(Error::Fatal(text)) | Err(Error::Failed { message: text, .. }) => Err(Error::Failed {
            message: message([&"failed to look up reference: " as _, &text as _]),
            status: 1,
        }),
        Err(other) => Err(other),
    }
}

fn raw_ref_exists(refs: &Refs, name: &[u8]) -> Result<bool> {
    if refs.read(name)?.is_some() {
        return Ok(true);
    }
    if refname::check_refname_format(name, RefNameOptions { allow_onelevel: true, refspec_pattern: false }) {
        return Ok(false);
    }
    for entry in refs.list_all(b"refs/")? {
        let listed = match &entry {
            Ok(reference) => &reference.name,
            Err(unresolved) => &unresolved.name,
        };
        if listed.as_slice() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CreateId {
    Message,
    NoDeref,
    CreateReflog,
}

static CREATE_SYNTAX: Syntax<CreateId> = Syntax {
    usage: &[REFS_CREATE_USAGE],
    options: &[
        Opt::new(CreateId::Message, "", "message", "reason of the update").takes("reason"),
        Opt::new(CreateId::NoDeref, "", "no-deref", "update <refname> not the one it points to"),
        Opt::new(CreateId::CreateReflog, "", "create-reflog", "create a reflog"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn create(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = CREATE_SYNTAX.parse(&context.environment, arguments)?;
    let mut reason: Option<Vec<u8>> = None;
    let mut no_deref = false;
    let mut create_reflog = false;
    for event in &parsed.events {
        match event.id {
            CreateId::Message => {
                reason = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
            CreateId::NoDeref => no_deref = !event.negated,
            CreateId::CreateReflog => create_reflog = !event.negated,
        }
    }
    if parsed.arguments.len() != 2 {
        return Err(options::usage("create requires reference name and an object ID"));
    }
    check_message(&reason)?;
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, directory.as_path(), &refs)?;
    let refname = parsed.arguments[0].as_bytes();
    let new_text = parsed.arguments[1].as_bytes();
    let resolved = resolve_with(&repository, &context.environment, &directory, &refs, &odb, &[new_text])?;
    let Some(newoid) = resolved[0] else {
        return Err(Error::fatal(message([&"invalid object ID: '" as _, &new_text as _, &"'" as _])));
    };
    if newoid.is_null() {
        return Err(Error::fatal("cannot create reference with null new object ID"));
    }
    let update_context =
        UpdateContext { repository: &repository, environment: &context.environment, odb: &odb };
    let update = RefUpdate {
        name: refname.to_vec(),
        new: Some(NewValue::Oid(newoid)),
        old: Some(OldValue::Missing),
        symbolic: if no_deref { SymbolicPolicy::Replace } else { SymbolicPolicy::Follow },
        log: if create_reflog { LogPolicy::Always } else { LogPolicy::Configured },
        message: reason.unwrap_or_default(),
    };
    let result = refs.update(vec![update], &update_context);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    map_update_result(refname, result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdateId {
    Message,
    NoDeref,
    CreateReflog,
}

static UPDATE_SYNTAX: Syntax<UpdateId> = Syntax {
    usage: &[REFS_UPDATE_USAGE],
    options: &[
        Opt::new(UpdateId::Message, "", "message", "reason of the update").takes("reason"),
        Opt::new(UpdateId::NoDeref, "", "no-deref", "update <refname> not the one it points to"),
        Opt::new(UpdateId::CreateReflog, "", "create-reflog", "create a reflog"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn update(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = UPDATE_SYNTAX.parse(&context.environment, arguments)?;
    let mut reason: Option<Vec<u8>> = None;
    let mut no_deref = false;
    let mut create_reflog = false;
    for event in &parsed.events {
        match event.id {
            UpdateId::Message => {
                reason = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
            UpdateId::NoDeref => no_deref = !event.negated,
            UpdateId::CreateReflog => create_reflog = !event.negated,
        }
    }
    if parsed.arguments.len() < 2 || parsed.arguments.len() > 3 {
        return Err(options::usage("update requires reference name, new value and an optional old value"));
    }
    check_message(&reason)?;
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, directory.as_path(), &refs)?;
    let refname = parsed.arguments[0].as_bytes();
    let new_text = parsed.arguments[1].as_bytes();
    let old_text = parsed.arguments.get(2).map(|value| value.as_bytes());
    let mut texts = vec![new_text];
    if let Some(old_text) = old_text {
        texts.push(old_text);
    }
    let resolved = resolve_with(&repository, &context.environment, &directory, &refs, &odb, &texts)?;
    let Some(newoid) = resolved[0] else {
        return Err(Error::fatal(message([&"invalid new object ID: '" as _, &new_text as _, &"'" as _])));
    };
    let old = match old_text {
        None => None,
        Some(old_text) => {
            let Some(oldoid) = resolved[1] else {
                return Err(Error::fatal(message([&"invalid old object ID: '" as _, &old_text as _, &"'" as _])));
            };
            Some(OldValue::Oid(oldoid))
        }
    };
    let update_context =
        UpdateContext { repository: &repository, environment: &context.environment, odb: &odb };
    let change = RefUpdate {
        name: refname.to_vec(),
        new: Some(NewValue::Oid(newoid)),
        old,
        symbolic: if no_deref { SymbolicPolicy::Replace } else { SymbolicPolicy::Follow },
        log: if create_reflog { LogPolicy::Always } else { LogPolicy::Configured },
        message: reason.unwrap_or_default(),
    };
    let result = refs.update(vec![change], &update_context);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    map_update_result(refname, result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeleteId {
    Message,
    NoDeref,
}

static DELETE_SYNTAX: Syntax<DeleteId> = Syntax {
    usage: &[REFS_DELETE_USAGE],
    options: &[
        Opt::new(DeleteId::Message, "", "message", "reason of the update").takes("reason"),
        Opt::new(DeleteId::NoDeref, "", "no-deref", "update <refname> not the one it points to"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn delete(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = DELETE_SYNTAX.parse(&context.environment, arguments)?;
    let mut reason: Option<Vec<u8>> = None;
    let mut no_deref = false;
    for event in &parsed.events {
        match event.id {
            DeleteId::Message => {
                reason = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
            DeleteId::NoDeref => no_deref = !event.negated,
        }
    }
    if parsed.arguments.is_empty() || parsed.arguments.len() > 2 {
        return Err(options::usage("delete requires reference name and an optional old object ID"));
    }
    check_message(&reason)?;
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, directory.as_path(), &refs)?;
    let refname = parsed.arguments[0].as_bytes();
    let old_text = parsed.arguments.get(1).map(|value| value.as_bytes());
    let old = match old_text {
        None => None,
        Some(old_text) => {
            let resolved =
                resolve_with(&repository, &context.environment, &directory, &refs, &odb, &[old_text])?;
            let Some(oldoid) = resolved[0] else {
                return Err(Error::fatal(message([&"invalid old object ID: '" as _, &old_text as _, &"'" as _])));
            };
            if oldoid.is_null() {
                return Err(Error::fatal("cannot delete reference with null old object ID"));
            }
            Some(OldValue::Oid(oldoid))
        }
    };
    let update_context =
        UpdateContext { repository: &repository, environment: &context.environment, odb: &odb };
    let change = RefUpdate {
        name: refname.to_vec(),
        new: Some(NewValue::Deleted),
        old,
        symbolic: if no_deref { SymbolicPolicy::Replace } else { SymbolicPolicy::Follow },
        log: LogPolicy::Configured,
        message: reason.unwrap_or_default(),
    };
    let result = refs.update(vec![change], &update_context);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    map_update_result(refname, result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenameId {
    Message,
}

static RENAME_SYNTAX: Syntax<RenameId> = Syntax {
    usage: &[REFS_RENAME_USAGE],
    options: &[Opt::new(RenameId::Message, "", "message", "reason of the update").takes("reason")],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn rename(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = RENAME_SYNTAX.parse(&context.environment, arguments)?;
    let mut reason: Option<Vec<u8>> = None;
    for event in &parsed.events {
        match event.id {
            RenameId::Message => {
                reason = if event.negated {
                    None
                } else {
                    event.value.as_ref().map(|value| value.as_bytes().to_vec())
                };
            }
        }
    }
    if parsed.arguments.len() != 2 {
        return Err(options::usage("rename requires old and new reference name"));
    }
    check_message(&reason)?;
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let old = parsed.arguments[0].as_bytes();
    let new = parsed.arguments[1].as_bytes();
    for name in [old, new] {
        if !refname::check_refname_format(name, RefNameOptions::default()) {
            return Err(Error::fatal(message([&"invalid ref format: '" as _, &name as _, &"'" as _])));
        }
    }
    if !matches!(refs.resolve(old)?, Resolution::Found { .. }) {
        return Err(Error::fatal(message([&"reference does not exist: '" as _, &old as _, &"'" as _])));
    }
    if matches!(refs.resolve(new)?, Resolution::Found { .. }) {
        return Err(Error::fatal(message([&"reference already exists: '" as _, &new as _, &"'" as _])));
    }
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, directory.as_path(), &refs)?;
    let update_context =
        UpdateContext { repository: &repository, environment: &context.environment, odb: &odb };
    let result = refs.rename(old, new, reason.as_deref().unwrap_or_default(), &update_context);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    match result {
        Ok(()) => Ok(0),
        Err(Error::Fatal(text)) | Err(Error::Failed { message: text, .. }) => {
            Err(Error::Failed { message: text, status: 1 })
        }
        Err(other) => Err(other),
    }
}

fn check_message(reason: &Option<Vec<u8>>) -> Result<()> {
    if reason.as_deref().is_some_and(|reason| reason.is_empty()) {
        return Err(Error::fatal("refusing to perform update with empty message"));
    }
    Ok(())
}

fn map_update_result(refname: &[u8], result: Result<()>) -> Result<u8> {
    match result {
        Ok(()) => Ok(0),
        Err(Error::Fatal(text)) | Err(Error::Failed { message: text, .. }) => {
            let mut message = b"update_ref failed for ref '".to_vec();
            message.extend_from_slice(refname);
            message.extend_from_slice(b"': ");
            message.extend_from_slice(&text);
            Err(Error::Failed { message, status: 1 })
        }
        Err(other) => Err(other),
    }
}

fn resolve_arg(names: &ObjectNames<'_>, hash: HashKind, text: &[u8]) -> Result<Option<Oid>> {
    if let Some(oid) = Oid::from_hex(hash, text) {
        return Ok(Some(oid));
    }
    match names.resolve(text, &ResolveOptions::default()) {
        Ok(Answer::Found(named)) => Ok(Some(named.oid)),
        Ok(_) => Ok(None),
        Err(error @ Error::Unsupported(_)) => Err(error),
        Err(_) => Ok(None),
    }
}

fn resolve_with(
    repository: &Repository,
    environment: &Environment,
    directory: &Path,
    refs: &Refs,
    odb: &Odb,
    texts: &[&[u8]],
) -> Result<Vec<Option<Oid>>> {
    let names = ObjectNames::new(repository, environment, directory, refs, odb).without_id_warnings();
    texts.iter().map(|text| resolve_arg(&names, repository.format.hash, text)).collect()
}
