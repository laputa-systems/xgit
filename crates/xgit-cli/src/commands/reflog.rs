//! `git reflog`: manage reflog information.
//!
//! Behavior follows upstream `builtin/reflog.c`, `reflog.c` and `reflog-walk.c`.

use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::date;
use xgit_core::error::message;
use xgit_core::grep::{self, GrepOptions, HeaderField, PatternToken};
use xgit_core::mailmap::Mailmap;
use xgit_core::object_name::ObjectNames;
use xgit_core::odb::Odb;
use xgit_core::oid::Oid;
use xgit_core::refname::{RefNameOptions, check_refname_format};
use xgit_core::refs::{Refs, UpdateContext};
use xgit_core::reflog::expire::{self, DeleteFlags, ExpireOptions};
use xgit_core::reflog::show::{self, Abbrev, Format, ShowContext, ShowOptions};
use xgit_core::reflog::walk;
use xgit_core::reflog::write;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax, usage};

const SHOW_USAGE: &str = "git reflog [show] [<log-options>] [<ref>]";
const LIST_USAGE: &str = "git reflog list";
const EXISTS_USAGE: &str = "git reflog exists <ref>";
const WRITE_USAGE: &str = "git reflog write <ref> <old-oid> <new-oid> <message>";
const DELETE_USAGE: &str =
    "git reflog delete [--rewrite] [--updateref]\n                  [--dry-run | -n] [--verbose] <ref>@{<specifier>}...";
const DROP_USAGE: &str = "git reflog drop [--all [--single-worktree] | <refs>...]";
const EXPIRE_USAGE: &str = "git reflog expire [--expire=<time>] [--expire-unreachable=<time>]\n                  [--rewrite] [--updateref] [--stale-fix]\n                  [--dry-run | -n] [--verbose] [--all [--single-worktree] | <refs>...]";

const ALLOW_ONELEVEL: RefNameOptions = RefNameOptions { allow_onelevel: true, refspec_pattern: false };
const FULL_NAME: RefNameOptions = RefNameOptions { allow_onelevel: false, refspec_pattern: false };

