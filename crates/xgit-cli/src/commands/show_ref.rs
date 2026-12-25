//! `git show-ref`: list references in a local repository.
//!
//! Behavior follows upstream `builtin/show-ref.c`.

use std::ffi::OsString;
use std::io::{self, BufRead as _, Read as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::config::Config;
use xgit_core::ctype;
use xgit_core::error::{errno_text, message};
use xgit_core::number;
use xgit_core::object::ObjectKind;
use xgit_core::odb::{Odb, ReadError};
use xgit_core::oid::Oid;
use xgit_core::refname::{self, RefNameOptions};
use xgit_core::refs::{Peeled, Reference, Refs, Resolution};
use xgit_core::repository::Repository;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Tags,
    Branches,
    Heads,
    Exists,
    Verify,
    HeadShort,
    Head,
    Dereference,
    Hash,
    Abbrev,
    Quiet,
    ExcludeExisting,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &[
        "git show-ref [--head] [-d | --dereference]\n             [-s | --hash[=<n>]] [--abbrev[=<n>]] [--branches] [--tags]\n             [--] [<pattern>...]",
        "git show-ref --verify [-q | --quiet] [-d | --dereference]\n             [-s | --hash[=<n>]] [--abbrev[=<n>]]\n             [--] [<ref>...]",
        "git show-ref --exclude-existing[=<pattern>]",
        "git show-ref --exists <ref>",
    ],
    options: &[
        Opt::new(
            Id::Tags,
            "",
            "tags",
            "only show tags (can be combined with --branches)",
        ),
        Opt::new(
            Id::Branches,
            "",
            "branches",
            "only show branches (can be combined with --tags)",
        ),
        Opt::new(Id::Heads, "", "heads", "deprecated synonym for --branches").hidden(),
        Opt::new(
            Id::Exists,
            "",
            "exists",
            "check for reference existence without resolving",
        ),
        Opt::new(
            Id::Verify,
            "",
            "verify",
            "stricter reference checking, requires exact ref path",
        ),
        Opt::new(
            Id::HeadShort,
            "h",
            "",
            "show the HEAD reference, even if it would be filtered out",
        )
        .hidden(),
        Opt::new(
            Id::Head,
            "",
            "head",
            "show the HEAD reference, even if it would be filtered out",
        ),
        Opt::new(Id::Dereference, "d", "dereference", "dereference tags into object IDs"),
        Opt::new(Id::Hash, "s", "hash", "only show SHA1 hash using <n> digits").may_take("n"),
        Opt::new(Id::Abbrev, "", "abbrev", "use <n> digits to display object names").may_take("n"),
        Opt::new(
            Id::Quiet,
            "q",
            "quiet",
            "do not print results to stdout (useful with --verify)",
        ),
        Opt::new(
            Id::ExcludeExisting,
            "",
            "exclude-existing",
            "show refs from stdin that aren't in local repository",
        )
        .may_take("pattern")
        .no_negation(),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

const ONELEVEL: RefNameOptions = RefNameOptions { allow_onelevel: true, refspec_pattern: false };
const MINIMUM_ABBREV: i32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AbbrevState {
    Numeric(i64),
    Configured,
}

#[derive(Debug)]
struct ExcludeExisting {
    enabled: bool,
    pattern: Option<Vec<u8>>,
}

#[derive(Debug)]
struct Settings {
    tags_only: bool,
    branches_only: bool,
    show_head: bool,
    exists: bool,
    verify: bool,
    deref_tags: bool,
    hash_only: bool,
    quiet: bool,
    abbrev: AbbrevState,
    exclude_existing: ExcludeExisting,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            tags_only: false,
            branches_only: false,
            show_head: false,
            exists: false,
            verify: false,
            deref_tags: false,
            hash_only: false,
            quiet: false,
            abbrev: AbbrevState::Numeric(0),
            exclude_existing: ExcludeExisting { enabled: false, pattern: None },
        }
    }
}

