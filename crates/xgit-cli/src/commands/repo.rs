//! `git repo`: retrieve information about the repository.

use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;

use xgit_core::error::message;
use xgit_core::odb::Odb;
use xgit_core::progress::Progress;
use xgit_core::refs::Refs;
use xgit_core::repo_info::{self, Format, INFO_FIELDS};
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{self, Opt, Rules, Syntax};

const INFO_USAGE_1: &str = "git repo info [--format=(lines|nul) | -z] [--all | <key>...]";
const INFO_USAGE_2: &str = "git repo info --keys [--format=(lines|nul) | -z]";
const STRUCTURE_USAGE: &str = "git repo structure [--format=(table|lines|nul) | -z]";

static SYNTAX: Syntax<()> = Syntax {
    usage: &[INFO_USAGE_1, INFO_USAGE_2, STRUCTURE_USAGE],
    options: &[],
    rules: Rules { keep_dashdash: true, stop_at_non_option: true, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum InfoId {
    Format,
    Nul,
    All,
    Keys,
}

static INFO_SYNTAX: Syntax<InfoId> = Syntax {
    usage: &[INFO_USAGE_1, INFO_USAGE_2],
    options: &[
        Opt::new(InfoId::Format, "", "format", "output format").takes("format").no_negation(),
        Opt::new(InfoId::Nul, "z", "", "synonym for --format=nul").no_negation(),
        Opt::new(InfoId::All, "", "all", "print all keys/values"),
        Opt::new(InfoId::Keys, "", "keys", "show keys"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum StructureId {
    Format,
    Nul,
    Progress,
}

static STRUCTURE_SYNTAX: Syntax<StructureId> = Syntax {
    usage: &[STRUCTURE_USAGE],
    options: &[
        Opt::new(StructureId::Format, "", "format", "output format").takes("format").no_negation(),
        Opt::new(StructureId::Nul, "z", "", "synonym for --format=nul").no_negation(),
        Opt::new(StructureId::Progress, "", "progress", "show progress"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    SYNTAX.parse(&context.environment, arguments)?;
    match arguments.split_first() {
        Some((word, rest)) if word == "info" => run_info(context, rest),
        Some((word, rest)) if word == "structure" => run_structure(context, rest),
        Some((word, _)) if word != "--" && word != "--end-of-options" => {
            let word = word.as_os_str();
            Err(SYNTAX.misuse(Some(&message([&"unknown subcommand: `" as _, &word as _, &"'" as _]))))
        }
        _ => Err(SYNTAX.misuse(Some(b"need a subcommand"))),
    }
}

fn parse_format(value: &OsStr) -> Result<Format> {
    match value.as_bytes() {
        b"lines" => Ok(Format::Lines),
        b"nul" => Ok(Format::Nul),
        b"table" => Ok(Format::Table),
        other => {
            let mut text = b"invalid format '".to_vec();
            text.extend_from_slice(other);
            text.push(b'\'');
            Err(Error::Fatal(text))
        }
    }
}

fn run_info(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = INFO_SYNTAX.parse(&context.environment, arguments)?;
    let mut format = Format::Lines;
    let mut all = false;
    let mut keys = false;
    for event in parsed.events {
        match event.id {
            InfoId::Format => {
                if let Some(value) = event.value {
                    format = parse_format(&value)?;
                }
            }
            InfoId::Nul => format = Format::Nul,
            InfoId::All => all = !event.negated,
            InfoId::Keys => keys = !event.negated,
        }
    }
    if keys && (all || !parsed.arguments.is_empty()) {
        return Err(Error::fatal("--keys cannot be used with a <key> or --all"));
    }
    if keys {
        if !matches!(format, Format::Lines | Format::Nul) {
            return Err(Error::fatal("--keys can only be used with --format=lines or --format=nul"));
        }
        let mut out = Vec::new();
        repo_info::append_info_keys(format, &mut out);
        context.write(&out)?;
        return Ok(0);
    }
    if !matches!(format, Format::Lines | Format::Nul) {
        return Err(Error::fatal("unsupported output format"));
    }
    if all && !parsed.arguments.is_empty() {
        return Err(Error::fatal("--all and <key> cannot be used together"));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let mut failed = false;
    let mut out = Vec::new();
    if all {
        for field in INFO_FIELDS {
            let value = field.value(&repository, &context.environment, &directory);
            repo_info::append_info_field(field.key.as_bytes(), &value, format, &mut out);
        }
    } else {
        for argument in &parsed.arguments {
            let key = argument.as_bytes();
            match repo_info::find_info_field(key) {
                Some(field) => {
                    let value = field.value(&repository, &context.environment, &directory);
                    repo_info::append_info_field(key, &value, format, &mut out);
                }
                None => {
                    failed = true;
                    let mut line = b"error: key '".to_vec();
                    line.extend_from_slice(key);
                    line.extend_from_slice(b"' not found\n");
                    let _ = io::stderr().lock().write_all(&line);
                }
            }
        }
    }
    context.write(&out)?;
    if failed {
        return Err(Error::Status(255));
    }
    Ok(0)
}

fn run_structure(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = STRUCTURE_SYNTAX.parse(&context.environment, arguments)?;
    let mut format = Format::Table;
    let mut show_progress = None;
    for event in parsed.events {
        match event.id {
            StructureId::Format => {
                if let Some(value) = event.value {
                    format = parse_format(&value)?;
                }
            }
            StructureId::Nul => format = Format::Nul,
            StructureId::Progress => show_progress = Some(!event.negated),
        }
    }
    if !parsed.arguments.is_empty() {
        return Err(options::usage("too many arguments"));
    }
    let repository = context.repository()?;
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;
    let show_progress = show_progress.unwrap_or_else(|| io::stderr().is_terminal());
    let mut stderr = io::stderr().lock();
    let mut refs_progress = if show_progress {
        Some(Progress::start_delayed(&context.environment, "Counting references", None)?)
    } else {
        None
    };
    let pending = repo_info::count_references(&refs, &mut |count| {
        if let Some(progress) = &mut refs_progress {
            progress.update(&mut stderr, count);
        }
    })?;
    if let Some(progress) = refs_progress {
        progress.stop(&mut stderr);
    }
    let mut objects_progress = if show_progress {
        Some(Progress::start_delayed(&context.environment, "Counting objects", None)?)
    } else {
        None
    };
    let objects = repo_info::count_objects(
        &repository,
        &context.environment,
        &directory,
        &odb,
        &refs,
        &pending,
        &mut |count| {
            if let Some(progress) = &mut objects_progress {
                progress.update(&mut stderr, count);
            }
        },
    )?;
    if let Some(progress) = objects_progress {
        progress.stop(&mut stderr);
    }
    drop(stderr);
    let stats = repo_info::Structure { refs: pending.counts, objects };
    let text = repo_info::render_structure(&stats, format);
    context.write(&text)?;
    Ok(0)
}
