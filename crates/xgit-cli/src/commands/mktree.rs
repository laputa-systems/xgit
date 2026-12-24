//! `git mktree`: build tree objects from non-recursive `ls-tree` output.

use std::ffi::OsString;
use std::io::{self, BufRead as _};
use std::path::PathBuf;

use xgit_core::config::{Config, Entry};
use xgit_core::error::errno_text;
use xgit_core::object::{self, ObjectKind};
use xgit_core::odb::Odb;
use xgit_core::permissions::Sharing;
use xgit_core::refs::Refs;
use xgit_core::tree;
use xgit_core::{Error, Result, loose};

use crate::context::Context;
use crate::options::{Opt, Rules, Syntax};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Id {
    NulTerminated,
    Missing,
    Batch,
}

static SYNTAX: Syntax<Id> = Syntax {
    usage: &["git mktree [-z] [--missing] [--batch]"],
    options: &[
        Opt::new(Id::NulTerminated, "z", "", "input is NUL terminated"),
        Opt::new(Id::Missing, "", "missing", "allow missing objects"),
        Opt::new(Id::Batch, "", "batch", "allow creation of more than one tree"),
    ],
    rules: Rules { keep_dashdash: false, stop_at_non_option: false, keep_unknown: false },
};

pub fn run(context: &mut Context<'_>, arguments: &[OsString]) -> Result<u8> {
    let parsed = SYNTAX.parse(&context.environment, arguments)?;
    let mut nul_terminated = false;
    let mut allow_missing = false;
    let mut batch = false;
    for event in &parsed.events {
        match event.id {
            Id::NulTerminated => {
                if !event.negated {
                    nul_terminated = true;
                }
            }
            Id::Missing => allow_missing = !event.negated,
            Id::Batch => batch = !event.negated,
        }
    }

    let repository = context.repository()?;
    if let Some(root) = repository.work_tree.as_ref()
        && repository.prefix(context.directory()?).is_some()
    {
        context.change_directory(root)?;
    }
    let directory = context.directory()?.to_owned();
    let hash = repository.format.hash;
    let sharing = Sharing::from_config(&repository.config)?;
    let level = compression_level(&repository.config)?;
    let objects_dir = match context.environment.get("GIT_OBJECT_DIRECTORY").filter(|path| !path.is_empty()) {
        Some(path) => {
            let path = PathBuf::from(path);
            if path.is_absolute() { path } else { directory.join(path) }
        }
        None => repository.common_dir.join("objects"),
    };
    let odb = {
        let refs = Refs::open(&repository)?;
        Odb::open(&repository, &context.environment, &directory, &refs)?
    };

    let delimiter = if nul_terminated { 0 } else { b'\n' };
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut entries: Vec<tree::TreeEntry> = Vec::new();
    let mut got_eof = false;
    while !got_eof {
        loop {
            let mut line = Vec::new();
            let read = input.read_until(delimiter, &mut line).map_err(|error| {
                Error::fatal(format!("read error from stdin: {}", errno_text(&error)))
            })?;
            if read == 0 {
                got_eof = true;
                break;
            }
            if line.last() == Some(&delimiter) {
                line.pop();
            }
            if line.first().copied().unwrap_or(0) == 0 {
                if batch {
                    break;
                }
                return Err(Error::fatal("input format error: (blank line only valid in batch mode)"));
            }
            entries.push(tree::parse_ls_tree_entry(&line, nul_terminated, allow_missing, &odb)?);
        }
        if batch && got_eof && entries.is_empty() {
            // The final newline after a tree is optional, so a trailing end of input
            // before any entry creates no tree.
        } else {
            let content = tree::serialize_tree(&mut entries);
            let oid = object::hash_object(hash, ObjectKind::Tree, &content)?;
            loose::write(&objects_dir, sharing, level, ObjectKind::Tree, &content, oid)?;
            let mut text = oid.to_string().into_bytes();
            text.push(b'\n');
            context.write(&text)?;
            context.out.flush().map_err(|error| crate::context::write_error(&error))?;
        }
        entries.clear();
    }
    Ok(0)
}

fn compression_level(config: &Config) -> Result<i32> {
    let mut level = -1;
    let mut loose_seen = false;
    for entry in config.entries() {
        match entry.key.as_slice() {
            b"core.loosecompression" => {
                level = parse_level(entry)?;
                loose_seen = true;
            }
            b"core.compression" if !loose_seen => {
                level = parse_level(entry)?;
            }
            _ => {}
        }
    }
    Ok(level)
}

fn parse_level(entry: &Entry) -> Result<i32> {
    let level = entry.integer()?;
    if level == -1 {
        Ok(-1)
    } else if (0..=9).contains(&level) {
        Ok(level as i32)
    } else {
        Err(Error::fatal(format!("bad zlib compression level {level}")))
    }
}