impl Settings {
    fn apply(&mut self, event: &Event<Id>) -> Result<()> {
        let on = !event.negated;
        match event.id {
            Id::Tags => self.tags_only = on,
            Id::Branches | Id::Heads => self.branches_only = on,
            Id::Exists => self.exists = on,
            Id::Verify => self.verify = on,
            Id::HeadShort | Id::Head => self.show_head = on,
            Id::Dereference => self.deref_tags = on,
            Id::Hash => {
                self.hash_only = true;
                if let Some(value) = &event.value {
                    self.abbrev = AbbrevState::Numeric(parse_abbrev("hash", value.as_bytes(), event.negated)?);
                }
            }
            Id::Abbrev => {
                self.abbrev = if event.negated {
                    AbbrevState::Numeric(0)
                } else if let Some(value) = &event.value {
                    AbbrevState::Numeric(parse_abbrev("abbrev", value.as_bytes(), false)?)
                } else {
                    AbbrevState::Configured
                };
            }
            Id::Quiet => self.quiet = on,
            Id::ExcludeExisting => {
                self.exclude_existing.enabled = true;
                self.exclude_existing.pattern = event.value.as_ref().map(|value| value.as_bytes().to_vec());
            }
        }
        Ok(())
    }

    fn incompatible(&self) -> Option<Vec<&'static str>> {
        let mut chosen = Vec::new();
        if self.exclude_existing.enabled {
            chosen.push("--exclude-existing");
        }
        if self.verify {
            chosen.push("--verify");
        }
        if self.exists {
            chosen.push("--exists");
        }
        (chosen.len() > 1).then_some(chosen)
    }
}

fn incompatible_message(names: &[&str]) -> Vec<u8> {
    let joined = match names {
        [one, two] => format!("'{one}' and '{two}'"),
        [one, two, three] => format!("'{one}', '{two}', and '{three}'"),
        _ => return Vec::new(),
    };
    format!("options {joined} cannot be used together").into_bytes()
}

/// Upstream `parse_opt_abbrev_cb` for an option value present on the command line.
fn parse_abbrev(name: &str, value: &[u8], _unset: bool) -> Result<i64> {
    let bad = || Error::Usage {
        text: format!("error: option `{name}' expects a numerical value\n").into_bytes(),
        requested: false,
    };
    if value.is_empty() {
        return Err(bad());
    }
    let (number, consumed) = number::leading_decimal(value).ok_or_else(bad)?;
    if consumed != value.len() {
        return Err(bad());
    }
    let mut digits = number as i32;
    if digits != 0 && digits < MINIMUM_ABBREV {
        digits = MINIMUM_ABBREV;
    }
    Ok(i64::from(digits))
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut settings = Settings::default();
    for event in &parsed.events {
        settings.apply(event)?;
    }
    if let Some(names) = settings.incompatible() {
        return Err(Error::Fatal(incompatible_message(&names)));
    }
    let repository = context.repository()?;
    let refs = Refs::open(&repository)?;
    let result = if settings.exclude_existing.enabled {
        exclude_existing(context, &refs, &settings.exclude_existing)
    } else if settings.verify {
        let odb = open_odb(context, &repository, &refs)?;
        verify(context, &repository, &refs, &odb, &settings, &parsed.arguments)
    } else if settings.exists {
        exists(&refs, &parsed.arguments)
    } else {
        let odb = open_odb(context, &repository, &refs)?;
        patterns(context, &repository, &refs, &odb, &settings, &parsed.arguments)
    };
    let _ = refs.notices().write_to(&mut io::stderr().lock());
    result
}

fn open_odb(context: &Context<'_>, repository: &Repository, refs: &Refs) -> Result<Odb> {
    let directory = context.directory()?.to_owned();
    Odb::open(repository, &context.environment, &directory, refs)
}

struct ShowOne {
    quiet: bool,
    hash_only: bool,
    deref_tags: bool,
    abbrev: i64,
}

