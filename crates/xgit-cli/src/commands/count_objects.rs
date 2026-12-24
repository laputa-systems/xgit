//! `git count-objects`: loose objects and the disk space they take, with a verbose breakdown
//! of packs, garbage and alternates. Ported from upstream Git `builtin/count-objects.c`.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use xgit_core::odb::{GarbageKind, Odb, linked_checkout_garbage};
use xgit_core::quote;
use xgit_core::refs::Refs;
use xgit_core::{Error, Result};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    Verbose,
    HumanReadable,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git count-objects [-v] [-H | --human-readable]"],
    options: &[
        Opt::new(Id::Verbose, "v", "verbose", "be verbose"),
        Opt::new(
            Id::HumanReadable,
            "H",
            "human-readable",
            "print sizes in human readable format",
        ),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

#[derive(Default)]
struct Counts {
    loose: u64,
    loose_size: u64,
    packed: u64,
    packs: u64,
    size_pack: u64,
    prune_packable: u64,
    garbage: u64,
    garbage_size: u64,
}

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let repository = context.repository()?;
    let mut verbose = 0u64;
    let mut human_readable = false;
    for event in &parsed.events {
        match event.id {
            Id::Verbose => {
                if event.negated {
                    verbose = 0;
                } else {
                    verbose = verbose.saturating_add(1);
                }
            }
            Id::HumanReadable => human_readable = !event.negated,
        }
    }
    let verbose = verbose > 0;
    if !parsed.arguments.is_empty() {
        return Err(SYNTAX.misuse(None));
    }
    if context.environment.get("GIT_DIR").is_none() {
        let target = repository.work_tree.as_deref().unwrap_or(repository.git_dir.as_path());
        context.change_directory(target)?;
    }
    let directory = context.directory()?.to_owned();
    let refs = Refs::open(&repository)?;
    let odb = Odb::open(&repository, &context.environment, &directory, &refs)?;

    let outcome = count(context, &repository, &odb, verbose, human_readable);
    let _ = odb.notices().write_to(&mut io::stderr().lock());
    outcome?;
    Ok(0)
}

/// Prints the count and, with `verbose`, the breakdown, to `context`.
fn count(
    context: &mut Context<'_>,
    repository: &xgit_core::repository::Repository,
    odb: &Odb,
    verbose: bool,
    human_readable: bool,
) -> Result<()> {
    let mut counts = Counts::default();
    if verbose {
        for path in linked_checkout_garbage(repository) {
            report_garbage(&mut counts, GarbageKind::Garbage, &path, &path);
        }
    }
    let mut failure: Option<Error> = None;
    odb.loose_files(&mut |file| match &file.oid {
        Some(oid) => match fs::symlink_metadata(&file.path) {
            Ok(metadata) if metadata.is_file() => {
                counts.loose_size += metadata.blocks() * 512;
                counts.loose += 1;
                if verbose {
                    match odb.packed(oid) {
                        Ok(true) => counts.prune_packable += 1,
                        Ok(false) => {}
                        Err(problem) => {
                            failure.get_or_insert(problem.into());
                        }
                    }
                }
            }
            _ => {
                if verbose {
                    report_garbage(&mut counts, GarbageKind::Garbage, &file.path, &file.display);
                }
            }
        },
        None => {
            if verbose {
                report_garbage(&mut counts, GarbageKind::Garbage, &file.path, &file.display);
            }
        }
    });
    if let Some(error) = failure {
        return Err(error);
    }

    if verbose {
        let (packs, garbage) = odb.packs(true)?;
        for item in garbage {
            report_garbage(&mut counts, item.kind, &item.path, &item.display);
        }
        for pack in packs {
            counts.packed += u64::from(pack.objects);
            counts.size_pack += pack.pack_size + pack.index_size;
            counts.packs += 1;
        }
        let size = |bytes: u64| {
            if human_readable {
                humanise(bytes)
            } else {
                (bytes / 1024).to_string()
            }
        };
        let text = format!(
            "count: {}\nsize: {}\nin-pack: {}\npacks: {}\nsize-pack: {}\n\
             prune-packable: {}\ngarbage: {}\nsize-garbage: {}\n",
            counts.loose,
            size(counts.loose_size),
            counts.packed,
            counts.packs,
            size(counts.size_pack),
            counts.prune_packable,
            counts.garbage,
            size(counts.garbage_size),
        );
        context.write(text.as_bytes())?;
        for alternate in odb.alternates() {
            let mut line = b"alternate: ".to_vec();
            quote::quote_c_style(alternate.as_os_str().as_bytes(), false, &mut line);
            line.push(b'\n');
            context.write(&line)?;
        }
    } else {
        let size = if human_readable {
            humanise(counts.loose_size)
        } else {
            format!("{} kilobytes", counts.loose_size / 1024)
        };
        context.write(format!("{} objects, {}\n", counts.loose, size).as_bytes())?;
    }
    Ok(())
}

fn report_garbage(counts: &mut Counts, kind: GarbageKind, actual: &Path, display: &Path) {
    let description = match kind {
        GarbageKind::Garbage => "garbage found",
        GarbageKind::NoPackOrIndex => "no corresponding .idx or .pack",
        GarbageKind::NoIndex => "no corresponding .idx",
        GarbageKind::NoPack => "no corresponding .pack",
    };
    if let Ok(metadata) = fs::metadata(actual) {
        counts.garbage_size += metadata.len();
    }
    let mut line = b"warning: ".to_vec();
    line.extend_from_slice(description.as_bytes());
    line.extend_from_slice(b": ");
    line.extend_from_slice(display.as_os_str().as_bytes());
    line.push(b'\n');
    let _ = io::stderr().lock().write_all(&line);
    counts.garbage += 1;
}

/// Upstream `strbuf_humanise_bytes`: IEC units and the exact rounding it uses.
fn humanise(bytes: u64) -> String {
    if bytes > 1 << 30 {
        format!("{}.{:02} GiB", bytes >> 30, (bytes & ((1 << 30) - 1)) / 10737419)
    } else if bytes > 1 << 20 {
        let x = bytes as u32 + 5243;
        format!("{}.{:02} MiB", x >> 20, ((x & ((1 << 20) - 1)) * 100) >> 20)
    } else if bytes > 1 << 10 {
        let x = bytes as u32 + 5;
        format!("{}.{:02} KiB", x >> 10, ((x & ((1 << 10) - 1)) * 100) >> 10)
    } else {
        format!("{bytes} {}", if bytes == 1 { "byte" } else { "bytes" })
    }
}