static TOP: Syntax<()> = Syntax {
    usage: &[SHOW_USAGE, LIST_USAGE, EXISTS_USAGE, WRITE_USAGE, DELETE_USAGE, DROP_USAGE, EXPIRE_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpireId {
    DryRun,
    Rewrite,
    UpdateRef,
    Verbose,
    Expire,
    ExpireUnreachable,
    StaleFix,
    All,
    SingleWorktree,
}

static EXPIRE: Syntax<ExpireId> = Syntax {
    usage: &[EXPIRE_USAGE],
    options: &[
        Opt::new(ExpireId::DryRun, "n", "dry-run", "do not actually prune any entries"),
        Opt::new(ExpireId::Rewrite, "", "rewrite", "rewrite the old SHA1 with the new SHA1 of the entry that now precedes it"),
        Opt::new(ExpireId::UpdateRef, "", "updateref", "update the reference to the value of the top reflog entry"),
        Opt::new(ExpireId::Verbose, "", "verbose", "print extra information on screen"),
        Opt::new(ExpireId::Expire, "", "expire", "prune entries older than the specified time")
            .takes("timestamp")
            .no_negation(),
        Opt::new(
            ExpireId::ExpireUnreachable,
            "",
            "expire-unreachable",
            "prune entries older than <time> that are not reachable from the current tip of the branch",
        )
        .takes("timestamp")
        .no_negation(),
        Opt::new(ExpireId::StaleFix, "", "stale-fix", "prune any reflog entries that point to broken commits"),
        Opt::new(ExpireId::All, "", "all", "process the reflogs of all references"),
        Opt::new(ExpireId::SingleWorktree, "", "single-worktree", "limits processing to reflogs from the current worktree only"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static DELETE: Syntax<ExpireId> = Syntax {
    usage: &[DELETE_USAGE],
    options: &[
        Opt::new(ExpireId::DryRun, "n", "dry-run", "do not actually prune any entries"),
        Opt::new(ExpireId::Rewrite, "", "rewrite", "rewrite the old SHA1 with the new SHA1 of the entry that now precedes it"),
        Opt::new(ExpireId::UpdateRef, "", "updateref", "update the reference to the value of the top reflog entry"),
        Opt::new(ExpireId::Verbose, "", "verbose", "print extra information on screen"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DropId {
    All,
    SingleWorktree,
}

static DROP: Syntax<DropId> = Syntax {
    usage: &[DROP_USAGE],
    options: &[
        Opt::new(DropId::All, "", "all", "drop the reflogs of all references"),
        Opt::new(DropId::SingleWorktree, "", "single-worktree", "drop reflogs from the current worktree only"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static EXISTS: Syntax<()> = Syntax {
    usage: &[EXISTS_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static LIST: Syntax<()> = Syntax {
    usage: &[LIST_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

static WRITE: Syntax<()> = Syntax {
    usage: &[WRITE_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

/// Runs `git reflog`.
pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    if let Some(first) = arguments.first() {
        if first == "-h" || first == "--help-all" {
            let help = TOP.parse(&context.environment, &arguments[..1]);
            return match help {
                Err(error) => Err(error),
                Ok(_) => Ok(0),
            };
        }
        match first.as_bytes() {
            b"show" => return show_command(context, &arguments[1..]),
            b"list" => return list_command(context, &arguments[1..]),
            b"exists" => return exists_command(context, &arguments[1..]),
            b"write" => return write_command(context, &arguments[1..]),
            b"delete" => return delete_command(context, &arguments[1..]),
            b"drop" => return drop_command(context, &arguments[1..]),
            b"expire" => return expire_command(context, &arguments[1..]),
            _ => {}
        }
    }
    show_command(context, arguments)
}

fn error_text(error: &Error) -> Vec<u8> {
    match error {
        Error::Fatal(text) | Error::Unsupported(text) => text.clone(),
        Error::Failed { message, .. } => message.clone(),
        Error::Usage { text, .. } => text.clone(),
        Error::Status(_) | Error::ClosedOutput => Vec::new(),
    }
}

fn write_error(text: &[u8]) {
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(b"error: ");
    let _ = stderr.write_all(&xgit_core::ctype::without_controls(text));
    let _ = stderr.write_all(b"\n");
}

fn exists_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = EXISTS.parse(&context.environment, arguments)?;
    let Some(refname) = parsed.arguments.first() else { return Err(EXISTS.misuse(None)) };
    let refname = refname.as_bytes();
    if !check_refname_format(refname, ALLOW_ONELEVEL) {
        return Err(Error::fatal(message([&"invalid ref format: " as _, &refname as _])));
    }
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    Ok(if refs.reflog(refname)?.is_some() { 0 } else { 1 })
}

fn list_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = LIST.parse(&context.environment, arguments)?;
    if let Some(argument) = parsed.arguments.first() {
        return Err(Error::Failed {
            message: message([&"list does not accept arguments: '" as _, &argument.as_bytes() as _, &"'" as _]),
            status: 255,
        });
    }
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let mut out = Vec::new();
    for name in refs.reflog_names()? {
        out.extend_from_slice(&name);
        out.push(b'\n');
    }
    context.write(&out)?;
    Ok(0)
}

fn write_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = WRITE.parse(&context.environment, arguments)?;
    if parsed.arguments.len() != 4 {
        return Err(WRITE.misuse(None));
    }
    let refname = parsed.arguments[0].as_bytes();
    if !write::is_root_ref(refname) && !check_refname_format(refname, FULL_NAME) {
        return Err(Error::fatal(message([&"invalid reference name: " as _, &refname as _])));
    }
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let directory = context.directory()?.to_owned();
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let hash = repository.format.hash;
    let parse_id = |argument: &OsString, what: &str| -> Result<Oid> {
        Oid::from_hex(hash, argument.as_bytes()).ok_or_else(|| {
            let head = format!("invalid {what} object ID: '");
            Error::fatal(message([&head.as_str() as _, &argument.as_bytes() as _, &"'" as _]))
        })
    };
    let old = parse_id(&parsed.arguments[1], "old")?;
    if !old.is_null() && !odb.exists(&old)? {
        return Err(Error::fatal(message([
            &"old object '" as _,
            &parsed.arguments[1].as_bytes() as _,
            &"' does not exist" as _,
        ])));
    }
    let new = parse_id(&parsed.arguments[2], "new")?;
    if !new.is_null() && !odb.exists(&new)? {
        return Err(Error::fatal(message([
            &"new object '" as _,
            &parsed.arguments[2].as_bytes() as _,
            &"' does not exist" as _,
        ])));
    }
    let update_context = UpdateContext { repository: &repository, environment: &context.environment, odb: &odb };
    write::append(&refs, &update_context, refname, old, new, parsed.arguments[3].as_bytes())?;
    Ok(0)
}

fn show_usage() -> Error {
    Error::Usage { text: format!("usage: {SHOW_USAGE}\n\n").into_bytes(), requested: true }
}

fn set_format(options: &mut ShowOptions, value: &[u8]) -> Result<()> {
    let value = value
        .strip_prefix(b"format:")
        .or_else(|| value.strip_prefix(b"tformat:"))
        .unwrap_or(value);
    options.format = match value {
        b"short" => Format::Short,
        b"oneline" => Format::Oneline,
        b"medium" | b"full" | b"fuller" | b"raw" | b"email" | b"mboxrd" | b"reference" => {
            return Err(Error::unsupported(format!(
                "pretty format '{}'",
                String::from_utf8_lossy(value)
            )));
        }
        other if other.contains(&b'%') => Format::User(other.to_vec()),
        other => {
            return Err(Error::unsupported(format!(
                "pretty format '{}'",
                String::from_utf8_lossy(other)
            )));
        }
    };
    Ok(())
}

fn parse_usize(option: &str, value: &[u8]) -> Result<usize> {
    std::str::from_utf8(value)
        .ok()
        .and_then(|text| text.parse().ok())
        .ok_or_else(|| Error::fatal(format!("option `{option}' expects a numerical value")))
}

fn show_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let mut options = ShowOptions::new(date::now(&context.environment));
    let config = context.config()?;
    let mut grep = GrepOptions::new(&context.environment)?;
    grep.apply_config(&config)?;
    let mut argument: Option<Vec<u8>> = None;
    let mut pathspec_mode = false;
    let mut at = 0;
    while at < arguments.len() {
        let word = arguments[at].as_bytes();
        if pathspec_mode {
            options.pathspecs.push(word.to_vec());
            at += 1;
            continue;
        }
        if word == b"--" {
            pathspec_mode = true;
            at += 1;
            continue;
        }
        if word == b"-h" || word == b"--help-all" {
            return Err(show_usage());
        }
        if word.starts_with(b"--") {
            let (name, inline) = match word.iter().position(|&byte| byte == b'=') {
                Some(split) => (&word[..split], Some(&word[split + 1..])),
                None => (word, None),
            };
            let value = |at: &mut usize| -> Result<Vec<u8>> {
                if let Some(value) = inline {
                    return Ok(value.to_vec());
                }
                *at += 1;
                arguments
                    .get(*at)
                    .map(|word| word.as_bytes().to_vec())
                    .ok_or_else(|| Error::fatal(format!("option `{}' requires a value", String::from_utf8_lossy(&name[2..]))))
            };
            match name {
                b"--format" | b"--pretty" => {
                    let text = value(&mut at)?;
                    set_format(&mut options, &text)?;
                }
                b"--oneline" => options.format = Format::Oneline,
                b"--date" => {
                    let text = value(&mut at)?;
                    options.date_mode = date::parse_date_format(&text, false)?;
                    options.date_explicit = true;
                }
                b"--abbrev-commit" => {
                    if !matches!(options.abbrev, Abbrev::Digits(_)) {
                        options.abbrev = Abbrev::Digits(None);
                    }
                }
                b"--no-abbrev-commit" => options.abbrev = Abbrev::Full,
                b"--abbrev" => {
                    let text = value(&mut at)?;
                    options.abbrev = Abbrev::Digits(Some(parse_usize("abbrev", &text)?));
                }
                b"--max-count" => {
                    let text = value(&mut at)?;
                    options.max_count = Some(parse_usize("max-count", &text)?);
                }
                b"--walk-reflogs" => {}
                b"--all" => options.all_refs = true,
                b"--grep" => {
                    let text = value(&mut at)?;
                    grep::append_pattern(
                        &mut grep,
                        &text,
                        Some(b"command line"),
                        0,
                        PatternToken::PatternBody,
                    );
                }
                b"--grep-reflog" => {
                    let text = value(&mut at)?;
                    options.use_reflog_filter = true;
                    grep::append_header_pattern(&mut grep, HeaderField::Reflog, &text);
                }
                b"--author" => {
                    let text = value(&mut at)?;
                    grep::append_header_pattern(&mut grep, HeaderField::Author, &text);
                }
                b"--committer" => {
                    let text = value(&mut at)?;
                    grep::append_header_pattern(&mut grep, HeaderField::Committer, &text);
                }
                b"--regexp-ignore-case" => grep.ignore_case = true,
                b"--extended-regexp" => grep.pattern_type = grep::PatternType::Ere,
                b"--fixed-strings" => grep.pattern_type = grep::PatternType::Fixed,
                b"--perl-regexp" => grep.pattern_type = grep::PatternType::Pcre,
                b"--basic-regexp" => grep.pattern_type = grep::PatternType::Bre,
                b"--all-match" => grep.all_match = true,
                b"--invert-grep" => grep.no_body_match = true,
                other => {
                    return Err(Error::unsupported(format!(
                        "reflog show option {}",
                        String::from_utf8_lossy(other)
                    )));
                }
            }
            at += 1;
            continue;
        }
        if word == b"-n" || (word.starts_with(b"-n") && word[2..].iter().all(u8::is_ascii_digit)) {
            let text = if word.len() > 2 {
                word[2..].to_vec()
            } else {
                at += 1;
                arguments
                    .get(at)
                    .map(|word| word.as_bytes().to_vec())
                    .ok_or_else(|| Error::fatal("option `-n' requires a value"))?
            };
            options.max_count = Some(parse_usize("n", &text)?);
            at += 1;
            continue;
        }
        if word.len() > 1 && word[0] == b'-' && word[1..].iter().all(u8::is_ascii_digit) {
            let count = parse_usize("max-count", &word[1..])?;
            options.max_count = Some(count);
            at += 1;
            continue;
        }
        if word == b"-g" {
            at += 1;
            continue;
        }
        if word == b"-i" {
            grep.ignore_case = true;
            at += 1;
            continue;
        }
        if word == b"-E" {
            grep.pattern_type = grep::PatternType::Ere;
            at += 1;
            continue;
        }
        if word == b"-F" {
            grep.pattern_type = grep::PatternType::Fixed;
            at += 1;
            continue;
        }
        if word == b"-P" {
            grep.pattern_type = grep::PatternType::Pcre;
            at += 1;
            continue;
        }
        if word.len() > 1 && word[0] == b'-' {
            return Err(Error::unsupported(format!(
                "reflog show option {}",
                String::from_utf8_lossy(word)
            )));
        }
        if argument.is_some() {
            return Err(Error::unsupported("more than one reflog argument to show"));
        }
        argument = Some(word.to_vec());
        at += 1;
    }
    grep::compile_patterns(&mut grep)?;
    let repository = context.repository()?;
    options.prefix = repository
        .prefix(context.directory()?)
        .map(|prefix| prefix.as_os_str().as_bytes().to_vec())
        .unwrap_or_default();
    let out = {
        let refs = Refs::open(&repository)?;
        let directory = context.directory()?.to_owned();
        let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
        let names = ObjectNames::new(&repository, &context.environment, &directory, &refs, &odb);
        let mailmap = if !grep.header_patterns.is_empty()
            && config.flag("log.mailmap")?.unwrap_or(true)
        {
            Some(Mailmap::load(&repository, &context.environment, &directory, &odb, &names)?)
        } else {
            None
        };
        let show_context = ShowContext {
            repository: &repository,
            environment: &context.environment,
            refs: &refs,
            odb: &odb,
            config: &config,
            mailmap: mailmap.as_ref(),
        };
        let result = show::show(&show_context, &names, &options, argument.as_deref(), &grep);
        let mut stderr = std::io::stderr().lock();
        let _ = refs.notices().write_to(&mut stderr);
        let _ = odb.notices().write_to(&mut stderr);
        result?
    };
    context.write(&out)?;
    Ok(0)
}

fn delete_flags(events: &[crate::options::Event<ExpireId>]) -> DeleteFlags {
    let mut flags = DeleteFlags::default();
    for event in events {
        let on = !event.negated;
        match event.id {
            ExpireId::DryRun => flags.dry_run = on,
            ExpireId::Rewrite => flags.rewrite = on,
            ExpireId::UpdateRef => flags.update_ref = on,
            ExpireId::Verbose => flags.verbose = on,
            _ => {}
        }
    }
    flags
}

fn delete_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = DELETE.parse(&context.environment, arguments)?;
    if parsed.arguments.is_empty() {
        return Err(Error::Failed { message: b"no reflog specified to delete".to_vec(), status: 255 });
    }
    let flags = delete_flags(&parsed.events);
    let repository = context.repository()?;
    let out = {
        let refs = Refs::open(&repository)?;
        let directory = context.directory()?.to_owned();
        let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
        let update = UpdateContext { repository: &repository, environment: &context.environment, odb: &odb };
        let mut out = Vec::new();
        let mut failed = false;
        for argument in &parsed.arguments {
            if let Err(error) = expire::delete_rev(&refs, &update, argument.as_bytes(), flags, &mut out) {
                let text = error_text(&error);
                if !text.is_empty() {
                    write_error(&text);
                }
                failed = true;
            }
        }
        let mut stderr = std::io::stderr().lock();
        let _ = refs.notices().write_to(&mut stderr);
        let _ = odb.notices().write_to(&mut stderr);
        drop(stderr);
        context.write(&out)?;
        failed
    };
    if out {
        Err(Error::Status(255))
    } else {
        Ok(0)
    }
}

fn drop_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = DROP.parse(&context.environment, arguments)?;
    let mut do_all = false;
    let mut single_worktree = false;
    for event in &parsed.events {
        let on = !event.negated;
        match event.id {
            DropId::All => do_all = on,
            DropId::SingleWorktree => single_worktree = on,
        }
    }
    if do_all && !parsed.arguments.is_empty() {
        return Err(usage("references specified along with --all"));
    }
    let repository = context.repository()?;
    let failed = {
        let refs = Refs::open(&repository)?;
        let directory = context.directory()?.to_owned();
        let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
        let update = UpdateContext { repository: &repository, environment: &context.environment, odb: &odb };
        let mut failed = false;
        if do_all {
            for name in expire::all_reflog_names(&repository, &refs, single_worktree)? {
                if let Err(error) = refs.delete_reflog(&name, &update) {
                    let text = error_text(&error);
                    if !text.is_empty() {
                        write_error(&text);
                    }
                    failed = true;
                }
            }
        }
        for argument in &parsed.arguments {
            let name = match walk::dwim_log(&refs, argument.as_bytes())? {
                Some(name) => name,
                None => {
                    write_error(&message([
                        &"reflog could not be found: '" as _,
                        &argument.as_bytes() as _,
                        &"'" as _,
                    ]));
                    failed = true;
                    continue;
                }
            };
            if let Err(error) = refs.delete_reflog(&name, &update) {
                let text = error_text(&error);
                if !text.is_empty() {
                    write_error(&text);
                }
                failed = true;
            }
        }
        let mut stderr = std::io::stderr().lock();
        let _ = refs.notices().write_to(&mut stderr);
        drop(stderr);
        failed
    };
    if failed {
        Err(Error::Status(255))
    } else {
        Ok(0)
    }
}

fn expire_named(
    refs: &Refs,
    update: &UpdateContext<'_>,
    name: &[u8],
    options: &ExpireOptions,
    out: &mut Vec<u8>,
    failed: &mut bool,
) {
    if let Err(error) = expire::expire_ref(refs, update, name, options, out) {
        let text = error_text(&error);
        if !text.is_empty() {
            write_error(&text);
        }
        *failed = true;
    }
}

fn expire_command(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let repository = context.repository()?;
    let now = date::now(&context.environment);
    let mut options = ExpireOptions::from_config(&repository.config, now)?;
    let parsed = EXPIRE.parse(&context.environment, arguments)?;
    let mut do_all = false;
    let mut single_worktree = false;
    for event in &parsed.events {
        let on = !event.negated;
        match event.id {
            ExpireId::DryRun => options.dry_run = on,
            ExpireId::Rewrite => options.rewrite = on,
            ExpireId::UpdateRef => options.update_ref = on,
            ExpireId::Verbose => options.verbose = on,
            ExpireId::StaleFix => options.stalefix = on,
            ExpireId::All => do_all = on,
            ExpireId::SingleWorktree => single_worktree = on,
            ExpireId::Expire | ExpireId::ExpireUnreachable => {
                let which = if event.id == ExpireId::Expire { "--expire" } else { "--expire-unreachable" };
                let value = event.value.as_ref().ok_or_else(|| Error::fatal(format!("option `{which}' requires a value")))?;
                let seconds = date::parse_expiry_date(value.as_bytes(), now).ok_or_else(|| {
                    Error::fatal(message([
                        &"invalid timestamp '" as _,
                        &value.as_bytes() as _,
                        &format!("' given to '{which}'") as _,
                    ]))
                })?;
                if event.id == ExpireId::Expire {
                    options.expire_total = seconds;
                    options.explicit_total = true;
                } else {
                    options.expire_unreachable = seconds;
                    options.explicit_unreachable = true;
                }
            }
        }
    }
    let out = {
        let refs = Refs::open(&repository)?;
        let directory = context.directory()?.to_owned();
        let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
        let update = UpdateContext { repository: &repository, environment: &context.environment, odb: &odb };
        let mut out = Vec::new();
        if options.stalefix && options.verbose {
            out.extend_from_slice(b"Marking reachable objects...\n");
        }
        let mut failed = false;
        if do_all {
            for name in expire::all_reflog_names(&repository, &refs, single_worktree)? {
                expire_named(&refs, &update, &name, &options, &mut out, &mut failed);
            }
        }
        for argument in &parsed.arguments {
            match walk::dwim_log(&refs, argument.as_bytes())? {
                Some(name) => expire_named(&refs, &update, &name, &options, &mut out, &mut failed),
                None => {
                    write_error(&message([
                        &"reflog could not be found: '" as _,
                        &argument.as_bytes() as _,
                        &"'" as _,
                    ]));
                    failed = true;
                }
            }
        }
        let mut stderr = std::io::stderr().lock();
        let _ = refs.notices().write_to(&mut stderr);
        let _ = odb.notices().write_to(&mut stderr);
        drop(stderr);
        context.write(&out)?;
        failed
    };
    if out {
        Err(Error::Status(255))
    } else {
        Ok(0)
    }
}