fn show_one_options(settings: &Settings, repository: &Repository) -> Result<ShowOne> {
    let abbrev = match settings.abbrev {
        AbbrevState::Numeric(value) => value,
        AbbrevState::Configured => default_abbrev(&repository.config)?,
    };
    Ok(ShowOne {
        quiet: settings.quiet,
        hash_only: settings.hash_only,
        deref_tags: settings.deref_tags,
        abbrev,
    })
}

/// Upstream `default_abbrev` as `git_default_config` sets it from `core.abbrev`.
fn default_abbrev(config: &Config) -> Result<i64> {
    let Some(entry) = config.get("core.abbrev") else { return Ok(-1) };
    let value = entry.string()?;
    if value.eq_ignore_ascii_case(b"auto") {
        return Ok(-1);
    }
    let off = value.is_empty()
        || value.eq_ignore_ascii_case(b"false")
        || value.eq_ignore_ascii_case(b"no")
        || value.eq_ignore_ascii_case(b"off");
    if off {
        return Ok(64);
    }
    let digits = entry.small_integer()?;
    if digits < i64::from(MINIMUM_ABBREV) {
        return Err(Error::fatal(format!("abbrev length out of range: {digits}")));
    }
    Ok(digits)
}

fn show_one(
    context: &mut Context<'_>,
    odb: &Odb,
    show: &ShowOne,
    name: &[u8],
    oid: &Oid,
    peeled: Peeled,
) -> Result<()> {
    if !object_exists(odb, oid)? {
        let full = oid.to_string();
        return Err(Error::Fatal(message([
            &"git show-ref: bad ref " as _,
            &name as _,
            &" (" as _,
            &full as _,
            &")" as _,
        ])));
    }
    if show.quiet {
        return Ok(());
    }
    let hex = abbreviated(odb, oid, show.abbrev)?;
    let mut line = Vec::new();
    line.extend_from_slice(&hex);
    if !show.hash_only {
        line.push(b' ');
        line.extend_from_slice(name);
    }
    line.push(b'\n');
    context.write(&line)?;
    if !show.deref_tags {
        return Ok(());
    }
    if let Some(peeled) = peeled_oid(odb, oid, peeled)? {
        let hex = abbreviated(odb, &peeled, show.abbrev)?;
        let mut line = hex;
        line.push(b' ');
        line.extend_from_slice(name);
        line.extend_from_slice(b"^{}\n");
        context.write(&line)?;
    }
    Ok(())
}

/// Upstream `odb_has_object` with `ODB_HAS_OBJECT_RECHECK_PACKED | ODB_HAS_OBJECT_FETCH_PROMISOR`.
fn object_exists(odb: &Odb, oid: &Oid) -> Result<bool> {
    if odb.exists(oid)? {
        return Ok(true);
    }
    odb.look_for_new_packs()?;
    if odb.exists(oid)? {
        return Ok(true);
    }
    let _ = odb.info(oid)?;
    Ok(false)
}

/// Upstream `reference_get_peeled_oid`: an error peeling means no `^{}` line.
fn peeled_oid(odb: &Odb, oid: &Oid, peeled: Peeled) -> Result<Option<Oid>> {
    match peeled {
        Peeled::NotATag => Ok(None),
        Peeled::To(oid) => Ok(Some(oid)),
        Peeled::Unknown => {
            let info = match odb.info(oid) {
                Ok(Some(info)) => info,
                Ok(None) => return Ok(None),
                Err(ReadError::Failed(error @ Error::Unsupported(_))) => return Err(error),
                Err(_) => return Ok(None),
            };
            if info.kind != ObjectKind::Tag {
                return Ok(None);
            }
            match odb.peel_tags(oid) {
                Ok(Some((peeled, _))) => Ok(Some(peeled)),
                Ok(None) => Ok(None),
                Err(ReadError::Failed(error @ Error::Unsupported(_))) => Err(error),
                Err(_) => Ok(None),
            }
        }
    }
}

