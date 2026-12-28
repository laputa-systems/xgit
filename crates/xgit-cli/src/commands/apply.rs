//! `git apply`: apply a patch to files and/or the index, ported from upstream `builtin/apply.c`.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::apply::{self, Options, Run};
use xgit_core::config;
use xgit_core::convert::Precompose;
use xgit_core::odb::{Notices, Odb};
use xgit_core::repository::RepositoryForConfig;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Event, Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Exclude,
    Include,
    P,
    NoAdd,
    Stat,
    AllowBinaryReplacement,
    Binary,
    Numstat,
    Summary,
    Check,
    Index,
    IntentToAdd,
    Cached,
    UnsafePaths,
    Apply,
    Threeway,
    Ours,
    Theirs,
    Union,
    BuildFakeAncestor,
    Z,
    Context,
    Whitespace,
    IgnoreSpaceChange,
    IgnoreWhitespace,
    Reverse,
    UnidiffZero,
    Reject,
    AllowOverlap,
    Verbose,
    Quiet,
    InaccurateEof,
    Recount,
    Directory,
    AllowEmpty,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git apply [<options>] [<patch>...]"],
    options: &[
        Opt::new(Id::Exclude, "", "exclude", "don't apply changes matching the given path")
            .takes("path")
            .no_negation(),
        Opt::new(Id::Include, "", "include", "apply changes matching the given path")
            .takes("path")
            .no_negation(),
        Opt::new(
            Id::P,
            "p",
            "",
            "remove <num> leading slashes from traditional diff paths",
        )
        .takes("num")
        .no_negation(),
        Opt::new(Id::NoAdd, "", "no-add", "ignore additions made by the patch"),
        Opt::new(
            Id::Stat,
            "",
            "stat",
            "instead of applying the patch, output diffstat for the input",
        ),
        Opt::new(
            Id::AllowBinaryReplacement,
            "",
            "allow-binary-replacement",
            "allow binary replacement",
        ),
        Opt::new(Id::Binary, "", "binary", "allow binary replacement"),
        Opt::new(
            Id::Numstat,
            "",
            "numstat",
            "show number of added and deleted lines in decimal notation",
        ),
        Opt::new(
            Id::Summary,
            "",
            "summary",
            "instead of applying the patch, output a summary for the input",
        ),
        Opt::new(
            Id::Check,
            "",
            "check",
            "instead of applying the patch, see if the patch is applicable",
        ),
        Opt::new(
            Id::Index,
            "",
            "index",
            "make sure the patch is applicable to the current index",
        ),
        Opt::new(
            Id::IntentToAdd,
            "N",
            "intent-to-add",
            "mark new files with `git add --intent-to-add`",
        ),
        Opt::new(
            Id::Cached,
            "",
            "cached",
            "apply a patch without touching the working tree",
        ),
        Opt::new(
            Id::UnsafePaths,
            "",
            "unsafe-paths",
            "accept a patch that touches outside the working area",
        ),
        Opt::new(
            Id::Apply,
            "",
            "apply",
            "also apply the patch (use with --stat/--summary/--check)",
        ),
        Opt::new(
            Id::Threeway,
            "3",
            "3way",
            "attempt three-way merge, fall back on normal patch if that fails",
        ),
        Opt::new(Id::Ours, "", "ours", "for conflicts, use our version").no_negation(),
        Opt::new(Id::Theirs, "", "theirs", "for conflicts, use their version").no_negation(),
        Opt::new(Id::Union, "", "union", "for conflicts, use a union version").no_negation(),
        Opt::new(
            Id::BuildFakeAncestor,
            "",
            "build-fake-ancestor",
            "build a temporary index based on embedded index information",
        )
        .takes("file"),
        Opt::new(Id::Z, "z", "", "paths are separated with NUL character").no_negation(),
        Opt::new(
            Id::Context,
            "C",
            "",
            "ensure at least <n> lines of context match",
        )
        .takes("n")
        .no_negation(),
        Opt::new(
            Id::Whitespace,
            "",
            "whitespace",
            "detect new or modified lines that have whitespace errors",
        )
        .takes("action")
        .no_negation(),
        Opt::new(
            Id::IgnoreSpaceChange,
            "",
            "ignore-space-change",
            "ignore changes in whitespace when finding context",
        ),
        Opt::new(
            Id::IgnoreWhitespace,
            "",
            "ignore-whitespace",
            "ignore changes in whitespace when finding context",
        ),
        Opt::new(Id::Reverse, "R", "reverse", "apply the patch in reverse"),
        Opt::new(
            Id::UnidiffZero,
            "",
            "unidiff-zero",
            "don't expect at least one line of context",
        ),
        Opt::new(
            Id::Reject,
            "",
            "reject",
            "leave the rejected hunks in corresponding *.rej files",
        ),
        Opt::new(Id::AllowOverlap, "", "allow-overlap", "allow overlapping hunks"),
        Opt::new(Id::Verbose, "v", "verbose", "be more verbose"),
        Opt::new(Id::Quiet, "q", "quiet", "be more quiet"),
        Opt::new(
            Id::InaccurateEof,
            "",
            "inaccurate-eof",
            "tolerate incorrectly detected missing new-line at the end of file",
        ),
        Opt::new(
            Id::Recount,
            "",
            "recount",
            "do not trust the line counts in the hunk headers",
        ),
        Opt::new(
            Id::Directory,
            "",
            "directory",
            "prepend <root> to all filenames",
        )
        .takes("root")
        .no_negation(),
        Opt::new(
            Id::AllowEmpty,
            "",
            "allow-empty",
            "don't return error for empty patches",
        ),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

fn parse_p_value(value: &[u8]) -> Result<usize> {
    let invalid = || {
        let mut text = b"option -p expects a non-negative integer, got '".to_vec();
        text.extend_from_slice(value);
        text.push(b'\'');
        Error::Fatal(text)
    };
    let text = std::str::from_utf8(value).map_err(|_| invalid())?;
    let number: i32 = text.parse().map_err(|_| invalid())?;
    if number < 0 {
        return Err(invalid());
    }
    Ok(number as usize)
}

fn parse_context(value: &[u8]) -> Result<u32> {
    let text = std::str::from_utf8(value).unwrap_or("");
    let (digits, multiplier) = match text.as_bytes().last() {
        Some(b'k' | b'K') => (&text[..text.len() - 1], 1024u64),
        Some(b'm' | b'M') => (&text[..text.len() - 1], 1024u64 * 1024),
        Some(b'g' | b'G') => (&text[..text.len() - 1], 1024u64 * 1024 * 1024),
        _ => (text, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(Error::Usage {
            text: b"error: option `context' expects a numerical value\n".to_vec(),
            requested: false,
        });
    }
    let value: u64 = digits.parse().map_err(|_| Error::Usage {
        text: b"error: option `context' expects a non-negative integer value with an optional k/m/g suffix\n"
            .to_vec(),
        requested: false,
    })?;
    let value = value.saturating_mul(multiplier);
    Ok(u32::try_from(value).unwrap_or(u32::MAX))
}

fn normalize_directory(value: &[u8]) -> Result<Vec<u8>> {
    let rejected = || {
        let mut text = b"unable to normalize directory: '".to_vec();
        text.extend_from_slice(value);
        text.push(b'\'');
        Error::Usage { text: [b"error: ".as_slice(), &text, b"\n"].concat(), requested: false }
    };
    if value.is_empty() {
        return Ok(Vec::new());
    }
    let absolute = value[0] == b'/';
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in value.split(|&byte| byte == b'/') {
        match part {
            b"" | b"." => {}
            b".." => {
                if parts.last().is_some_and(|last| *last != b"..") {
                    parts.pop();
                } else if absolute {
                    return Err(rejected());
                } else {
                    return Err(rejected());
                }
            }
            _ => parts.push(part),
        }
    }
    let mut out = Vec::new();
    if absolute {
        out.push(b'/');
    }
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    if !out.is_empty() && out.last() != Some(&b'/') {
        out.push(b'/');
    }
    Ok(out)
}

fn prefix_filename(prefix: &[u8], argument: &[u8]) -> Vec<u8> {
    if argument.first() == Some(&b'/') || prefix.is_empty() {
        argument.to_vec()
    } else {
        let mut out = prefix.to_vec();
        out.extend_from_slice(argument);
        out
    }
}

fn fold(options: &mut Options, event: &Event<Id>) -> Result<()> {
    let value = || event.value.as_ref().map(|value| value.as_bytes());
    let bad_number = |what: &str| Error::Usage {
        text: format!("error: {what}\n").into_bytes(),
        requested: false,
    };
    match event.id {
        Id::Exclude => {
            let pattern = value().unwrap_or_default().to_vec();
            options.limits.push((pattern, true));
        }
        Id::Include => {
            let pattern = value().unwrap_or_default().to_vec();
            options.limits.push((pattern, false));
            options.has_include = true;
        }
        Id::P => options.p_value = Some(parse_p_value(value().unwrap_or_default())?),
        Id::NoAdd => options.no_add = !event.negated,
        Id::Stat => options.stat = !event.negated,
        Id::AllowBinaryReplacement | Id::Binary => {}
        Id::Numstat => options.numstat = !event.negated,
        Id::Summary => options.summary = !event.negated,
        Id::Check => options.check = !event.negated,
        Id::Index => options.index = !event.negated,
        Id::IntentToAdd => options.intent_to_add = !event.negated,
        Id::Cached => options.cached = !event.negated,
        Id::UnsafePaths => options.unsafe_paths = !event.negated,
        Id::Apply => options.force_apply = !event.negated,
        Id::Threeway => options.threeway = !event.negated,
        Id::Ours => options.merge_variant = if event.negated { 0 } else { 1 },
        Id::Theirs => options.merge_variant = if event.negated { 0 } else { 2 },
        Id::Union => options.merge_variant = if event.negated { 0 } else { 3 },
        Id::BuildFakeAncestor => {
            options.fake_ancestor = if event.negated { None } else { value().map(<[u8]>::to_vec) };
        }
        Id::Z => options.line_termination = if event.negated { b'\n' } else { 0 },
        Id::Context => {
            options.context = Some(if event.negated {
                0
            } else {
                parse_context(value().unwrap_or_default())?
            });
        }
        Id::Whitespace => {
            if event.negated {
                return Err(bad_number("option `whitespace' takes no value"));
            }
            let raw = value().unwrap_or_default().to_vec();
            match raw.as_slice() {
                b"warn" | b"nowarn" | b"error" | b"error-all" | b"strip" | b"fix" => {
                    options.whitespace = Some(raw);
                }
                _ => {
                    let mut text = b"unrecognized whitespace option '".to_vec();
                    text.extend_from_slice(&raw);
                    text.push(b'\'');
                    return Err(Error::Usage {
                        text: [b"error: ".as_slice(), &text, b"\n"].concat(),
                        requested: false,
                    });
                }
            }
        }
        Id::IgnoreSpaceChange | Id::IgnoreWhitespace => {
            options.ignore_whitespace = Some(!event.negated);
        }
        Id::Reverse => options.reverse = !event.negated,
        Id::UnidiffZero => options.unidiff_zero = !event.negated,
        Id::Reject => options.reject = !event.negated,
        Id::AllowOverlap => options.allow_overlap = !event.negated,
        Id::Verbose => {
            if event.negated {
                options.verbosity = 0;
            } else if options.verbosity >= 0 {
                options.verbosity += 1;
            } else {
                options.verbosity = 1;
            }
        }
        Id::Quiet => {
            if event.negated {
                options.verbosity = 0;
            } else if options.verbosity <= 0 {
                options.verbosity -= 1;
            } else {
                options.verbosity = -1;
            }
        }
        Id::InaccurateEof => options.inaccurate_eof = !event.negated,
        Id::Recount => options.recount = !event.negated,
        Id::Directory => {
            let raw = value().unwrap_or_default();
            options.directory = normalize_directory(raw)?;
        }
        Id::AllowEmpty => options.allow_empty = !event.negated,
    }
    Ok(())
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut options = Options::default();
    for event in &parsed.events {
        fold(&mut options, event)?;
    }
    if options.merge_variant != 0 && !options.threeway {
        return Err(Error::Fatal(
            b"--ours, --theirs, and --union require --3way".to_vec(),
        ));
    }
    let notices = Notices::default();
    let found = RepositoryForConfig::discover(&context.environment, context.directory()?, &notices)?;
    let _ = notices.write_to(&mut io::stderr().lock());
    let view = found.as_ref().map(RepositoryForConfig::view);
    let repository = match view.as_ref() {
        Some(view) => Some(view.contents()?),
        None => None,
    };
    let (prefix, odb, config) = match repository {
        Some(repository) => {
            let directory = context.directory()?.to_owned();
            let prefix = context.follow_setup(repository)?;
            let refs = Refs::open(repository)?;
            let odb = Odb::open(repository, &context.environment, &directory, &refs)?;
            (prefix.as_bytes().to_vec(), Some(odb), repository.config.clone())
        }
        None => (Vec::new(), None, config::Config::load(&context.environment, None)?),
    };
    if let Some(fake) = options.fake_ancestor.as_mut() {
        *fake = prefix_filename(&prefix, fake);
    }
    let precompose = Precompose::from_config(&config)?;
    let patch_arguments: Vec<Vec<u8>> = parsed
        .arguments
        .iter()
        .map(|argument| precompose.bytes(argument.as_bytes()))
        .collect();
    let directory = context.directory()?.to_owned();
    let mut stdin = io::stdin();
    let mut stderr = io::stderr().lock();
    let result = {
        let Context { environment, out, .. } = context;
        let environment = &*environment;
        let sink: &mut dyn io::Write = &mut **out;
        apply::run(Run {
            environment,
            repository,
            odb: odb.as_ref(),
            config: &config,
            prefix: &prefix,
            directory: &directory,
            options,
            arguments: patch_arguments,
            stdin: &mut stdin,
            stdout: sink,
            stderr: &mut stderr,
        })
    };
    result
}