fn abbreviated(odb: &Odb, oid: &Oid, abbrev: i64) -> Result<Vec<u8>> {
    let full = oid.to_string().into_bytes();
    if abbrev == 0 || (abbrev > 0 && abbrev as usize >= oid.kind().hex_len()) {
        return Ok(full);
    }
    let least = if abbrev < 0 {
        odb.default_digits()?
    } else {
        usize::try_from(abbrev).unwrap_or(usize::MAX)
    };
    let length = odb.unique_digits(oid, least)?;
    Ok(full[..length.min(full.len())].to_vec())
}

fn patterns(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    settings: &Settings,
    arguments: &[OsString],
) -> Result<u8> {
    let show = show_one_options(settings, repository)?;
    let patterns: Vec<&[u8]> = arguments.iter().map(|argument| argument.as_bytes()).collect();
    let mut found = 0usize;
    if settings.show_head {
        if let Resolution::Found { oid, .. } = refs.resolve(b"HEAD")? {
            consider(
                context,
                odb,
                &show,
                &patterns,
                settings.show_head,
                &mut found,
                b"HEAD",
                &oid,
                Peeled::Unknown,
            )?;
        }
    }
    if settings.branches_only || settings.tags_only {
        if settings.branches_only {
            for reference in refs.list(b"refs/heads/")? {
                consider_reference(context, odb, &show, &patterns, settings.show_head, &mut found, &reference)?;
            }
        }
        if settings.tags_only {
            for reference in refs.list(b"refs/tags/")? {
                consider_reference(context, odb, &show, &patterns, settings.show_head, &mut found, &reference)?;
            }
        }
    } else {
        for reference in refs.list(b"refs/")? {
            consider_reference(context, odb, &show, &patterns, settings.show_head, &mut found, &reference)?;
        }
    }
    Ok(if found == 0 { 1 } else { 0 })
}

#[allow(clippy::too_many_arguments)]
fn consider_reference(
    context: &mut Context<'_>,
    odb: &Odb,
    show: &ShowOne,
    patterns: &[&[u8]],
    show_head: bool,
    found: &mut usize,
    reference: &Reference,
) -> Result<()> {
    consider(context, odb, show, patterns, show_head, found, &reference.name, &reference.oid, reference.peeled)
}

#[allow(clippy::too_many_arguments)]
fn consider(
    context: &mut Context<'_>,
    odb: &Odb,
    show: &ShowOne,
    patterns: &[&[u8]],
    show_head: bool,
    found: &mut usize,
    name: &[u8],
    oid: &Oid,
    peeled: Peeled,
) -> Result<()> {
    let matched = (show_head && name == b"HEAD")
        || patterns.is_empty()
        || patterns.iter().any(|pattern| matches_pattern(name, pattern));
    if !matched {
        return Ok(());
    }
    *found += 1;
    show_one(context, odb, show, name, oid, peeled)
}

fn matches_pattern(name: &[u8], pattern: &[u8]) -> bool {
    if pattern.len() > name.len() {
        return false;
    }
    let tail = &name[name.len() - pattern.len()..];
    if tail != pattern {
        return false;
    }
    pattern.len() == name.len() || name[name.len() - pattern.len() - 1] == b'/'
}

fn verify(
    context: &mut Context<'_>,
    repository: &Repository,
    refs: &Refs,
    odb: &Odb,
    settings: &Settings,
    arguments: &[OsString],
) -> Result<u8> {
    if arguments.is_empty() {
        return Err(Error::fatal("--verify requires a reference"));
    }
    let show = show_one_options(settings, repository)?;
    for argument in arguments {
        let name = argument.as_bytes();
        let oid = if name.starts_with(b"refs/") || refname_is_safe(name) {
            match refs.resolve(name) {
                Ok(Resolution::Found { oid, .. }) => Some(oid),
                Err(error @ Error::Unsupported(_)) => return Err(error),
                _ => None,
            }
        } else {
            None
        };
        if let Some(oid) = oid {
            show_one(context, odb, &show, name, &oid, Peeled::Unknown)?;
        } else if !show.quiet {
            return Err(Error::Fatal(message([&"'" as _, &name as _, &"' - not a valid ref" as _])));
        } else {
            return Ok(1);
        }
    }
    Ok(0)
}

/// Upstream `refname_is_safe` for the root refs that show-ref passes to it.
fn refname_is_safe(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().all(|&byte| byte.is_ascii_uppercase() || byte == b'_')
}

fn exists(refs: &Refs, arguments: &[OsString]) -> Result<u8> {
    if arguments.is_empty() {
        return Err(Error::fatal("--exists requires a reference"));
    }
    if arguments.len() > 1 {
        return Err(Error::fatal("--exists requires exactly one reference"));
    }
    match raw_ref_exists(refs, arguments[0].as_bytes()) {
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
    if refname::check_refname_format(name, ONELEVEL) {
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

fn exclude_existing(context: &mut Context<'_>, refs: &Refs, options: &ExcludeExisting) -> Result<u8> {
    let existing: std::collections::BTreeSet<Vec<u8>> =
        refs.list(b"refs/")?.into_iter().map(|reference| reference.name).collect();
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut chunk = Vec::new();
    loop {
        chunk.clear();
        let read = input
            .by_ref()
            .take(1023)
            .read_until(b'\n', &mut chunk)
            .map_err(|error| Error::fatal(format!("could not read the input: {}", errno_text(&error))))?;
        if read == 0 {
            break;
        }
        let end = chunk.iter().position(|&byte| byte == 0).unwrap_or(chunk.len());
        let mut line = chunk[..end].to_vec();
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.len() >= 3 && line[line.len() - 3..] == *b"^{}" {
            line.truncate(line.len() - 3);
        }
        let len = line.len();
        let start = line[..len].iter().rposition(|&byte| ctype::is_space(byte)).map_or(0, |at| at + 1);
        let name = &line[start..len];
        if let Some(pattern) = &options.pattern
            && (name.len() < pattern.len() || !name.starts_with(pattern.as_slice()))
        {
            continue;
        }
        if !refname::check_refname_format(name, RefNameOptions::default()) {
            refs.notices().warning(message([&"ref '" as _, &name as _, &"' ignored" as _]));
            let _ = refs.notices().write_to(&mut io::stderr().lock());
            continue;
        }
        if !existing.contains(name) {
            context.write(&line)?;
            context.write(b"\n")?;
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_whole_components_at_the_end() {
        assert!(matches_pattern(b"refs/heads/master", b"master"));
        assert!(matches_pattern(b"refs/remotes/origin/master", b"master"));
        assert!(matches_pattern(b"refs/tags/jedi/master", b"master"));
        assert!(matches_pattern(b"refs/heads/master", b"refs/heads/master"));
        assert!(!matches_pattern(b"refs/heads/mymaster", b"master"));
        assert!(!matches_pattern(b"refs/remotes/master/jedi", b"master"));
        assert!(!matches_pattern(b"refs/heads/master", b"refs/heads"));
    }

    #[test]
    fn abbrev_values_follow_parse_opt_abbrev_cb() {
        assert_eq!(parse_abbrev("abbrev", b"12", false).unwrap(), 12);
        assert_eq!(parse_abbrev("abbrev", b"2", false).unwrap(), 4);
        assert_eq!(parse_abbrev("abbrev", b"0", false).unwrap(), 0);
        assert_eq!(parse_abbrev("abbrev", b"-1", false).unwrap(), 4);
        assert!(parse_abbrev("abbrev", b"", false).is_err());
        assert!(parse_abbrev("abbrev", b"5x", false).is_err());
    }

    #[test]
    fn root_ref_names_are_safe_only_with_capitals_and_underscores() {
        assert!(refname_is_safe(b"HEAD"));
        assert!(refname_is_safe(b"CHERRY_PICK_HEAD"));
        assert!(!refname_is_safe(b""));
        assert!(!refname_is_safe(b"main"));
        assert!(!refname_is_safe(b"HEAD/1"));
    }
}
